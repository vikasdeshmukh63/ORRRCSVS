//! Phase 4 six-layer structured memory tests.

use std::path::PathBuf;

use agent_memory::{
    MemoryLayer, MemoryNamespace, MemoryPrincipal, StructuredMemoryStore,
};
use agent_storage::AgentStorage;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p4-mem-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn six_layers_persist_and_acl_hides_restricted_records() {
    let ws = temp_ws("acl");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (user_id, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let mem = StructuredMemoryStore::new(storage);

    let operator = MemoryPrincipal::operator(user_id.clone());
    let agent_principal = MemoryPrincipal::agent(
        agent_storage::AgentId::new(),
        vec!["backend".into()],
    );

    let project_rec = mem
        .save(
            MemoryNamespace::project(project_id.clone(), "facts"),
            &operator,
            "Stack",
            "This project uses SQLite WAL.",
            "fact",
            &["storage".into()],
            Some(vec!["*".into()]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(project_rec.layer, MemoryLayer::Project);

    let secret = mem
        .save(
            MemoryNamespace::project(project_id.clone(), "secrets"),
            &operator,
            "Credential note",
            "Do not share outside operators.",
            "note",
            &[],
            Some(vec!["operator".into()]),
            None,
        )
        .await
        .unwrap();

    let visible = mem
        .search(
            Some(&project_id),
            &[MemoryLayer::Project],
            "sqlite",
            &agent_principal,
            10,
        )
        .await
        .unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, project_rec.id);

    let hidden = mem.get(&secret.id, &agent_principal).await.unwrap();
    assert!(hidden.is_none(), "backend agent must not read operator-only memory");

    let allowed = mem.get(&secret.id, &operator).await.unwrap();
    assert!(allowed.is_some());
}

#[tokio::test]
async fn reconstruct_task_context_aggregates_project_and_task_layers() {
    let ws = temp_ws("reconstruct");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (user_id, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();

    // Create a real task row so FK on memory_records.task_id succeeds.
    let task_id = {
        use agent_tasks::{CreateTaskRequest, TaskManager};
        let tasks = TaskManager::new(storage.clone(), None);
        let task = tasks
            .create_task(CreateTaskRequest::new(project_id.clone(), "Resume me"))
            .await
            .unwrap();
        task.id
    };

    let mem = StructuredMemoryStore::new(storage);
    let principal = MemoryPrincipal::operator(user_id);

    mem.save(
        MemoryNamespace::project(project_id.clone(), "defaults"),
        &principal,
        "Style",
        "Prefer typed errors.",
        "note",
        &[],
        None,
        None,
    )
    .await
    .unwrap();

    mem.save(
        MemoryNamespace::task(project_id.clone(), task_id.clone(), task_id.as_str()),
        &principal,
        "Checkpoint",
        "Finished researching auth handlers.",
        "context_snapshot",
        &["auth".into()],
        None,
        None,
    )
    .await
    .unwrap();

    let pack = mem
        .reconstruct_task_context(&project_id, &task_id, &principal)
        .await
        .unwrap();
    assert_eq!(pack["task_id"], task_id.as_str());
    assert!(pack["project_memories"].as_array().unwrap().len() >= 1);
    assert!(pack["task_memories"].as_array().unwrap().len() >= 1);
}

#[tokio::test]
async fn expired_memory_is_invisible() {
    let ws = temp_ws("expiry");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (user_id, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let mem = StructuredMemoryStore::new(storage);
    let principal = MemoryPrincipal::operator(user_id);
    let past = agent_storage::now_unix_ms() - 1_000;

    let expired = mem
        .save(
            MemoryNamespace::project(project_id.clone(), "temp"),
            &principal,
            "Ephemeral",
            "Gone soon",
            "note",
            &[],
            None,
            Some(past),
        )
        .await
        .unwrap();

    assert!(mem.get(&expired.id, &principal).await.unwrap().is_none());
    assert!(
        mem.search(Some(&project_id), &MemoryLayer::ALL, "Gone", &principal, 10)
            .await
            .unwrap()
            .is_empty()
    );
}
