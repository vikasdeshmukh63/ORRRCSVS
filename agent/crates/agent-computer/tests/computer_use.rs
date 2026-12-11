//! Phase 5 Computer Use integration tests (mock adapter — no live desktop required).

use std::sync::Arc;

use agent_computer::{
    ComputerError, ComputerUseService, DesktopAction, EmergencyStopHandle, MockDesktopAdapter,
    Point, SafetyMode, SessionConfig, UiSelector,
};

#[tokio::test]
async fn observe_authorize_act_verify_succeeds_with_token() {
    let adapter = Arc::new(MockDesktopAdapter::new());
    let stop = EmergencyStopHandle::new();
    let service = ComputerUseService::new(adapter, stop);
    let config = SessionConfig {
        mode: SafetyMode::AskEveryAction,
        show_indicator: true,
        ..SessionConfig::default()
    };
    let session = service.start_session(config.clone()).await.unwrap();
    assert!(session.indicator_visible);

    let before = service.observe(&session.session_id).await.unwrap();
    assert!(!before.windows.is_empty());

    let err = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::Click {
                selector: Some(UiSelector {
                    app_name: Some("Notepad".into()),
                    automation_id: Some("MenuFile".into()),
                    name: Some("File".into()),
                    control_type: Some("MenuItem".into()),
                    path: None,
                }),
                point: None,
                button: Default::default(),
                click_count: 1,
            },
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ComputerError::NotAuthorized(_)));

    let report = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::Click {
                selector: Some(UiSelector {
                    app_name: Some("Notepad".into()),
                    automation_id: Some("MenuFile".into()),
                    name: Some("File".into()),
                    control_type: Some("MenuItem".into()),
                    path: None,
                }),
                point: None,
                button: Default::default(),
                click_count: 1,
            },
            Some("approve-once"),
            false,
        )
        .await
        .unwrap();
    assert!(report.authorized);
    assert!(report.executed);
    assert!(report.log.verification.as_ref().unwrap().succeeded);
    assert!(report.observation_after.is_some());
}

#[tokio::test]
async fn observe_only_rejects_mutating_actions() {
    let adapter = Arc::new(MockDesktopAdapter::new());
    let service = ComputerUseService::new(adapter, EmergencyStopHandle::new());
    let config = SessionConfig {
        mode: SafetyMode::ObserveOnly,
        show_indicator: true,
        ..SessionConfig::default()
    };
    let session = service.start_session(config.clone()).await.unwrap();
    let err = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::TypeText {
                text: "hello".into(),
                selector: None,
            },
            Some("token"),
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ComputerError::SafetyRejected { .. }));
}

#[tokio::test]
async fn allowlisted_apps_block_unknown_targets() {
    let adapter = Arc::new(MockDesktopAdapter::new());
    let service = ComputerUseService::new(adapter, EmergencyStopHandle::new());
    let config = SessionConfig {
        mode: SafetyMode::AllowlistedApps,
        allowed_apps: vec!["Notepad".into()],
        show_indicator: true,
        ..SessionConfig::default()
    };
    let session = service.start_session(config.clone()).await.unwrap();
    let err = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::OpenApplication {
                name_or_path: "PowerShell".into(),
            },
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ComputerError::AppNotAllowlisted(_)));
}

#[tokio::test]
async fn irreversible_actions_need_confirmation_even_in_trusted_mode() {
    let adapter = Arc::new(MockDesktopAdapter::new());
    let service = ComputerUseService::new(adapter, EmergencyStopHandle::new());
    let config = SessionConfig {
        mode: SafetyMode::TrustedAutomation,
        require_confirmation_for_irreversible: true,
        show_indicator: true,
        ..SessionConfig::default()
    };
    let session = service.start_session(config.clone()).await.unwrap();
    let err = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::CloseApplication {
                window_id: "win-notepad".into(),
            },
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ComputerError::NeedsConfirmation(_)));

    let report = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::CloseApplication {
                window_id: "win-notepad".into(),
            },
            None,
            true,
        )
        .await
        .unwrap();
    assert!(report.executed);
}

#[tokio::test]
async fn verification_failure_is_surfaced_and_logged() {
    let adapter = Arc::new(MockDesktopAdapter::new());
    adapter.fail_next_verification();
    let service = ComputerUseService::new(adapter, EmergencyStopHandle::new());
    let config = SessionConfig {
        mode: SafetyMode::TrustedAutomation,
        require_confirmation_for_irreversible: false,
        show_indicator: true,
        ..SessionConfig::default()
    };
    let session = service.start_session(config.clone()).await.unwrap();
    let err = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::MoveMouse {
                point: Point { x: 10.0, y: 10.0 },
            },
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ComputerError::VerificationFailed(_)));
    assert_eq!(service.action_log().len(), 1);
    assert!(service.action_log()[0].executed);
}

#[tokio::test]
async fn emergency_stop_freezes_all_further_automation() {
    let adapter = Arc::new(MockDesktopAdapter::new());
    let stop = EmergencyStopHandle::new();
    let service = ComputerUseService::new(adapter, stop.clone());
    let config = SessionConfig {
        mode: SafetyMode::TrustedAutomation,
        require_confirmation_for_irreversible: false,
        show_indicator: true,
        ..SessionConfig::default()
    };
    let session = service.start_session(config.clone()).await.unwrap();
    service.emergency_stop().await.unwrap();
    assert!(stop.is_stopped());

    let err = service.observe(&session.session_id).await.unwrap_err();
    assert!(matches!(err, ComputerError::EmergencyStopped));

    let err = service
        .run_step(
            &session.session_id,
            &config,
            DesktopAction::ListApplications,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ComputerError::EmergencyStopped));
}

#[tokio::test]
async fn plan_loop_runs_multiple_verified_steps() {
    let adapter = Arc::new(MockDesktopAdapter::new());
    let service = ComputerUseService::new(adapter, EmergencyStopHandle::new());
    let config = SessionConfig {
        mode: SafetyMode::TrustedAutomation,
        require_confirmation_for_irreversible: false,
        allowed_apps: vec!["Notepad".into()],
        show_indicator: true,
    };
    let session = service.start_session(config.clone()).await.unwrap();
    let reports = service
        .run_plan(
            &session.session_id,
            &config,
            vec![
                (DesktopAction::ListApplications, None, false),
                (
                    DesktopAction::FocusWindow {
                        window_id: "win-notepad".into(),
                    },
                    None,
                    false,
                ),
                (
                    DesktopAction::TypeText {
                        text: "hello agent os".into(),
                        selector: None,
                    },
                    None,
                    false,
                ),
            ],
        )
        .await
        .unwrap();
    assert_eq!(reports.len(), 3);
    assert!(reports.iter().all(|r| r.executed));
}
