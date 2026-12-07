use async_trait::async_trait;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    pub pattern: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default = "default_max_matches")]
    pub max_matches: usize,
    #[serde(default)]
    pub case_insensitive: bool,
}

fn default_max_matches() -> usize {
    50
}

pub struct SearchTool;

pub(super) const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "upstream", "graphify-out", ".orca"];

#[async_trait]
impl Tool for SearchTool {
    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        "Search workspace text files for a regex pattern; returns path:line:content hits."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string", "description": "Subdirectory relative to workspace" },
                "glob": { "type": "string", "description": "Simple suffix filter, e.g. .rs or .md" },
                "max_matches": { "type": "integer", "minimum": 1 },
                "case_insensitive": { "type": "boolean" }
            },
            "required": ["pattern"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: SearchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let regex = RegexBuilder::new(&args.pattern)
            .case_insensitive(args.case_insensitive)
            .build()
            .map_err(|error| ToolError::Message(format!("invalid regex: {error}")))?;

        let start = match args.path.as_deref() {
            Some(path) => cx.ensure_inside_workspace(std::path::Path::new(path))?,
            None => cx.workspace_root.clone(),
        };

        let glob_suffix = args.glob.as_ref().map(|g| g.trim_start_matches('*').to_owned());
        let root = cx.workspace_root.canonicalize().unwrap_or_else(|_| cx.workspace_root.clone());
        let max = args.max_matches.max(1);

        let pattern = args.pattern.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let mut hits = Vec::new();
            let walker = WalkDir::new(&start).into_iter().filter_entry(|entry| {
                if entry.file_type().is_dir() {
                    let name = entry.file_name().to_string_lossy();
                    return !SKIP_DIRS.iter().any(|skip| *skip == name);
                }
                true
            });

            for entry in walker.flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                if let Some(suffix) = glob_suffix.as_deref() {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !name.ends_with(suffix) {
                        continue;
                    }
                }
                let Ok(content) = std::fs::read_to_string(path) else {
                    continue;
                };
                // Skip obvious binaries / huge blobs.
                if content.bytes().take(1024).any(|b| b == 0) {
                    continue;
                }
                for (idx, line) in content.lines().enumerate() {
                    if regex.is_match(line) {
                        let rel = path
                            .strip_prefix(&root)
                            .unwrap_or(path)
                            .display()
                            .to_string()
                            .replace('\\', "/");
                        hits.push(format!("{rel}:{}:{line}", idx + 1));
                        if hits.len() >= max {
                            break;
                        }
                    }
                }
                if hits.len() >= max {
                    break;
                }
            }

            if hits.is_empty() {
                format!("no matches for `{pattern}`")
            } else {
                hits.join("\n")
            }
        })
        .await
        .map_err(|error| ToolError::Message(error.to_string()))?;

        Ok(ToolOutcome::ok(outcome))
    }
}
