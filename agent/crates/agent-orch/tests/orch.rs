use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_core::{AgentError, AgentSettings, ChatRequest, Message, Provider, Role, ToolRegistry};
use agent_orch::{
    AgentRole, FileLeaseManager, LeaseBlocked, ModelRouter, PlanError, RouteTarget, ScriptedProvider, SubTask, Supervisor, SupervisorConfig,
    SupervisorEvent, TaskStatus, parse_plan, text_reply, tool_reply,
};
use serde_json::json;
use tokio::sync::watch;

fn temp_workspace(name: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("orca-orch-{name}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("temp workspace");
    dir
}

fn subtask(id: &str, role: AgentRole, deps: &[&str], writes: &[&str], instruction: &str) -> SubTask {
    SubTask {
        id: id.into(),
        role,
        title: format!("{id} work"),
        instruction: instruction.into(),
        depends_on: deps.iter().map(|dep| (*dep).to_owned()).collect(),
        write_paths: writes.iter().map(|path| (*path).to_owned()).collect(),
        model: None,
    }
}

/// The subtask id in the first user message (`Subtask \`id\`: ...`), if this request is a subtask.
fn subtask_id(request: &ChatRequest) -> Option<String> {
    let text = request.messages.iter().find(|message| message.role == Role::User)?.plain_text();
    let start = text.find("Subtask `")? + "Subtask `".len();
    let rest = &text[start..];
    Some(rest[..rest.find('`')?].to_owned())
}

fn last_is_tool_result(request: &ChatRequest) -> bool {
    request.messages.last().is_some_and(|message| message.role == Role::Tool)
}

/// Plays the team: a planner that returns a fixed plan, members that write through tools, one that fails.
fn team_provider() -> ScriptedProvider {
    ScriptedProvider::new(|request: &ChatRequest| -> Result<Message, AgentError> {
        let system = request.messages.first().map(Message::plain_text).unwrap_or_default();
        if system.contains("Split the user's goal") {
            return Ok(text_reply(
                "Here is the plan.\n```json\n{\"tasks\": [\
                 {\"id\": \"research\", \"role\": \"research\", \"title\": \"Find the API\", \"instruction\": \"Locate the API.\"},\
                 {\"id\": \"backend\", \"role\": \"backend\", \"title\": \"Write the API\", \"instruction\": \"Write src/api.rs.\", \"depends_on\": [\"research\"], \"write_paths\": [\"src/api.rs\"]},\
                 {\"id\": \"testing\", \"role\": \"testing\", \"title\": \"Test it\", \"instruction\": \"Write tests.\", \"depends_on\": [\"backend\"], \"write_paths\": [\"tests\"]},\
                 {\"id\": \"reviewer\", \"role\": \"reviewer\", \"title\": \"Review\", \"instruction\": \"Review the change.\", \"depends_on\": [\"testing\"]}\
                 ]}\n```",
            ));
        }
        let Some(id) = subtask_id(request) else { return Ok(text_reply("unexpected request")) };
        if last_is_tool_result(request) {
            return Ok(text_reply(format!("report from {id}: done")));
        }
        let reply = match id.as_str() {
            "research" => text_reply("The API is declared in src/lib.rs."),
            "backend" => tool_reply("apply_patch", json!({ "path": "src/api.rs", "contents": "pub fn answer() -> u8 { 42 }\n" })),
            "testing" => tool_reply("apply_patch", json!({ "path": "tests/api.rs", "contents": "#[test]\nfn answer() {}\n" })),
            "reviewer" => text_reply("Looks fine."),
            // A frontend member that only leases `ui` tries to change the backend's file.
            "rogue" => tool_reply("apply_patch", json!({ "path": "src/api.rs", "contents": "pub fn answer() -> u8 { 0 }\n" })),
            "flaky" => return Err(AgentError::Provider("upstream unavailable".into())),
            _ => text_reply("nothing to do"),
        };
        Ok(reply)
    })
}

fn supervisor_for(workspace: &PathBuf, provider: Arc<dyn Provider>) -> Supervisor {
    let settings = AgentSettings { model: "team-model".into(), ..AgentSettings::default() };
    let router = ModelRouter::from_settings(&settings, provider.clone());
    Supervisor::new(router, SupervisorConfig::new(workspace))
}

#[test]
fn every_role_has_a_fixed_mode_and_read_only_roles_cannot_write() {
    use agent_core::AgentMode;
    assert_eq!(AgentRole::Planner.mode(), AgentMode::Plan);
    assert_eq!(AgentRole::Research.mode(), AgentMode::Ask);
    assert_eq!(AgentRole::Reviewer.mode(), AgentMode::Ask);
    assert_eq!(AgentRole::Debugging.mode(), AgentMode::Debug);
    assert!(!AgentRole::Research.mode().is_write_capable());
    assert_eq!(AgentRole::ALL.len(), 7);
}

#[test]
fn the_router_uses_per_role_models_from_settings() {
    let mut settings = AgentSettings { model: "fast".into(), ..AgentSettings::default() };
    settings.role_models.insert("reviewer".into(), "strong".into());
    settings.role_models.insert("not-a-role".into(), "ignored".into());
    let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(|_| Ok(text_reply("x"))));
    let router = ModelRouter::from_settings(&settings, provider);
    assert_eq!(router.resolve(AgentRole::Reviewer).model, "strong");
    assert_eq!(router.resolve(AgentRole::Backend).model, "fast");
    let explicit = ModelRouter::new(RouteTarget { provider: Arc::new(ScriptedProvider::new(|_| Ok(text_reply("y")))), model: "base".into() });
    assert_eq!(explicit.resolve(AgentRole::Planner).model, "base");
}

#[tokio::test]
async fn a_waiting_subtask_gets_the_lease_once_the_holder_releases_it() {
    let leases = FileLeaseManager::new();
    let held = leases.try_acquire("first", &["src".to_owned()]).expect("lease");
    let waiter_leases = leases.clone();
    let waiter = tokio::spawn(async move { waiter_leases.acquire("second", &["src/lib.rs".to_owned()]).await.map(|set| set.owner().to_owned()) });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!waiter.is_finished(), "the second member waits while the folder is leased");
    drop(held);
    let owner = tokio::time::timeout(Duration::from_secs(2), waiter).await.expect("released in time").expect("join");
    assert_eq!(owner.expect("lease"), "second");
    assert!(matches!(leases.try_acquire("third", &["../escape".to_owned()]), Err(LeaseBlocked::BadPath(_))));
}

#[tokio::test]
async fn a_planned_team_runs_in_dependency_order_and_writes_only_its_paths() {
    let workspace = temp_workspace("team");
    let provider = Arc::new(team_provider());
    let supervisor = supervisor_for(&workspace, provider.clone());
    let (_cancel_tx, cancel) = watch::channel(false);
    let mut events = supervisor.subscribe();

    let report = supervisor.run_goal("add an answer function", cancel).await.expect("run");
    assert!(report.succeeded(), "{report:#?}");
    assert_eq!(report.tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(), vec!["research", "backend", "testing", "reviewer"]);
    assert_eq!(report.changed_files(), vec!["src/api.rs".to_owned(), "tests/api.rs".to_owned()]);
    assert!(report.tasks.iter().all(|task| task.undeclared_writes.is_empty()));
    assert_eq!(std::fs::read_to_string(workspace.join("src/api.rs")).expect("backend file"), "pub fn answer() -> u8 { 42 }\n");
    assert!(workspace.join("tests/api.rs").exists());

    let mut started = Vec::new();
    let mut finished_last = None;
    while let Ok(event) = events.try_recv() {
        match event {
            SupervisorEvent::TaskStarted { id, .. } => started.push(id),
            SupervisorEvent::Finished { succeeded } => finished_last = Some(succeeded),
            _ => {}
        }
    }
    assert_eq!(started, vec!["research", "backend", "testing", "reviewer"], "a dependent starts only after its dependency");
    assert_eq!(finished_last, Some(true));
}

#[tokio::test]
async fn a_member_can_not_write_a_path_it_does_not_lease() {
    let workspace = temp_workspace("guard");
    let provider = Arc::new(team_provider());
    let supervisor = supervisor_for(&workspace, provider).with_tools(Arc::new(ToolRegistry::mvp));
    let (_cancel_tx, cancel) = watch::channel(false);
    let plan = vec![
        subtask("backend", AgentRole::Backend, &[], &["src/api.rs"], "Write src/api.rs."),
        subtask("rogue", AgentRole::Frontend, &[], &["ui"], "Change src/api.rs too."),
    ];
    let report = supervisor.run("guard test", plan, cancel).await.expect("run");
    let rogue = report.tasks.iter().find(|task| task.id == "rogue").expect("rogue report");
    assert!(rogue.status.is_success(), "the member finishes; its write is what fails");
    assert!(rogue.changed_files.is_empty(), "{rogue:?}");
    assert!(!workspace.join("ui").exists());
    assert_eq!(std::fs::read_to_string(workspace.join("src/api.rs")).expect("file"), "pub fn answer() -> u8 { 42 }\n", "only the backend member wrote it");
}

#[tokio::test]
async fn a_failed_subtask_skips_everything_that_depends_on_it() {
    let workspace = temp_workspace("cascade");
    let provider = Arc::new(team_provider());
    let supervisor = supervisor_for(&workspace, provider);
    let (_cancel_tx, cancel) = watch::channel(false);
    let plan = vec![
        subtask("flaky", AgentRole::Debugging, &[], &[], "Reproduce the crash."),
        subtask("after", AgentRole::Testing, &["flaky"], &["tests"], "Test the fix."),
        subtask("after-after", AgentRole::Reviewer, &["after"], &[], "Review."),
        subtask("independent", AgentRole::Research, &[], &[], "Read the README."),
    ];
    let report = supervisor.run("cascade", plan, cancel).await.expect("run");
    let status = |id: &str| report.tasks.iter().find(|task| task.id == id).expect("report").status.clone();
    assert!(matches!(status("flaky"), TaskStatus::Failed(message) if message.contains("upstream unavailable")));
    assert!(matches!(status("after"), TaskStatus::Skipped(_)));
    assert!(matches!(status("after-after"), TaskStatus::Skipped(_)), "skips cascade down the graph");
    assert_eq!(status("independent"), TaskStatus::Succeeded, "unrelated work still runs");
    assert!(!report.succeeded());
}

#[tokio::test]
async fn an_invalid_plan_is_refused_before_anything_runs() {
    let workspace = temp_workspace("invalid");
    let provider = Arc::new(team_provider());
    let supervisor = supervisor_for(&workspace, provider.clone());
    let (_cancel_tx, cancel) = watch::channel(false);
    let cycle = vec![subtask("a", AgentRole::Research, &["b"], &[], "x"), subtask("b", AgentRole::Research, &["a"], &[], "y")];
    assert!(matches!(supervisor.run("cycle", cycle, cancel).await, Err(PlanError::Cycle(_))));
    assert_eq!(provider.calls(), 0, "no model call was made");
}

#[tokio::test]
async fn a_planner_reply_without_a_plan_is_reported() {
    let workspace = temp_workspace("noplan");
    let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(|_| Ok(text_reply("I think we should just do it."))));
    let supervisor = supervisor_for(&workspace, provider);
    let (_cancel_tx, cancel) = watch::channel(false);
    assert!(matches!(supervisor.plan("anything", cancel).await, Err(PlanError::Parse(_))));
}

#[test]
fn a_plan_from_the_planner_reply_keeps_its_dependencies() {
    let tasks = parse_plan("```json\n{\"tasks\":[{\"id\":\"a\",\"role\":\"research\",\"title\":\"A\",\"instruction\":\"x\"},{\"id\":\"b\",\"role\":\"backend\",\"title\":\"B\",\"instruction\":\"y\",\"depends_on\":[\"a\"],\"write_paths\":[\"src\"]}]}\n```").expect("plan");
    assert_eq!(tasks[1].depends_on, vec!["a".to_owned()]);
    assert_eq!(tasks[1].write_paths, vec!["src".to_owned()]);
}
