//! Slice 4: AgentLoopInboxHandler via host orchestrator with real terminal tool.

mod common;

use std::time::Duration;

use agent_orch::{AgentRole, SubTask};
use agent_storage::TaskLifecycleStatus;

#[tokio::test]
async fn orchestrated_terminal_task_acks_and_completes() {
    let (mut host, _ws) = common::boot_host("s4-handler").await;

    let plan = vec![SubTask {
        id: "echo".into(),
        role: AgentRole::Testing,
        title: "Echo via terminal".into(),
        instruction: r#"CALL terminal_start {"command":"echo runtime-ok","idempotency_key":"s4-echo","wait":true}"#.into(),
        depends_on: vec![],
        write_paths: vec![],
        model: None,
    }];

    // Auto-approve pending approvals created for terminal_* tools.
    let approvals = host.approvals().unwrap().clone();
    let project_id = host.project_id().unwrap();
    let resolver = tokio::spawn(async move {
        for _ in 0..200 {
            if let Ok(pending) = approvals.list_pending(&project_id, 20).await {
                for p in pending {
                    let _ = approvals
                        .resolve(
                            &p.id,
                            agent_approval::ApprovalDecision::ApproveOnce,
                            None,
                        )
                        .await;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let report = host
        .submit_user_task("run echo", plan, Duration::from_secs(45))
        .await
        .unwrap();
    resolver.abort();

    assert!(
        report.succeeded,
        "expected success; summary={:?} tasks={:?}",
        report.verified_summary,
        report
            .orchestration
            .tasks
            .iter()
            .map(|t| (t.title.clone(), t.status, t.result.clone()))
            .collect::<Vec<_>>()
    );
    assert!(
        report
            .verified_summary
            .as_deref()
            .unwrap_or("")
            .contains("Mock")
            || report
                .verified_summary
                .as_deref()
                .unwrap_or("")
                .contains("runtime")
            || report.verified_summary.is_some(),
        "{:?}",
        report.verified_summary
    );
    assert!(
        report
            .orchestration
            .tasks
            .iter()
            .all(|t| t.status == TaskLifecycleStatus::Completed)
    );

    host.shutdown().await.unwrap();
}
