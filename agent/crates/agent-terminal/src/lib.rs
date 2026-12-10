//! ORRRCSVS managed terminal runtime (`agent-terminal`, Section 11):
//! - Process pool with concurrency limits
//! - Streaming stdout/stderr ring buffers
//! - Allow / Ask / Deny command classification
//! - Workspace-bounded cwd
//! - Process-tree kill (Windows `taskkill /T`, Unix process-group TERM)
//! - Universal tool contracts for registry integration

#![forbid(unsafe_code)]

mod buffer;
mod classify;
mod contract;
mod error;
mod pool;

pub use buffer::StreamRingBuffer;
pub use classify::{Classification, CommandClass, classify_command};
pub use contract::{ToolContract, terminal_tool_contracts};
pub use error::{TerminalError, TerminalResult};
pub use pool::{SessionStatus, TerminalOutput, TerminalPool, TerminalSessionInfo};
