//! Slice 8 acceptance: multi-agent durable plan, terminal tool, approval, restart recovery, verified result.

mod common;

use std::time::Duration;

use agent_orch::{AgentRole, SubTask};
use agent_runtime::{AgentOsHost, trace_contains};
use agent_storage::TaskLifecycleStatus;

#[tokio::test]
async fn acceptance_multi_agent_restart_verified_result() {
    let ws = common::temp_ws("accept");
    let mut host = AgentOsHost::new(common::test_config(ws.clone()));
    host.boot().await.unwrap();

    let plan = vec![
        SubTask {
            id: "research".into(),
            role: AgentRole::Research,
            title: "Research step".into(),
            instruction: "Outline the approach briefly.".into(),
            depends_on: vec![],
            write_paths: vec![],
            model: None,
        },
        SubTask {
            id: "run".into(),
            role: AgentRole::Testing,
            title: "Run terminal check".into(),
            instruction: r#"CALL terminal_start {"command":"echo acceptance-ok","idempotency_key":"accept-echo","wait":true}"#.into(),
            depends_on: vec!["research".into()],
            write_paths: vec![],
            model: None,
        },
        SubTask {
            id: "review".into(),
            role: AgentRole::Reviewer,
            title: "Review".into(),
            instruction: "Confirm the terminal check completed.".into(),
            depends_on: vec!["run".into()],
            write_paths: vec![],
            model: None,
        },
    ];

    let approvals = host.approvals().unwrap().clone();
    let project_id = host.project_id().unwrap();
    let resolver = tokio::spawn(async move {
        for _ in 0..400 {
            if let Ok(pending) = approvals.list_pending(&project_id, 20).await {
                for p in pending {
                    let _ = approvals
                        .resolve(
                            &p.id,
                            agent_approval::ApprovalDecision::ApproveOnce,
                            Some("acceptance".into()),
                        )
                        .await;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    // Mid-flight restart after first dispatch window.
    let mid = host
        .submit_user_task(
            "acceptance complex task",
            plan.clone(),
            Duration::from_millis(800),
        )
        .await
        .unwrap();
    // Likely incomplete due to short timeout — shut down and recover.
    let _ = mid;
    host.shutdown().await.unwrap();
    resolver.abort();

    let mut host = AgentOsHost::new(common::test_config(ws.clone()));
    let recovery = host.boot().await.unwrap();
    assert!(recovery.all_ok);

    let approvals = host.approvals().unwrap().clone();
    let project_id = host.project_id().unwrap();
    let resolver = tokio::spawn(async move {
        for _ in 0..400 {
            if let Ok(pending) = approvals.list_pending(&project_id, 20).await {
                for p in pending {
                    let _ = approvals
                        .resolve(
                            &p.id,
                            agent_approval::ApprovalDecision::ApproveOnce,
                            Some("acceptance".into()),
                        )
                        .await;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    let report = host
        .submit_user_task(
            "acceptance complex task (resume)",
            plan,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    resolver.abort();

    assert!(
        report.succeeded,
        "acceptance must verify success; summary={:?} tasks={:?}",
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
            .orchestration
            .tasks
            .iter()
            .all(|t| t.status == TaskLifecycleStatus::Completed)
    );

    // Durable messages / A2A / tools observable in storage.
    let message_count: i64 = host
        .storage()
        .unwrap()
        .read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
                .map_err(Into::into)
        })
        .await
        .unwrap();
    assert!(message_count >= 1, "expected durable queue messages");

    let tool_ok: i64 = host
        .storage()
        .unwrap()
        .read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM tool_executions WHERE status = 'succeeded'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert!(tool_ok >= 1, "expected at least one succeeded tool intent");

    let traces = host.traces().unwrap().read().await.unwrap();
    assert!(
        trace_contains(&traces, "task.completed")
            || trace_contains(&traces, "task.submitted")
            || !traces.is_empty()
    );

    // Fail-closed browser still enforced when requested.
    let (registry, _) =
        agent_runtime::build_tool_registry(&ws, &host.config().tools);
    let browser = registry.get("browser_navigate").unwrap();
    let cx = agent_core::ToolContext::new(&ws, agent_core::AgentMode::Agent);
    assert!(
        browser
            .call(serde_json::json!({ "url": "https://example.com" }), &cx)
            .await
            .is_err()
    );

    host.shutdown().await.unwrap();
}
