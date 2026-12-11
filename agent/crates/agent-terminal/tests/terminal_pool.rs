//! Phase 6 managed terminal pool integration tests.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_terminal::{
    CommandClass, SessionStatus, TerminalError, TerminalPool, classify_command,
    terminal_tool_contracts,
};

fn temp_ws(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("orca-p6-term-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn runs_allowlisted_command_and_captures_output() {
    let ws = temp_ws("echo");
    let pool = TerminalPool::new(&ws).with_limits(4, 8_000);
    let command = if cfg!(windows) {
        "echo hello-agent-os"
    } else {
        "echo hello-agent-os"
    };
    let output = pool
        .run_to_completion(command, None, false, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(output.info.status, SessionStatus::Exited);
    assert!(
        output.stdout.contains("hello-agent-os") || output.stderr.contains("hello-agent-os"),
        "stdout={} stderr={}",
        output.stdout,
        output.stderr
    );
}

#[tokio::test]
async fn ask_commands_require_approval_and_deny_is_hard() {
    let ws = temp_ws("policy");
    let pool = TerminalPool::new(&ws);
    let err = pool
        .start("npm install left-pad", None, false)
        .await
        .unwrap_err();
    assert!(matches!(err, TerminalError::NeedsApproval(_)));

    let err = pool
        .start("sudo rm -rf /", None, true)
        .await
        .unwrap_err();
    assert!(matches!(err, TerminalError::Blocked(_)));
    assert_eq!(classify_command("cargo test").class, CommandClass::Allow);
}

#[tokio::test]
async fn background_session_can_be_polled_and_killed() {
    let ws = temp_ws("bg");
    let pool = TerminalPool::new(&ws);
    let command = if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    };
    let info = pool.start(command, None, false).await.unwrap();
    assert_eq!(info.status, SessionStatus::Running);
    assert!(info.pid.is_some());

    let polled = pool.poll(&info.session_id).await.unwrap();
    assert!(matches!(
        polled.info.status,
        SessionStatus::Running | SessionStatus::Exited
    ));

    let killed = pool.kill(&info.session_id).await.unwrap();
    assert_eq!(killed.status, SessionStatus::Killed);
}

#[tokio::test]
async fn rejects_cwd_outside_workspace() {
    let ws = temp_ws("cwd");
    let pool = TerminalPool::new(&ws);
    let outside = std::env::temp_dir();
    let err = pool
        .start("echo nope", Some(&outside), false)
        .await
        .unwrap_err();
    assert!(matches!(err, TerminalError::Blocked(_)));
}

#[tokio::test]
async fn enforces_max_concurrent_sessions() {
    let ws = temp_ws("limit");
    let pool = TerminalPool::new(&ws).with_limits(1, 4_000);
    let command = if cfg!(windows) {
        "ping -n 20 127.0.0.1"
    } else {
        "sleep 20"
    };
    let first = pool.start(command, None, false).await.unwrap();
    let err = pool.start(command, None, false).await.unwrap_err();
    assert!(matches!(err, TerminalError::Invalid(_)));
    let _ = pool.kill(&first.session_id).await;
}

#[test]
fn terminal_tool_contracts_exist() {
    let contracts = terminal_tool_contracts();
    assert!(contracts.iter().any(|c| c.tool_id == "terminal.start"));
    assert!(contracts.iter().any(|c| c.tool_id == "terminal.kill"));
}
