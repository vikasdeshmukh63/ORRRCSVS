//! @-mentions (B3): pull `@path` tokens from user text into prompt attachments.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::fs;

use crate::error::AgentResult;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MentionAttachment {
    pub path: String,
    pub contents: String,
    pub truncated: bool,
}

/// Collect `@relative/path` tokens (letters, digits, `_`, `-`, `.`, `/`, `\`).
pub fn parse_at_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find('@') {
        rest = &rest[idx + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\')))
            .unwrap_or(rest.len());
        let token = &rest[..end];
        rest = &rest[end..];
        if token.is_empty() || token.chars().all(|c| c == '.') {
            continue;
        }
        // Paths with `/`, or a known code extension — skip email domains like `x.com`.
        let is_path = token.contains('/')
            || token.contains('\\')
            || token
                .rsplit('.')
                .next()
                .is_some_and(|ext| matches!(ext, "rs" | "ts" | "tsx" | "js" | "jsx" | "md" | "json" | "toml" | "py" | "go" | "css" | "html" | "yml" | "yaml" | "mdc" | "txt"));
        if !is_path {
            continue;
        }
        if !out.iter().any(|existing| existing == token) {
            out.push(token.replace('\\', "/"));
        }
    }
    out
}

/// Load mentioned files under the workspace, capped per file and overall.
pub async fn load_mentions(workspace_root: &Path, text: &str, per_file_chars: usize, total_chars: usize) -> AgentResult<Vec<MentionAttachment>> {
    let mut attachments = Vec::new();
    let mut used = 0usize;
    let root = workspace_root.canonicalize().unwrap_or_else(|_| workspace_root.to_path_buf());

    for rel in parse_at_paths(text) {
        if used >= total_chars {
            break;
        }
        let path = workspace_root.join(&rel);
        let Ok(full) = path.canonicalize() else {
            continue;
        };
        if !full.starts_with(&root) || !full.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&full).await else {
            continue;
        };
        let remaining = total_chars.saturating_sub(used).min(per_file_chars);
        let truncated = raw.len() > remaining;
        let contents = if truncated { raw[..remaining].to_owned() } else { raw };
        used = used.saturating_add(contents.len());
        attachments.push(MentionAttachment {
            path: rel,
            contents,
            truncated,
        });
    }
    Ok(attachments)
}

/// Format attachments as a user-message appendix the model can cite.
pub fn format_attachments(attachments: &[MentionAttachment]) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let mut body = String::from("\n\n# Attached context\n");
    for attachment in attachments {
        body.push_str(&format!(
            "\n## @{}\n```\n{}\n```\n",
            attachment.path,
            attachment.contents
        ));
        if attachment.truncated {
            body.push_str("(truncated)\n");
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paths_not_emails() {
        let paths = parse_at_paths("see @src/main.rs and email me@x.com plus @lib/util.ts");
        assert_eq!(paths, vec!["src/main.rs".to_owned(), "lib/util.ts".to_owned()]);
    }
}
