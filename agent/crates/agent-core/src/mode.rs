use serde::{Deserialize, Serialize};

/// Ask = read-only tools; Agent = edits and terminal (with policy); Plan = propose then wait.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    Ask,
    #[default]
    Agent,
    Plan,
}

impl AgentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Agent => "agent",
            Self::Plan => "plan",
        }
    }

    /// Whether the tool may run in this mode without an extra confirmation gate.
    pub fn allows(self, tool_name: &str) -> bool {
        match self {
            Self::Ask => matches!(tool_name, "read_file" | "echo" | "search" | "graphify_query"),
            Self::Agent => true,
            // Plan may call read/search tools; apply_patch / run_terminal wait for confirm (enforced by the host).
            Self::Plan => !matches!(tool_name, "apply_patch" | "run_terminal"),
        }
    }
}
