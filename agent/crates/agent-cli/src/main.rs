//! ORRRCSVS agent CLI — one-shot prompts and a REPL. Binary name: `orca-agent`.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{
    AgentEvent, AgentLoop, AgentMode, AgentSettings, ApprovalRequest, Approver, ChangeTracker, ContextAssembler, Decision, LoopConfig, Message, MockProvider,
    Provider, Role, ToolRegistry, TurnHints,
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use clap::{Parser, ValueEnum};
use tokio::sync::{broadcast, watch};

#[derive(Debug, Parser)]
#[command(name = "orca-agent", about = "ORRRCSVS agent harness CLI")]
struct Args {
    /// Workspace root (defaults to current directory).
    #[arg(long, short = 'w')]
    workspace: Option<PathBuf>,

    /// Ask | Agent | Plan.
    #[arg(long, short = 'm', value_enum, default_value_t = ModeArg::Agent)]
    mode: ModeArg,

    /// Use the deterministic mock provider (no network).
    #[arg(long)]
    mock: bool,

    /// Approve `run_terminal` for this run.
    #[arg(long)]
    approve_terminal: bool,

    /// Emit AgentEvent JSON lines on stdout (for the Workbench panel / automation).
    #[arg(long)]
    json_events: bool,

    /// Model id (overrides settings).
    #[arg(long)]
    model: Option<String>,

    /// OpenAI-compatible API base URL.
    #[arg(long)]
    api_base: Option<String>,

    /// Boot the Agent OS host and submit `prompt` as a durable orchestrated task.
    #[arg(long)]
    agent_os: bool,

    /// Timeout seconds for `--agent-os` runs.
    #[arg(long, default_value_t = 60)]
    os_timeout_secs: u64,

    /// One-shot prompt. If omitted, starts a REPL.
    prompt: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ModeArg {
    Ask,
    Agent,
    Plan,
    Debug,
    Port,
}

impl From<ModeArg> for AgentMode {
    fn from(value: ModeArg) -> Self {
        match value {
            ModeArg::Ask => AgentMode::Ask,
            ModeArg::Agent => AgentMode::Agent,
            ModeArg::Plan => AgentMode::Plan,
            ModeArg::Debug => AgentMode::Debug,
            ModeArg::Port => AgentMode::Port,
        }
    }
}

/// Asks on the terminal before a command runs: `y` once, `a` for the rest of the run, anything else denies.
struct StdinApprover;

#[async_trait]
impl Approver for StdinApprover {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        tokio::task::spawn_blocking(move || {
            eprint!("
Run `{}`? [y]es / [a]lways this run / [N]o: ", request.summary);
            let _ = io::stderr().flush();
            let mut answer = String::new();
            let _ = io::stdin().read_line(&mut answer);
            match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => Decision::Allow,
                "a" | "always" => Decision::AllowForRun,
                _ => Decision::Deny,
            }
        })
        .await
        .unwrap_or(Decision::Deny)
    }
}

async fn system_prompt(workspace: &std::path::Path, token_budget: usize, mode: AgentMode) -> Result<String> {
    let hints = TurnHints { mode: Some(mode), ..TurnHints::default() };
    let assembled = ContextAssembler::new(workspace, token_budget).assemble_with_hints(&hints).await.context("assemble context")?;
    Ok(assembled.system)
}

#[tokio::main]
async fn main() -> Result<()> {
    // Repo-root / cwd `.env` (does not override vars already set in the shell).
    let _ = dotenvy::dotenv();
    if let Ok(cwd) = std::env::current_dir() {
        let _ = dotenvy::from_path(cwd.join(".env"));
        let _ = dotenvy::from_path(cwd.join("..").join(".env"));
    }
    let args = Args::parse();
    let workspace = args
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().expect("cwd"))
        .canonicalize()
        .context("resolve workspace")?;
    let _ = dotenvy::from_path(workspace.join(".env"));

    let mut settings = if args.mock {
        AgentSettings { model: "mock".into(), ..AgentSettings::default() }
    } else if args.api_base.as_deref().is_some_and(|url| url.contains("11434")) {
        AgentSettings::local_ollama()
    } else {
        AgentSettings::default()
    };
    if let Some(model) = &args.model {
        settings.model = model.clone();
    }
    if let Some(base) = &args.api_base {
        settings.api_base_url = base.clone();
    }

    if args.agent_os {
        let prompt = args
            .prompt
            .clone()
            .context("--agent-os requires a one-shot prompt")?;
        return run_agent_os(&workspace, &prompt, args.mock, args.os_timeout_secs).await;
    }

    let provider: Arc<dyn Provider> = if args.mock {
        Arc::new(MockProvider { model: settings.model.clone() })
    } else {
        // Honors local/self-hosted: no OpenAI tools payload; Orca runs tools in-app.
        settings.build_provider(settings.api_key_from_env())
    };

    let mut config = LoopConfig::new(&workspace);
    config.set_mode(args.mode.into());
    config.model = settings.model.clone();
    config.max_steps = settings.effective_max_steps(&workspace);
    config.terminal_approved = args.approve_terminal;
    config.path_policy = settings.path_policy.clone();
    config.permissions = settings.permissions.clone();
    let changes = ChangeTracker::new();
    config.changes = changes.clone();
    if !args.approve_terminal && !args.json_events {
        config.approver = Some(Arc::new(StdinApprover));
    }

    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), config);

    if let Some(prompt) = args.prompt {
        let system = system_prompt(&workspace, settings.context_token_budget, args.mode.into()).await?;
        run_turn(&agent, &workspace, &system, prompt, args.json_events, &changes).await?;
        return Ok(());
    }

    if args.json_events {
        bail!("--json-events requires a one-shot prompt argument");
    }

    eprintln!("orca-agent REPL — workspace {}", workspace.display());
    eprintln!("mode={} model={}  (commands: /ask /agent /plan /debug /port /quit)", AgentMode::from(args.mode).as_str(), settings.model);
    let mut mode = AgentMode::from(args.mode);
    loop {
        eprint!("> ");
        let _ = io::stderr().flush();
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "/quit" | "/exit" => break,
            "/ask" => {
                mode = AgentMode::Ask;
                eprintln!("mode=ask");
                continue;
            }
            "/agent" => {
                mode = AgentMode::Agent;
                eprintln!("mode=agent");
                continue;
            }
            "/plan" => {
                mode = AgentMode::Plan;
                eprintln!("mode=plan");
                continue;
            }
            "/debug" => {
                mode = AgentMode::Debug;
                eprintln!("mode=debug");
                continue;
            }
            "/port" => {
                mode = AgentMode::Port;
                eprintln!("mode=port");
                continue;
            }
            _ => {}
        }
        // Rebuild loop config for mode switches without rebuilding the provider.
        let mut turn_config = LoopConfig::new(&workspace);
        turn_config.set_mode(mode);
        turn_config.model = settings.model.clone();
        turn_config.max_steps = settings.effective_max_steps(&workspace);
        turn_config.terminal_approved = args.approve_terminal;
        turn_config.path_policy = settings.path_policy.clone();
        turn_config.permissions = settings.permissions.clone();
        turn_config.changes = changes.clone();
        if !args.approve_terminal {
            turn_config.approver = Some(Arc::new(StdinApprover));
        }
        let turn = AgentLoop::new(
            if args.mock {
                Arc::new(MockProvider { model: settings.model.clone() }) as Arc<dyn Provider>
            } else {
                settings.build_provider(settings.api_key_from_env())
            },
            ToolRegistry::mvp(),
            turn_config,
        );
        let system = system_prompt(&workspace, settings.context_token_budget, mode).await?;
        run_turn(&turn, &workspace, &system, line.to_owned(), false, &changes).await?;
    }
    Ok(())
}

async fn run_agent_os(
    workspace: &std::path::Path,
    prompt: &str,
    mock: bool,
    timeout_secs: u64,
) -> Result<()> {
    use std::time::Duration;

    use agent_orch::{AgentRole, SubTask};
    use agent_runtime::{AgentOsConfig, AgentOsHost};

    let mut cfg = AgentOsConfig::new(workspace);
    cfg.use_mock_provider = mock;
    cfg.record_traces = true;

    let mut host = AgentOsHost::new(cfg);
    let recovery = host.boot().await.context("agent OS boot")?;
    eprintln!(
        "agent-os boot ok (recovery_ok={} project={:?})",
        recovery.all_ok,
        recovery.project_id
    );

    // Background resolver so gated tools can proceed in unattended CLI runs with --mock.
    let approvals = host.approvals()?.clone();
    let project_id = host.project_id()?;
    let resolver = tokio::spawn(async move {
        for _ in 0..500 {
            if let Ok(pending) = approvals.list_pending(&project_id, 20).await {
                for p in pending {
                    let _ = approvals
                        .resolve(
                            &p.id,
                            agent_approval::ApprovalDecision::ApproveOnce,
                            Some("cli".into()),
                        )
                        .await;
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    });

    let plan = vec![
        SubTask {
            id: "plan".into(),
            role: AgentRole::Research,
            title: "Understand request".into(),
            instruction: format!("Summarize the user request: {prompt}"),
            depends_on: vec![],
            write_paths: vec![],
            model: None,
        },
        SubTask {
            id: "act".into(),
            role: AgentRole::Testing,
            title: "Execute".into(),
            instruction: if mock {
                format!(
                    "CALL terminal_start {}\nUser request: {prompt}",
                    serde_json::json!({
                        "command": "echo agent-os-cli",
                        "idempotency_key": "cli-echo",
                        "wait": true
                    })
                )
            } else {
                prompt.to_owned()
            },
            depends_on: vec!["plan".into()],
            write_paths: vec![],
            model: None,
        },
    ];

    let report = host
        .submit_user_task(prompt, plan, Duration::from_secs(timeout_secs))
        .await
        .context("submit agent OS task")?;
    resolver.abort();

    if let Some(summary) = &report.verified_summary {
        println!("{summary}");
    }
    if !report.succeeded {
        bail!(
            "agent OS task did not verify success (root={}, corr={})",
            report.root_task_id,
            report.correlation_id
        );
    }
    eprintln!(
        "agent-os completed root={} corr={}",
        report.root_task_id, report.correlation_id
    );
    host.shutdown().await.context("agent OS shutdown")?;
    Ok(())
}

async fn run_turn(agent: &AgentLoop, workspace: &std::path::Path, system: &str, prompt: String, json_events: bool, changes: &ChangeTracker) -> Result<()> {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let _ = cancel_tx; // cancel reserved for Ctrl-C later
    let (events_tx, mut events_rx) = broadcast::channel(256);

    let mut messages = Vec::new();
    if !system.is_empty() {
        messages.push(Message::text(Role::System, system));
    }
    // Files named with @ go in with the message, as in the IDE.
    let attachments = agent_core::load_mentions(workspace, &prompt, 8_000, 16_000).await.unwrap_or_default();
    messages.push(Message::text(Role::User, format!("{prompt}{}", agent_core::format_attachments(&attachments))));

    let runner = agent.run(messages, cancel_rx, events_tx);
    tokio::pin!(runner);

    let printer = async {
        while let Ok(event) = events_rx.recv().await {
            if json_events {
                println!("{}", serde_json::to_string(&event)?);
            } else {
                print_human(&event);
            }
            if matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. }) {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    };

    let (outcome, _) = tokio::join!(runner, printer);
    let outcome = outcome.context("agent loop")?;
    if !json_events {
        let files = changes.list();
        if !files.is_empty() {
            eprintln!("
Changed {} file(s) (undo with git checkout, or .orca/checkpoints):", files.len());
            for file in files {
                eprintln!("  {} {} +{} -{}", file.kind.label(), file.path, file.added, file.removed);
            }
        }
        if let Some(last) = outcome.messages.iter().rev().find(|message| message.role == Role::Assistant) {
            if !last.plain_text().is_empty() {
                println!("{}", last.plain_text());
            }
        }
    }
    Ok(())
}

fn print_human(event: &AgentEvent) {
    match event {
        AgentEvent::Token { text } => {
            eprint!("{text}");
            let _ = io::stderr().flush();
        }
        AgentEvent::ToolStarted { name, .. } => eprintln!("\n→ tool {name}"),
        AgentEvent::ToolFinished { name, content, is_error, .. } => {
            let preview: String = content.chars().take(200).collect();
            if *is_error {
                eprintln!("✗ {name}: {preview}");
            } else {
                eprintln!("✓ {name}: {preview}");
            }
        }
        AgentEvent::FileChanged { path, kind, added, removed, .. } => eprintln!("± {} {path} (+{added} -{removed})", kind.label()),
        AgentEvent::ApprovalRequested { name, summary, .. } => eprintln!("? {name} wants to run: {summary}"),
        AgentEvent::Notice { text } => eprintln!("note: {text}"),
        AgentEvent::Todos { items } => eprintln!("todo:
{}", agent_core::todo_markdown(items)),
        AgentEvent::Error { message } => eprintln!("error: {message}"),
        AgentEvent::ModeChanged { mode } => eprintln!("mode → {}", mode.as_str()),
        AgentEvent::Assistant { .. }
        | AgentEvent::Done { .. }
        | AgentEvent::ContextUsage { .. }
        | AgentEvent::StateChanged { .. }
        | AgentEvent::Metrics { .. } => {}
    }
}
