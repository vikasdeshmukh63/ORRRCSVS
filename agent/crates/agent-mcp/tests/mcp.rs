use std::collections::BTreeMap;
use std::time::Duration;

use agent_core::{AgentMode, ToolContext, ToolRegistry, needs_approval};
use agent_mcp::{McpClient, McpError, PROTOCOL_VERSION, ServerSpec, Transport, connect_all, exposed_name, parse_config};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const CURSOR_STYLE: &str = r#"{
  "mcpServers": {
    "docs": { "command": "npx", "args": ["-y", "docs-server"], "env": { "TOKEN_ENV": "x" } },
    "remote": { "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer t" } },
    "off": { "command": "never", "enabled": false },
    "broken": { "args": ["no command or url"] },
    "badurl": { "url": "ftp://example.com/x" }
  }
}"#;

#[test]
fn a_cursor_style_file_yields_enabled_servers_and_reports_the_rest() {
    let config = parse_config(CURSOR_STYLE).expect("parse");
    let names: Vec<&str> = config.servers.iter().map(|server| server.name.as_str()).collect();
    assert_eq!(names, vec!["docs", "remote"], "disabled servers are dropped silently");
    assert_eq!(config.problems.len(), 2, "{:?}", config.problems);
    assert!(matches!(&config.servers[0].transport, Transport::Stdio { command, .. } if command == "npx"));
    assert!(matches!(&config.servers[1].transport, Transport::Http { url, .. } if url.starts_with("https://")));
    assert!(parse_config("{ not json").is_err());
}

#[test]
fn exposed_names_are_safe_and_bounded() {
    assert_eq!(exposed_name("docs", "search"), "mcp__docs__search");
    assert_eq!(exposed_name("my server", "get/item"), "mcp__my_server__get_item");
    assert!(exposed_name(&"s".repeat(80), &"t".repeat(80)).len() <= 64);
}

/// A fake server on the other end of a duplex pipe: answers `initialize`, `tools/list` and `tools/call`.
/// Two `tools/call` requests are held and answered in reverse order, to prove replies are matched by id.
async fn fake_stdio_server(stream: tokio::io::DuplexStream) {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    let mut held: Vec<Value> = Vec::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let message: Value = serde_json::from_str(&line).expect("client sends JSON");
        let Some(id) = message.get("id").cloned() else { continue };
        let reply = match message["method"].as_str().unwrap_or("") {
            "initialize" => json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": PROTOCOL_VERSION, "capabilities": {"tools": {}}}}),
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                {"name": "echo", "description": "Echo the text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                {"name": "fail", "description": "Always fails", "inputSchema": {"type": "object"}}
            ]}}),
            "tools/call" if message["params"]["name"] == "fail" => json!({"jsonrpc": "2.0", "id": id, "result": {"isError": true, "content": [{"type": "text", "text": "it broke"}]}}),
            "tools/call" => {
                held.push(message.clone());
                if held.len() < 2 {
                    continue;
                }
                // Answer the second caller first.
                let mut out = String::new();
                for call in held.drain(..).rev() {
                    let text = call["params"]["arguments"]["text"].as_str().unwrap_or("").to_owned();
                    let reply = json!({"jsonrpc": "2.0", "id": call["id"], "result": {"content": [{"type": "text", "text": format!("echo: {text}")}]}});
                    out.push_str(&format!("{reply}\n"));
                }
                write.write_all(out.as_bytes()).await.expect("write");
                continue;
            }
            _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown"}}),
        };
        // An unrelated notification first, to be ignored by the client.
        let line = format!("{}\n{}\n", json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}}), reply);
        write.write_all(line.as_bytes()).await.expect("write");
    }
}

#[tokio::test]
async fn stdio_client_matches_replies_by_id_and_maps_errors() {
    let (client_side, server_side) = tokio::io::duplex(64 * 1024);
    tokio::spawn(fake_stdio_server(server_side));
    let (read, write) = tokio::io::split(client_side);
    let client = McpClient::over_stream("docs", read, write, None);

    client.initialize().await.expect("handshake");
    let tools = client.list_tools().await.expect("tools");
    assert_eq!(tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), vec!["echo", "fail"]);

    let (first, second) = tokio::join!(client.call_tool("echo", json!({"text": "one"})), client.call_tool("echo", json!({"text": "two"})));
    assert_eq!(first.expect("first").text, "echo: one");
    assert_eq!(second.expect("second").text, "echo: two");

    let failed = client.call_tool("fail", json!({})).await.expect("call");
    assert!(failed.is_error);
    assert_eq!(failed.text, "it broke");
}

#[tokio::test]
async fn a_closed_server_fails_waiting_requests() {
    let (client_side, server_side) = tokio::io::duplex(1024);
    drop(server_side);
    let (read, write) = tokio::io::split(client_side);
    let client = McpClient::over_stream("gone", read, write, None);
    let outcome = client.request("tools/list", json!({})).await;
    assert!(matches!(outcome, Err(McpError::Closed | McpError::Transport(_))), "{outcome:?}");
}

/// Minimal Streamable HTTP server: JSON replies for most methods, an SSE reply for `tools/call`, and it requires
/// the `Mcp-Session-Id` header the initialize reply handed out.
async fn fake_http_server(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        tokio::spawn(async move {
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    break position + 4;
                }
                let read = socket.read(&mut chunk).await.expect("read");
                if read == 0 {
                    return;
                }
                buffer.extend_from_slice(&chunk[..read]);
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
            let length = head
                .lines()
                .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|value| value.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            while buffer.len() < header_end + length {
                let read = socket.read(&mut chunk).await.expect("read");
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body: Value = serde_json::from_slice(&buffer[header_end..header_end + length]).expect("JSON body");
            let has_session = head.to_ascii_lowercase().contains("mcp-session-id: session-1");
            let id = body.get("id").cloned().unwrap_or(Value::Null);

            let response = match body["method"].as_str().unwrap_or("") {
                "initialize" => http_response("200 OK", "application/json", Some("Mcp-Session-Id: session-1"), json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": PROTOCOL_VERSION, "capabilities": {}}}).to_string()),
                "notifications/initialized" => http_response("202 Accepted", "application/json", None, String::new()),
                _ if !has_session => http_response("400 Bad Request", "text/plain", None, "missing session".into()),
                "tools/list" => http_response(
                    "200 OK",
                    "application/json",
                    None,
                    json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "lookup", "description": "Look a thing up", "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}}]}}).to_string(),
                ),
                "tools/call" => {
                    // A notification first, then the reply, as a streaming server does.
                    let notification = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}});
                    let reply = json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": format!("found {}", body["params"]["arguments"]["q"].as_str().unwrap_or(""))}]}});
                    let stream = format!("event: message\ndata: {notification}\n\ndata: {reply}\n\n");
                    // No Content-Length: the body ends when the connection closes.
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{stream}")
                }
                _ => http_response("404 Not Found", "text/plain", None, String::new()),
            };
            socket.write_all(response.as_bytes()).await.expect("write");
            let _ = socket.shutdown().await;
        });
    }
}

fn http_response(status: &str, content_type: &str, extra: Option<&str>, body: String) -> String {
    let extra = extra.map(|line| format!("{line}\r\n")).unwrap_or_default();
    format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}", body.len())
}

#[tokio::test]
async fn http_servers_are_connected_and_their_tools_run_through_the_registry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(fake_http_server(listener));

    let spec = ServerSpec { name: "knowledge".into(), transport: Transport::Http { url: format!("http://{address}/mcp"), headers: BTreeMap::new() } };
    let hub = connect_all(&agent_mcp::McpConfig { servers: vec![spec], problems: vec![] }, Duration::from_secs(10)).await;
    assert!(hub.servers[0].error.is_none(), "{:?}", hub.servers[0].error);
    assert_eq!(hub.servers[0].tools, vec!["mcp__knowledge__lookup".to_owned()]);

    let mut registry = ToolRegistry::new();
    hub.register_into(&mut registry);
    let tool = registry.get("mcp__knowledge__lookup").expect("registered");
    let cx = ToolContext::new(std::env::temp_dir(), AgentMode::Agent);
    let outcome = tool.call(json!({ "q": "rust" }), &cx).await.expect("call");
    assert_eq!(outcome.content, "found rust");
    assert!(!outcome.is_error);

    // External tools ask first, and are never offered read-only.
    assert!(needs_approval("mcp__knowledge__lookup"));
    let offered = |mode| registry.definitions_for(mode).len();
    assert_eq!(offered(AgentMode::Ask), 0);
    assert_eq!(offered(AgentMode::Plan), 0);
    assert_eq!(offered(AgentMode::Agent), 1);
}

#[tokio::test]
async fn an_unreachable_server_is_reported_not_fatal() {
    let spec = ServerSpec { name: "nowhere".into(), transport: Transport::Stdio { command: "orca-no-such-command-xyz".into(), args: vec![], env: BTreeMap::new(), cwd: None } };
    let hub = connect_all(&agent_mcp::McpConfig { servers: vec![spec], problems: vec![] }, Duration::from_secs(5)).await;
    assert!(hub.tools.is_empty());
    assert!(hub.servers[0].error.is_some());
}

#[tokio::test]
async fn an_http_error_status_is_a_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(fake_http_server(listener));
    let spec = ServerSpec { name: "strict".into(), transport: Transport::Http { url: format!("http://{address}/mcp"), headers: BTreeMap::new() } };
    let client = McpClient::connect(&spec).await.expect("connect");
    // No initialize first, so the fake server refuses the session.
    let outcome = client.request("tools/list", json!({})).await;
    assert!(matches!(outcome, Err(McpError::Transport(message)) if message.contains("400")));
}
