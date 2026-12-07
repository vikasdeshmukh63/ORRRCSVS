use async_trait::async_trait;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::find_files::glob_matcher;
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    #[serde(alias = "query", alias = "regex")]
    pub pattern: String,
    #[serde(default, alias = "relative_workspace_path", alias = "directory")]
    pub path: Option<String>,
    #[serde(default, alias = "include_pattern", alias = "include")]
    pub glob: Option<String>,
    #[serde(default)]
    pub exclude_pattern: Option<String>,
    #[serde(default = "default_max_matches")]
    pub max_matches: usize,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    #[serde(default)]
    pub case_insensitive: Option<bool>,
}

fn default_max_matches() -> usize {
    50
}

pub struct SearchTool;

pub(super) const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "upstream", "graphify-out", ".orca"];

/// A filter on file paths from `*.ts`, `src/**/*.rs` or the older suffix form `.rs`.
fn path_filter(pattern: Option<&str>) -> Result<Option<(String, Option<regex::Regex>)>, ToolError> {
    let Some(pattern) = pattern.map(str::trim).filter(|pattern| !pattern.is_empty()) else { return Ok(None) };
    let pattern = if pattern.starts_with('.') && !pattern.contains(['*', '?', '{', '/']) { format!("*{pattern}") } else { pattern.to_owned() };
    let matcher = glob_matcher(&pattern)?;
    Ok(Some((pattern, matcher)))
}

#[async_trait]
impl Tool for SearchTool {
    fn name(&self) -> &str {
        "grep_search"
    }

    fn description(&self) -> &str {
        "Fast exact text or regex search over the workspace's files (ripgrep-like). Best when you know the exact symbol, string or pattern; \
         use codebase_search to find code by meaning. Escape regex special characters ( ) [ ] . * + ? to match them literally. \
         Narrow it with include_pattern (a glob like *.ts) or exclude_pattern. Returns path:line:content, at most 50 matches."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "The regex to search for" },
                "include_pattern": { "type": "string", "description": "Glob of files to include, e.g. *.ts" },
                "exclude_pattern": { "type": "string", "description": "Glob of files to leave out" },
                "case_sensitive": { "type": "boolean", "description": "Default: sensitive only when the query has a capital letter" },
                "explanation": { "type": "string", "description": "One sentence on why this tool is used" }
            },
            "required": ["query"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: SearchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let sensitive = args.case_sensitive.or(args.case_insensitive.map(|insensitive| !insensitive)).unwrap_or_else(|| args.pattern.chars().any(char::is_uppercase));
        let regex = RegexBuilder::new(&args.pattern)
            .case_insensitive(!sensitive)
            .build()
            .or_else(|_| RegexBuilder::new(&regex::escape(&args.pattern)).case_insensitive(!sensitive).build())
            .map_err(|error| ToolError::Message(format!("invalid regex: {error}")))?;

        let start = match args.path.as_deref() {
            Some(path) => cx.ensure_inside_workspace(std::path::Path::new(path))?,
            None => cx.workspace_root.clone(),
        };
        let include = path_filter(args.glob.as_deref())?;
        let exclude = path_filter(args.exclude_pattern.as_deref())?;
        let root = cx.workspace_root.canonicalize().unwrap_or_else(|_| cx.workspace_root.clone());
        let max = args.max_matches.clamp(1, 200);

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
                let rel = path.strip_prefix(&root).unwrap_or(path).display().to_string().replace('\\', "/");
                if include.as_ref().is_some_and(|(pattern, matcher)| !super::find_files::matches_pattern(pattern, &rel, matcher.as_ref())) {
                    continue;
                }
                if exclude.as_ref().is_some_and(|(pattern, matcher)| super::find_files::matches_pattern(pattern, &rel, matcher.as_ref())) {
                    continue;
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
                        let shown: String = line.chars().take(300).collect();
                        hits.push(format!("{rel}:{}:{shown}", idx + 1));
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
