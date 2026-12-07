//! ORRRCSVS agent harness core: provider → tool_calls → execute → repeat.
//!
//! Phase 4 adds @-mentions, checkpoints, and inline-edit mock scripting.
//! Secrets stay out of this crate; providers read them from the environment or OS keychain
//! at the integration boundary.

#![forbid(unsafe_code)]

mod checkpoint;
mod context;
mod error;
mod loop_;
mod mentions;
mod mode;
mod models;
mod policy;
mod provider;
mod session;
mod settings;
mod tools;
mod types;

pub use checkpoint::{CheckpointId, CheckpointMeta, CheckpointStore};
pub use context::{AssembledContext, ContextAssembler, ContextSource, TurnHints};
pub use error::{AgentError, AgentResult};
pub use loop_::{AgentEvent, AgentLoop, LoopConfig, LoopOutcome};
pub use mentions::{format_attachments, load_mentions, parse_at_paths, MentionAttachment};
pub use mode::AgentMode;
pub use models::{list_provider_models, parse_openai_models, ModelList};
pub use policy::{PathPolicy, ProtectedAction};
pub use provider::{AnthropicProvider, ChatRequest, MockProvider, OpenAiCompatibleProvider, Provider, ProviderStream};
pub use session::{Session, SessionId, ThreadStore};
pub use settings::{AgentSettings, ProviderKind};
pub use tools::{
    ApplyPatchArgs, ApplyPatchTool, EchoTool, GraphifyQueryArgs, GraphifyQueryTool, ReadFileArgs, ReadFileTool, RunTerminalArgs, RunTerminalTool, SearchArgs,
    SearchTool, Tool, ToolContext, ToolError, ToolOutcome, ToolRegistry,
};
pub use types::{ContentPart, Message, Role, ToolCall, ToolResultMessage};

#[cfg(test)]
mod mode_tests {
    use super::AgentMode;

    #[test]
    fn ask_mode_is_read_only() {
        assert!(AgentMode::Ask.allows("read_file"));
        assert!(AgentMode::Ask.allows("echo"));
        assert!(AgentMode::Ask.allows("search"));
        assert!(AgentMode::Ask.allows("graphify_query"));
        assert!(!AgentMode::Ask.allows("apply_patch"));
        assert!(!AgentMode::Ask.allows("run_terminal"));
    }

    #[test]
    fn agent_mode_allows_all_mvp_tools() {
        for name in ["echo", "read_file", "search", "apply_patch", "run_terminal", "graphify_query"] {
            assert!(AgentMode::Agent.allows(name), "{name}");
        }
    }

    #[test]
    fn plan_mode_blocks_writes() {
        assert!(AgentMode::Plan.allows("read_file"));
        assert!(AgentMode::Plan.allows("search"));
        assert!(!AgentMode::Plan.allows("apply_patch"));
        assert!(!AgentMode::Plan.allows("run_terminal"));
    }
}
