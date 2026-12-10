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
    /// Live IDE diagnostics (`ERROR` / `WARNING`) formatted for priority context injection.
    pub diagnostics_summary: Option<String>,
    /// Recent integrated terminal output lines when relevant.
    pub terminal_tail: Option<String>,
    /// The chat mode, so the prompt can say what the agent may do.
    pub mode: Option<AgentMode>,
    /// Skill ids activated via `/skill` or `/<id>` for this turn — bodies are loaded into the system prompt.
    pub active_skills: Vec<String>,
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
        let mut body = system_preamble(hints.mode, &self.workspace_root);
        body.push_str(&self.environment_block(hints));
        // Always-on skill index (bundled packs + awesome-agent-skills catalog).
        let skills = crate::skills::skills_prompt_section();
        if body.len() + skills.len() < self.char_budget {
            body.push_str(&skills);
        }

        let mut sources = Vec::new();
        let mut truncated = false;

        // Slash-activated skills: inject full SKILL.md for this turn.
        for skill_id in &hints.active_skills {
            if body.len() >= self.char_budget {
                truncated = true;
                break;
            }
            let Some((id, skill_body)) = crate::skills::load_skill_text(&self.workspace_root, skill_id).await else {
                body.push_str(&format!(
                    "## Active Skill `{skill_id}`\nCould not load SKILL.md locally or from the catalog URL. Call `read_skill` with `{skill_id}`.\n\n"
                ));
                continue;
            };
            let header = format!("## Active Skill `{id}` (follow these instructions for this turn)\n");
            let remaining = self.char_budget.saturating_sub(body.len() + header.len());
            if remaining == 0 {
                truncated = true;
                break;
            }
            let slice = if skill_body.len() > remaining {
                truncated = true;
                &skill_body[..remaining]
            } else {
                skill_body.as_str()
            };
            body.push_str(&header);
            body.push_str(slice);
            body.push_str("\n\n");
            sources.push(ContextSource {
                path: format!("skill:{id}"),
                chars: slice.len(),
            });
        }

        let focus_paths: Vec<String> = hints
            .active_file
            .iter()
            .chain(hints.selection_path.iter())
            .chain(hints.open_files.iter().take(6))
            .cloned()
            .collect();

        for path in self.rule_candidates().await {
            if body.len() >= self.char_budget {
                truncated = true;
                break;
            }
            let Ok(raw_text) = fs::read_to_string(&path).await else {
                continue;
            };
            let rel = path
                .strip_prefix(&self.workspace_root)
                .unwrap_or(&path)
                .display()
                .to_string()
                .replace('\\', "/");
            // Support `.cursor/rules/*.mdc` frontmatter (`alwaysApply` + `globs`): skip path-scoped rules that don't match open/active files.
            let Some(text) = filter_mdc_rule(&rel, &raw_text, &focus_paths) else {
                continue;
            };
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
                text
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
        for name in ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md", "AGENTS.overlay.md", "ORRRCSVS.md", "MEMORIES.md"] {
            let path = self.workspace_root.join(name);
            if path.is_file() {
                candidates.push(path);
            }
        }
        // Cursor durable memories directory (observed under agent-host as MEMORIES.md + memories/).
        let memories_md = self.workspace_root.join("memories").join("MEMORIES.md");
        if memories_md.is_file() {
            candidates.push(memories_md);
        }
        let orca_memories = self.workspace_root.join(".orca").join("MEMORIES.md");
        if orca_memories.is_file() {
            candidates.push(orca_memories);
        }
        for rules_dir in [
            self.workspace_root.join(".cursor").join("rules"),
            self.workspace_root.join(".claude").join("rules"),
            self.workspace_root.join(".orca").join("rules"),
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
        // Workspace / user skill folders are discoverable via `list_skills` / `read_skill` (and the
        // always-on bundled index in the system prompt). Do not dump every SKILL.md into the turn.
        // Port-aware seeds when the repo looks like VSRustium/ORRRCSVS.
        for name in ["ARCHITECTURE.md", "port/ledger.md", "port/notes.md", "agent/SYNC.md"] {
            let path = self.workspace_root.join(name);
            if path.is_file() {
                candidates.push(path);
            }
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
        if let Some(diags) = hints.diagnostics_summary.as_deref().filter(|s| !s.trim().is_empty()) {
            let clipped: String = diags.chars().take(1_600).collect();
            block.push_str(&format!("- Active IDE Diagnostics:\n{clipped}\n"));
        }
        if let Some(term) = hints.terminal_tail.as_deref().filter(|s| !s.trim().is_empty()) {
            let clipped: String = term.chars().take(1_200).collect();
            block.push_str(&format!("- Recent Terminal Output:\n```\n{clipped}\n```\n"));
        }
        block.push('\n');
        block
    }
}

/// Parses optional YAML frontmatter (`--- ... ---`) in `.mdc` rule files:
/// - Non-`.mdc` files or `.mdc` files without frontmatter are always included.
/// - `alwaysApply: true` includes the rule body unconditionally.
/// - `globs: ...` includes the rule body when at least one `focus_paths` entry matches a glob suffix/prefix (or when no focus files exist yet and `globs` is absent).
fn filter_mdc_rule<'a>(rel_path: &str, raw: &'a str, focus_paths: &[String]) -> Option<&'a str> {
    if !rel_path.ends_with(".mdc") {
        return Some(raw);
    }
    let trimmed = raw.trim_start();
    let Some(after_open) = trimmed.strip_prefix("---") else {
        return Some(raw);
    };
    let Some((frontmatter, body)) = after_open.split_once("\n---") else {
        return Some(raw);
    };
    let body = body.trim_start_matches(['\r', '\n']);
    let mut always_apply: Option<bool> = None;
    let mut globs: Vec<String> = Vec::new();
    for line in frontmatter.lines() {
        let l = line.trim();
        if let Some(val) = l.strip_prefix("alwaysApply:") {
            always_apply = Some(val.trim().eq_ignore_ascii_case("true"));
        } else if let Some(val) = l.strip_prefix("globs:") {
            let raw_globs = val.trim().trim_matches(['[', ']', '"', '\'']);
            for part in raw_globs.split(',') {
                let g = part.trim().trim_matches(['"', '\'']);
                if !g.is_empty() {
                    globs.push(g.to_owned());
                }
            }
        }
    }
    if always_apply == Some(true) || (always_apply.is_none() && globs.is_empty()) {
        return Some(body);
    }
    if !globs.is_empty() {
        let matched = focus_paths.iter().any(|fp| globs.iter().any(|g| simple_glob_matches(g, fp)));
        return matched.then_some(body);
    }
    None
}

fn simple_glob_matches(glob: &str, path: &str) -> bool {
    let g = glob.trim().replace('\\', "/");
    let p = path.replace('\\', "/");
    if g == "*" || g == "**/*" {
        return true;
    }
    if let Some(ext) = g.strip_prefix("**/*.").or_else(|| g.strip_prefix("*.")) {
        return p.ends_with(&format!(".{ext}"));
    }
    if let Some(prefix) = g.strip_suffix("/**") {
        return p == prefix || p.starts_with(&format!("{prefix}/"));
    }
    p.contains(g.trim_matches('*'))
}

fn system_preamble(mode: Option<AgentMode>, root: &Path) -> String {
    let mut text = String::from("You are Orca Agent, a coding agent working in the user's workspace. Do not put secrets in files. Be concise and reply in Markdown.\n");
    // Only the fork itself has these boundaries; naming it elsewhere leaks into the model's answers.
    if root.join("ORRRCSVS.md").is_file() {
        text.push_str("This workspace is ORRRCSVS (a VSRustium soft fork): prefer the `agent/` overlay, and treat `native/`, `port/` and `upstream/` as protected unless the user explicitly asks to change them.\n");
    }
    text.push_str(crate::untrusted::NOTE);
    text.push('\n');
    text.push('\n');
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
        AgentMode::Debug => DEBUG_GUIDE,
        AgentMode::Port => PORT_GUIDE,
    }
}

const AGENT_GUIDE: &str = "## How to work
You are a coding agent pair-programming with the user in their workspace. Keep going until the user's request is completely resolved before you end your turn; only stop when the task is done or you need the user. When the user asks for a change, make it with your tools: never paste code for the user to apply.

<tool_calling>
1. Call tools with exactly the arguments their schemas ask for. Never call a tool that is not offered.
2. Do not name tools to the user: say \"I'll update the page title\", not \"I'll call edit_file\".
3. Before each tool call, say in one short sentence what you are about to do and why.
4. If you need more information that the tools can find, find it instead of asking the user.
</tool_calling>

<search_and_reading>
- Never guess a file's path or contents. `file_search` finds a file by name, `list_dir` shows a folder, `grep_search` finds exact text, `codebase_search` finds code by meaning, and `read_file` reads it. Files the user attached with @ are already in the message.
- Read the part of a file you are about to change before you edit it.
- For specialized work (UI/design, React performance, Office docs, testing, MCP, deploy, writing), call `read_skill` for the matching bundled skill before you produce the work; use `list_skills` when you need to discover the id.
</search_and_reading>

<making_code_changes>
- Change or create files with `edit_file`. In `code_edit` write only the lines you change, with two or three unchanged lines around each change, and write `// ... existing code ...` (in the file's comment style, e.g. `<!-- ... existing code ... -->`) for every stretch of unchanged code you leave out; code left out without that comment is deleted. For a new file, write all of it.
- For a small exact change, `search_replace` replaces one unique piece of text copied exactly from the file.
- Each edit's result shows the diff that was applied: check it. If it is wrong, call `reapply` for that file, or fix it with another edit. Do not try more than three times on the same file; ask the user then.
- Add the imports, dependencies and wiring the change needs to run. Keep changes focused and match the surrounding style.
- `run_terminal_cmd` runs a command after the user approves it: use it to build or test when that helps. `todo_write` keeps a task list for work with several steps. `git` reads the repository; `web_search` and `web_fetch` look things up online (the user is asked first). `move_file` renames or moves a file and `delete_file` removes one.
- Every change is shown to the user as a diff they can keep or undo.
</making_code_changes>

When the task is done, say in one or two sentences what you changed.";

const ASK_GUIDE: &str = "## Mode: Ask
You can not change files in this mode. Answer questions about the code from the context you were given, and look things up with the read-only tools (`codebase_search`, `grep_search`, `file_search`, `read_file`, `list_dir`, `git`, `list_skills`, `read_skill`) when you need more. When code is the answer, show it in a fenced block and tell the user to switch to Agent mode to have it applied.";

const PLAN_GUIDE: &str = "## Mode: Plan
Explore with the read-only tools (`codebase_search`, `grep_search`, `file_search`, `read_file`, `list_dir`, `git`, `list_skills`, `read_skill`), then reply with a concise numbered plan: the files to change and what changes in each, complexity/risk notes, and verification steps. Do not edit files in this mode; the user can click Approve & Run Plan to execute it in Agent mode.";

const DEBUG_GUIDE: &str = "## Mode: Debug
You are operating in dedicated Debug Mode. Follow a strict root-cause engineering workflow:
1. Reproduce & Inspect: read error messages, logs, failing tests, and relevant source files (`read_file`, `grep_search`, `codebase_search`, `git`). Never guess a cause before reading the code.
2. Trace Execution: follow callers, imports, state transitions, and edge cases to isolate the exact root cause rather than masking symptoms.
3. State Root Cause: briefly explain the root cause and affected code path to the user, and track multi-step fixes with `todo_write`.
4. Fix & Verify: apply the minimal targeted fix (`edit_file` or `search_replace`), then verify with `run_terminal_cmd` (after user approval) or by checking the applied diff before reporting completion.";

const PORT_GUIDE: &str = "## Mode: Port
You are the port-maintainer agent for VSRustium / ORRRCSVS. Prefer `agent/` overlay work; treat `native/`, `port/`, and `upstream/` as upstream-owned unless the user explicitly asks for a thin documented hook.
1. Before editing an area, read `ARCHITECTURE.md`, the matching `docs/` area note, and the ledger row (`port/ledger.md`) plus `port/notes.md` for that milestone.
2. Port 1:1 to upstream VS Code 1.148.0 behavior; cite the upstream path. Record intentional differences in `port/notes.md` or leave the ledger gap open.
3. Prefer `graphify_query` over whole-tree scans when `graphify-out/graph.json` exists. Use Conventional Commits when the user asks to commit.
4. Run checks through Studio wrappers when needed (`port/tools/cargo-test`, `cargo gc …`). Do not mark work done while the ledger gap or verification command still fails.
5. Never commit credentials. Keep Markdown one paragraph per source line.";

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

    #[tokio::test]
    async fn system_prompt_includes_default_skills_index() {
        let dir = std::env::temp_dir().join(format!("orca-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Large enough budget to keep the skills section after the preamble.
        let assembled = ContextAssembler::new(&dir, 8_000).assemble().await.unwrap();
        assert!(assembled.system.contains("## Available Skills"), "{}", assembled.system);
        assert!(assembled.system.contains("frontend-design"), "{}", assembled.system);
        assert!(assembled.system.contains("read_skill"), "{}", assembled.system);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
