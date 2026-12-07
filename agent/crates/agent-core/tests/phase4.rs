use agent_core::{format_attachments, load_mentions, parse_at_paths, CheckpointStore, MockProvider, Provider, ChatRequest};

#[test]
fn at_mentions_parse() {
    assert_eq!(parse_at_paths("look at @src/app.ts"), vec!["src/app.ts".to_owned()]);
}

#[tokio::test]
async fn load_mentioned_file() {
    let dir = std::env::temp_dir().join(format!("agent-mention-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.rs"), "fn main() {}").unwrap();
    let attachments = load_mentions(&dir, "see @src/a.rs", 1000, 4000).await.unwrap();
    assert_eq!(attachments.len(), 1);
    assert!(attachments[0].contents.contains("fn main"));
    assert!(format_attachments(&attachments).contains("@src/a.rs"));
}

#[tokio::test]
async fn checkpoint_lists_after_create() {
    let dir = std::env::temp_dir().join(format!("agent-ckpt-list-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    let store = CheckpointStore::in_workspace(&dir);
    store.create("t", &["f.txt".into()]).await.unwrap();
    let list = store.list().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].label, "t");
}

#[tokio::test]
async fn mock_inline_edit_returns_selection() {
    let provider = MockProvider::default();
    let request = ChatRequest {
        messages: vec![agent_core::Message::text(
            agent_core::Role::User,
            "INLINE_EDIT capitalize\n<<<\nhello\n>>>",
        )],
        tools: vec![],
        model: "mock".into(),
    };
    let mut stream = provider.complete(request).await.unwrap();
    use futures::StreamExt;
    let mut finished = None;
    while let Some(item) = stream.next().await {
        if let Ok(agent_core::ProviderStream::Finished(message)) = item {
            finished = Some(message);
        }
    }
    let text = finished.unwrap().plain_text();
    assert!(text.contains("hello"), "{text}");
    assert!(text.contains("// edited"), "{text}");
}
