use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::skills::SkillLibraries;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct ListSkillsArgs {
    #[serde(default)]
    pub query: Option<String>,
    /// When true, include the full awesome-agent-skills catalog matches (not only bundled).
    #[serde(default = "default_true")]
    pub include_catalog: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

fn default_true() -> bool {
    true
}

pub struct ListSkillsTool;

#[async_trait]
impl Tool for ListSkillsTool {
    fn name(&self) -> &str {
        "list_skills"
    }

    fn description(&self) -> &str {
        "Search always-available Agent Skills (bundled offline packs + awesome-agent-skills catalog). \
         Returns matching skill ids and descriptions. Call `read_skill` with an id to load the full SKILL.md."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional search text matched against skill id, name, description, and section"
                },
                "include_catalog": {
                    "type": "boolean",
                    "description": "Include the awesome-agent-skills catalog (default true). Set false for bundled-only."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 80,
                    "description": "Max matches to return (default 24)"
                },
                "explanation": { "type": "string", "description": "One sentence on why this tool is used" }
            },
        })
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ListSkillsArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let libs = SkillLibraries::global();
        let limit = args.limit.unwrap_or(24).clamp(1, 80);
        let query = args.query.as_deref().unwrap_or("").trim().to_ascii_lowercase();

        let mut lines = Vec::new();
        lines.push(format!(
            "Bundled offline: {} · Catalog index: {}",
            libs.bundled.len(),
            libs.catalog.len()
        ));
        lines.push(String::new());
        lines.push("### Bundled".into());

        let mut bundled_hits = 0usize;
        for skill in &libs.bundled {
            if matches_query(skill, &query) {
                lines.push(format_entry(skill, "bundled"));
                bundled_hits += 1;
                if bundled_hits >= limit {
                    break;
                }
            }
        }
        if bundled_hits == 0 {
            lines.push("(no bundled matches)".into());
        }

        if args.include_catalog {
            lines.push(String::new());
            lines.push("### Catalog".into());
            let mut catalog_hits = 0usize;
            for skill in &libs.catalog {
                if matches_query(skill, &query) {
                    lines.push(format_entry(skill, "catalog"));
                    catalog_hits += 1;
                    if catalog_hits >= limit {
                        break;
                    }
                }
            }
            if catalog_hits == 0 {
                lines.push("(no catalog matches)".into());
            } else if catalog_hits >= limit {
                lines.push(format!("(truncated at {limit}; refine query)"));
            }
        }

        lines.push(String::new());
        lines.push("Next: call `read_skill` with a skill id from the list.".into());
        Ok(ToolOutcome::ok(lines.join("\n")))
    }
}

fn matches_query(skill: &crate::skills::SkillEntry, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let hay = format!(
        "{} {} {} {}",
        skill.id,
        skill.name,
        skill.description,
        skill.section.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    query.split_whitespace().all(|part| hay.contains(part))
}

fn format_entry(skill: &crate::skills::SkillEntry, source: &str) -> String {
    let desc = if skill.description.is_empty() {
        String::new()
    } else {
        let short: String = skill.description.chars().take(140).collect();
        format!(" — {short}")
    };
    format!("- `{}` ({source}){}{}", skill.id, desc, optional_url(skill))
}

fn optional_url(skill: &crate::skills::SkillEntry) -> String {
    match &skill.url {
        Some(url) if !url.is_empty() => format!(" · {url}"),
        _ => String::new(),
    }
}
