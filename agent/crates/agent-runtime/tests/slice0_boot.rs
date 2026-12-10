//! Slice 0: host opens an empty DB and shuts down cleanly.

mod common;

#[tokio::test]
async fn boot_and_shutdown_clean_database() {
    let (mut host, _ws) = common::boot_host("s0").await;
    assert!(host.is_running());
    let project = host.project_id().unwrap();
    assert!(!project.as_str().is_empty());
    let snap = host.command_center_snapshot().await.unwrap();
    assert!(snap.dashboard.active_agents >= 1);
    host.shutdown().await.unwrap();
    assert!(!host.is_running());
    // Second shutdown is idempotent.
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn double_boot_is_rejected() {
    let (mut host, _ws) = common::boot_host("s0-dup").await;
    let err = host.boot().await.unwrap_err();
    assert!(err.to_string().contains("already running"));
    host.shutdown().await.unwrap();
}
