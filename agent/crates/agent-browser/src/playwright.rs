//! Playwright worker adapter placeholder.
//!
//! A future `orca-browserd` (Bun + Playwright) will speak the same `BrowserEngine`
//! surface over stdio. Until that worker is packaged, callers use `MockBrowserEngine`
//! for deterministic tests or implement `BrowserEngine` against a local driver.

use async_trait::async_trait;

use crate::engine::BrowserEngine;
use crate::error::{BrowserError, BrowserResult};
use crate::protocol::{
    ActionResult, BrowserAction, BrowserSessionConfig, BrowserSessionInfo, PageSnapshot, TabInfo,
};

/// Stub that fails closed until a Playwright worker binary is configured.
pub struct PlaywrightBrowserEngine {
    worker_bin: Option<std::path::PathBuf>,
}

impl PlaywrightBrowserEngine {
    pub fn unconfigured() -> Self {
        Self { worker_bin: None }
    }

    pub fn with_worker(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            worker_bin: Some(path.into()),
        }
    }
}

#[async_trait]
impl BrowserEngine for PlaywrightBrowserEngine {
    async fn start_session(
        &self,
        _config: BrowserSessionConfig,
    ) -> BrowserResult<BrowserSessionInfo> {
        match &self.worker_bin {
            None => Err(BrowserError::Invalid(
                "Playwright worker not configured; use MockBrowserEngine or set orca-browserd path"
                    .into(),
            )),
            Some(path) => Err(BrowserError::Invalid(format!(
                "Playwright worker at `{}` is reserved for the Bun sidecar (not launched in this build)",
                path.display()
            ))),
        }
    }

    async fn stop_session(&self, _session_id: &str) -> BrowserResult<()> {
        Err(BrowserError::Invalid("Playwright worker not configured".into()))
    }

    async fn list_tabs(&self, _session_id: &str) -> BrowserResult<Vec<TabInfo>> {
        Err(BrowserError::Invalid("Playwright worker not configured".into()))
    }

    async fn snapshot(&self, _session_id: &str) -> BrowserResult<PageSnapshot> {
        Err(BrowserError::Invalid("Playwright worker not configured".into()))
    }

    async fn execute(
        &self,
        _session_id: &str,
        _action: BrowserAction,
    ) -> BrowserResult<ActionResult> {
        Err(BrowserError::Invalid("Playwright worker not configured".into()))
    }
}
