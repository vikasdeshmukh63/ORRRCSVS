//! Approval gate (A8): the loop asks the host before running a tool that needs consent.

use async_trait::async_trait;
use futures::channel::{mpsc, oneshot};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: String,
    pub tool: String,
    /// What the user is asked to allow, e.g. the shell command.
    pub summary: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Allow this and every later call of the same tool in this run.
    AllowForRun,
    Deny,
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: ApprovalRequest) -> Decision;
}

/// Approves everything. For tests and unattended CLI runs only.
pub struct AutoApprove;

#[async_trait]
impl Approver for AutoApprove {
    async fn approve(&self, _request: ApprovalRequest) -> Decision {
        Decision::Allow
    }
}

/// A request waiting for the user, handed to the host over a channel. Dropping it unanswered denies it.
#[derive(Debug)]
pub struct PendingApproval {
    pub request: ApprovalRequest,
    reply: oneshot::Sender<Decision>,
}

impl PendingApproval {
    pub fn resolve(self, decision: Decision) {
        let _ = self.reply.send(decision);
    }
}

/// An `Approver` that forwards each request to whoever reads the receiver (the IDE's chat panel) and waits for the answer.
pub struct ChannelApprover {
    tx: mpsc::UnboundedSender<PendingApproval>,
}

pub fn approval_channel() -> (ChannelApprover, mpsc::UnboundedReceiver<PendingApproval>) {
    let (tx, rx) = mpsc::unbounded();
    (ChannelApprover { tx }, rx)
}

#[async_trait]
impl Approver for ChannelApprover {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        let (reply, answer) = oneshot::channel();
        if self.tx.unbounded_send(PendingApproval { request, reply }).is_err() {
            return Decision::Deny;
        }
        answer.await.unwrap_or(Decision::Deny)
    }
}

/// Tools that need consent before they run.
pub fn needs_approval(tool_name: &str) -> bool {
    crate::mode::is_external_tool(tool_name)
        || matches!(
            tool_name,
            "run_terminal" | "run_terminal_cmd" | "web_fetch" | "web_search" | "git_write"
        )
        || tool_name.starts_with("terminal_")
        || tool_name.starts_with("browser_")
        || tool_name.starts_with("computer_")
}

/// The text shown in the approval prompt.
pub fn approval_summary(tool_name: &str, arguments: &serde_json::Value) -> String {
    match tool_name {
        "run_terminal" | "run_terminal_cmd" | "terminal_start" => arguments
            .get("command")
            .and_then(|value| value.as_str())
            .unwrap_or("(no command)")
            .to_owned(),
        "git_write" => {
            let joined = match arguments.get("args") {
                Some(serde_json::Value::Array(arr)) => arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" "),
                Some(serde_json::Value::String(s)) => s.clone(),
                _ => arguments.to_string(),
            };
            format!("git {joined}")
        }
        "web_search" => arguments.get("search_term").or_else(|| arguments.get("query")).and_then(|value| value.as_str()).unwrap_or("(no query)").to_owned(),
        "web_fetch" => arguments.get("url").and_then(|value| value.as_str()).unwrap_or("(no address)").to_owned(),
        _ => arguments.to_string(),
    }
}
