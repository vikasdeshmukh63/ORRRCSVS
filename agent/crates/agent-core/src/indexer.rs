//! Incremental `.gitignore`-aware Workspace Symbol & Semantic Chunk Indexer (Phase 4).
//!
//! - Skips `.gitignore` / `.orcaignore` rules and standard build/vendor folders.
//! - Caches per-file `(mtime_secs, size)` metadata and symbol-boundary chunks under
//!   `<workspace>/.orca/index/workspace-index.json` so warm searches only re-read modified files.
//! - Ranks chunks with a hybrid score combining BM25/IDF lexical overlap, identifier splitting,
//!   symbol-definition boosts, path affinity, and optional Graphify knowledge-graph neighbor boosts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

use crate::tools::codebase_search::query_terms;

const INDEX_VERSION: u32 = 1;
const MAX_INDEXED_FILES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 750_000;
const MAX_CHUNK_LINES: usize = 46;
const MIN_SPLIT_LINES: usize = 10;

const DEFAULT_SKIP_DIRS: &[&str] = &[
    ".git",
    ".orca",
    "node_modules",
    "target",
    "target-agent",
    "upstream",
    "graphify-out",
    "dist",
    "build",
    ".next",
    "__pycache__",
    ".venv",
    "venv",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IndexedChunk {
    pub start_line: usize,
    pub end_line: usize,
    pub symbols: Vec<String>,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IndexedFile {
    pub mtime_secs: u64,
    pub size: u64,
    pub chunks: Vec<IndexedChunk>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceIndex {
    pub version: u32,
    pub files: BTreeMap<String, IndexedFile>,
}

impl Default for WorkspaceIndex {
    fn default() -> Self {
        Self {
            version: INDEX_VERSION,
            files: BTreeMap::new(),
        }
    }
}

/// Simple `.gitignore` / `.orcaignore` rule matcher (directory names, path prefixes, `*.ext` suffix globs).
#[derive(Default)]
pub struct IgnoreMatcher {
    dir_names: HashSet<String>,
    path_prefixes: Vec<String>,
    suffixes: Vec<String>,
    exact_names: HashSet<String>,
}

impl IgnoreMatcher {
    pub fn from_workspace(root: &Path) -> Self {
        let mut matcher = Self::default();
        for dir in DEFAULT_SKIP_DIRS {
            matcher.dir_names.insert((*dir).to_owned());
        }
        for name in [".gitignore", ".orcaignore"] {
            if let Ok(text) = std::fs::read_to_string(root.join(name)) {
                matcher.add_rules(&text);
            }
        }
        matcher
    }

    pub fn add_rules(&mut self, text: &str) {
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let cleaned = line.trim_start_matches('/');
            if let Some(dir) = cleaned.strip_suffix('/') {
                if !dir.contains('/') && !dir.contains('*') {
                    self.dir_names.insert(dir.to_owned());
                } else {
                    self.path_prefixes.push(dir.trim_end_matches('*').to_owned());
                }
            } else if let Some(ext) = cleaned.strip_prefix("*.") {
                if !ext.contains('/') && !ext.contains('*') {
                    self.suffixes.push(format!(".{ext}"));
                }
            } else if cleaned.contains('/') {
                self.path_prefixes.push(cleaned.trim_end_matches("/**").to_owned());
            } else if !cleaned.contains('*') {
                self.exact_names.insert(cleaned.to_owned());
                self.dir_names.insert(cleaned.to_owned());
            }
        }
    }

    pub fn ignores_dir(&self, name: &str, rel_path: &str) -> bool {
        if self.dir_names.contains(name) {
            return true;
        }
        self.path_prefixes
            .iter()
            .any(|prefix| rel_path == prefix || rel_path.starts_with(&format!("{prefix}/")))
    }

    pub fn ignores_file(&self, name: &str, rel_path: &str) -> bool {
        if self.exact_names.contains(name) {
            return true;
        }
        if self.suffixes.iter().any(|suf| name.ends_with(suf)) {
            return true;
        }
        self.path_prefixes
            .iter()
            .any(|prefix| rel_path == prefix || rel_path.starts_with(&format!("{prefix}/")))
    }
}

impl WorkspaceIndex {
    pub fn index_path(workspace_root: &Path) -> PathBuf {
        workspace_root.join(".orca").join("index").join("workspace-index.json")
    }

    /// Loads cached index from `<workspace>/.orca/index/workspace-index.json` (if present), incrementally
    /// updates changed/added files under `starts`, prunes deleted files when scanning the full workspace,
    /// and saves when changes occurred (only if `.orca/` already exists or `persist` is requested).
    pub fn load_or_update(workspace_root: &Path, starts: &[PathBuf], persist: bool) -> Self {
        let index_file = Self::index_path(workspace_root);
        let mut index: WorkspaceIndex = std::fs::read_to_string(&index_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .filter(|idx: &WorkspaceIndex| idx.version == INDEX_VERSION)
            .unwrap_or_default();

        let ignore = IgnoreMatcher::from_workspace(workspace_root);
        let full_scan = starts.len() == 1 && starts[0] == workspace_root;
        let mut visited: HashSet<String> = HashSet::new();
        let mut dirty = false;
        let mut seen = 0usize;

        for start in starts {
            let walker = WalkDir::new(start).into_iter().filter_entry(|entry| {
                if !entry.file_type().is_dir() {
                    return true;
                }
                if entry.path() == workspace_root {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                let rel = entry
                    .path()
                    .strip_prefix(workspace_root)
                    .unwrap_or(entry.path())
                    .display()
                    .to_string()
                    .replace('\\', "/");
                !ignore.ignores_dir(&name, &rel)
            });

            for entry in walker.flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let Ok(meta) = entry.metadata() else { continue };
                let size = meta.len();
                if size == 0 || size > MAX_FILE_BYTES {
                    continue;
                }
                let name = entry.file_name().to_string_lossy();
                let rel = entry
                    .path()
                    .strip_prefix(workspace_root)
                    .unwrap_or(entry.path())
                    .display()
                    .to_string()
                    .replace('\\', "/");
                if ignore.ignores_file(&name, &rel) {
                    continue;
                }
                seen += 1;
                if seen > MAX_INDEXED_FILES {
                    break;
                }
                visited.insert(rel.clone());
                let mtime_secs = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);

                if let Some(existing) = index.files.get(&rel) {
                    if existing.mtime_secs == mtime_secs && existing.size == size {
                        continue;
                    }
                }

                let Ok(content) = std::fs::read_to_string(entry.path()) else {
                    continue;
                };
                if content.bytes().take(1024).any(|b| b == 0) {
                    continue;
                }
                let chunks = chunk_source_file(&content);
                index.files.insert(rel, IndexedFile { mtime_secs, size, chunks });
                dirty = true;
            }
        }

        if full_scan && seen < MAX_INDEXED_FILES {
            let before_len = index.files.len();
            index.files.retain(|path, _| visited.contains(path));
            if index.files.len() != before_len {
                dirty = true;
            }
        }

        if dirty && (persist || workspace_root.join(".orca").is_dir()) {
            if let Some(parent) = index_file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(serialized) = serde_json::to_string(&index) {
                let _ = std::fs::write(&index_file, serialized);
            }
        }

        index
    }

    /// Hybrid search across indexed chunks, optionally scoped to `dir_prefixes` and boosted by Graphify neighbor paths.
    pub fn search(
        &self,
        workspace_root: &Path,
        query: &str,
        dir_prefixes: &[String],
        limit: usize,
    ) -> Vec<String> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let graph_neighbors = graphify_related_paths(workspace_root, &terms);

        struct Candidate<'a> {
            path: &'a str,
            chunk: &'a IndexedChunk,
            counts: Vec<usize>,
            symbol_hits: usize,
        }

        let mut candidates: Vec<Candidate<'_>> = Vec::new();
        for (path, file) in &self.files {
            if !dir_prefixes.is_empty()
                && !dir_prefixes
                    .iter()
                    .any(|p| path == p || path.starts_with(&format!("{}/", p.trim_end_matches('/'))))
            {
                continue;
            }
            for chunk in &file.chunks {
                let lower = chunk.text.to_ascii_lowercase();
                let counts: Vec<usize> = terms.iter().map(|t| lower.matches(t.as_str()).count()).collect();
                let symbol_hits = chunk
                    .symbols
                    .iter()
                    .filter(|sym| {
                        let sym_l = sym.to_ascii_lowercase();
                        terms.iter().any(|t| sym_l.contains(t.as_str()))
                    })
                    .count();
                if counts.iter().any(|&c| c > 0) || symbol_hits > 0 {
                    candidates.push(Candidate { path, chunk, counts, symbol_hits });
                }
            }
        }

        if candidates.is_empty() {
            return Vec::new();
        }

        let total = candidates.len().max(1) as f64;
        let mut df: HashMap<usize, usize> = HashMap::new();
        for cand in &candidates {
            for (idx, &count) in cand.counts.iter().enumerate() {
                if count > 0 {
                    *df.entry(idx).or_default() += 1;
                }
            }
        }
        let weight = |idx: usize| (1.0 + total / (*df.get(&idx).unwrap_or(&1) as f64)).ln();

        let mut scored: Vec<(f64, &Candidate<'_>)> = candidates
            .iter()
            .map(|cand| {
                let path_lower = cand.path.to_ascii_lowercase();
                let mut score = 0.0;
                let mut distinct = 0usize;
                for (idx, &count) in cand.counts.iter().enumerate() {
                    if count > 0 {
                        distinct += 1;
                        score += weight(idx) * (1.0 + (count as f64).ln());
                    }
                    if path_lower.contains(terms[idx].as_str()) {
                        score += weight(idx) * 1.6;
                    }
                }
                if cand.symbol_hits > 0 {
                    score *= 1.0 + (cand.symbol_hits as f64 * 0.65).min(1.8);
                }
                if graph_neighbors.iter().any(|g| cand.path.ends_with(g) || g.ends_with(cand.path)) {
                    score *= 1.35;
                }
                let coverage = 1.0 + distinct as f64 / terms.len() as f64;
                (score * coverage, cand)
            })
            .collect();

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, cand)| {
                let sym_tag = if cand.chunk.symbols.is_empty() {
                    String::new()
                } else {
                    format!(" [symbols: {}]", cand.chunk.symbols.join(", "))
                };
                format!(
                    "{}:{}-{}{}\n```\n{}\n```",
                    cand.path, cand.chunk.start_line, cand.chunk.end_line, sym_tag, cand.chunk.text
                )
            })
            .collect()
    }
}

/// Splits source text along top-level symbol boundaries (`fn`, `struct`, `impl`, `class`, `function`, `def`, `# `)
/// while capping chunks at `MAX_CHUNK_LINES`.
pub fn chunk_source_file(content: &str) -> Vec<IndexedChunk> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start_idx = 0usize;
    let mut current_symbols: Vec<String> = Vec::new();

    for (idx, &line) in lines.iter().enumerate() {
        let sym = extract_boundary_symbol(line);
        let len_so_far = idx.saturating_sub(start_idx);
        let should_split = len_so_far >= MAX_CHUNK_LINES || (sym.is_some() && len_so_far >= MIN_SPLIT_LINES);
        if should_split && idx > start_idx {
            chunks.push(IndexedChunk {
                start_line: start_idx + 1,
                end_line: idx,
                symbols: std::mem::take(&mut current_symbols),
                text: lines[start_idx..idx].join("\n"),
            });
            start_idx = idx;
        }
        if let Some(name) = sym {
            if !current_symbols.contains(&name) {
                current_symbols.push(name);
            }
        }
    }

    if start_idx < lines.len() {
        chunks.push(IndexedChunk {
            start_line: start_idx + 1,
            end_line: lines.len(),
            symbols: current_symbols,
            text: lines[start_idx..].join("\n"),
        });
    }
    chunks
}

fn extract_boundary_symbol(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    // Only split on top-level or lightly indented definitions.
    if line.len() - trimmed.len() > 4 {
        return None;
    }
    if let Some(heading) = trimmed.strip_prefix("## ").or_else(|| trimmed.strip_prefix("# ")) {
        let clean: String = heading.trim().chars().take(48).collect();
        return (!clean.is_empty()).then_some(clean);
    }
    let stripped = trimmed
        .strip_prefix("pub(crate) ")
        .or_else(|| trimmed.strip_prefix("pub(super) "))
        .or_else(|| trimmed.strip_prefix("pub "))
        .or_else(|| trimmed.strip_prefix("export default "))
        .or_else(|| trimmed.strip_prefix("export "))
        .unwrap_or(trimmed);
    let stripped = stripped.strip_prefix("async ").unwrap_or(stripped);

    for kw in ["fn ", "struct ", "enum ", "trait ", "impl ", "class ", "interface ", "type ", "function ", "def "] {
        if let Some(rest) = stripped.strip_prefix(kw) {
            let ident: String = rest
                .trim_start_matches('<')
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if ident.len() >= 2 {
                return Some(ident);
            }
        }
    }
    None
}

/// Reads `<workspace>/graphify-out/graph.json` when available and returns file paths connected to nodes matching `terms`.
fn graphify_related_paths(workspace_root: &Path, terms: &[String]) -> Vec<String> {
    let graph_path = workspace_root.join("graphify-out").join("graph.json");
    let Ok(meta) = std::fs::metadata(&graph_path) else {
        return Vec::new();
    };
    if meta.len() > 8_000_000 {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read_to_string(&graph_path) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(nodes) = doc.get("nodes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut matched_ids: HashSet<String> = HashSet::new();
    let mut node_files: HashMap<String, String> = HashMap::new();
    for node in nodes {
        let Some(id) = node.get("id").and_then(Value::as_str) else { continue };
        let label = node.get("label").and_then(Value::as_str).unwrap_or(id).to_ascii_lowercase();
        let file = node
            .get("source_file")
            .or_else(|| node.get("file"))
            .or_else(|| node.get("path"))
            .and_then(Value::as_str)
            .map(|s| s.replace('\\', "/"));
        if let Some(ref f) = file {
            node_files.insert(id.to_owned(), f.clone());
        }
        if terms.iter().any(|t| label.contains(t.as_str())) {
            matched_ids.insert(id.to_owned());
        }
    }
    if matched_ids.is_empty() {
        return Vec::new();
    }
    let mut paths: Vec<String> = matched_ids
        .iter()
        .filter_map(|id| node_files.get(id).cloned())
        .collect();
    if let Some(links) = doc.get("links").or_else(|| doc.get("edges")).and_then(Value::as_array) {
        for link in links {
            let src = link.get("source").and_then(Value::as_str).unwrap_or("");
            let dst = link.get("target").and_then(Value::as_str).unwrap_or("");
            if matched_ids.contains(src) {
                if let Some(f) = node_files.get(dst) {
                    if !paths.contains(f) {
                        paths.push(f.clone());
                    }
                }
            } else if matched_ids.contains(dst) {
                if let Some(f) = node_files.get(src) {
                    if !paths.contains(f) {
                        paths.push(f.clone());
                    }
                }
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_gitignore_and_boosts_symbol_definitions() {
        let dir = std::env::temp_dir().join(format!("orca-indexer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("generated")).unwrap();
        std::fs::write(dir.join(".gitignore"), "generated/\n*.min.js\n").unwrap();
        std::fs::write(dir.join("generated/secret.rs"), "pub fn compute_invoice_tax() {}").unwrap();
        std::fs::write(dir.join("src/bundle.min.js"), "function compute_invoice_tax() {}").unwrap();
        std::fs::write(
            dir.join("src/billing.rs"),
            "pub struct Invoice {}\n\npub fn compute_invoice_tax(amount: f64) -> f64 {\n    amount * 0.18\n}\n",
        )
        .unwrap();

        let idx = WorkspaceIndex::load_or_update(&dir, std::slice::from_ref(&dir), true);
        assert!(idx.files.contains_key("src/billing.rs"));
        assert!(!idx.files.contains_key("generated/secret.rs"));
        assert!(!idx.files.contains_key("src/bundle.min.js"));
        assert!(WorkspaceIndex::index_path(&dir).is_file());

        let hits = idx.search(&dir, "compute invoice tax", &[], 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].starts_with("src/billing.rs:"));
        assert!(hits[0].contains("compute_invoice_tax"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
