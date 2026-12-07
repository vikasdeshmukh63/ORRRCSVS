use async_trait::async_trait;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::search::SKIP_DIRS;
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct FindFilesArgs {
    pub pattern: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default = "default_max")]
    pub max_results: usize,
}

fn default_max() -> usize {
    200
}

pub struct FindFilesTool;

/// A glob (`*.html`, `src/**/*.rs`, `{a,b}.txt`) as an anchored regex over `/`-separated paths.
fn glob_regex(glob: &str) -> String {
    let mut out = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut index = 0;
    let mut braces = 0;
    while index < chars.len() {
        match chars[index] {
            '*' if chars.get(index + 1) == Some(&'*') => {
                index += 1;
                if chars.get(index + 1) == Some(&'/') {
                    index += 1;
                    out.push_str("(?:.*/)?");
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '{' => {
                braces += 1;
                out.push_str("(?:");
            }
            '}' if braces > 0 => {
                braces -= 1;
                out.push(')');
            }
            ',' if braces > 0 => out.push('|'),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
        index += 1;
    }
    while braces > 0 {
        out.push(')');
        braces -= 1;
    }
    out.push('$');
    out
}

fn has_glob_chars(pattern: &str) -> bool {
    pattern.contains(['*', '?', '{', '['])
}

/// Whether `relative` (a `/`-separated path under the search folder) matches `pattern`.
pub(super) fn matches_pattern(pattern: &str, relative: &str, matcher: Option<&regex::Regex>) -> bool {
    match matcher {
        Some(regex) => {
            // A pattern without a `/` names files wherever they are.
            let target = if pattern.contains('/') { relative } else { relative.rsplit('/').next().unwrap_or(relative) };
            regex.is_match(target)
        }
        None => relative.to_lowercase().contains(&pattern.to_lowercase()),
    }
}

#[async_trait]
impl Tool for FindFilesTool {
    fn name(&self) -> &str {
        "find_files"
    }

    fn description(&self) -> &str {
        "Find files by name. `pattern` is a glob (`*.html`, `src/**/*.rs`) or plain text that a path contains. Lists paths relative to the workspace."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob such as **/*.tsx, or a piece of a file name" },
                "path": { "type": "string", "description": "Folder to search, relative to the workspace; default the root" },
                "max_results": { "type": "integer", "minimum": 1 }
            },
            "required": ["pattern"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: FindFilesArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let pattern = args.pattern.trim().trim_start_matches("./").to_owned();
        if pattern.is_empty() {
            return Err(ToolError::Message("pattern is empty".into()));
        }
        let base = cx.ensure_inside_workspace(std::path::Path::new(args.path.as_deref().unwrap_or(".")))?;
        if !base.is_dir() {
            return Err(ToolError::Message(format!("`{}` is not a folder", args.path.as_deref().unwrap_or("."))));
        }
        let root = cx.workspace_root.canonicalize().unwrap_or_else(|_| cx.workspace_root.clone());
        let max = args.max_results.clamp(1, 1000);
        let matcher = has_glob_chars(&pattern)
            .then(|| RegexBuilder::new(&glob_regex(&pattern)).case_insensitive(true).build().map_err(|error| ToolError::Message(format!("invalid pattern: {error}"))))
            .transpose()?;

        let shown = pattern.clone();
        let (found, truncated) = tokio::task::spawn_blocking(move || {
            let mut found = Vec::new();
            let mut truncated = false;
            let walker = WalkDir::new(&base).sort_by_file_name().into_iter().filter_entry(|entry| !entry.file_type().is_dir() || !SKIP_DIRS.iter().any(|skip| entry.file_name() == *skip));
            for entry in walker.flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let relative_to_base = entry.path().strip_prefix(&base).unwrap_or(entry.path()).display().to_string().replace('\\', "/");
                if !matches_pattern(&pattern, &relative_to_base, matcher.as_ref()) {
                    continue;
                }
                if found.len() >= max {
                    truncated = true;
                    break;
                }
                found.push(entry.path().strip_prefix(&root).unwrap_or(entry.path()).display().to_string().replace('\\', "/"));
            }
            (found, truncated)
        })
        .await
        .map_err(|error| ToolError::Message(error.to_string()))?;

        if found.is_empty() {
            return Ok(ToolOutcome::ok(format!("no files match `{shown}`")));
        }
        let mut body = found.join("\n");
        if truncated {
            body.push_str(&format!("\n… more than {max} files; narrow the pattern"));
        }
        Ok(ToolOutcome::ok(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, path: &str) -> bool {
        let matcher = has_glob_chars(pattern).then(|| RegexBuilder::new(&glob_regex(pattern)).case_insensitive(true).build().unwrap());
        matches_pattern(pattern, path, matcher.as_ref())
    }

    #[test]
    fn a_name_glob_matches_anywhere() {
        assert!(matches("*.html", "index.html"));
        assert!(matches("*.html", "public/pages/about.html"));
        assert!(!matches("*.html", "index.htm"));
    }

    #[test]
    fn a_path_glob_matches_the_path() {
        assert!(matches("src/**/*.rs", "src/a/b/c.rs"));
        assert!(matches("src/**/*.rs", "src/c.rs"));
        assert!(!matches("src/*.rs", "src/a/c.rs"));
        assert!(matches("src/{a,b}.rs", "src/b.rs"));
        assert!(!matches("src/{a,b}.rs", "src/c.rs"));
    }

    #[test]
    fn plain_text_is_a_case_insensitive_substring() {
        assert!(matches("Index", "src/index.html"));
        assert!(!matches("about", "src/index.html"));
    }
}
