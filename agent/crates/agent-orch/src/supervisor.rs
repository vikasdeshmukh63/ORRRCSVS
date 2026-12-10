//! The supervisor plans a goal, then runs its subtasks as a dependency graph. Independent subtasks run in
//! parallel (up to `max_parallel`), each as its own agent loop with the role's mode and model. A subtask waits
//! for its write paths to be free, and a file write outside its leases is refused by the tool guard.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use agent_core::{
    AgentLoop, AgentResult, ChangeTracker, ExecutionId, IdeHostBridge, LoopConfig, LoopOutcome, Message, Provider, Role, ToolRegistry,
};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::{Semaphore, broadcast, watch};
use tokio::task::JoinError;

use crate::guard::{FILE_WRITE_TOOLS, LeaseGuard};
use crate::lease::{FileLeaseManager, LeaseBlocked, LeaseSet};
use crate::plan::{PlanError, SubTask, parse_plan, validate_plan};
use crate::role::AgentRole;
use crate::router::ModelRouter;

/// Subtasks that run at the same time when the config does not say.
pub const DEFAULT_MAX_PARALLEL: usize = 3;

/// Characters of an upstream subtask's report passed to a dependent subtask.
const DEPENDENCY_CHARS: usize = 4_000;

/// Builds the tool set each run starts with: the chat's tools, plus any MCP or memory tools.
pub type ToolFactory = Arc<dyn Fn() -> ToolRegistry + Send + Sync>;

const PLANNER_INSTRUCTIONS: &str = "Split the user's goal into at most 12 small subtasks. Reply with one JSON object in a ```json block of this shape: \
{\"tasks\": [{\"id\": \"short-kebab-id\", \"role\": \"planner|research|frontend|backend|testing|debugging|reviewer\", \
\"title\": \"...\", \"instruction\": \"self-contained instruction\", \"depends_on\": [\"ids\"], \"write_paths\": [\"workspace-relative files or folders\"]}]}. \
Use research to read code first, frontend, backend, testing or debugging for changes, and reviewer last. \
Give each writer only the paths it needs: a subtask can change nothing outside its write_paths. Do not change files yourself.";

#[derive(Clone)]
pub struct SupervisorConfig {
    pub workspace_root: PathBuf,
    pub max_parallel: usize,
    /// Model steps one subtask may take.
    pub max_steps: usize,
    pub host_bridge: Option<Arc<dyn IdeHostBridge>>,
    pub record_traces: bool,
}

impl SupervisorConfig {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self { workspace_root: workspace_root.into(), max_parallel: DEFAULT_MAX_PARALLEL, max_steps: 12, host_bridge: None, record_traces: false }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Succeeded,
    Failed(String),
    /// Not run, because a subtask it depends on did not succeed.
    Skipped(String),
    Cancelled,
}

impl TaskStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed(_) => "failed",
            Self::Skipped(_) => "skipped",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskReport {
    pub id: String,
    pub role: AgentRole,
    pub title: String,
    pub status: TaskStatus,
    /// The member's final reply.
    pub output: String,
    /// Files the member changed, workspace-relative.
    pub changed_files: Vec<String>,
    /// Changed files outside the member's leases. Stays empty while the guard holds.
    pub undeclared_writes: Vec<String>,
    pub steps: usize,
}

impl TaskReport {
    fn without_run(task: &SubTask, status: TaskStatus) -> Self {
        Self {
            id: task.id.clone(),
            role: task.role,
            title: task.title.clone(),
            status,
            output: String::new(),
            changed_files: Vec::new(),
            undeclared_writes: Vec::new(),
            steps: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisorReport {
    pub goal: String,
    /// One report per subtask, in plan order.
    pub tasks: Vec<TaskReport>,
}

impl SupervisorReport {
    pub fn succeeded(&self) -> bool {
        self.tasks.iter().all(|task| task.status.is_success())
    }

    /// Every file changed by any member, once each, in plan order.
    pub fn changed_files(&self) -> Vec<String> {
        let mut files: Vec<String> = Vec::new();
        for file in self.tasks.iter().flat_map(|task| task.changed_files.iter()) {
            if !files.contains(file) {
                files.push(file.clone());
            }
        }
        files
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupervisorEvent {
    Started { tasks: usize },
    /// A subtask is waiting until another subtask releases a path it needs.
    TaskWaiting { id: String, path: String, held_by: String },
    TaskStarted { id: String, role: AgentRole },
    TaskFinished(TaskReport),
    Finished { succeeded: bool },
}

#[derive(Clone)]
pub struct Supervisor {
    router: Arc<ModelRouter>,
    config: SupervisorConfig,
    tools: ToolFactory,
    leases: FileLeaseManager,
    events: broadcast::Sender<SupervisorEvent>,
}

/// Everything one subtask needs, moved into its task.
#[derive(Clone)]
struct TaskContext {
    router: Arc<ModelRouter>,
    config: SupervisorConfig,
    tools: ToolFactory,
    leases: FileLeaseManager,
    events: broadcast::Sender<SupervisorEvent>,
    cancel: watch::Receiver<bool>,
    permits: Arc<Semaphore>,
}

impl Supervisor {
    pub fn new(router: ModelRouter, config: SupervisorConfig) -> Self {
        let (events, _) = broadcast::channel(256);
        let tools: ToolFactory = Arc::new(ToolRegistry::mvp);
        Self { router: Arc::new(router), config, tools, leases: FileLeaseManager::new(), events }
    }

    /// Replaces the tool set each run starts with.
    pub fn with_tools(mut self, tools: ToolFactory) -> Self {
        self.tools = tools;
        self
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SupervisorEvent> {
        self.events.subscribe()
    }

    /// The lease table, for a view of which member is writing where.
    pub fn leases(&self) -> &FileLeaseManager {
        &self.leases
    }

    /// Asks the Planner role for a plan for `goal` and reads it.
    pub async fn plan(&self, goal: &str, cancel: watch::Receiver<bool>) -> Result<Vec<SubTask>, PlanError> {
        let target = self.router.resolve(AgentRole::Planner).clone();
        let system = format!("{}\n\n{PLANNER_INSTRUCTIONS}", AgentRole::Planner.system_prompt());
        let messages = vec![Message::text(Role::System, system), Message::text(Role::User, goal)];
        let config = build_config(&self.config, AgentRole::Planner, target.model.clone(), ChangeTracker::new());
        let outcome = run_loop((self.tools)(), target.provider, config, messages, cancel).await.map_err(|error| PlanError::Planner(error.to_string()))?;
        if outcome.cancelled {
            return Err(PlanError::Planner("cancelled".into()));
        }
        parse_plan(&last_reply(&outcome.messages))
    }

    /// Plans `goal`, then runs the plan.
    pub async fn run_goal(&self, goal: &str, cancel: watch::Receiver<bool>) -> Result<SupervisorReport, PlanError> {
        let tasks = self.plan(goal, cancel.clone()).await?;
        self.run(goal, tasks, cancel).await
    }

    /// Runs a plan. Every subtask gets a report, in plan order, even when it was skipped or cancelled.
    pub async fn run(&self, goal: &str, tasks: Vec<SubTask>, cancel: watch::Receiver<bool>) -> Result<SupervisorReport, PlanError> {
        let tasks = validate_plan(&tasks)?;
        let _ = self.events.send(SupervisorEvent::Started { tasks: tasks.len() });
        let ctx = TaskContext {
            router: self.router.clone(),
            config: self.config.clone(),
            tools: self.tools.clone(),
            leases: self.leases.clone(),
            events: self.events.clone(),
            cancel,
            permits: Arc::new(Semaphore::new(self.config.max_parallel.max(1))),
        };

        let mut reports: HashMap<String, TaskReport> = HashMap::new();
        let mut running: HashSet<String> = HashSet::new();
        let mut inflight: FuturesUnordered<Pin<Box<dyn std::future::Future<Output = (String, Result<TaskReport, JoinError>)> + Send>>> = FuturesUnordered::new();

        loop {
            // Start every subtask whose dependencies succeeded; skip those with a failed dependency. A skip can
            // unblock or doom others, so repeat until nothing changes.
            let mut skipped_any = true;
            while skipped_any {
                skipped_any = false;
                for task in &tasks {
                    if reports.contains_key(&task.id) || running.contains(&task.id) {
                        continue;
                    }
                    let failed_dep = task.depends_on.iter().find(|dep| reports.get(*dep).is_some_and(|report| !report.status.is_success()));
                    if let Some(dep) = failed_dep {
                        let report = TaskReport::without_run(task, TaskStatus::Skipped(format!("`{dep}` did not succeed")));
                        let _ = self.events.send(SupervisorEvent::TaskFinished(report.clone()));
                        reports.insert(task.id.clone(), report);
                        skipped_any = true;
                    } else if task.depends_on.iter().all(|dep| reports.get(dep).is_some_and(|report| report.status.is_success())) {
                        running.insert(task.id.clone());
                        let upstream: Vec<TaskReport> = task.depends_on.iter().filter_map(|dep| reports.get(dep).cloned()).collect();
                        let handle = tokio::spawn(run_subtask(ctx.clone(), task.clone(), upstream));
                        let id = task.id.clone();
                        inflight.push(Box::pin(async move { (id, handle.await) }));
                    }
                }
            }

            if inflight.is_empty() {
                break;
            }
            let Some((id, outcome)) = inflight.next().await else { break };
            running.remove(&id);
            let report = match outcome {
                Ok(report) => report,
                Err(error) => {
                    let task = tasks.iter().find(|task| task.id == id).expect("running tasks come from the plan");
                    TaskReport::without_run(task, TaskStatus::Failed(format!("the subtask stopped unexpectedly: {error}")))
                }
            };
            let _ = self.events.send(SupervisorEvent::TaskFinished(report.clone()));
            reports.insert(id, report);
        }

        let tasks_report: Vec<TaskReport> = tasks
            .iter()
            .map(|task| {
                reports.remove(&task.id).unwrap_or_else(|| TaskReport::without_run(task, TaskStatus::Skipped("the plan could not be scheduled".into())))
            })
            .collect();
        let report = SupervisorReport { goal: goal.to_owned(), tasks: tasks_report };
        let _ = self.events.send(SupervisorEvent::Finished { succeeded: report.succeeded() });
        Ok(report)
    }
}

async fn run_subtask(ctx: TaskContext, task: SubTask, upstream: Vec<TaskReport>) -> TaskReport {
    let lease = match acquire_lease(&ctx, &task).await {
        Ok(lease) => Arc::new(lease),
        Err(status) => return TaskReport::without_run(&task, status),
    };
    let _permit = match ctx.permits.clone().acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => return TaskReport::without_run(&task, TaskStatus::Failed("the team was shut down".into())),
    };
    if *ctx.cancel.borrow() {
        return TaskReport::without_run(&task, TaskStatus::Cancelled);
    }
    let _ = ctx.events.send(SupervisorEvent::TaskStarted { id: task.id.clone(), role: task.role });

    let target = ctx.router.resolve(task.role).clone();
    let model = task.model.clone().unwrap_or_else(|| target.model.clone());
    let mut registry = (ctx.tools)();
    for name in FILE_WRITE_TOOLS {
        if let Some(inner) = registry.get(name) {
            registry.register(Arc::new(LeaseGuard::new(inner, lease.clone())));
        }
    }
    let changes = ChangeTracker::new();
    let config = build_config(&ctx.config, task.role, model, changes.clone());
    let messages = vec![
        Message::text(Role::System, subtask_system(task.role, lease.paths())),
        Message::text(Role::User, subtask_user(&task, &upstream)),
    ];
    let outcome = run_loop(registry, target.provider, config, messages, ctx.cancel.clone()).await;

    let changed_files: Vec<String> = changes.list().into_iter().map(|change| change.path).collect();
    let undeclared_writes: Vec<String> = changed_files.iter().filter(|path| !lease.covers(path)).cloned().collect();
    let (status, output, steps) = match outcome {
        Ok(outcome) if outcome.cancelled => (TaskStatus::Cancelled, String::new(), outcome.steps),
        Ok(outcome) => (TaskStatus::Succeeded, last_reply(&outcome.messages), outcome.steps),
        Err(error) => (TaskStatus::Failed(error.to_string()), String::new(), 0),
    };
    TaskReport { id: task.id.clone(), role: task.role, title: task.title.clone(), status, output, changed_files, undeclared_writes, steps }
}

/// Takes the subtask's write paths, waiting while another subtask holds an overlapping one.
async fn acquire_lease(ctx: &TaskContext, task: &SubTask) -> Result<LeaseSet, TaskStatus> {
    match ctx.leases.try_acquire(&task.id, &task.write_paths) {
        Ok(lease) => return Ok(lease),
        Err(LeaseBlocked::BadPath(path)) => return Err(TaskStatus::Failed(format!("`{path}` is not a workspace path"))),
        Err(LeaseBlocked::Held(conflict)) => {
            let _ = ctx.events.send(SupervisorEvent::TaskWaiting { id: task.id.clone(), path: conflict.path, held_by: conflict.owner });
        }
    }
    ctx.leases.acquire(&task.id, &task.write_paths).await.map_err(|blocked| match blocked {
        LeaseBlocked::BadPath(path) => TaskStatus::Failed(format!("`{path}` is not a workspace path")),
        LeaseBlocked::Held(conflict) => TaskStatus::Failed(format!("`{}` stayed held by `{}`", conflict.path, conflict.owner)),
    })
}

fn build_config(config: &SupervisorConfig, role: AgentRole, model: String, changes: ChangeTracker) -> LoopConfig {
    let mut loop_config = LoopConfig::new(&config.workspace_root);
    loop_config.set_mode(role.mode());
    loop_config.model = model;
    loop_config.max_steps = config.max_steps;
    loop_config.changes = changes;
    // Nobody answers approval prompts inside a team run, so terminal, web and git-write calls are refused.
    loop_config.approver = None;
    loop_config.terminal_approved = false;
    loop_config.execution_id = ExecutionId::new();
    loop_config.host_bridge = config.host_bridge.clone();
    loop_config.record_traces = config.record_traces;
    loop_config.verify_edits = role.mode().is_write_capable();
    loop_config
}

async fn run_loop(
    registry: ToolRegistry,
    provider: Arc<dyn Provider>,
    config: LoopConfig,
    messages: Vec<Message>,
    cancel: watch::Receiver<bool>,
) -> AgentResult<LoopOutcome> {
    let agent = AgentLoop::new(provider, registry, config);
    let (events, _unused) = broadcast::channel(256);
    agent.run(messages, cancel, events).await
}

fn subtask_system(role: AgentRole, paths: &[String]) -> String {
    let scope = if paths.is_empty() {
        "You have no write paths: do not change files, report what you found instead.".to_owned()
    } else {
        format!("You may change only these paths: {}. Any other file is refused.", paths.join(", "))
    };
    format!(
        "{}\n\nYou are one member of a team coordinated by a supervisor, and you do only the subtask you are given. {scope}\n\
         When you finish, reply with a short report: what you changed or found, with file paths, and anything the next member must know.",
        role.system_prompt()
    )
}

fn subtask_user(task: &SubTask, upstream: &[TaskReport]) -> String {
    let mut text = format!("Subtask `{}`: {}\n\n{}", task.id, task.title, task.instruction);
    if !upstream.is_empty() {
        text.push_str("\n\nReports from the subtasks this one depends on:");
        for report in upstream {
            text.push_str(&format!("\n\n### {} ({})\n{}", report.id, report.role.id(), truncate(&report.output, DEPENDENCY_CHARS)));
        }
    }
    text
}

fn truncate(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(chars).collect();
    format!("{kept}\n[truncated]")
}

/// The last assistant message that has text.
fn last_reply(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .filter(|message| message.role == Role::Assistant)
        .map(Message::plain_text)
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default()
}
