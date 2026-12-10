//! The seven specialist roles a supervisor can hand a subtask to. Each role has a fixed mode, so its tool set
//! is limited by the same rules as a single chat: a Research or Reviewer subtask can not write at all.

use agent_core::AgentMode;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRole {
    /// Breaks a goal into subtasks. Read-only.
    Planner,
    /// Reads code and answers questions about it. Read-only.
    Research,
    /// Builds UI components, layout and styling.
    Frontend,
    /// Builds services, APIs, storage and async code.
    Backend,
    /// Writes and runs tests.
    Testing,
    /// Reproduces a failure, finds its cause and applies a targeted fix.
    Debugging,
    /// Audits a change for bugs and risks. Read-only.
    Reviewer,
}

impl AgentRole {
    pub const ALL: [AgentRole; 7] = [
        AgentRole::Planner,
        AgentRole::Research,
        AgentRole::Frontend,
        AgentRole::Backend,
        AgentRole::Testing,
        AgentRole::Debugging,
        AgentRole::Reviewer,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Research => "research",
            Self::Frontend => "frontend",
            Self::Backend => "backend",
            Self::Testing => "testing",
            Self::Debugging => "debugging",
            Self::Reviewer => "reviewer",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.id() == value.trim().to_ascii_lowercase())
    }

    /// The mode the role runs in. Planner plans, Research and Reviewer only read, Debugging uses Debug mode.
    pub fn mode(self) -> AgentMode {
        match self {
            Self::Planner => AgentMode::Plan,
            Self::Research | Self::Reviewer => AgentMode::Ask,
            Self::Frontend | Self::Backend | Self::Testing => AgentMode::Agent,
            Self::Debugging => AgentMode::Debug,
        }
    }

    pub fn system_prompt(self) -> &'static str {
        match self {
            Self::Planner => {
                "You are the Planner. You split a goal into small, ordered subtasks for specialist members and name the files each one may change. You do not change files."
            }
            Self::Research => {
                "You are the Research specialist. You trace symbols, call paths, data flow and module boundaries and report exact file paths and line ranges. You do not change files."
            }
            Self::Frontend => {
                "You are the Frontend specialist. You build UI components, state wiring, keyboard interactions and styling that match the existing theme and conventions."
            }
            Self::Backend => {
                "You are the Backend specialist. You implement typed APIs, storage, async pipelines and error handling, and keep the existing public interfaces working."
            }
            Self::Testing => {
                "You are the Testing specialist. You write focused unit and regression tests for the behaviour described, run them, and report results truthfully."
            }
            Self::Debugging => {
                "You are the Debugging specialist. You reproduce the failure first, find the root cause, apply the smallest fix that addresses it, and verify the fix."
            }
            Self::Reviewer => {
                "You are the Reviewer. You audit the changes made by other members for correctness bugs, security risks and performance regressions, and list concrete findings with file paths."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_round_trips_its_id() {
        for role in AgentRole::ALL {
            assert_eq!(AgentRole::parse(role.id()), Some(role));
        }
        assert_eq!(AgentRole::parse("Coder"), None);
    }
}
