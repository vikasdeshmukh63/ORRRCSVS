//! The permission matrix (Phase 6): one decision per tool call, made before the tool runs.
//!
//! - `Deny`: refused without asking. A path outside the workspace is the case.
//! - `Ask`: always prompts, even after the user chose "allow for this run". Deleting a file, committing or switching
//!   branches in git, and installing packages are asked every time.
//! - `Trusted`: runs without a prompt. A web fetch to a domain the user listed in `web_domains` is the case.
//! - `Allow`: the tool's own rules apply (`needs_approval` still asks for terminal, web and git writes).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Argument names that hold a workspace path. A value under any of them is checked against the workspace root.
const PATH_KEYS: &[&str] = &["target_file", "file_path", "path", "file", "source_path", "destination_path", "from", "to"];

/// The user's standing choices for tools that reach past the workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPolicy {
    /// Domains `web_fetch` may read without a prompt. A host matches the domain or any subdomain of it. Empty asks for every fetch.
    #[serde(default)]
    pub web_domains: Vec<String>,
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
        "run_terminal_cmd" | "run_terminal" => match arguments.get("command").and_then(Value::as_str).and_then(package_install) {
            Some(command) => Verdict::Ask(format!("Install packages: {command}")),
            None => Verdict::Allow,
        },
        "web_fetch" => match arguments.get("url").and_then(Value::as_str).and_then(host_of) {
            Some(host) if domain_listed(&host, &policy.web_domains) => Verdict::Trusted,
            _ => Verdict::Allow,
        },
        _ => Verdict::Allow,
    }
}

/// Whether `raw` names a place outside `root`: an absolute path elsewhere, or a relative one that climbs above it.
pub fn escapes_workspace(root: &Path, raw: &str) -> bool {
    let path = raw.trim().replace('\\', "/");
    if path.is_empty() {
        return false;
    }
    if is_absolute(&path) {
        let root_text = root.display().to_string().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
        let lower = path.to_ascii_lowercase();
        return !(lower == root_text || lower.starts_with(&format!("{root_text}/")));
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
        assert!(escapes_workspace(root(), "../secrets.txt"));
        assert!(escapes_workspace(root(), "src/../../x"));
        assert!(escapes_workspace(root(), "C:\\Users\\me\\.ssh\\id_rsa"));
        assert!(escapes_workspace(root(), "/etc/passwd"));
        assert!(escapes_workspace(root(), "E:/work/repository/x"));
        let verdict = evaluate("read_file", &json!({ "path": "../x" }), &PermissionPolicy::default(), root());
        assert!(matches!(verdict, Verdict::Deny(message) if message.contains("outside the workspace")));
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
        let policy = PermissionPolicy { web_domains: vec!["docs.rs".into(), "*.github.com".into()] };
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
}
