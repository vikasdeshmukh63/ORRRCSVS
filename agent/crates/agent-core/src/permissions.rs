//! The permission matrix (Phase 6): one decision per tool call, made before the tool runs.
//!
//! Cursor-compatible fields (`approvalMode`, `mcpAllowlist`, `terminalAllowlist`, `autoRun`) mirror
//! `cursor-always-local/schemas/permissions.schema.json` so `/import-cursor` can reuse project
//! `permissions.json` without a separate schema.
//!
//! - `Deny`: refused without asking. A path outside the workspace is the case.
//! - `Ask`: always prompts, even after the user chose "allow for this run". Deleting a file, committing or switching
//!   branches in git, and installing packages are asked every time (unless `approvalMode` is `unrestricted`).
//! - `Trusted`: runs without a prompt. A web fetch to a domain the user listed in `web_domains` is the case.
//! - `Allow`: the tool's own rules apply (`needs_approval` still asks for terminal, web and git writes).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Argument names that hold a workspace path. A value under any of them is checked against the workspace root.
const PATH_KEYS: &[&str] = &["target_file", "file_path", "path", "file", "source_path", "destination_path", "from", "to"];

/// Cursor `approvalMode`: how tool calls that need consent are treated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    /// Ask when the matrix says Ask / when `needs_approval` fires (Cursor: Ask Every Time).
    Manual,
    /// Auto-run tools that match allowlists; ask otherwise (Cursor default for Auto-Run).
    #[default]
    Allowlist,
    /// Never prompt for tool consent (still deny workspace escapes).
    Unrestricted,
}

/// Cursor `autoRun` / `autoReview` instruction lists for Auto-review style gating.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRunInstructions {
    #[serde(default, alias = "allow_instructions")]
    pub allow_instructions: Vec<String>,
    #[serde(default, alias = "block_instructions")]
    pub block_instructions: Vec<String>,
}

/// The user's standing choices for tools that reach past the workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPolicy {
    /// Domains `web_fetch` may read without a prompt. A host matches the domain or any subdomain of it. Empty asks for every fetch.
    #[serde(default)]
    pub web_domains: Vec<String>,
    /// Cursor `approvalMode`.
    #[serde(default)]
    pub approval_mode: ApprovalMode,
    /// MCP tools that can run automatically. Entries use `server:tool`, `server:*`, `*:tool`, or `*:*`.
    #[serde(default, alias = "mcpAllowlist")]
    pub mcp_allowlist: Vec<String>,
    /// Terminal command patterns that can run automatically (substring / prefix match, case-insensitive).
    #[serde(default, alias = "terminalAllowlist")]
    pub terminal_allowlist: Vec<String>,
    /// Cursor `autoRun` / `autoReview` instructions (surfaced in context; block list forces Ask).
    #[serde(default, alias = "autoRun", alias = "autoReview")]
    pub auto_run: AutoRunInstructions,
}

impl PermissionPolicy {
    /// Load Cursor/ORR `permissions.json` (user or project). Unknown keys are ignored.
    pub fn load_file(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Merge Cursor project permissions over `self` (project wins on set fields).
    pub fn merge_cursor(&mut self, other: PermissionPolicy) {
        if !other.web_domains.is_empty() {
            self.web_domains = other.web_domains;
        }
        self.approval_mode = other.approval_mode;
        if !other.mcp_allowlist.is_empty() {
            self.mcp_allowlist = other.mcp_allowlist;
        }
        if !other.terminal_allowlist.is_empty() {
            self.terminal_allowlist = other.terminal_allowlist;
        }
        if !other.auto_run.allow_instructions.is_empty() || !other.auto_run.block_instructions.is_empty() {
            self.auto_run = other.auto_run;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Trusted,
    Ask(String),
    Deny(String),
}

/// The decision for one call of `tool` with `arguments` in the workspace at `root`.
pub fn evaluate(tool: &str, arguments: &Value, policy: &PermissionPolicy, root: &Path) -> Verdict {
    for key in PATH_KEYS {
        if let Some(raw) = arguments.get(*key).and_then(Value::as_str) {
            if escapes_workspace(root, raw) {
                return Verdict::Deny(format!(
                    "`{raw}` is outside the workspace, so `{tool}` was not run. Use a path inside the workspace."
                ));
            }
        }
    }

    if policy.approval_mode == ApprovalMode::Unrestricted {
        // Trusted skips the loop's `needs_approval` prompt path while still denying escapes above.
        return Verdict::Trusted;
    }

    // Auto-run block instructions force Ask for matching tool/command text.
    if let Some(reason) = blocked_by_auto_run(tool, arguments, &policy.auto_run) {
        return Verdict::Ask(reason);
    }

    match tool {
        "delete_file" => {
            let path = arguments.get("path").or_else(|| arguments.get("target_file")).and_then(Value::as_str).unwrap_or("(no path)");
            Verdict::Ask(format!("Delete {path}"))
        }
        "git_write" => {
            let args = git_args(arguments);
            match args.first().map(String::as_str) {
                Some("commit" | "checkout") => Verdict::Ask(format!("git {}", args.join(" "))),
                _ => Verdict::Allow,
            }
        }
        "run_terminal_cmd" | "run_terminal" => {
            let command = arguments.get("command").and_then(Value::as_str).unwrap_or("");
            if terminal_allowlisted(command, &policy.terminal_allowlist) {
                return Verdict::Trusted;
            }
            match package_install(command) {
                Some(command) => Verdict::Ask(format!("Install packages: {command}")),
                None if policy.approval_mode == ApprovalMode::Manual => Verdict::Ask(format!("Run terminal: {command}")),
                None => Verdict::Allow,
            }
        }
        "web_fetch" => match arguments.get("url").and_then(Value::as_str).and_then(host_of) {
            Some(host) if domain_listed(&host, &policy.web_domains) => Verdict::Trusted,
            _ => Verdict::Allow,
        },
        name if name.starts_with(crate::mode::EXTERNAL_TOOL_PREFIX) => {
            if mcp_allowlisted(name, &policy.mcp_allowlist) {
                Verdict::Trusted
            } else if policy.approval_mode == ApprovalMode::Manual {
                Verdict::Ask(format!("MCP tool `{name}`"))
            } else {
                Verdict::Allow
            }
        }
        _ => Verdict::Allow,
    }
}

fn blocked_by_auto_run(tool: &str, arguments: &Value, auto: &AutoRunInstructions) -> Option<String> {
    if auto.block_instructions.is_empty() {
        return None;
    }
    let hay = format!("{tool} {}", arguments);
    let lower = hay.to_ascii_lowercase();
    for rule in &auto.block_instructions {
        let needle = rule.trim().to_ascii_lowercase();
        if !needle.is_empty() && lower.contains(&needle) {
            return Some(format!("Blocked by auto-run instruction: {rule}"));
        }
    }
    None
}

fn terminal_allowlisted(command: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let cmd = command.trim().to_ascii_lowercase();
    patterns.iter().any(|pat| {
        let p = pat.trim().to_ascii_lowercase();
        !p.is_empty() && (cmd == p || cmd.starts_with(&p) || cmd.contains(&p))
    })
}

/// Whether an MCP tool name (`mcp__server__tool`) matches a Cursor-style allowlist entry.
pub fn mcp_allowlisted(tool_name: &str, allowlist: &[String]) -> bool {
    if allowlist.is_empty() {
        return false;
    }
    let rest = tool_name.strip_prefix(crate::mode::EXTERNAL_TOOL_PREFIX).unwrap_or(tool_name);
    let (server, tool) = match rest.split_once("__") {
        Some(pair) => pair,
        None => (rest, "*"),
    };
    allowlist.iter().any(|entry| {
        let entry = entry.trim();
        if entry == "*:*" {
            return true;
        }
        let Some((s, t)) = entry.split_once(':') else {
            return false;
        };
        let server_ok = s == "*" || s.eq_ignore_ascii_case(server);
        let tool_ok = t == "*" || t.eq_ignore_ascii_case(tool);
        server_ok && tool_ok
    })
}

/// Whether `raw` names a place outside `root`: an absolute path elsewhere, or a relative one that climbs above it.
pub fn escapes_workspace(root: &Path, raw: &str) -> bool {
    let path = normalize_path_text(raw);
    if path.is_empty() {
        return false;
    }
    // Agent Skills (bundled, host AppData, `.agents/skills`, …) are readable via read_file / read_skill.
    if looks_like_skill_path(&path) {
        return false;
    }
    if is_absolute(&path) {
        let root_text = normalize_path_text(&root.display().to_string());
        let lower = path.to_ascii_lowercase();
        let root_lower = root_text.to_ascii_lowercase();
        return !(lower == root_lower || lower.starts_with(&format!("{root_lower}/")));
    }
    let mut depth: i64 = 0;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

/// Strip Windows verbatim (`\\?\` / `//?/`) prefixes and normalize separators.
fn normalize_path_text(raw: &str) -> String {
    let mut path = raw.trim().replace('\\', "/");
    // `\\?\E:\foo` becomes `//?/E:/foo` after slash normalize.
    if let Some(rest) = path.strip_prefix("//?/UNC/") {
        path = format!("//{rest}");
    } else if let Some(rest) = path.strip_prefix("//?/") {
        path = rest.to_owned();
    } else if let Some(rest) = path.strip_prefix("/?/") {
        path = rest.to_owned();
    }
    path.trim_end_matches('/').to_owned()
}

fn looks_like_skill_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/skills/")
        || lower.contains("/.claude/skills/")
        || lower.contains("/.agents/skills/")
        || lower.contains("/.cursor/skills/")
        || lower.contains("/.orca/skills/")
        || lower.contains("/orca/data/skills/")
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || path.as_bytes().get(1) == Some(&b':')
}

/// The arguments of a `git_write` call: an `args` array, or a command line.
fn git_args(arguments: &Value) -> Vec<String> {
    let args: Vec<String> = match arguments.get("args").or_else(|| arguments.get("command")) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        Some(Value::String(line)) => line.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    if args.first().is_some_and(|first| first == "git") { args[1..].to_vec() } else { args }
}

/// The package-install command in `command`, if any segment of it installs packages.
///
/// Segments are split on `;`, `&`, `|` and newlines; each starts with its program name, after any `VAR=value` words and `sudo`.
pub fn package_install(command: &str) -> Option<String> {
    for segment in command.split([';', '&', '|', '\n']) {
        let words: Vec<&str> = segment.split_whitespace().skip_while(|word| word.contains('=') || *word == "sudo").collect();
        let Some(program) = words.first() else { continue };
        let program = program.trim_end_matches(".exe").rsplit(['/', '\\']).next().unwrap_or("");
        let verb = words.get(1).copied().unwrap_or("");
        let installs = match program {
            "npm" | "pnpm" | "bun" => matches!(verb, "install" | "i" | "add" | "ci" | "update" | "upgrade"),
            "yarn" => verb.is_empty() || matches!(verb, "install" | "add" | "upgrade"),
            "pip" | "pip3" | "pipx" | "gem" | "conda" | "mamba" => matches!(verb, "install"),
            "uv" => verb == "add" || (verb == "pip" && words.get(2) == Some(&"install")),
            "poetry" => matches!(verb, "add" | "install"),
            "cargo" => matches!(verb, "install" | "add"),
            "go" => matches!(verb, "get" | "install"),
            "composer" => verb == "require",
            "dotnet" => verb == "add" && words.get(2) == Some(&"package"),
            "apt" | "apt-get" | "yum" | "dnf" | "apk" | "brew" | "choco" | "winget" | "pacman" | "zypper" => matches!(verb, "install" | "add"),
            _ => false,
        };
        if installs {
            return Some(command.trim().to_owned());
        }
    }
    None
}

/// The host of an `http://` or `https://` address, lowercased, or `None` for anything else.
pub fn host_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?.trim().to_ascii_lowercase();
    if host.is_empty() { None } else { Some(host) }
}

/// Whether `host` is one of `domains` or a subdomain of one.
pub fn domain_listed(host: &str, domains: &[String]) -> bool {
    domains.iter().map(|domain| domain.trim().trim_start_matches("*.").to_ascii_lowercase()).filter(|domain| !domain.is_empty()).any(|domain| host == domain || host.ends_with(&format!(".{domain}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root() -> &'static Path {
        Path::new("E:/work/repo")
    }

    #[test]
    fn paths_inside_the_workspace_are_fine_and_outside_ones_are_denied() {
        assert!(!escapes_workspace(root(), "src/lib.rs"));
        assert!(!escapes_workspace(root(), "./src/../src/lib.rs"));
        assert!(!escapes_workspace(root(), "E:\\work\\repo\\src\\lib.rs"));
        assert!(!escapes_workspace(root(), r"\\?\E:\work\repo\src\lib.rs"));
        assert!(!escapes_workspace(root(), r"\\?\E:/work/repo/agent/skills/bundled/web-design-guidelines/references/command.md"));
        assert!(!escapes_workspace(
            root(),
            r"C:\Users\me\AppData\Roaming\Orca\data\skills\frontend-design\SKILL.md"
        ));
        assert!(escapes_workspace(root(), "../secrets.txt"));
        assert!(escapes_workspace(root(), "src/../../x"));
        assert!(escapes_workspace(root(), "C:\\Users\\me\\.ssh\\id_rsa"));
        assert!(escapes_workspace(root(), "/etc/passwd"));
        assert!(escapes_workspace(root(), "E:/work/repository/x"));
        let verdict = evaluate("read_file", &json!({ "path": "../x" }), &PermissionPolicy::default(), root());
        assert!(matches!(verdict, Verdict::Deny(message) if message.contains("outside the workspace")));
        let verbatim = evaluate(
            "read_file",
            &json!({ "target_file": r"\\?\E:\work\repo\agent\skills\bundled\x\SKILL.md" }),
            &PermissionPolicy::default(),
            root(),
        );
        assert_eq!(verbatim, Verdict::Allow);
    }

    #[test]
    fn deletes_and_git_commits_always_ask() {
        let policy = PermissionPolicy::default();
        assert_eq!(evaluate("delete_file", &json!({ "path": "a.txt" }), &policy, root()), Verdict::Ask("Delete a.txt".into()));
        assert!(matches!(evaluate("git_write", &json!({ "args": ["commit", "-m", "x"] }), &policy, root()), Verdict::Ask(_)));
        assert!(matches!(evaluate("git_write", &json!({ "command": "git checkout main" }), &policy, root()), Verdict::Ask(_)));
        assert_eq!(evaluate("git_write", &json!({ "args": ["add", "a"] }), &policy, root()), Verdict::Allow);
    }

    #[test]
    fn package_installs_ask_and_other_commands_do_not() {
        for command in [
            "npm install left-pad",
            "cd app && npm i react",
            "FOO=1 sudo apt-get install -y curl",
            "cargo add serde",
            "pip install requests",
            "uv pip install numpy",
            "C:\\tools\\npm.exe install x",
            "go get example.com/x",
            "dotnet add package Newtonsoft.Json",
        ] {
            assert!(package_install(command).is_some(), "{command} installs packages");
        }
        for command in ["cargo test -p app", "npm run build", "git status", "echo install", "npx vitest", "cat install.sh"] {
            assert!(package_install(command).is_none(), "{command} does not");
        }
    }

    #[test]
    fn listed_web_domains_run_without_a_prompt_and_others_are_asked_by_the_tool_rules() {
        let policy = PermissionPolicy { web_domains: vec!["docs.rs".into(), "*.github.com".into()], ..Default::default() };
        assert_eq!(evaluate("web_fetch", &json!({ "url": "https://docs.rs/serde" }), &policy, root()), Verdict::Trusted);
        assert_eq!(evaluate("web_fetch", &json!({ "url": "https://api.github.com/x" }), &policy, root()), Verdict::Trusted);
        assert_eq!(evaluate("web_fetch", &json!({ "url": "https://evil-docs.rs/x" }), &policy, root()), Verdict::Allow);
        assert_eq!(evaluate("web_fetch", &json!({ "url": "https://example.com" }), &policy, root()), Verdict::Allow);
    }

    #[test]
    fn hosts_are_read_from_http_addresses_only() {
        assert_eq!(host_of("https://User@Docs.RS:443/a?b#c").as_deref(), Some("docs.rs"));
        assert_eq!(host_of("file:///etc/passwd"), None);
        assert_eq!(host_of("docs.rs"), None);
    }

    #[test]
    fn unrestricted_skips_ask_but_still_denies_escapes() {
        let policy = PermissionPolicy { approval_mode: ApprovalMode::Unrestricted, ..Default::default() };
        assert_eq!(evaluate("delete_file", &json!({ "path": "a.txt" }), &policy, root()), Verdict::Trusted);
        assert!(matches!(evaluate("read_file", &json!({ "path": "../x" }), &policy, root()), Verdict::Deny(_)));
    }

    #[test]
    fn mcp_and_terminal_allowlists_trust_matches() {
        let policy = PermissionPolicy {
            mcp_allowlist: vec!["browser:*".into(), "*:search".into()],
            terminal_allowlist: vec!["cargo test".into(), "rg ".into()],
            ..Default::default()
        };
        assert!(matches!(evaluate("mcp__browser__navigate", &json!({}), &policy, root()), Verdict::Trusted));
        assert!(matches!(evaluate("mcp__other__search", &json!({}), &policy, root()), Verdict::Trusted));
        assert!(matches!(evaluate("run_terminal_cmd", &json!({ "command": "cargo test -p app" }), &policy, root()), Verdict::Trusted));
        assert_eq!(evaluate("run_terminal_cmd", &json!({ "command": "rm -rf /" }), &policy, root()), Verdict::Allow);
    }

    #[test]
    fn cursor_permissions_json_deserializes() {
        let raw = r#"{
            "approvalMode": "allowlist",
            "mcpAllowlist": ["*:*"],
            "terminalAllowlist": ["cargo test"],
            "autoRun": { "allow_instructions": ["tests"], "block_instructions": ["rm -rf"] }
        }"#;
        let policy: PermissionPolicy = serde_json::from_str(raw).unwrap();
        assert_eq!(policy.approval_mode, ApprovalMode::Allowlist);
        assert_eq!(policy.mcp_allowlist, vec!["*:*".to_owned()]);
        assert!(policy.auto_run.block_instructions.iter().any(|s| s.contains("rm")));
    }
}
