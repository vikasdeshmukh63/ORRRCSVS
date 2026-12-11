use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use crate::skills::{SkillLibraries, find_local_skill_path, github_raw_url, parse_skill_frontmatter};

use super::{Tool, ToolContext, ToolError, ToolOutcome};

const MAX_SKILL_CHARS: usize = 120_000;

#[derive(Debug, Deserialize)]
pub struct ReadSkillArgs {
    #[serde(alias = "skill", alias = "name", alias = "id")]
    pub skill_id: String,
    /// Optional override URL (GitHub blob/tree/repo or raw).
    #[serde(default)]
    pub url: Option<String>,
}

pub struct ReadSkillTool;

#[async_trait]
impl Tool for ReadSkillTool {
    fn name(&self) -> &str {
        "read_skill"
    }

    fn description(&self) -> &str {
        "Load the full SKILL.md for an always-available Agent Skill by id. Prefer this over guessing \
         specialized workflows (design, React performance, Office docs, testing, MCP, deploy). \
         Reads bundled/workspace copies first; falls back to the catalog GitHub URL when needed."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "skill_id": {
                    "type": "string",
                    "description": "Skill id from the bundled index or list_skills (e.g. frontend-design, react-best-practices)"
                },
                "url": {
                    "type": "string",
                    "description": "Optional GitHub URL when loading a catalog skill that is not bundled"
                },
                "explanation": { "type": "string", "description": "One sentence on why this tool is used" }
            },
            "required": ["skill_id"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ReadSkillArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let id = args.skill_id.trim();
        if id.is_empty() {
            return Err(ToolError::Message("skill_id is required".into()));
        }

        if let Some(path) = find_local_skill_path(&cx.workspace_root, id).await {
            let raw = fs::read_to_string(&path)
                .await
                .map_err(|error| ToolError::Message(format!("cannot read skill `{}`: {error}", path.display())))?;
            return Ok(ToolOutcome::ok(format_skill(id, "local", &path.display().to_string(), &raw)));
        }

        // Also try bundled id aliases from the index (name field).
        let libs = SkillLibraries::global();
        if let Some(entry) = libs.find_bundled(id) {
            if let Some(path) = find_local_skill_path(&cx.workspace_root, &entry.id).await {
                let raw = fs::read_to_string(&path)
                    .await
                    .map_err(|error| ToolError::Message(format!("cannot read skill `{}`: {error}", path.display())))?;
                return Ok(ToolOutcome::ok(format_skill(&entry.id, "bundled", &path.display().to_string(), &raw)));
            }
        }

        let url = args
            .url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
            .or_else(|| libs.find_catalog(id).and_then(|e| e.url.clone()))
            .or_else(|| libs.find_bundled(id).and_then(|e| e.url.clone()));

        let Some(url) = url else {
            return Err(ToolError::Message(format!(
                "skill `{id}` not found locally and has no catalog URL; try `list_skills` with a query"
            )));
        };

        let candidates = raw_url_candidates(&url, id);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent("orca-agent-skills/0.1")
            .build()
            .map_err(|error| ToolError::Message(error.to_string()))?;

        let mut last_err = String::from("no candidate URL succeeded");
        for candidate in candidates {
            match client.get(&candidate).send().await {
                Ok(response) if response.status().is_success() => {
                    let text = response.text().await.map_err(|error| ToolError::Message(error.to_string()))?;
                    if text.trim().is_empty() || looks_like_html_404(&text) {
                        last_err = format!("empty or HTML response from {candidate}");
                        continue;
                    }
                    // Skill bodies are intentional instructions to follow (not untrusted web scrapes).
                    return Ok(ToolOutcome::ok(format_skill(id, "remote", &candidate, &text)));
                }
                Ok(response) => {
                    last_err = format!("HTTP {} from {candidate}", response.status());
                }
                Err(error) => {
                    last_err = format!("{candidate}: {error}");
                }
            }
        }

        Err(ToolError::Message(format!(
            "could not load skill `{id}` from catalog ({last_err}). If you have the repo cloned, copy its SKILL.md into `.orca/skills/{id}/`."
        )))
    }
}

fn format_skill(id: &str, origin: &str, location: &str, raw: &str) -> String {
    let (name, description, body) = parse_skill_frontmatter(raw);
    let mut out = format!("# Skill `{id}` ({origin})\nSource: {location}\n");
    if let Some(name) = name {
        out.push_str(&format!("Name: {name}\n"));
    }
    if let Some(description) = description {
        out.push_str(&format!("Description: {description}\n"));
    }
    out.push('\n');
    let clipped: String = body.chars().take(MAX_SKILL_CHARS).collect();
    out.push_str(&clipped);
    if body.chars().count() > MAX_SKILL_CHARS {
        out.push_str("\n\n[skill truncated; open the source path for the rest]");
    }
    out
}

fn raw_url_candidates(url: &str, id: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(raw) = github_raw_url(url) {
        out.push(raw.clone());
        // If we guessed repo-root SKILL.md, also try skills/<id>/SKILL.md and .agents/skills/<id>/SKILL.md
        if raw.ends_with("/main/SKILL.md") || raw.ends_with("/master/SKILL.md") {
            let base = raw.trim_end_matches("/SKILL.md");
            out.push(format!("{base}/skills/{id}/SKILL.md"));
            out.push(format!("{base}/.agents/skills/{id}/SKILL.md"));
            out.push(format!("{base}/.claude/skills/{id}/SKILL.md"));
            out.push(format!("{base}/.cursor/skills/{id}/SKILL.md"));
        }
    } else if url.starts_with("https://") || url.starts_with("http://") {
        out.push(url.to_owned());
    }
    out
}

fn looks_like_html_404(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("<!doctype html") && (lower.contains("404") || lower.contains("not found"))
}
