//! Context assembly (A4): Claude-style project memory + environment snapshot for the system prompt.
//!
//! Mirrors Claude Code's startup context shape (CLAUDE.md / AGENTS.md / rules + env/git/open files),
//! kept lean so local models stay within budget. Path-scoped rules and compaction come later.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use tokio::fs;

use crate::error::AgentResult;
use crate::mode::AgentMode;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AssembledContext {
    pub system: String,
    pub sources: Vec<ContextSource>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContextSource {
    pub path: String,
    pub chars: usize,
}

/// Per-turn hints from the IDE (Claude Code loads open files / selection into context similarly).
#[derive(Clone, Debug, Default)]
pub struct TurnHints {
    pub open_files: Vec<String>,
    pub active_file: Option<String>,
    pub selection_path: Option<String>,
    pub selection_text: Option<String>,
    /// The chat mode, so the prompt can say what the agent may do.
    pub mode: Option<AgentMode>,
}

#[derive(Clone, Debug)]
pub struct ContextAssembler {
    pub workspace_root: PathBuf,
    /// Approximate character budget (~4 chars/token heuristic).
    pub char_budget: usize,
}

impl ContextAssembler {
    pub fn new(workspace_root: impl Into<PathBuf>, token_budget: usize) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            char_budget: token_budget.saturating_mul(4),
        }
    }

    /// Load CLAUDE.md / AGENTS*.md / ORRRCSVS.md and `.cursor` / `.claude` rules until the budget is hit.
    pub async fn assemble(&self) -> AgentResult<AssembledContext> {
        self.assemble_with_hints(&TurnHints::default()).await
    }

    pub async fn assemble_with_hints(&self, hints: &TurnHints) -> AgentResult<AssembledContext> {
        let mut body = system_preamble(hints.mode);
        body.push_str(&self.environment_block(hints));

        let mut sources = Vec::new();
        let mut truncated = false;

        for path in self.rule_candidates().await {
            if body.len() >= self.char_budget {
                truncated = true;
                break;
            }
            let Ok(text) = fs::read_to_string(&path).await else {
                continue;
            };
            let rel = path
                .strip_prefix(&self.workspace_root)
                .unwrap_or(&path)
                .display()
                .to_string()
                .replace('\\', "/");
            let header = format!("## Project instructions: {rel}\n");
            let remaining = self.char_budget.saturating_sub(body.len() + header.len());
            if remaining == 0 {
                truncated = true;
                break;
            }
            let slice = if text.len() > remaining {
                truncated = true;
                &text[..remaining]
            } else {
                &text
            };
            body.push_str(&header);
            body.push_str(slice);
            body.push_str("\n\n");
            sources.push(ContextSource { path: rel, chars: slice.len() });
        }

        Ok(AssembledContext { system: body, sources, truncated })
    }

    /// Rules plus `@path` mention attachments from the user turn (B3).
    pub async fn assemble_for_turn(&self, user_text: &str) -> AgentResult<(AssembledContext, String)> {
        self.assemble_for_turn_with_hints(user_text, &TurnHints::default()).await
    }

    pub async fn assemble_for_turn_with_hints(&self, user_text: &str, hints: &TurnHints) -> AgentResult<(AssembledContext, String)> {
        let mut assembled = self.assemble_with_hints(hints).await?;
        let attachments = crate::mentions::load_mentions(&self.workspace_root, user_text, 8_000, self.char_budget.saturating_div(2)).await?;
        let appendix = crate::mentions::format_attachments(&attachments);
        for attachment in &attachments {
            assembled.sources.push(ContextSource {
                path: format!("@{}", attachment.path),
                chars: attachment.contents.len(),
            });
        }
        Ok((assembled, appendix))
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    async fn rule_candidates(&self) -> Vec<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        // Claude Code: CLAUDE.md (+ local). Cursor/ORR: AGENTS*.md. Both are concatenated like Claude's memory files.
        for name in ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md", "AGENTS.overlay.md", "ORRRCSVS.md"] {
            let path = self.workspace_root.join(name);
            if path.is_file() {
                candidates.push(path);
            }
        }
        for rules_dir in [
            self.workspace_root.join(".cursor").join("rules"),
            self.workspace_root.join(".claude").join("rules"),
        ] {
            if !rules_dir.is_dir() {
                continue;
            }
            let mut entries = match fs::read_dir(&rules_dir).await {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            let mut rule_files = Vec::new();
            while let Some(entry) = entries.next_entry().await.ok().flatten() {
                let path = entry.path();
                let ext = path.extension().and_then(|ext| ext.to_str());
                if matches!(ext, Some("mdc" | "md")) {
                    rule_files.push(path);
                }
            }
            rule_files.sort();
            candidates.extend(rule_files);
        }
        candidates
    }

    fn environment_block(&self, hints: &TurnHints) -> String {
        let mut block = String::from("## Environment\n");
        block.push_str(&format!("- Workspace: {}\n", self.workspace_root.display()));
        block.push_str(&format!("- OS: {} ({})\n", std::env::consts::OS, std::env::consts::ARCH));
        block.push_str(&format!("- Date: {}\n", chrono_date()));
        if let Some(git) = git_snapshot(&self.workspace_root) {
            block.push_str(&format!("- Git: {git}\n"));
        }
        if let Some(active) = &hints.active_file {
            block.push_str(&format!("- Active file: {active}\n"));
        }
        if !hints.open_files.is_empty() {
            let listed: Vec<_> = hints.open_files.iter().take(12).map(|path| path.as_str()).collect();
            block.push_str(&format!("- Open editors: {}\n", listed.join(", ")));
            if hints.open_files.len() > 12 {
                block.push_str(&format!("  (…{} more)\n", hints.open_files.len() - 12));
            }
        }
        if let (Some(path), Some(text)) = (&hints.selection_path, &hints.selection_text) {
            if !text.is_empty() {
                let clipped: String = text.chars().take(2_000).collect();
                block.push_str(&format!("- Current selection in `{path}`:\n```\n{clipped}\n```\n"));
            }
        }
        block.push('\n');
        block
    }
}

fn system_preamble(mode: Option<AgentMode>) -> String {
    let mut text = String::from(
        "You are Orca Agent in ORRRCSVS (a VSRustium soft fork). Prefer the `agent/` overlay. Do not put secrets in files. Treat `native/`, `port/`, and `upstream/` as protected unless the user explicitly asks to change them. Be concise and reply in Markdown.

",
    );
    text.push_str(mode_guide(mode.unwrap_or(AgentMode::Agent)));
    text.push_str("

");
    text
}

/// The how-to-work section of the system prompt for `mode`. It tells the model to call tools, so a run that
/// switches to the text protocol takes it out (the loop removes exactly this text).
pub fn mode_guide(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Agent => AGENT_GUIDE,
        AgentMode::Ask => ASK_GUIDE,
        AgentMode::Plan => PLAN_GUIDE,
    }
}

const AGENT_GUIDE: &str = "## How to work
You are an agent with tools: when the user asks for a change, make it, do not just describe it.
- Look before you edit: `list_dir`, `find_files`, `search` and `read_file` first. Never guess what a file contains or where it is.
- Change existing files with `edit_file` (a small `old_string` that is unique in the file, copied exactly). Use `write_file` only for new files or a full rewrite, `move_file` to rename or move a file, and `delete_file` to remove one.
- `git` reads the repository (status, diff, log); `web_fetch` reads a web page when the task needs documentation (the user is asked first).
- Do not paste code into the chat for the user to apply. Apply it with the tools, then say in a sentence or two what you changed and why.
- Keep changes focused: no reformatting or renaming beyond the task. Match the surrounding style.
- Every edit is shown to the user as a diff they can keep or undo. `run_terminal` asks the user first, so use it for checks (build, tests) when it helps, not for editing files.
- Keep going until the task is done, then stop with a short summary.";

const ASK_GUIDE: &str = "## Mode: Ask
You can not change files in this mode. Answer questions about the code from the context you were given, and look things up with the read-only tools (`read_file`, `find_files`, `search`, `list_dir`, `git`) when you need more. When code is the answer, show it in a fenced block and tell the user to switch to Agent mode to have it applied.";

const PLAN_GUIDE: &str = "## Mode: Plan
Explore with the read-only tools (`list_dir`, `find_files`, `search`, `read_file`, `git`), then reply with a concise numbered plan: the files to change and what changes in each, and any risk or question. Do not edit files in this mode; the user switches to Agent mode to apply the plan.";

fn chrono_date() -> String {
    // Avoid a chrono dependency: local YYYY-MM-DD via the process.
    #[cfg(windows)]
    {
        Command::new("powershell")
            .args(["-NoProfile", "-Command", "Get-Date -Format yyyy-MM-dd"])
            .output()
            .ok()
            .and_then(|output| output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
            .unwrap_or_else(|| "unknown".into())
    }
    #[cfg(not(windows))]
    {
        Command::new("date")
            .arg("+%Y-%m-%d")
            .output()
            .ok()
            .and_then(|output| output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
            .unwrap_or_else(|| "unknown".into())
    }
}

fn git_snapshot(root: &Path) -> Option<String> {
    let branch = Command::new("git")
        .args(["-C", &root.display().to_string(), "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())?;
    if branch.is_empty() {
        return None;
    }
    let status = Command::new("git")
        .args(["-C", &root.display().to_string(), "status", "-sb", "--untracked-files=no"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            let text = String::from_utf8_lossy(&output.stdout);
            let first = text.lines().next().unwrap_or("").trim();
            first.to_owned()
        })
        .unwrap_or_default();
    if status.is_empty() {
        Some(branch)
    } else {
        Some(format!("{branch} · {status}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loads_claude_md_into_system() {
        let dir = std::env::temp_dir().join(format!("orca-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "Prefer small diffs.").unwrap();
        let assembled = ContextAssembler::new(&dir, 2_000).assemble().await.unwrap();
        assert!(assembled.system.contains("Prefer small diffs."), "{}", assembled.system);
        assert!(assembled.system.contains("Environment"), "{}", assembled.system);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
