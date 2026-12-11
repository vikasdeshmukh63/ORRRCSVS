use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_core::{AgentMode, Tool, ToolContext, ToolRegistry};
use agent_memory::{MemoryScope, MemorySaveTool, MemorySearchTool, MemoryStore, register_memory_tools, tokenize};
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("orca-memory-{name}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn entries_are_markdown_files_a_person_can_read_and_edit() {
    let workspace = temp_dir("markdown");
    let store = MemoryStore::new(&workspace, None, None);
    let saved = store
        .save(MemoryScope::Project, "Run tests offline", "Use `cargo test --offline` in agent/.", &["Build".into(), "build".into(), "".into()], None)
        .expect("save");
    assert_eq!(saved.id, "run-tests-offline");
    assert_eq!(saved.tags, vec!["build".to_owned()], "tags are lowercased, de-duplicated and empty ones dropped");

    let file = workspace.join(".orca/memory/project/run-tests-offline.md");
    let text = std::fs::read_to_string(&file).expect("file");
    assert!(text.starts_with("---\ntitle: Run tests offline\n"), "{text}");
    assert!(text.contains("Use `cargo test --offline` in agent/."));

    // A person edits the file by hand (no front matter at all): it is still a memory, titled by its id.
    std::fs::write(&file, "Always keep Cargo.lock in sync.\n").expect("edit");
    let read = store.get(MemoryScope::Project, "run-tests-offline").expect("get").expect("exists");
    assert_eq!(read.title, "run tests offline");
    assert_eq!(read.body, "Always keep Cargo.lock in sync.");
}

#[test]
fn project_memory_never_crosses_workspaces_and_task_memory_never_crosses_sessions() {
    let home = temp_dir("home");
    let alpha = temp_dir("alpha");
    let beta = temp_dir("beta");
    let alpha_store = MemoryStore::new(&alpha, Some(home.clone()), Some("1b2c3d4e-0000-4000-8000-000000000001".into()));
    let beta_store = MemoryStore::new(&beta, Some(home.clone()), Some("1b2c3d4e-0000-4000-8000-000000000002".into()));

    alpha_store.save(MemoryScope::Project, "Alpha database", "The alpha service uses Postgres.", &[], None).expect("save");
    alpha_store.save(MemoryScope::Task, "Current bug", "Investigating the retry loop in worker.", &[], None).expect("save");
    alpha_store.save(MemoryScope::User, "Style", "Prefer small functions.", &[], None).expect("save");

    assert!(beta_store.search("postgres", &[MemoryScope::Project], 5).expect("search").is_empty(), "other workspace's project memory is invisible");
    assert!(beta_store.search("retry", &[MemoryScope::Task], 5).expect("search").is_empty(), "other session's task memory is invisible");
    let shared = beta_store.search("small functions", &[MemoryScope::User], 5).expect("search");
    assert_eq!(shared.len(), 1, "user memory is shared across workspaces on purpose");
}

#[test]
fn search_ranks_titles_above_bodies_and_stems_plurals() {
    let workspace = temp_dir("search");
    let store = MemoryStore::new(&workspace, None, None);
    store.save(MemoryScope::Project, "Deploy checklist", "Run the migration first.", &["release".into()], None).expect("save");
    store.save(MemoryScope::Project, "Notes", "Tests run in CI. Tests need a database. Tests are slow.", &[], None).expect("save");
    store.save(MemoryScope::Project, "Unrelated", "Colors live in the theme.", &[], None).expect("save");

    let hits = store.search("deploy", &[MemoryScope::Project], 5).expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.title, "Deploy checklist");

    let hits = store.search("test", &[MemoryScope::Project], 5).expect("search");
    assert_eq!(hits.len(), 1, "`test` matches `Tests` by stem: {hits:?}");
    assert_eq!(tokenize("Tests"), vec!["test".to_owned()]);

    let hits = store.search("release", &[MemoryScope::Project], 5).expect("search");
    assert_eq!(hits[0].entry.title, "Deploy checklist", "a tag hit counts");
    assert!(store.search("   ", &[MemoryScope::Project], 5).expect("search").is_empty());
}

#[test]
fn ids_cannot_escape_their_folder_and_delete_removes_the_entry() {
    let workspace = temp_dir("ids");
    let store = MemoryStore::new(&workspace, None, None);
    assert!(store.save(MemoryScope::Project, "x", "y", &[], Some("../escape")).is_err());
    assert!(store.get(MemoryScope::Project, "a/b").is_err());
    let entry = store.save(MemoryScope::Project, "Temporary", "soon gone", &[], None).expect("save");
    assert!(store.delete(MemoryScope::Project, &entry.id).expect("delete"));
    assert!(!store.delete(MemoryScope::Project, &entry.id).expect("delete again"));
    assert!(store.list(MemoryScope::Project).expect("list").is_empty());
}

#[test]
fn a_store_without_a_session_or_home_reaches_only_project_memory() {
    let workspace = temp_dir("scopes");
    let store = MemoryStore::new(&workspace, None, None);
    assert_eq!(store.available_scopes(), vec![MemoryScope::Project]);
    assert!(store.save(MemoryScope::User, "x", "y", &[], None).is_err());
    assert!(store.list(MemoryScope::Task).expect("list").is_empty());
}

#[tokio::test]
async fn the_tools_save_and_search_through_the_tool_trait() {
    let workspace = temp_dir("tools");
    let home = temp_dir("tools-home");
    let cx = ToolContext::new(&workspace, AgentMode::Agent);
    let save = MemorySaveTool { user_home: Some(home.clone()), session_id: None };
    let search = MemorySearchTool { user_home: Some(home), session_id: None };

    let saved = save
        .call(json!({ "title": "Formatting rule", "body": "Format with rustfmt before committing.", "scope": "user", "tags": ["style"] }), &cx)
        .await
        .expect("save call");
    assert!(!saved.is_error, "{}", saved.content);

    let found = search.call(json!({ "query": "rustfmt", "scopes": ["user"] }), &cx).await.expect("search call");
    assert!(found.content.contains("Formatting rule") && found.content.contains("(id: formatting-rule)"), "{}", found.content);

    let missing = search.call(json!({ "query": "kubernetes" }), &cx).await.expect("search call");
    assert_eq!(missing.content, "No saved memory matches.");

    let bad_scope = search.call(json!({ "query": "x", "scopes": ["galaxy"] }), &cx).await;
    assert!(bad_scope.is_err(), "an unknown scope is an argument error");
}

#[test]
fn the_memory_tools_follow_the_mode_rules() {
    let mut registry = ToolRegistry::new();
    register_memory_tools(&mut registry, None, None);
    let names = |mode| -> Vec<String> {
        registry
            .definitions_for(mode)
            .iter()
            .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(names(AgentMode::Ask), vec!["memory_search".to_owned()], "Ask may read memory but not write it");
    assert_eq!(names(AgentMode::Plan), vec!["memory_search".to_owned()], "Plan is read-only, so it may search but not save");
    assert!(names(AgentMode::Agent).contains(&"memory_save".to_owned()));
}
