//! ORRRCSVS agent CLI — one-shot prompts and a REPL. Binary name: `orca-agent`.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{
    AgentEvent, AgentLoop, AgentMode, AgentSettings, ContextAssembler, LoopConfig, Message, MockProvider, OpenAiCompatibleProvider, Provider, Role, ToolRegistry,
};
use anyhow::{Context, Result, bail};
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

    /// One-shot prompt. If omitted, starts a REPL.
    prompt: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ModeArg {
    Ask,
    Agent,
    Plan,
}

impl From<ModeArg> for AgentMode {
    fn from(value: ModeArg) -> Self {
        match value {
            ModeArg::Ask => AgentMode::Ask,
            ModeArg::Agent => AgentMode::Agent,
            ModeArg::Plan => AgentMode::Plan,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let workspace = args
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().expect("cwd"))
        .canonicalize()
        .context("resolve workspace")?;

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

    let provider: Arc<dyn Provider> = if args.mock {
        Arc::new(MockProvider { model: settings.model.clone() })
    } else {
        Arc::new(OpenAiCompatibleProvider::new(
            settings.api_base_url.clone(),
            settings.model.clone(),
            settings.api_key_from_env(),
        ))
    };

    let mut config = LoopConfig::new(&workspace);
    config.mode = args.mode.into();
    config.model = settings.model.clone();
    config.max_steps = settings.max_steps;
    config.terminal_approved = args.approve_terminal;
    config.path_policy = settings.path_policy.clone();

    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), config);
    let system = ContextAssembler::new(&workspace, settings.context_token_budget)
        .assemble()
        .await
        .context("assemble context")?;

    if let Some(prompt) = args.prompt {
        run_turn(&agent, &system.system, prompt, args.json_events).await?;
        return Ok(());
    }

    if args.json_events {
        bail!("--json-events requires a one-shot prompt argument");
    }

    eprintln!("orca-agent REPL — workspace {}", workspace.display());
    eprintln!("mode={} model={}  (commands: /ask /agent /plan /quit)", AgentMode::from(args.mode).as_str(), settings.model);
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
            _ => {}
        }
        // Rebuild loop config for mode switches without rebuilding the provider.
        let mut turn_config = LoopConfig::new(&workspace);
        turn_config.mode = mode;
        turn_config.model = settings.model.clone();
        turn_config.max_steps = settings.max_steps;
        turn_config.terminal_approved = args.approve_terminal;
        turn_config.path_policy = settings.path_policy.clone();
        let turn = AgentLoop::new(
            if args.mock {
                Arc::new(MockProvider { model: settings.model.clone() }) as Arc<dyn Provider>
            } else {
                Arc::new(OpenAiCompatibleProvider::new(
                    settings.api_base_url.clone(),
                    settings.model.clone(),
                    settings.api_key_from_env(),
                )) as Arc<dyn Provider>
            },
            ToolRegistry::mvp(),
            turn_config,
        );
        run_turn(&turn, &system.system, line.to_owned(), false).await?;
    }
    Ok(())
}

async fn run_turn(agent: &AgentLoop, system: &str, prompt: String, json_events: bool) -> Result<()> {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let _ = cancel_tx; // cancel reserved for Ctrl-C later
    let (events_tx, mut events_rx) = broadcast::channel(256);

    let mut messages = Vec::new();
    if !system.is_empty() {
        messages.push(Message::text(Role::System, system));
    }
    messages.push(Message::text(Role::User, prompt));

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
        AgentEvent::Error { message } => eprintln!("error: {message}"),
        AgentEvent::Assistant { .. } | AgentEvent::Done { .. } => {}
    }
}
