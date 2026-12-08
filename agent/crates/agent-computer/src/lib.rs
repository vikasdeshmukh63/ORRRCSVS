//! ORRRCSVS Computer Use runtime (`agent-computer`, Section 7):
//! - Typed desktop action / observation protocol shared with `orca-computerd`
//! - Four safety modes (ObserveOnly, AskEveryAction, AllowlistedApps, TrustedAutomation)
//! - Observe → Authorize → Act → Verify loop that never trusts click success alone
//! - Emergency stop handle + full action log
//! - Sidecar JSON-Lines client for the out-of-process native daemon
//!
//! This crate is `#![forbid(unsafe_code)]`. All OS FFI lives in `agent-computerd`.

#![forbid(unsafe_code)]

mod adapter;
mod error;
mod mock;
mod protocol;
mod safety;
mod service;
mod sidecar;

pub use adapter::{AdapterCapabilities, DesktopPlatformAdapter};
pub use error::{ComputerError, ComputerResult};
pub use mock::MockDesktopAdapter;
pub use protocol::{
    ActionLogEntry, ActionVerification, DesktopAction, IpcErrorBody, IpcRequest, IpcResponse,
    MouseButton, Point, Rect, SafetyMode, ScreenObservation, SessionConfig, SessionInfo,
    UiElement, UiSelector, WindowInfo, fingerprint_observation, now_unix_ms,
};
pub use safety::{AuthorizationDecision, authorize_action};
pub use service::{ComputerUseService, EmergencyStopHandle, StepReport};
pub use sidecar::SidecarDesktopAdapter;
