//! Golden trace suite (Phase 6). Each scenario runs a mock turn with traces on; its canonical trace must match
//! `tests/golden/loop_trace.txt`. Regenerate after an intended change with `UPDATE_GOLDEN=1 cargo test -p agent-core --test replay`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_core::{AgentLoop, LoopConfig, MockProvider, ToolRegistry, TraceStore, canonical_trace, read_trace};

const GOLDEN: &str = "tests/golden/loop_trace.txt";

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agent-core-replay-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("workspace");
    std::fs::write(dir.join("a.txt"), "one").expect("a.txt");
    dir
}

/// One mock turn of `prompt`, returned as its canonical trace under a `## name` heading.
async fn scenario(name: &str, prompt: &str) -> String {
    let dir = workspace(name);
    let mut config = LoopConfig::new(&dir);
    config.record_traces = true;
    config.verify_edits = false;
    let id = config.execution_id;
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), config);
    loop_.run_once(prompt).await.expect("turn");
    let records = read_trace(&TraceStore::in_workspace(&dir).trace_path(&id)).expect("trace file");
    format!("## {name}\n{}\n", canonical_trace(&records))
}

async fn suite() -> String {
    let mut text = String::new();
    text.push_str(&scenario("read_file", r#"CALL read_file {"path":"a.txt"}"#).await);
    text.push_str(&scenario("outside_path", r#"CALL read_file {"path":"../elsewhere.txt"}"#).await);
    text.push_str(&scenario("delete_without_approver", r#"CALL delete_file {"path":"a.txt"}"#).await);
    text.push_str(&scenario("web_fetch_without_approver", r#"CALL web_fetch {"url":"https://example.invalid/"}"#).await);
    text
}

fn golden_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(GOLDEN)
}

#[tokio::test]
async fn the_turns_match_the_golden_trace() {
    let first = suite().await;
    let second = suite().await;
    assert_eq!(first, second, "the same mock turns give the same trace");

    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(golden_path().parent().expect("golden dir")).expect("golden dir");
        std::fs::write(golden_path(), &first).expect("write golden");
        return;
    }
    let golden = std::fs::read_to_string(golden_path()).expect("golden file: run with UPDATE_GOLDEN=1 once to create it");
    assert_eq!(first.trim_end(), golden.trim_end(), "the trace changed; review it and regenerate with UPDATE_GOLDEN=1 if the change is intended");
}
