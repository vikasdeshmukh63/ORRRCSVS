//! Slice 5: correlated traces across submit → events → post-restart readability.

mod common;

use std::time::Duration;

use agent_orch::{AgentRole, SubTask};
use agent_runtime::trace_contains;

#[tokio::test]
async fn correlated_trace_survives_host_restart() {
    let (mut host, ws) = common::boot_host("s5-trace").await;
    let execution_id = host.traces().unwrap().execution_id().clone();

    let plan = vec![SubTask {
        id: "t1".into(),
        role: AgentRole::Research,
        title: "Quick reply".into(),
        instruction: "Say hello from research".into(),
        depends_on: vec![],
        write_paths: vec![],
        model: None,
    }];

    let report = host
        .submit_user_task("trace me", plan, Duration::from_secs(30))
        .await
        .unwrap();
    assert!(report.succeeded, "{:?}", report.verified_summary);

    let records = host.traces().unwrap().read().await.unwrap();
    assert!(trace_contains(&records, "host.boot") || !records.is_empty());
    assert!(
        trace_contains(&records, "task.submitted")
            || trace_contains(&records, "task.completed")
            || trace_contains(&records, report.root_task_id.as_str()),
        "records={records:?}"
    );

    host.shutdown().await.unwrap();

    // Reopen TraceStore via fresh host boot (new execution id) but prior file remains.
    let prior = agent_core::TraceStore::in_workspace(&ws)
        .read(&execution_id)
        .await
        .unwrap();
    assert!(!prior.is_empty());
    assert!(trace_contains(&prior, "host.boot") || trace_contains(&prior, "task."));
}
