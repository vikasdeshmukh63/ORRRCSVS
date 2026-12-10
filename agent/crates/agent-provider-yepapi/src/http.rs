//! Direct REST adapter for YepAPI. Used when transport == "http" (not simultaneously with MCP).

use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;

use agent_provider::{ProviderError, ProviderResult, ToolExecutionResult};

use crate::cost::{estimate_tool_cost_usd, map_yepapi_error};
use crate::provider::YEPAPI_ID;

pub const API_BASE: &str = "https://api.yepapi.com";

pub struct YupHttpClient {
    base_url: String,
    api_key: String,
    app_name: Option<String>,
    app_website: Option<String>,
    app_description: Option<String>,
    client: reqwest::Client,
}

impl YupHttpClient {
    pub fn new(
        api_key: String,
        base_url: Option<String>,
        app_name: Option<String>,
        app_website: Option<String>,
        app_description: Option<String>,
    ) -> Self {
        Self {
            base_url: base_url.unwrap_or_else(|| API_BASE.to_owned()),
            api_key,
            app_name,
            app_website,
            app_description,
            client: reqwest::Client::new(),
        }
    }

    fn headers(&self) -> ProviderResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-api-key",
            HeaderValue::from_str(&self.api_key).map_err(|e| ProviderError::Message(e.to_string()))?,
        );
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        if let Some(name) = &self.app_name {
            if let Ok(v) = HeaderValue::from_str(&name.chars().take(100).collect::<String>()) {
                headers.insert("X-App-Name", v);
            }
        }
        if let Some(site) = &self.app_website {
            if let Ok(v) = HeaderValue::from_str(&site.chars().take(300).collect::<String>()) {
                headers.insert("X-App-Website", v);
            }
        }
        if let Some(desc) = &self.app_description {
            if let Ok(v) = HeaderValue::from_str(&desc.chars().take(500).collect::<String>()) {
                headers.insert("X-App-Description", v);
            }
        }
        Ok(headers)
    }

    pub async fn balance_usd(&self) -> ProviderResult<f64> {
        let url = format!("{}/v1/account/balance", self.base_url.trim_end_matches('/'));
        let response = self
            .client
            .get(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ProviderError::Message(e.to_string()))?;
        let body: Value = response.json().await.map_err(|e| ProviderError::Message(e.to_string()))?;
        if body.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            let code = body["error"]["code"].as_str().unwrap_or("PROVIDER_ERROR");
            let message = body["error"]["message"].as_str().unwrap_or("balance failed");
            return Err(ProviderError::Message(format!("{code}: {message}")));
        }
        Ok(body["data"]["balanceUsd"]
            .as_f64()
            .or_else(|| body["data"]["balanceCents"].as_f64().map(|c| c / 100.0))
            .unwrap_or(0.0))
    }

    /// Generic POST helper for catalog-mapped REST tools (HTTP transport only).
    pub async fn post_tool(&self, tool_id: &str, path: &str, body: Value) -> ToolExecutionResult {
        let estimate = estimate_tool_cost_usd(tool_id);
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let response = match self.client.post(&url).headers(match self.headers() {
            Ok(h) => h,
            Err(e) => {
                return ToolExecutionResult {
                    success: false,
                    provider: YEPAPI_ID.into(),
                    tool_id: tool_id.into(),
                    data: None,
                    error: Some(agent_provider::ToolExecutionError {
                        code: "PROVIDER_ERROR".into(),
                        message: e.to_string(),
                    }),
                    estimated_cost_usd: Some(estimate),
                    actual_cost_usd: None,
                };
            }
        }).json(&body).send().await {
            Ok(r) => r,
            Err(e) => {
                return ToolExecutionResult {
                    success: false,
                    provider: YEPAPI_ID.into(),
                    tool_id: tool_id.into(),
                    data: None,
                    error: Some(agent_provider::ToolExecutionError {
                        code: "PROVIDER_ERROR".into(),
                        message: e.to_string(),
                    }),
                    estimated_cost_usd: Some(estimate),
                    actual_cost_usd: None,
                };
            }
        };
        let parsed: Value = match response.json().await {
            Ok(v) => v,
            Err(e) => {
                return ToolExecutionResult {
                    success: false,
                    provider: YEPAPI_ID.into(),
                    tool_id: tool_id.into(),
                    data: None,
                    error: Some(agent_provider::ToolExecutionError {
                        code: "PROVIDER_ERROR".into(),
                        message: e.to_string(),
                    }),
                    estimated_cost_usd: Some(estimate),
                    actual_cost_usd: None,
                };
            }
        };
        if parsed.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            let code = parsed["error"]["code"].as_str().unwrap_or("PROVIDER_ERROR");
            let message = parsed["error"]["message"].as_str().unwrap_or("request failed");
            return map_yepapi_error(YEPAPI_ID, tool_id, code, message);
        }
        ToolExecutionResult {
            success: true,
            provider: YEPAPI_ID.into(),
            tool_id: tool_id.into(),
            data: Some(parsed.get("data").cloned().unwrap_or(parsed)),
            error: None,
            estimated_cost_usd: Some(estimate),
            actual_cost_usd: Some(estimate),
        }
    }
}

/// Documented MCP name → REST path (OpenAPI / docs). Only mapped tools are offered over HTTP.
pub fn http_path_for_mcp(mcp_name: &str) -> Option<&'static str> {
    match mcp_name {
        "seo_keywords" => Some("/v1/seo/keywords"),
        "seo_serp" => Some("/v1/seo/serp"),
        "seo_domain_overview" => Some("/v1/seo/domain-overview"),
        "scrape" => Some("/v1/scrape"),
        "scrape_stealth" => Some("/v1/scrape/stealth"),
        "tools_whois" => Some("/v1/tools/whois"),
        "tools_qr" => Some("/v1/tools/qr"),
        "tools_pdf" => Some("/v1/tools/pdf"),
        _ => None,
    }
}
