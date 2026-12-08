//! ORRRCSVS Agent OS registry & runtime (`agent-registry`, Sections 4 & 5):
//! - 10-state agent lifecycle with create/clone/start/stop/pause/resume/import/export
//! - Heartbeat monitor and stale-agent reclaim
//! - Typed Agent-to-Agent communication (`send_message`, `delegate_task`, `request_approval`)
//! - Inbox workers that consume persistent queues with at-least-once delivery

#![forbid(unsafe_code)]

mod definition;
mod error;
mod registry;
mod runtime;

pub use definition::{
    AgentConfigRecord, AgentDefinition, AgentExportDocument, AgentRecord, RegistryPolicy,
};
pub use error::{RegistryError, RegistryResult};
pub use registry::AgentRegistry;
pub use runtime::{
    AgentCommunicator, AgentInboxWorker, HandleOutcome, InboxHandler, ScriptedInboxHandler,
};
