//! End-to-end JSON-Lines RPC against `orca-computerd --backend mock`.

use std::process::Stdio;
use std::time::Duration;

use agent_computer::{
    ComputerUseService, DesktopAction, EmergencyStopHandle, SafetyMode, SessionConfig,
    SidecarDesktopAdapter,
};
use std::sync::Arc;

#[tokio::test]
async fn mock_sidecar_list_apps_and_emergency_stop() {
    let bin = env!("CARGO_BIN_EXE_orca-computerd");
    let adapter = Arc::new(SidecarDesktopAdapter::with_args(
        bin,
        vec![
            "--stdio".into(),
            "--backend".into(),
            "mock".into(),
        ],
    ));
    let service = ComputerUseService::new(adapter, EmergencyStopHandle::new());
    let config = SessionConfig {
        mode: SafetyMode::TrustedAutomation,
        require_confirmation_for_irreversible: false,
        show_indicator: true,
        ..SessionConfig::default()
    };

    let session = tokio::time::timeout(Duration::from_secs(15), service.start_session(config.clone()))
        .await
        .expect("timeout starting session")
        .expect("start_session");

    let report = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::ListApplications,
            None,
            false,
        )
        .await
        .unwrap();
    assert!(report.executed);
    assert!(
        report
            .observation_before
            .windows
            .iter()
            .any(|w| w.app_name == "Notepad")
    );

    service.emergency_stop().await.unwrap();
}

#[tokio::test]
async fn binary_rejects_missing_stdio_flag() {
    let bin = env!("CARGO_BIN_EXE_orca-computerd");
    let output = std::process::Command::new(bin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--stdio"), "stderr={stderr}");
}
