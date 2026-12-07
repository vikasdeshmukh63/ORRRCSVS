//! `codebase_search`: find code by what it is about. Cursor ranks embedded chunks; without an index this ranks chunks of
//! files by the query's words (split from camelCase and snake_case), weighting words that are rare in the workspace
//! and words in the file's path.

use std::collections::HashMap;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::search::SKIP_DIRS;
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct CodebaseSearchArgs {
    #[serde(alias = "search_term", alias = "pattern")]
    pub query: String,
    #[serde(default)]
    pub target_directories: Vec<String>,
}

/// Lines per chunk of a file.
const CHUNK_LINES: usize = 40;
const RESULTS: usize = 8;
const MAX_FILES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 1_000_000;

const STOP_WORDS: &[&str] = &[
    "the", "and", "for", "are", "how", "what", "where", "which", "does", "this", "that", "with", "from", "into", "when", "who", "why", "can", "code", "file", "files", "find",
    "function", "there", "their", "them", "then", "used", "use", "using", "all", "any", "get", "set", "has", "have", "its", "not", "our", "out", "you", "your",
];

pub struct CodebaseSearchTool;

/// The query's words, lowercase, with identifiers split: `renderTitle` gives `render`, `title` and `rendertitle`.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut push = |term: String| {
        if term.len() >= 3 && !STOP_WORDS.contains(&term.as_str()) && !terms.contains(&term) {
            terms.push(term);
        }
    };
    for word in query.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if word.is_empty() {
            continue;
        }
        push(word.to_lowercase().replace('_', ""));
        let mut part = String::new();
        let mut previous_lower = false;
        for c in word.chars() {
            if c == '_' || (c.is_uppercase() && previous_lower) {
                push(std::mem::take(&mut part).to_lowercase());
            }
            if c != '_' {
                part.push(c);
            }
            previous_lower = c.is_lowercase() || c.is_ascii_digit();
        }
        push(part.to_lowercase());
    }
    terms
}

struct Chunk {
    path: String,
    start: usize,
    text: String,
    counts: Vec<usize>,
}

#[async_trait]
impl Tool for CodebaseSearchTool {
    fn name(&self) -> &str {
        "codebase_search"
    }

    fn description(&self) -> &str {
        "Find the code most relevant to a question or description, e.g. 'where is the page title set' or 'how are tool calls parsed'. \
         Use the user's own words; they often help. Returns the best matching pieces of files with their line numbers. \
         Use grep_search instead when you know the exact text."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "What to look for, in words" },
                "target_directories": { "type": "array", "items": { "type": "string" }, "description": "Folders to search, relative to the workspace" },
                "explanation": { "type": "string", "description": "One sentence on why this tool is used" }
            },
            "required": ["query"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: CodebaseSearchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let terms = query_terms(&args.query);
        if terms.is_empty() {
            return Err(ToolError::Message("the query has no words to search for".into()));
        }
        let mut starts = Vec::new();
        for folder in &args.target_directories {
            let folder = folder.trim().trim_end_matches(['*', '/']);
            if !folder.is_empty() {
                starts.push(cx.ensure_inside_workspace(std::path::Path::new(folder))?);
            }
        }
        if starts.is_empty() {
            starts.push(cx.workspace_root.clone());
        }
        let root = cx.workspace_root.canonicalize().unwrap_or_else(|_| cx.workspace_root.clone());
        let dir_prefixes: Vec<String> = args
            .target_directories
            .iter()
            .map(|d| d.trim().trim_matches(['*', '/']).replace('\\', "/"))
            .filter(|d| !d.is_empty())
            .collect();

        let query = args.query.clone();
        let found = tokio::task::spawn_blocking(move || {
            let idx = crate::indexer::WorkspaceIndex::load_or_update(&root, &starts, false);
            let hits = idx.search(&root, &query, &dir_prefixes, RESULTS);
            if !hits.is_empty() {
                hits
            } else {
                rank(&root, &starts, &terms)
            }
        })
        .await
        .map_err(|error| ToolError::Message(error.to_string()))?;
        if found.is_empty() {
            return Ok(ToolOutcome::ok(format!("nothing found for `{}`; try other words or grep_search", args.query)));
        }
        Ok(ToolOutcome::ok(found.join("\n\n")))
    }
}

fn rank(root: &std::path::Path, starts: &[std::path::PathBuf], terms: &[String]) -> Vec<String> {
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut seen = 0;
    for start in starts {
        let walker = WalkDir::new(start).into_iter().filter_entry(|entry| !entry.file_type().is_dir() || !SKIP_DIRS.iter().any(|skip| entry.file_name() == *skip));
        for entry in walker.flatten() {
            if !entry.file_type().is_file() || entry.metadata().map_or(true, |meta| meta.len() > MAX_FILE_BYTES) {
                continue;
            }
            seen += 1;
            if seen > MAX_FILES {
                break;
            }
            let Ok(content) = std::fs::read_to_string(entry.path()) else { continue };
            if content.bytes().take(1024).any(|byte| byte == 0) {
                continue;
            }
            let path = entry.path().strip_prefix(root).unwrap_or(entry.path()).display().to_string().replace('\\', "/");
            let lines: Vec<&str> = content.lines().collect();
            for (index, piece) in lines.chunks(CHUNK_LINES).enumerate() {
                let text = piece.join("\n");
                let lower = text.to_lowercase();
                let counts: Vec<usize> = terms.iter().map(|term| lower.matches(term.as_str()).count()).collect();
                if counts.iter().any(|&count| count > 0) {
                    chunks.push(Chunk { path: path.clone(), start: index * CHUNK_LINES + 1, text, counts });
                }
            }
        }
    }
    // Words found in few chunks say more than words found everywhere.
    let total = chunks.len().max(1) as f64;
    let mut document_frequency: HashMap<usize, usize> = HashMap::new();
    for chunk in &chunks {
        for (term, &count) in chunk.counts.iter().enumerate() {
            if count > 0 {
                *document_frequency.entry(term).or_default() += 1;
            }
        }
    }
    let weight = |term: usize| (1.0 + total / (*document_frequency.get(&term).unwrap_or(&1) as f64)).ln();
    let mut scored: Vec<(f64, &Chunk)> = chunks
        .iter()
        .map(|chunk| {
            let path = chunk.path.to_lowercase();
            let mut score = 0.0;
            let mut distinct = 0;
            for (term, &count) in chunk.counts.iter().enumerate() {
                if count > 0 {
                    distinct += 1;
                    score += weight(term) * (1.0 + (count as f64).ln());
                }
                if path.contains(terms[term].as_str()) {
                    score += weight(term) * 1.5;
                }
            }
            (score * (1.0 + distinct as f64 / terms.len() as f64), chunk)
        })
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored
        .into_iter()
        .take(RESULTS)
        .map(|(_, chunk)| {
            let end = chunk.start + chunk.text.lines().count().saturating_sub(1);
            format!("{}:{}-{}\n```\n{}\n```", chunk.path, chunk.start, end, chunk.text)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_split_and_stop_words_dropped() {
        assert_eq!(query_terms("where is renderTitle set"), vec!["rendertitle", "render", "title"]);
        assert_eq!(query_terms("tool_calls parser"), vec!["toolcalls", "tool", "calls", "parser"]);
    }

    #[test]
    fn the_chunk_about_the_query_ranks_first() {
        let dir = std::env::temp_dir().join(format!("agent-codebase-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/title.js"), "export function setPageTitle(title) {\n  document.title = title;\n}\n").unwrap();
        std::fs::write(dir.join("src/other.js"), "export const page = 1;\n").unwrap();
        let found = rank(&dir, &[dir.clone()], &query_terms("where is the page title set"));
        assert!(found[0].starts_with("src/title.js:1-3"), "{found:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
