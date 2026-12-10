//! Platform adapter contract implemented by mock backends and by `orca-computerd`.

use async_trait::async_trait;

use crate::error::ComputerResult;
use crate::protocol::{
    ActionVerification, DesktopAction, ScreenObservation, SessionConfig, SessionInfo, WindowInfo,
};

/// Capability matrix reported by a desktop backend.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdapterCapabilities {
    pub platform: String,
    pub screenshots: bool,
    pub accessibility_tree: bool,
    pub ocr: bool,
    pub mouse: bool,
    pub keyboard: bool,
    pub window_management: bool,
}

/// Low-level desktop operator. Prefer accessibility selectors; verify after every mutating action.
#[async_trait]
pub trait DesktopPlatformAdapter: Send + Sync {
    fn capabilities(&self) -> AdapterCapabilities;

    async fn start_session(&self, config: SessionConfig) -> ComputerResult<SessionInfo>;

    async fn stop_session(&self, session_id: &str) -> ComputerResult<()>;

    async fn emergency_stop(&self) -> ComputerResult<()>;

    async fn is_emergency_stopped(&self) -> bool;

    async fn observe(&self, session_id: &str) -> ComputerResult<ScreenObservation>;

    async fn list_applications(&self, session_id: &str) -> ComputerResult<Vec<WindowInfo>>;

    async fn execute_action(
        &self,
        session_id: &str,
        action: DesktopAction,
    ) -> ComputerResult<ActionVerification>;

    async fn indicator_visible(&self, session_id: &str) -> ComputerResult<bool>;
}
