//! Managed MCP child: `npx -y @yepapi/mcp@PINNED` with env-injected key (never written to mcp.json).

use std::collections::BTreeMap;
use std::sync::Arc;

use agent_core::Tool;
use agent_mcp::{McpClient, RemoteTool, ServerSpec, Transport, exposed_name};
use agent_provider::{ProviderError, ProviderResult};

use crate::provider::{YEPAPI_PINNED_MCP, YepMcpTool};

pub struct YupMcpSession {
    pub client: Arc<McpClient>,
    pub remote_tools: Vec<RemoteTool>,
}

impl YupMcpSession {
    pub async fn start(api_key: &str) -> ProviderResult<Self> {
        let mut env = BTreeMap::new();
        env.insert("YEP_API_KEY".into(), api_key.to_owned());
        let spec = ServerSpec {
            name: "yepapi".into(),
            transport: Transport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), format!("@yepapi/mcp@{YEPAPI_PINNED_MCP}")],
                env,
                cwd: None,
            },
        };
        let client = McpClient::connect(&spec)
            .await
            .map_err(|e| ProviderError::Message(e.to_string()))?;
        client
            .initialize()
            .await
            .map_err(|e| ProviderError::Message(e.to_string()))?;
        let remote_tools = client
            .list_tools()
            .await
            .map_err(|e| ProviderError::Message(e.to_string()))?;
        Ok(Self {
            client: Arc::new(client),
            remote_tools,
        })
    }

    pub fn exposed_tools(&self, enabled: &[String]) -> Vec<(String, RemoteTool)> {
        self.remote_tools
            .iter()
            .filter(|remote| tool_enabled(enabled, &remote.name))
            .map(|remote| (exposed_name("yepapi", &remote.name), remote.clone()))
            .collect()
    }
}

pub fn tool_is_enabled(enabled: &[String], mcp_name: &str) -> bool {
    if enabled.is_empty() {
        return false; // deny-by-default
    }
    if enabled.iter().any(|e| e == "*" || e == "*:*") {
        return true;
    }
    let stable = crate::catalog::stable_id_for_mcp(mcp_name);
    enabled
        .iter()
        .any(|e| e == mcp_name || e == &stable || e.ends_with(&format!(".{mcp_name}")))
}

fn tool_enabled(enabled: &[String], mcp_name: &str) -> bool {
    tool_is_enabled(enabled, mcp_name)
}

/// Build agent-core Tools wrapping the live MCP session (filtered).
pub fn tools_from_session(session: &YupMcpSession, enabled: &[String]) -> Vec<Arc<dyn Tool>> {
    session
        .exposed_tools(enabled)
        .into_iter()
        .map(|(exposed, remote)| Arc::new(YepMcpTool::new(session.client.clone(), remote, exposed)) as Arc<dyn Tool>)
        .collect()
}
