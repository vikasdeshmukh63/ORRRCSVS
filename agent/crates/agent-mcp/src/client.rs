//! JSON-RPC 2.0 client for MCP servers.
//!
//! Stdio: one JSON message per line; a reader task routes each reply to the request waiting for its id.
//! Streamable HTTP: one POST per message; the reply is a JSON body or a `text/event-stream` whose frames are read
//! until the awaited reply arrives, so a server may send notifications first.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agent_core::SseDecoder;
use async_trait::async_trait;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

use crate::config::{ServerSpec, Transport};

/// The MCP protocol revision this client speaks.
pub const PROTOCOL_VERSION: &str = "2025-03-26";

/// Longest wait for one reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Pages of `tools/list` read before giving up on a server that never ends its list.
const MAX_TOOL_PAGES: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("could not start `{0}`: {1}")]
    Spawn(String, std::io::Error),
    #[error("{0}")]
    Transport(String),
    #[error("server error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("the server closed the connection")]
    Closed,
    #[error("no reply within {0:?}")]
    Timeout(Duration),
    #[error("unexpected reply: {0}")]
    Protocol(String),
}

/// A tool a server offers.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// The text a `tools/call` returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallOutcome {
    pub text: String,
    pub is_error: bool,
}

type Reply = Result<Value, McpError>;

/// Requests waiting for a reply, by id.
#[derive(Default)]
struct Dispatcher {
    pending: StdMutex<HashMap<u64, oneshot::Sender<Reply>>>,
}

impl Dispatcher {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Reply>>> {
        self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn register(&self, id: u64) -> oneshot::Receiver<Reply> {
        let (tx, rx) = oneshot::channel();
        self.lock().insert(id, tx);
        rx
    }

    fn forget(&self, id: u64) {
        self.lock().remove(&id);
    }

    /// Hands a reply to the request it answers. Returns that request's id, or `None` for anything else.
    fn deliver(&self, message: &Value) -> Option<u64> {
        let id = message.get("id")?.as_u64()?;
        if message.get("result").is_none() && message.get("error").is_none() {
            return None;
        }
        let tx = self.lock().remove(&id)?;
        let outcome = match message.get("error") {
            Some(error) => Err(McpError::Rpc {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                message: error.get("message").and_then(Value::as_str).unwrap_or("unknown error").to_owned(),
            }),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = tx.send(outcome);
        Some(id)
    }

    /// Drops every waiting sender, so each waiting request fails with `Closed`.
    fn close(&self) {
        self.lock().clear();
    }
}

type LineWriter = Box<dyn AsyncWrite + Send + Unpin>;

#[async_trait]
trait Wire: Send + Sync {
    /// Sends one JSON-RPC message. For a request, the reply reaches `dispatcher` before this returns, or later.
    async fn send(&self, message: &Value, dispatcher: &Dispatcher) -> Result<(), McpError>;
}

struct LineWire {
    writer: Arc<Mutex<LineWriter>>,
}

async fn write_line(writer: &Mutex<LineWriter>, message: &Value) -> Result<(), McpError> {
    let mut line = serde_json::to_vec(message).map_err(|error| McpError::Protocol(error.to_string()))?;
    line.push(b'\n');
    let mut guard = writer.lock().await;
    guard.write_all(&line).await.map_err(|error| McpError::Transport(error.to_string()))?;
    guard.flush().await.map_err(|error| McpError::Transport(error.to_string()))
}

#[async_trait]
impl Wire for LineWire {
    async fn send(&self, message: &Value, _dispatcher: &Dispatcher) -> Result<(), McpError> {
        write_line(&self.writer, message).await
    }
}

struct HttpWire {
    http: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    session: StdMutex<Option<String>>,
}

fn parse_frame(data: &str) -> Option<Value> {
    let trimmed = data.trim();
    if trimmed.is_empty() { None } else { serde_json::from_str(trimmed).ok() }
}

#[async_trait]
impl Wire for HttpWire {
    async fn send(&self, message: &Value, dispatcher: &Dispatcher) -> Result<(), McpError> {
        let mut request = self.http.post(&self.url).header(ACCEPT, "application/json, text/event-stream").json(message);
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let session = self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        if let Some(session) = session {
            request = request.header("Mcp-Session-Id", session);
        }
        let mut response = request.send().await.map_err(|error| McpError::Transport(error.to_string()))?;
        if let Some(session) = response.headers().get("mcp-session-id").and_then(|value| value.to_str().ok()) {
            *self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session.to_owned());
        }
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(200).collect();
            return Err(McpError::Transport(format!("HTTP {status}: {snippet}")));
        }
        // A notification has no reply to wait for.
        let Some(wanted) = message.get("id").and_then(Value::as_u64) else { return Ok(()) };
        let is_stream = response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(|value| value.starts_with("text/event-stream"));
        if is_stream {
            let mut decoder = SseDecoder::new();
            while let Some(chunk) = response.chunk().await.map_err(|error| McpError::Transport(error.to_string()))? {
                for frame in decoder.push_bytes(&chunk) {
                    if let Some(value) = parse_frame(&frame.data) {
                        if dispatcher.deliver(&value) == Some(wanted) {
                            return Ok(());
                        }
                    }
                }
            }
            for frame in decoder.finish() {
                if let Some(value) = parse_frame(&frame.data) {
                    if dispatcher.deliver(&value) == Some(wanted) {
                        return Ok(());
                    }
                }
            }
        } else {
            let bytes = response.bytes().await.map_err(|error| McpError::Transport(error.to_string()))?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|error| McpError::Protocol(error.to_string()))?;
            let items = match value {
                Value::Array(items) => items,
                other => vec![other],
            };
            for item in items {
                if dispatcher.deliver(&item) == Some(wanted) {
                    return Ok(());
                }
            }
        }
        Err(McpError::Protocol(format!("no reply to request {wanted}")))
    }
}

/// Reads lines from a server: replies go to waiting requests, server requests get "method not found".
fn spawn_reader<R>(reader: R, dispatcher: Arc<Dispatcher>, writer: Arc<Mutex<LineWriter>>) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            match (message.get("method"), message.get("id")) {
                (Some(_), Some(id)) => {
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not supported by this client" } });
                    if write_line(&writer, &reply).await.is_err() {
                        break;
                    }
                }
                (Some(_), None) => {}
                _ => {
                    dispatcher.deliver(&message);
                }
            }
        }
        dispatcher.close();
    })
}

/// One connection to one MCP server.
pub struct McpClient {
    name: String,
    wire: Box<dyn Wire>,
    dispatcher: Arc<Dispatcher>,
    next_id: AtomicU64,
    timeout: Duration,
    _child: Option<Child>,
    _reader: Option<JoinHandle<()>>,
}

impl McpClient {
    /// Speaks MCP over a byte stream with newline framing: a child's pipes, or any duplex stream in tests.
    pub fn over_stream<R, W>(name: impl Into<String>, reader: R, writer: W, child: Option<Child>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let dispatcher = Arc::new(Dispatcher::default());
        let writer: Arc<Mutex<LineWriter>> = Arc::new(Mutex::new(Box::new(writer)));
        let reader_task = spawn_reader(reader, dispatcher.clone(), writer.clone());
        Self {
            name: name.into(),
            wire: Box::new(LineWire { writer }),
            dispatcher,
            next_id: AtomicU64::new(1),
            timeout: REQUEST_TIMEOUT,
            _child: child,
            _reader: Some(reader_task),
        }
    }

    /// Starts or addresses the server described by `spec`. Stdio children are killed when the client is dropped.
    pub async fn connect(spec: &ServerSpec) -> Result<Self, McpError> {
        match &spec.transport {
            Transport::Stdio { command, args, env, cwd } => {
                let mut process = if cfg!(windows) && !command.contains(['/', '\\']) && !command.contains('.') {
                    // `npx`, `uvx` and similar are batch files on Windows, which only a shell starts.
                    let mut shell = Command::new("cmd");
                    shell.arg("/C").arg(command).args(args);
                    shell
                } else {
                    let mut direct = Command::new(command);
                    direct.args(args);
                    direct
                };
                process.envs(env).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
                if let Some(dir) = cwd {
                    process.current_dir(dir);
                }
                let mut child = process.spawn().map_err(|error| McpError::Spawn(command.clone(), error))?;
                let stdin = child.stdin.take().ok_or_else(|| McpError::Transport("no stdin".into()))?;
                let stdout = child.stdout.take().ok_or_else(|| McpError::Transport("no stdout".into()))?;
                Ok(Self::over_stream(spec.name.clone(), stdout, stdin, Some(child)))
            }
            Transport::Http { url, headers } => {
                let http = reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().map_err(|error| McpError::Transport(error.to_string()))?;
                let wire = HttpWire {
                    http,
                    url: url.clone(),
                    headers: headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect(),
                    session: StdMutex::new(None),
                };
                Ok(Self {
                    name: spec.name.clone(),
                    wire: Box::new(wire),
                    dispatcher: Arc::new(Dispatcher::default()),
                    next_id: AtomicU64::new(1),
                    timeout: REQUEST_TIMEOUT,
                    _child: None,
                    _reader: None,
                })
            }
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let receiver = self.dispatcher.register(id);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(error) = self.wire.send(&message, &self.dispatcher).await {
            self.dispatcher.forget(id);
            return Err(error);
        }
        match tokio::time::timeout(self.timeout, receiver).await {
            Err(_) => {
                self.dispatcher.forget(id);
                Err(McpError::Timeout(self.timeout))
            }
            Ok(Err(_)) => Err(McpError::Closed),
            Ok(Ok(outcome)) => outcome,
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        self.wire.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }), &self.dispatcher).await
    }

    /// The `initialize` handshake followed by `notifications/initialized`.
    pub async fn initialize(&self) -> Result<(), McpError> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "orca", "version": env!("CARGO_PKG_VERSION") }
            }),
        )
        .await?;
        self.notify("notifications/initialized", json!({})).await
    }

    pub async fn list_tools(&self) -> Result<Vec<RemoteTool>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = match &cursor {
                Some(next) => json!({ "cursor": next }),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            for item in result.get("tools").and_then(Value::as_array).cloned().unwrap_or_default() {
                let Some(name) = item.get("name").and_then(Value::as_str) else { continue };
                tools.push(RemoteTool {
                    name: name.to_owned(),
                    description: item.get("description").and_then(Value::as_str).unwrap_or("").to_owned(),
                    input_schema: item.get("inputSchema").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                });
            }
            cursor = result.get("nextCursor").and_then(Value::as_str).map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<CallOutcome, McpError> {
        let result = self.request("tools/call", json!({ "name": name, "arguments": arguments })).await?;
        let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(content_text).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        Ok(CallOutcome { text, is_error })
    }
}

fn content_text(item: &Value) -> String {
    match item.get("type").and_then(Value::as_str) {
        Some("text") => item.get("text").and_then(Value::as_str).unwrap_or("").to_owned(),
        Some("resource") => item
            .get("resource")
            .and_then(|resource| resource.get("text"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| "[resource]".into()),
        Some("image") => "[image]".into(),
        other => format!("[{} content]", other.unwrap_or("unknown")),
    }
}
