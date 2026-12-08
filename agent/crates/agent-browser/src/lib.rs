//! ORRRCSVS browser automation runtime (`agent-browser`, Section 8):
//! - Multi-tab session manager with isolated / persistent profile modes
//! - DOM snapshot refs, screenshots, console capture
//! - Sensitive-action confirmation (payments, publish, messaging, account deletion)
//! - Cookie / credential scrubbing before anything reaches agent messages or logs
//! - Universal tool contracts for registry integration
//! - `BrowserEngine` trait with an in-memory mock (Playwright worker can plug in later)

#![forbid(unsafe_code)]

mod contract;
mod engine;
mod error;
mod mock;
mod playwright;
mod protocol;
mod scrub;
mod service;

pub use contract::{
    ResourceLimits, RetryPolicy, ToolContract, ToolPermission, browser_tool_contracts,
};
pub use engine::BrowserEngine;
pub use error::{BrowserError, BrowserResult};
pub use mock::MockBrowserEngine;
pub use playwright::PlaywrightBrowserEngine;
pub use protocol::{
    ActionResult, BrowserAction, BrowserSessionConfig, BrowserSessionInfo, ConsoleMessage, DomNode,
    PageSnapshot, ProfileKind, TabInfo, new_id, now_unix_ms, page_looks_sensitive,
};
pub use scrub::{scrub_cookie_header, scrub_text};
pub use service::BrowserService;
