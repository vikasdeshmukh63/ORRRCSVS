//! Shared helpers for agent-runtime integration tests.

use std::path::PathBuf;
use std::time::Duration;

use agent_runtime::{AgentOsConfig, AgentOsHost, ToolBackendConfig};
use uuid::Uuid;

pub fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-rt-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn test_config(ws: PathBuf) -> AgentOsConfig {
    let mut cfg = AgentOsConfig::new(ws);
    cfg.use_mock_provider = true;
    cfg.record_traces = true;
    cfg.poll_idle = Duration::from_millis(15);
    cfg.outbox_poll = Duration::from_millis(20);
    cfg.approval_poll = Duration::from_millis(20);
    cfg.worker_visibility = Duration::from_secs(5);
    cfg.max_steps = 8;
    cfg.tools = ToolBackendConfig {
        computerd_path: None,
        browser_worker_path: None,
        terminal_pool_preapproved: false,
    };
    cfg
}

pub async fn boot_host(label: &str) -> (AgentOsHost, PathBuf) {
    let ws = temp_ws(label);
    let mut host = AgentOsHost::new(test_config(ws.clone()));
    let report = host.boot().await.expect("boot");
    assert!(report.all_ok, "recovery should succeed on clean db");
    (host, ws)
}
