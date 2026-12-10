//! ORRRCSVS agent harness core: provider → tool_calls → execute → repeat.
//!
//! Phase 4 adds @-mentions, checkpoints, and inline-edit mock scripting.
//! Secrets stay out of this crate; providers read them from the environment or OS keychain
//! at the integration boundary.

#![forbid(unsafe_code)]

mod apply;
mod approval;
mod changes;
mod checkpoint;
mod context;
mod context_usage;
mod diff;
mod error;
mod hooks;
mod host;
mod indexer;
mod loop_;
mod mentions;
mod mode;
mod mode_suggest;
mod models;
mod permissions;
mod policy;
mod provider;
mod replay;
mod runtime;
mod session;
mod settings;
mod skills;
mod sse;
mod text_edit;
mod tool_calls;
mod tools;
mod types;
mod untrusted;

pub use apply::{ApplyModel, ProviderApply, has_markers, is_marker_line, merge_code_edit};
pub use approval::{ApprovalRequest, Approver, AutoApprove, ChannelApprover, Decision, PendingApproval, approval_channel, needs_approval};
pub use changes::{ChangeKind, ChangeSummary, ChangeTracker};
pub use checkpoint::{CheckpointId, CheckpointMeta, CheckpointStore};
pub use context::{AssembledContext, ContextAssembler, ContextSource, TurnHints, mode_guide};
pub use context_usage::{ContextUsage, UsageCategory, default_context_window, estimate_tokens, measure as measure_context};
pub use diff::{DiffHunk, DiffStats, diff_hunks, diff_stats, select_hunk_text, unified_diff};
pub use error::{AgentError, AgentResult};
pub use hooks::{
    HookConfig, HookDecision, HookDefinition, HookEvent, HookPermission, HookRunner, shell_command_from_args,
};
pub use host::{DiagnosticSeverity, HostDiagnostic, IdeHostBridge, SnapshotHostBridge};
pub use indexer::{IgnoreMatcher, IndexedChunk, IndexedFile, WorkspaceIndex, chunk_source_file};
pub use loop_::{AgentEvent, AgentLoop, LoopConfig, LoopOutcome};
pub use mentions::{format_attachments, load_mentions, parse_at_paths, MentionAttachment};
pub use mode::{AgentMode, EXTERNAL_TOOL_PREFIX, READ_TOOLS, WRITE_TOOLS, is_external_tool};
pub use mode_suggest::{ModeSuggestion, suggest_mode};
pub use models::{
    list_provider_models, normalize_chat_model_id, ollama_native_root, parse_ollama_context_length, parse_openai_models,
    probe_model_context_window, refine_provider_models, ModelList,
};
pub use permissions::{
    ApprovalMode, AutoRunInstructions, PermissionPolicy, Verdict, escapes_workspace, evaluate as evaluate_permission,
    host_of, mcp_allowlisted, package_install,
};
pub use policy::{PathPolicy, ProtectedAction};
pub use replay::{canonical_trace, read_trace};
pub use untrusted::{NOTE as UNTRUSTED_NOTE, TAG as UNTRUSTED_TAG, fence as fence_untrusted, is_untrusted_source};
pub use provider::{AnthropicProvider, ChatRequest, FallbackProvider, MockProvider, OpenAiCompatibleProvider, Provider, ProviderStream};
pub use runtime::{
    AgentRunState, ExecutionId, PauseController, TraceRecord, TraceStore, UsageMetrics, VerificationReport,
    estimate_cost_usd, verify_workspace_changes,
};
pub use session::{
    AgentPreset, Session, SessionId, SessionStatus, SessionSummary, ThreadStore, TimelineEntry, TimelineKind,
    builtin_presets, load_presets, now_unix_ms,
};
pub use settings::{
    default_max_steps, max_steps_ceiling, normalize_openai_compatible_base_url, scale_max_steps_for_workspace, AgentSettings,
    ProviderKind, SourceControlSettings,
};
pub use skills::{
    SkillEntry, SkillLibraries, discover_local_skills, find_local_skill_path, github_raw_url, host_skill_roots,
    load_skill_text, parse_skill_frontmatter, skill_roots, skills_prompt_section,
};
pub use sse::{AnthropicStreamAssembler, OpenAiStreamAssembler, SseDecoder, SseFrame};
pub use text_edit::{CodeEdit, TextAction, TextEdit, TextToolCall, parse_text_actions, parse_text_edits, protocol_prompt, strip_actions};
pub use tool_calls::{announces_action, attempted_tool_call, calls_from_value, recover_tool_calls};
pub use tools::{
    AliasTool, AnalyzeImportsTool, ApplyPatchArgs, ApplyPatchTool, CodebaseSearchArgs, CodebaseSearchTool, DeleteFileArgs, DeleteFileTool, LastEdit, ReapplyArgs, ReapplyTool,
    SearchReplaceArgs, SearchReplaceTool, TodoItem, TodoWriteTool, WebSearchArgs, WebSearchTool, todo_markdown, EchoTool, EditFileArgs, EditFileTool, FindFilesArgs, FindFilesTool, FindReferencesTool, FindSymbolTool, GitTool, GitWriteTool, GraphifyQueryArgs,
    GraphifyQueryTool, ListDirArgs, ListDirTool, ListSkillsArgs, ListSkillsTool, MoveFileArgs, MoveFileTool, ReadDiagnosticsTool, ReadFileArgs, ReadFileTool, ReadSkillArgs, ReadSkillTool, RunTerminalArgs, RunTerminalTool, SearchArgs, SearchTool, SuggestModeTool, Tool,
    ToolContext, ToolError, ToolOutcome, ToolRegistry, WebFetchArgs, WebFetchTool, WriteFileTool,
};
pub use types::{ContentPart, Message, Role, ToolCall, ToolResultMessage};

#[cfg(test)]
mod mode_tests {
    use super::AgentMode;

    #[test]
    fn ask_mode_is_read_only() {
        assert!(AgentMode::Ask.allows("list_dir"));
        assert!(!AgentMode::Ask.allows("edit_file"));
        assert!(!AgentMode::Ask.allows("write_file"));
        assert!(!AgentMode::Ask.allows("delete_file"));
        assert!(AgentMode::Ask.allows("read_file"));
        assert!(AgentMode::Ask.allows("echo"));
        assert!(AgentMode::Ask.allows("search"));
        assert!(AgentMode::Ask.allows("graphify_query"));
        assert!(!AgentMode::Ask.allows("apply_patch"));
        assert!(!AgentMode::Ask.allows("run_terminal"));
    }

    #[test]
    fn agent_mode_allows_all_mvp_tools() {
        for name in crate::ToolRegistry::mvp().definitions().iter().filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned)) {
            assert!(AgentMode::Agent.allows(&name), "{name}");
        }
    }

    #[test]
    fn plan_mode_blocks_writes() {
        assert!(AgentMode::Plan.allows("read_file"));
        assert!(AgentMode::Plan.allows("search"));
        assert!(AgentMode::Plan.allows("list_dir"));
        for name in ["apply_patch", "edit_file", "search_replace", "reapply", "write_file", "delete_file", "run_terminal", "run_terminal_cmd"] {
            assert!(!AgentMode::Plan.allows(name), "{name}");
        }
    }

    #[test]
    fn debug_mode_allows_inspection_and_targeted_fixes() {
        assert!(AgentMode::Debug.is_write_capable());
        assert!(AgentMode::Debug.allows("read_file"));
        assert!(AgentMode::Debug.allows("edit_file"));
        assert!(AgentMode::Debug.allows("run_terminal_cmd"));
        assert!(crate::mode_guide(AgentMode::Debug).contains("Debug Mode"));
    }
}
