use serde::{Deserialize, Serialize};

/// Ask = read-only tools; Agent = edits and terminal (with policy); Plan = propose then wait;
/// Debug = root-cause investigation, targeted fix, and verification (with policy);
/// Port = VSRustium/ORRRCSVS port-maintainer mode (ledger / ARCHITECTURE / 1:1 rules).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    Ask,
    #[default]
    Agent,
    Plan,
    Debug,
    Port,
}

impl AgentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Agent => "agent",
            Self::Plan => "plan",
            Self::Debug => "debug",
            Self::Port => "port",
        }
    }

    pub fn is_write_capable(self) -> bool {
        matches!(self, Self::Agent | Self::Debug | Self::Port)
    }

    /// Whether the tool may run in this mode without an extra confirmation gate.
    pub fn allows(self, tool_name: &str) -> bool {
        match self {
            Self::Ask => READ_TOOLS.contains(&tool_name),
            Self::Agent | Self::Debug | Self::Port => true,
            // Plan may read and search; anything that writes, runs commands or reaches an external server waits for the user to leave Plan.
            Self::Plan => !WRITE_TOOLS.contains(&tool_name) && !is_external_tool(tool_name),
        }
    }
}

/// Tools served by an external MCP server: their side effects are unknown, so they are never read-only.
pub fn is_external_tool(tool_name: &str) -> bool {
    tool_name.starts_with(EXTERNAL_TOOL_PREFIX)
}

/// Name prefix of every tool an MCP server registers (`mcp__<server>__<tool>`).
pub const EXTERNAL_TOOL_PREFIX: &str = "mcp__";

/// Tools that only read.
pub const READ_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "codebase_search",
    "grep_search",
    "file_search",
    "find_files",
    "search",
    "read_diagnostics",
    "find_symbol",
    "find_references",
    "analyze_imports",
    "git",
    "web_search",
    "web_fetch",
    "graphify_query",
    "todo_write",
    "memory_search",
    "echo",
    "suggest_mode",
    "list_skills",
    "read_skill",
];

/// Tools that change files or run commands.
pub const WRITE_TOOLS: &[&str] = &[
    "edit_file",
    "search_replace",
    "reapply",
    "write_file",
    "apply_patch",
    "move_file",
    "delete_file",
    "run_terminal_cmd",
    "run_terminal",
    "git_write",
    "memory_save",
];
