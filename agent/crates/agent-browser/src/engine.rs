//! Browser engine trait — mock in-process or Playwright worker later.

use async_trait::async_trait;

use crate::error::BrowserResult;
use crate::protocol::{
    ActionResult, BrowserAction, BrowserSessionConfig, BrowserSessionInfo, PageSnapshot, TabInfo,
};

#[async_trait]
pub trait BrowserEngine: Send + Sync {
    async fn start_session(&self, config: BrowserSessionConfig) -> BrowserResult<BrowserSessionInfo>;
    async fn stop_session(&self, session_id: &str) -> BrowserResult<()>;
    async fn list_tabs(&self, session_id: &str) -> BrowserResult<Vec<TabInfo>>;
    async fn snapshot(&self, session_id: &str) -> BrowserResult<PageSnapshot>;
    async fn execute(
        &self,
        session_id: &str,
        action: BrowserAction,
    ) -> BrowserResult<ActionResult>;
}
