//! Default Agent Skills: bundled packs + awesome-agent-skills catalog.
//!
//! Full `SKILL.md` bodies are not dumped into every turn. The system prompt gets a
//! compact index of offline bundled skills; `list_skills` / `read_skill` load the rest.

use std::env;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::fs;

const BUNDLED_INDEX_JSON: &str = include_str!("../../../skills/bundled_index.json");
const CATALOG_JSON: &str = include_str!("../../../skills/catalog.compact.json");

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub section: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct SkillFile {
    #[serde(default)]
    skills: Vec<SkillEntry>,
}

#[derive(Clone, Debug)]
pub struct SkillLibraries {
    pub bundled: Vec<SkillEntry>,
    /// Host / workspace folders (`~/.claude/skills`, `.agents/skills`, …).
    pub local: Vec<SkillEntry>,
    pub catalog: Vec<SkillEntry>,
}

impl SkillLibraries {
    pub fn load() -> Self {
        let bundled = serde_json::from_str::<SkillFile>(BUNDLED_INDEX_JSON)
            .map(|f| f.skills)
            .unwrap_or_default();
        let catalog = serde_json::from_str::<SkillFile>(CATALOG_JSON)
            .map(|f| f.skills)
            .unwrap_or_default();
        // Host / workspace skill folders only — bundled packs stay in the JSON index.
        let local = discover_local_skills(Path::new("."));
        Self { bundled, local, catalog }
    }

    pub fn global() -> &'static SkillLibraries {
        static LIBS: OnceLock<SkillLibraries> = OnceLock::new();
        LIBS.get_or_init(Self::load)
    }

    pub fn find_bundled(&self, query: &str) -> Option<&SkillEntry> {
        find_entry(&self.bundled, query)
    }

    pub fn find_local(&self, query: &str) -> Option<&SkillEntry> {
        find_entry(&self.local, query)
    }

    pub fn find_catalog(&self, query: &str) -> Option<&SkillEntry> {
        find_entry(&self.catalog, query)
    }

    /// Local host skills, then bundled, then catalog — for `/skill <id>` and `/<id>` resolution.
    pub fn find_any(&self, query: &str) -> Option<&SkillEntry> {
        self.find_local(query)
            .or_else(|| self.find_bundled(query))
            .or_else(|| self.find_catalog(query))
    }

    /// Slash-popup matches: `(cmd, description, source)` ordered local → bundled → catalog.
    /// Cursor-style: prefer `/<id>` (not `/skill <id>`) unless the id collides with a built-in command.
    pub fn slash_suggestions(&self, query: &str, limit: usize) -> Vec<(String, String, &'static str)> {
        let q = query.trim().trim_start_matches('/').to_ascii_lowercase();
        let q = q.strip_prefix("skill ").unwrap_or(&q).trim().to_owned();
        let limit = limit.clamp(1, 40);
        let mut out = Vec::new();

        let matches = |entry: &SkillEntry| {
            q.is_empty()
                || entry.id.to_ascii_lowercase().starts_with(&q)
                || entry.id.to_ascii_lowercase().contains(&q)
                || entry.name.to_ascii_lowercase().contains(&q)
                || entry.description.to_ascii_lowercase().contains(&q)
        };
        let cmd_for = |entry: &SkillEntry| -> String {
            if RESERVED_SKILL_IDS.iter().any(|r| entry.id.eq_ignore_ascii_case(r)) {
                format!("/skill {}", entry.id)
            } else {
                format!("/{}", entry.id)
            }
        };
        let push = |out: &mut Vec<(String, String, &'static str)>, entry: &SkillEntry, source: &'static str| {
            let cmd = cmd_for(entry);
            if out.len() >= limit || out.iter().any(|(existing, _, _)| existing == &cmd) {
                return;
            }
            if out.iter().any(|(existing, _, _)| {
                existing.trim_start_matches("/skill ") == entry.id.as_str()
                    || existing.trim_start_matches('/') == entry.id.as_str()
            }) {
                return;
            }
            let desc = if entry.description.is_empty() {
                entry.name.clone()
            } else {
                entry.description.chars().take(120).collect::<String>()
            };
            out.push((cmd, format!("Skill · {desc}"), source));
        };

        for entry in &self.local {
            if matches(entry) {
                push(&mut out, entry, "local");
            }
        }
        for entry in &self.bundled {
            if matches(entry) {
                push(&mut out, entry, "bundled");
            }
        }
        for entry in &self.catalog {
            if out.len() >= limit {
                break;
            }
            if q.is_empty() {
                continue; // don't dump hundreds until the user types a filter
            }
            if matches(entry) {
                push(&mut out, entry, "catalog");
            }
        }
        out
    }
}

/// Slash commands that must not be shadowed by a bare `/<id>` skill token.
const RESERVED_SKILL_IDS: &[&str] = &[
    "agent", "ask", "plan", "debug", "port", "new", "bg", "orch", "skills", "skill", "import-cursor", "compact",
    "review", "diff", "fix", "center", "history", "clear",
];

fn find_entry<'a>(entries: &'a [SkillEntry], query: &str) -> Option<&'a SkillEntry> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let lower = q.to_ascii_lowercase();
    entries
        .iter()
        .find(|e| e.id.eq_ignore_ascii_case(q) || e.name.eq_ignore_ascii_case(q))
        .or_else(|| {
            entries.iter().find(|e| {
                e.id.to_ascii_lowercase().contains(&lower) || e.name.to_ascii_lowercase().contains(&lower)
            })
        })
}

/// Roots that may contain `<name>/SKILL.md` folders.
pub fn skill_roots(workspace_root: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(extra) = env::var("ORCA_SKILLS_DIR") {
        let path = PathBuf::from(extra);
        if path.is_dir() {
            roots.push(path);
        }
    }
    let bundled = workspace_root.join("agent").join("skills").join("bundled");
    if bundled.is_dir() {
        roots.push(bundled);
    }
    // Dev / crate-relative fallback when the workspace is not this repo.
    let manifest_bundled = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../skills/bundled")
        .canonicalize()
        .ok();
    if let Some(path) = manifest_bundled {
        if path.is_dir() && !roots.iter().any(|r| r == &path) {
            roots.push(path);
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            for rel in ["skills/bundled", "../skills/bundled", "resources/skills/bundled"] {
                let cand = parent.join(rel);
                if cand.is_dir() && !roots.iter().any(|r| r == &cand) {
                    roots.push(cand);
                }
            }
        }
    }
    // Cursor / Claude / Codex host skill folders (where `/rust-anything` etc. live).
    if let Some(home) = home_dir() {
        for rel in [
            PathBuf::from(".orca").join("skills"),
            PathBuf::from(".agents").join("skills"),
            PathBuf::from(".cursor").join("skills"),
            PathBuf::from(".claude").join("skills"),
            PathBuf::from(".codex").join("skills"),
            PathBuf::from(".kit").join("skills"),
        ] {
            let path = home.join(rel);
            if path.is_dir() && !roots.iter().any(|r| r == &path) {
                roots.push(path);
            }
        }
    }
    for rel in [
        PathBuf::from(".orca").join("skills"),
        PathBuf::from(".agents").join("skills"),
        PathBuf::from(".cursor").join("skills"),
        PathBuf::from(".claude").join("skills"),
        PathBuf::from(".codex").join("skills"),
    ] {
        let path = workspace_root.join(rel);
        if path.is_dir() && !roots.iter().any(|r| r == &path) {
            roots.push(path);
        }
    }
    roots
}

/// Host and workspace skill folders (excludes vendored `agent/skills/bundled`).
pub fn host_skill_roots(workspace_root: &Path) -> Vec<PathBuf> {
    skill_roots(workspace_root)
        .into_iter()
        .filter(|root| {
            let s = root.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            !s.contains("/agent/skills/bundled") && !s.ends_with("/skills/bundled")
        })
        .collect()
}

/// Scan host/workspace skill folders for `<id>/SKILL.md` (Cursor-style `/<id>` selection).
pub fn discover_local_skills(workspace_root: &Path) -> Vec<SkillEntry> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in host_skill_roots(workspace_root) {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let folder = entry.file_name().to_string_lossy().to_string();
            let Ok(raw) = std::fs::read_to_string(&skill_md) else {
                continue;
            };
            let (name, description, _) = parse_skill_frontmatter(&raw);
            let id = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\'))
                .unwrap_or(folder.as_str())
                .to_owned();
            let key = id.to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            out.push(SkillEntry {
                id,
                name: name.unwrap_or(folder),
                description: description.unwrap_or_default(),
                url: None,
                path: Some(skill_md.to_string_lossy().replace('\\', "/")),
                section: Some("local".into()),
                source: Some("local".into()),
            });
        }
    }
    out.sort_by(|a, b| a.id.to_ascii_lowercase().cmp(&b.id.to_ascii_lowercase()));
    out
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Compact always-on skills block for the system prompt (bundled + catalog always on).
pub fn skills_prompt_section() -> String {
    let libs = SkillLibraries::global();
    let mut out = String::from("## Available Skills\n");
    out.push_str(
        "Specialized Agent Skills are always available by default (bundled offline packs + the \
         awesome-agent-skills catalog). When the task matches a skill description, call `read_skill` \
         with that skill id **before** producing the specialized work. Users can also invoke skills \
         with slash commands: `/skill <id>`, `/skills`, or `/<bundled-id>` (e.g. `/frontend-design`).\n\n",
    );
    out.push_str("### Bundled (offline)\n");
    for skill in &libs.bundled {
        let desc = if skill.description.is_empty() {
            skill.name.as_str()
        } else {
            skill.description.as_str()
        };
        let short: String = desc.chars().take(160).collect();
        out.push_str(&format!("- `/{}` (`{}`): {}\n", skill.id, skill.id, short));
    }
    out.push_str(&format!(
        "\n### Catalog (awesome-agent-skills, always on)\n\
         {} skills are indexed and available without installing anything. \
         Search with `list_skills` / `/skill <id>`, then `read_skill`.\n",
        libs.catalog.len()
    ));
    // Compact sample so the model knows real catalog ids exist (not only bundled).
    let sample: Vec<_> = libs
        .catalog
        .iter()
        .filter(|s| {
            let id = s.id.to_ascii_lowercase();
            !libs.bundled.iter().any(|b| b.id.eq_ignore_ascii_case(&s.id))
                && (id.contains("react")
                    || id.contains("python")
                    || id.contains("test")
                    || id.contains("design")
                    || id.contains("git")
                    || id.contains("docker")
                    || id.contains("api")
                    || id.contains("security")
                    || id.contains("write")
                    || id.contains("debug"))
        })
        .take(24)
        .collect();
    if !sample.is_empty() {
        out.push_str("Examples:\n");
        for skill in sample {
            let short: String = skill.description.chars().take(100).collect();
            out.push_str(&format!("- `/skill {}`: {}\n", skill.id, short));
        }
    }
    out.push('\n');
    out
}

/// Load a skill body for an active slash invocation (local host/workspace first, else catalog URL).
pub async fn load_skill_text(workspace_root: &Path, id: &str) -> Option<(String, String)> {
    let needle = id.trim().trim_start_matches('/');
    if needle.is_empty() {
        return None;
    }
    // Prefer an on-disk SKILL.md even when the id is not in the JSON catalog (Cursor host skills).
    if let Some(path) = find_local_skill_path(workspace_root, needle).await {
        let raw = fs::read_to_string(&path).await.ok()?;
        let (name, _desc, body) = parse_skill_frontmatter(&raw);
        let resolved = name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| needle.to_owned());
        return Some((resolved, body));
    }
    let libs = SkillLibraries::global();
    let entry = libs.find_any(needle)?;
    let resolved_id = entry.id.clone();
    let url = entry.url.as_deref()?;
    let candidates = {
        let mut out = Vec::new();
        if let Some(raw) = github_raw_url(url) {
            out.push(raw.clone());
            if raw.ends_with("/main/SKILL.md") || raw.ends_with("/master/SKILL.md") {
                let base = raw.trim_end_matches("/SKILL.md");
                out.push(format!("{base}/skills/{resolved_id}/SKILL.md"));
                out.push(format!("{base}/.agents/skills/{resolved_id}/SKILL.md"));
            }
        } else if url.starts_with("http") {
            out.push(url.to_owned());
        }
        out
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("orca-agent-skills/0.1")
        .build()
        .ok()?;
    for candidate in candidates {
        let Ok(response) = client.get(&candidate).send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(text) = response.text().await else {
            continue;
        };
        if text.trim().is_empty() || text.to_ascii_lowercase().contains("<!doctype html") {
            continue;
        }
        let (_name, _desc, body) = parse_skill_frontmatter(&text);
        return Some((resolved_id, body));
    }
    None
}

/// Resolve a local `SKILL.md` path for `id` under known roots.
pub async fn find_local_skill_path(workspace_root: &Path, id: &str) -> Option<PathBuf> {
    let needle = id.trim().trim_matches(|c| c == '/' || c == '\\');
    if needle.is_empty() || needle.contains("..") {
        return None;
    }
    for root in skill_roots(workspace_root) {
        let direct = root.join(needle).join("SKILL.md");
        if direct.is_file() {
            return Some(direct);
        }
        // Allow name mismatches (e.g. vercel-react-best-practices folder vs id).
        if let Ok(mut entries) = fs::read_dir(&root).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name == needle.to_ascii_lowercase() || name.contains(&needle.to_ascii_lowercase()) {
                    let skill = path.join("SKILL.md");
                    if skill.is_file() {
                        return Some(skill);
                    }
                }
            }
        }
    }
    None
}

/// Parse YAML-ish frontmatter name/description from a SKILL.md body.
pub fn parse_skill_frontmatter(raw: &str) -> (Option<String>, Option<String>, String) {
    let trimmed = raw.trim_start();
    let Some(rest) = trimmed.strip_prefix("---") else {
        return (None, None, raw.to_owned());
    };
    let Some((fm, body)) = rest.split_once("\n---") else {
        return (None, None, raw.to_owned());
    };
    let mut name = None;
    let mut description = None;
    for line in fm.lines() {
        if let Some(v) = line.strip_prefix("name:") {
            name = Some(v.trim().trim_matches('"').to_owned());
        } else if let Some(v) = line.strip_prefix("description:") {
            description = Some(v.trim().trim_matches('"').to_owned());
        }
    }
    (name, description, body.trim_start_matches(['\r', '\n']).to_owned())
}

/// Turn a GitHub HTML URL into a raw.githubusercontent.com URL when possible.
pub fn github_raw_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    if let Some(rest) = url.strip_prefix("https://raw.githubusercontent.com/") {
        return Some(format!("https://raw.githubusercontent.com/{rest}"));
    }
    let Some(rest) = url.strip_prefix("https://github.com/") else {
        return None;
    };
    // owner/repo/blob/ref/path
    if let Some((owner_repo, after)) = rest.split_once("/blob/") {
        let mut parts = after.splitn(2, '/');
        let rev = parts.next()?;
        let path = parts.next().unwrap_or("SKILL.md");
        return Some(format!("https://raw.githubusercontent.com/{owner_repo}/{rev}/{path}"));
    }
    // owner/repo/tree/ref/path → try SKILL.md under that path
    if let Some((owner_repo, after)) = rest.split_once("/tree/") {
        let mut parts = after.splitn(2, '/');
        let rev = parts.next()?;
        let path = parts.next().unwrap_or("");
        let skill_path = if path.is_empty() {
            "SKILL.md".to_owned()
        } else if path.ends_with("SKILL.md") {
            path.to_owned()
        } else {
            format!("{path}/SKILL.md")
        };
        return Some(format!("https://raw.githubusercontent.com/{owner_repo}/{rev}/{skill_path}"));
    }
    // owner/repo → try SKILL.md at root (common for single-skill repos)
    let mut segs = rest.split('/');
    let owner = segs.next()?;
    let repo = segs.next()?;
    if segs.next().is_some() {
        return None;
    }
    Some(format!("https://raw.githubusercontent.com/{owner}/{repo}/main/SKILL.md"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_index_loads() {
        let libs = SkillLibraries::load();
        assert!(libs.bundled.len() >= 20, "{}", libs.bundled.len());
        assert!(libs.find_bundled("frontend-design").is_some());
    }

    #[test]
    fn catalog_loads() {
        let libs = SkillLibraries::load();
        assert!(libs.catalog.len() > 400, "{}", libs.catalog.len());
    }

    #[test]
    fn github_raw_from_blob() {
        let url = "https://github.com/anthropics/skills/blob/main/skills/frontend-design/SKILL.md";
        assert_eq!(
            github_raw_url(url).as_deref(),
            Some("https://raw.githubusercontent.com/anthropics/skills/main/skills/frontend-design/SKILL.md")
        );
    }

    #[test]
    fn prompt_section_lists_bundled() {
        let section = skills_prompt_section();
        assert!(section.contains("frontend-design"), "{section}");
        assert!(section.contains("read_skill"), "{section}");
        assert!(section.contains("/skill"), "{section}");
    }

    #[test]
    fn slash_suggestions_find_bundled() {
        let libs = SkillLibraries::load();
        let hits = libs.slash_suggestions("frontend", 10);
        assert!(hits.iter().any(|(cmd, _, src)| cmd == "/frontend-design" && *src == "bundled"), "{hits:?}");
    }

    #[test]
    fn slash_suggestions_find_host_skills() {
        let libs = SkillLibraries::load();
        let rust = libs.slash_suggestions("rust-anything", 10);
        let rea = libs.slash_suggestions("reverse-engineer", 10);
        // Present when the developer machine has ~/.claude or ~/.agents skills installed.
        if libs.local.iter().any(|s| s.id == "rust-anything") {
            assert!(rust.iter().any(|(cmd, _, _)| cmd == "/rust-anything"), "{rust:?}");
        }
        if libs.local.iter().any(|s| s.id == "reverse-engineer-anything") {
            assert!(rea.iter().any(|(cmd, _, _)| cmd == "/reverse-engineer-anything"), "{rea:?}");
        }
    }
}
