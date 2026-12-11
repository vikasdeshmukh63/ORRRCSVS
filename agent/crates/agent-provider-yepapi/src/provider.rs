//! YepApiProvider — the only type that talks to YepAPI.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_core::{Tool, ToolContext, ToolError, ToolOutcome};
use agent_mcp::{McpClient, RemoteTool};
use agent_provider::{
    ProviderConfig, ProviderError, ProviderHealth, ProviderLifecycle, ProviderManifest, ProviderResult, ToolCatalogEntry,
    ToolProvider, load_manifest,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::RwLock;

use crate::catalog::{category_for, mcp_name_for_stable, stable_id_for_mcp};
use crate::cost::estimate_tool_cost_usd;
use crate::http::YupHttpClient;
use crate::mcp::{YupMcpSession, tools_from_session};

pub const YEPAPI_ID: &str = "yepapi";
/// Pin the official package; bump deliberately after reviewing changelog.
/// Package id passed to `npx -y` (pin by changing this constant after review).
pub const YEPAPI_PINNED_MCP: &str = "latest";

pub struct YepApiProvider {
    workspace_root: PathBuf,
    state: RwLock<Inner>,
}

struct Inner {
    manifest: ProviderManifest,
    api_key: Option<String>,
    mcp: Option<YupMcpSession>,
    http: Option<YupHttpClient>,
    last_balance_usd: Option<f64>,
}

impl YepApiProvider {
    pub fn new(workspace_root: impl Into<PathBuf>, manifest: ProviderManifest) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            state: RwLock::new(Inner {
                manifest,
                api_key: None,
                mcp: None,
                http: None,
                last_balance_usd: None,
            }),
        }
    }

    fn reload_manifest(&self) -> ProviderManifest {
        load_manifest(&self.workspace_root, YEPAPI_ID)
    }

    async fn ensure_transport(&self) -> ProviderResult<()> {
        let mut guard = self.state.write().await;
        let key = guard
            .api_key
            .clone()
            .or_else(|| resolve_api_key())
            .ok_or_else(|| ProviderError::NotConfigured(YEPAPI_ID.into()))?;
        guard.api_key = Some(key.clone());
        let transport = guard.manifest.transport.to_ascii_lowercase();
        let base = guard
            .manifest
            .config
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let app_name = guard.manifest.config.get("app_name").and_then(|v| v.as_str()).map(str::to_owned);
        let app_website = guard.manifest.config.get("app_website").and_then(|v| v.as_str()).map(str::to_owned);
        let app_description = guard
            .manifest
            .config
            .get("app_description")
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        if transport == "http" {
            guard.mcp = None; // mutual exclusion
            guard.http = Some(YupHttpClient::new(key, base, app_name, app_website, app_description));
            return Ok(());
        }

        // MCP default
        guard.http = None;
        if guard.mcp.is_none() {
            let session = YupMcpSession::start(&key).await?;
            guard.mcp = Some(session);
        }
        Ok(())
    }
}

#[async_trait]
impl ToolProvider for YepApiProvider {
    fn id(&self) -> &str {
        YEPAPI_ID
    }

    fn name(&self) -> &str {
        "YepAPI"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    async fn initialize(&self, config: ProviderConfig) -> ProviderResult<()> {
        let mut guard = self.state.write().await;
        for (k, v) in config.values {
            if k == "api_key" {
                if let Some(key) = v.as_str().filter(|s| !s.is_empty()) {
                    guard.api_key = Some(key.to_owned());
                }
                continue; // never persist secret into manifest.config
            }
            guard.manifest.config.insert(k, v);
        }
        if let Some(t) = guard.manifest.config.get("transport").and_then(|v| v.as_str()) {
            guard.manifest.transport = t.to_owned();
        }
        guard.manifest.lifecycle = ProviderLifecycle::Configured;
        guard.manifest.installed = true;
        agent_provider::save_manifest(&self.workspace_root, &guard.manifest)?;
        Ok(())
    }

    async fn discover_tools(&self) -> ProviderResult<Vec<Arc<dyn Tool>>> {
        let manifest = self.reload_manifest();
        if !manifest.enabled {
            return Ok(Vec::new());
        }
        {
            let mut guard = self.state.write().await;
            guard.manifest = manifest.clone();
        }
        self.ensure_transport().await?;
        let guard = self.state.read().await;
        let enabled = &guard.manifest.tools_enabled;
        if guard.manifest.transport.eq_ignore_ascii_case("http") {
            let _ = guard
                .http
                .as_ref()
                .ok_or_else(|| ProviderError::Message("HTTP client not ready".into()))?;
            let key = guard.api_key.clone().unwrap_or_default();
            let base_url = guard
                .manifest
                .config
                .get("base_url")
                .and_then(|v| v.as_str())
                .unwrap_or(crate::http::API_BASE)
                .to_owned();
            let mut out: Vec<Arc<dyn Tool>> = Vec::new();
            // Expand from discovery/catalog seed — only tools with a known REST mapping.
            for name in [
                "seo_keywords",
                "seo_serp",
                "seo_domain_overview",
                "scrape",
                "scrape_stealth",
                "tools_whois",
                "tools_qr",
                "tools_pdf",
            ] {
                if !crate::mcp::tool_is_enabled(enabled, name) {
                    continue;
                }
                let Some(path) = crate::http::http_path_for_mcp(name) else {
                    continue;
                };
                out.push(Arc::new(HttpMappedTool {
                    client_key: key.clone(),
                    base_url: base_url.clone(),
                    mcp_name: name.to_owned(),
                    rest_path: path.to_owned(),
                    exposed: agent_mcp::exposed_name("yepapi", name),
                    tool_id: stable_id_for_mcp(name),
                }) as Arc<dyn Tool>);
            }
            return Ok(out);
        }
        let session = guard
            .mcp
            .as_ref()
            .ok_or_else(|| ProviderError::Message("MCP session not ready".into()))?;
        Ok(tools_from_session(session, enabled))
    }

    async fn catalog(&self) -> ProviderResult<Vec<ToolCatalogEntry>> {
        let manifest = self.reload_manifest();
        let mut entries = Vec::new();
        // Prefer live MCP list when connected.
        if let Ok(()) = self.ensure_transport().await {
            let guard = self.state.read().await;
            if let Some(session) = &guard.mcp {
                for remote in &session.remote_tools {
                    let id = stable_id_for_mcp(&remote.name);
                    let enabled = manifest.tools_enabled.iter().any(|e| e == "*" || e == &remote.name || e == &id);
                    entries.push(ToolCatalogEntry {
                        tool_id: id,
                        provider: YEPAPI_ID.into(),
                        name: remote.name.clone(),
                        category: category_for(&remote.name).into(),
                        description: remote.description.clone(),
                        enabled,
                        requires_approval: true,
                        estimated_cost_usd: Some(estimate_tool_cost_usd(&remote.name)),
                        billing_model: Some("pay_per_call".into()),
                        available: manifest.enabled,
                    });
                }
                return Ok(entries);
            }
        }
        // Offline catalog seed (documented MCP names only).
        for name in [
            "seo_keywords",
            "seo_serp",
            "seo_domain_overview",
            "seo_content_score",
            "ai_visibility",
            "scrape",
            "scrape_stealth",
            "scrape_ai_extract",
            "tools_qr",
            "tools_pdf",
            "tools_whois",
        ] {
            let id = stable_id_for_mcp(name);
            let enabled = manifest.tools_enabled.iter().any(|e| e == "*" || e == name || e == &id);
            entries.push(ToolCatalogEntry {
                tool_id: id,
                provider: YEPAPI_ID.into(),
                name: name.into(),
                category: category_for(name).into(),
                description: format!("YepAPI MCP tool `{name}` (enable to discover live schema)"),
                enabled,
                requires_approval: true,
                estimated_cost_usd: Some(estimate_tool_cost_usd(name)),
                billing_model: Some("pay_per_call".into()),
                available: false,
            });
        }
        Ok(entries)
    }

    async fn health_check(&self) -> ProviderResult<ProviderHealth> {
        let key = {
            let mut guard = self.state.write().await;
            if guard.api_key.is_none() {
                guard.api_key = resolve_api_key();
            }
            guard
                .api_key
                .clone()
                .ok_or_else(|| ProviderError::NotConfigured(YEPAPI_ID.into()))?
        };
        let http = YupHttpClient::new(key, None, Some("ORRRCSVS".into()), None, Some("Orca Agent OS".into()));
        match http.balance_usd().await {
            Ok(balance) => {
                let mut guard = self.state.write().await;
                guard.last_balance_usd = Some(balance);
                Ok(ProviderHealth {
                    provider_id: YEPAPI_ID.into(),
                    ok: true,
                    status: ProviderLifecycle::Connected,
                    message: Some(format!("balanceUsd={balance:.4}")),
                    balance_usd: Some(balance),
                })
            }
            Err(error) => Ok(ProviderHealth {
                provider_id: YEPAPI_ID.into(),
                ok: false,
                status: ProviderLifecycle::Error,
                message: Some(error.to_string()),
                balance_usd: None,
            }),
        }
    }

    async fn shutdown(&self) -> ProviderResult<()> {
        let mut guard = self.state.write().await;
        guard.mcp = None; // drop kills stdio child (kill_on_drop)
        guard.http = None;
        Ok(())
    }
}

/// Resolve key: env `YEP_API_KEY` first (dev/live tests), then leave workbench secrets to the IDE layer.
pub fn resolve_api_key() -> Option<String> {
    load_dotenv_once();
    std::env::var("YEP_API_KEY").ok().filter(|v| !v.is_empty())
}

fn load_dotenv_once() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Ok(cwd) = std::env::current_dir() {
            for path in [cwd.join(".env"), cwd.join("..").join(".env"), cwd.join("../..").join(".env")] {
                if path.is_file() {
                    let _ = dotenvy::from_path(path);
                    return;
                }
            }
        }
        let _ = dotenvy::dotenv();
    });
}

/// MCP tool adapter (mirrors agent-mcp::McpTool but kept inside this crate).
pub struct YepMcpTool {
    client: Arc<McpClient>,
    remote_name: String,
    exposed: String,
    description: String,
    schema: Value,
}

impl YepMcpTool {
    pub fn new(client: Arc<McpClient>, remote: RemoteTool, exposed: String) -> Self {
        let description = if remote.description.trim().is_empty() {
            format!("YepAPI MCP tool `{}`.", remote.name)
        } else {
            format!("[YepAPI] {}", remote.description)
        };
        Self {
            client,
            remote_name: remote.name,
            exposed,
            description,
            schema: remote.input_schema,
        }
    }
}

#[async_trait]
impl Tool for YepMcpTool {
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
        Duration::from_secs(120)
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        match self.client.call_tool(&self.remote_name, arguments).await {
            Ok(outcome) => {
                let text = if outcome.text.is_empty() {
                    "(no output)".to_owned()
                } else {
                    outcome.text
                };
                Ok(if outcome.is_error {
                    ToolOutcome::err(text)
                } else {
                    ToolOutcome::ok(text)
                })
            }
            Err(error) => Ok(ToolOutcome::err(error.to_string())),
        }
    }
}

struct HttpMappedTool {
    client_key: String,
    base_url: String,
    mcp_name: String,
    rest_path: String,
    exposed: String,
    tool_id: String,
}

#[async_trait]
impl Tool for HttpMappedTool {
    fn name(&self) -> &str {
        &self.exposed
    }

    fn description(&self) -> &str {
        // Static enough for schema; live MCP descriptions preferred when transport=mcp.
        "YepAPI HTTP tool (pay-per-call). Schema from OpenAPI/docs — prefer MCP discovery when available."
    }

    fn parameters_schema(&self) -> Value {
        if self.mcp_name == "seo_keywords" {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "keywords": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Keywords to look up"
                    }
                },
                "required": ["keywords"]
            })
        } else {
            serde_json::json!({
                "type": "object",
                "additionalProperties": true,
                "description": format!("Request body for POST {}", self.rest_path)
            })
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let client = YupHttpClient::new(
            self.client_key.clone(),
            Some(self.base_url.clone()),
            Some("ORRRCSVS".into()),
            None,
            None,
        );
        let result = client.post_tool(&self.tool_id, &self.rest_path, arguments).await;
        if result.success {
            Ok(ToolOutcome::ok(
                serde_json::to_string_pretty(result.data.as_ref().unwrap_or(&Value::Null)).unwrap_or_default(),
            ))
        } else {
            let msg = result
                .error
                .map(|e| format!("{}: {}", e.code, e.message))
                .unwrap_or_else(|| "YepAPI HTTP call failed".into());
            Ok(ToolOutcome::err(msg))
        }
    }
}

#[allow(dead_code)]
fn _workspace_hint(path: &Path) -> PathBuf {
    path.to_path_buf()
}

#[allow(dead_code)]
fn _stable_roundtrip(name: &str) -> String {
    mcp_name_for_stable(&stable_id_for_mcp(name))
}
