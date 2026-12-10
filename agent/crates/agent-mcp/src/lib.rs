//! ORRRCSVS MCP client. Connects the servers in `mcp.json`, lists their tools and exposes each one to the
//! agent as an ordinary `Tool` named `mcp__<server>__<tool>`. Such tools always ask for approval
//! (`agent_core::needs_approval`) and are never offered in Ask or Plan mode.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use agent_core::{EXTERNAL_TOOL_PREFIX, Tool, ToolContext, ToolError, ToolOutcome, ToolRegistry};
use async_trait::async_trait;
use serde_json::Value;

mod client;
mod config;

pub use client::{CallOutcome, McpClient, McpError, PROTOCOL_VERSION, RemoteTool};
pub use config::{
    McpConfig, McpServerListing, ServerSpec, Transport, list_servers, load_config, parse_config, set_server_enabled,
};

/// Longest wait for one server to start, handshake and list its tools.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest wait for one tool call.
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// Tool names are limited to this many characters by most model providers.
const MAX_TOOL_NAME: usize = 64;

/// Outcome of connecting every configured server.
#[derive(Default)]
pub struct McpHub {
    pub tools: Vec<Arc<dyn Tool>>,
    pub servers: Vec<ServerStatus>,
}

/// One server's result, for a server manager view or a log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerStatus {
    pub name: String,
    /// Names the server's tools were exposed under.
    pub tools: Vec<String>,
    pub error: Option<String>,
}

impl McpHub {
    /// Adds every connected server's tools to a registry.
    pub fn register_into(&self, registry: &mut ToolRegistry) {
        for tool in &self.tools {
            registry.register(tool.clone());
        }
    }
}

/// Connects all servers concurrently. A server that fails or times out is reported and skipped.
pub async fn connect_all(config: &McpConfig, connect_timeout: Duration) -> McpHub {
    let attempts = config.servers.iter().map(|spec| async move {
        let outcome = tokio::time::timeout(connect_timeout, connect_server(spec)).await;
        (spec.name.clone(), outcome)
    });
    let results = futures::future::join_all(attempts).await;

    let mut hub = McpHub::default();
    let mut used: HashSet<String> = HashSet::new();
    for (name, outcome) in results {
        match outcome {
            Ok(Ok((client, remote_tools))) => {
                let client = Arc::new(client);
                let mut exposed_names = Vec::new();
                for remote in remote_tools {
                    let exposed = exposed_name(&name, &remote.name);
                    if !used.insert(exposed.clone()) {
                        continue;
                    }
                    exposed_names.push(exposed.clone());
                    hub.tools.push(Arc::new(McpTool::new(client.clone(), remote, exposed)));
                }
                hub.servers.push(ServerStatus { name, tools: exposed_names, error: None });
            }
            Ok(Err(error)) => hub.servers.push(ServerStatus { name, tools: Vec::new(), error: Some(error.to_string()) }),
            Err(_) => hub.servers.push(ServerStatus {
                name,
                tools: Vec::new(),
                error: Some(format!("no response within {}s", connect_timeout.as_secs())),
            }),
        }
    }
    hub
}

async fn connect_server(spec: &ServerSpec) -> Result<(McpClient, Vec<RemoteTool>), McpError> {
    let client = McpClient::connect(spec).await?;
    client.initialize().await?;
    let tools = client.list_tools().await?;
    Ok((client, tools))
}

/// `mcp__<server>__<tool>` with every character outside `[A-Za-z0-9_-]` replaced, at most 64 characters.
pub fn exposed_name(server: &str, tool: &str) -> String {
    let mut name = format!("{EXTERNAL_TOOL_PREFIX}{}__{}", sanitize(server), sanitize(tool));
    name.truncate(MAX_TOOL_NAME);
    name
}

fn sanitize(part: &str) -> String {
    part.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

/// One remote tool, as an agent tool.
pub struct McpTool {
    client: Arc<McpClient>,
    remote_name: String,
    exposed: String,
    description: String,
    schema: Value,
}

impl McpTool {
    fn new(client: Arc<McpClient>, remote: RemoteTool, exposed: String) -> Self {
        let description = if remote.description.trim().is_empty() {
            format!("Tool `{}` from MCP server `{}`.", remote.name, client.name())
        } else {
            format!("[MCP {}] {}", client.name(), remote.description)
        };
        Self { client, remote_name: remote.name, exposed, description, schema: remote.input_schema }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.exposed
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }

    fn timeout(&self) -> Duration {
        TOOL_TIMEOUT
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        match self.client.call_tool(&self.remote_name, arguments).await {
            Ok(outcome) => {
                let text = if outcome.text.is_empty() { "(no output)".to_owned() } else { outcome.text };
                Ok(if outcome.is_error { ToolOutcome::err(text) } else { ToolOutcome::ok(text) })
            }
            Err(error) => Ok(ToolOutcome::err(error.to_string())),
        }
    }
}
