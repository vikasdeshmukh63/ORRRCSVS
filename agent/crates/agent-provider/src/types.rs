use std::sync::Arc;

use agent_core::Tool;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type ProviderId = String;
pub type ProviderResult<T> = Result<T, ProviderError>;

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("{0}")]
    Message(String),
    #[error("provider `{0}` is disabled")]
    Disabled(String),
    #[error("provider `{0}` is not configured")]
    NotConfigured(String),
    #[error("provider `{0}` is not installed")]
    NotInstalled(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Provider lifecycle machine (plan §9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderLifecycle {
    #[default]
    Uninstalled,
    Installed,
    Disabled,
    Configured,
    Connecting,
    Connected,
    Error,
    Disconnecting,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Non-secret knobs (base URL, transport mode, attribution headers).
    #[serde(default)]
    pub values: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug)]
pub struct ProviderHealth {
    pub provider_id: ProviderId,
    pub ok: bool,
    pub status: ProviderLifecycle,
    pub message: Option<String>,
    pub balance_usd: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCatalogEntry {
    pub tool_id: String,
    pub provider: ProviderId,
    pub name: String,
    pub category: String,
    pub description: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub requires_approval: bool,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default)]
    pub billing_model: Option<String>,
    #[serde(default)]
    pub available: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ToolExecutionContext {
    pub workspace_root: std::path::PathBuf,
    pub execution_id: Option<String>,
    pub task_id: Option<String>,
    pub agent_id: Option<String>,
    pub project_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolExecutionError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolExecutionResult {
    pub success: bool,
    pub provider: ProviderId,
    pub tool_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolExecutionError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_cost_usd: Option<f64>,
}

/// Pluggable external capability provider. Core never imports concrete providers.
#[async_trait]
pub trait ToolProvider: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn version(&self) -> &str;

    async fn initialize(&self, config: ProviderConfig) -> ProviderResult<()>;
    async fn discover_tools(&self) -> ProviderResult<Vec<Arc<dyn Tool>>>;
    async fn catalog(&self) -> ProviderResult<Vec<ToolCatalogEntry>>;
    async fn health_check(&self) -> ProviderResult<ProviderHealth>;
    async fn shutdown(&self) -> ProviderResult<()>;
}
