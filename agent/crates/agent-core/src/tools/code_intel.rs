//! Code Intelligence tools (Phase 3 — Section 2C & Section 5):
//! - `read_diagnostics`: live compiler/LSP diagnostics from `IdeHostBridge` + workspace JSON/conflict checks
//! - `find_symbol`: language-aware symbol definition search (Rust, TS/JS, Python, Go, Java)
//! - `find_references`: workspace-wide identifier usage & call-site search
//! - `analyze_imports`: outgoing module imports & incoming dependents graph for a target file

use std::path::Path;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

const SKIP_DIRS: &[&str] = &["node_modules", ".git", "target", "target-agent", "upstream", ".orca", "graphify-out", "dist", "build"];

fn should_visit_dir(name: &str) -> bool {
    !SKIP_DIRS.contains(&name)
}

fn is_source_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "java" | "json" | "css" | "html" | "md" | "toml"
    )
}

fn rel_slash(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
        .replace('\\', "/")
}

// -----------------------------------------------------------------------------
// 1. read_diagnostics
// -----------------------------------------------------------------------------

pub struct ReadDiagnosticsTool;

#[async_trait]
impl Tool for ReadDiagnosticsTool {
    fn name(&self) -> &str {
        "read_diagnostics"
    }

    fn description(&self) -> &str {
        "Read live compiler, linter, and language-server diagnostics (errors and warnings) in the workspace or for a specific file."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target_file": {
                    "type": "string",
                    "description": "Optional workspace-relative file path to filter diagnostics."
                },
                "errors_only": {
                    "type": "boolean",
                    "description": "When true, omit warnings/hints and return only errors."
                }
            }
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let target = arguments
            .get("target_file")
            .or_else(|| arguments.get("path"))
            .and_then(Value::as_str);
        let errors_only = arguments.get("errors_only").and_then(Value::as_bool).unwrap_or(false);

        let mut lines = Vec::new();
        if let Some(bridge) = &cx.host_bridge {
            for diag in bridge.diagnostics(target) {
                if errors_only && diag.severity != crate::host::DiagnosticSeverity::Error {
                    continue;
                }
                let src = diag.source.as_deref().map(|s| format!(" ({s})")).unwrap_or_default();
                lines.push(format!(
                    "[{}]{} {}:{}:{} — {}",
                    diag.severity.label(),
                    src,
                    diag.file,
                    diag.line,
                    diag.column,
                    diag.message
                ));
            }
        }

        // Also scan target file (or modified files) for conflict markers / malformed JSON when running headless.
        if let Some(rel) = target {
            let full = cx.ensure_inside_workspace(Path::new(rel))?;
            if full.is_file() {
                if let Ok(text) = tokio::fs::read_to_string(&full).await {
                    for (i, line) in text.lines().enumerate() {
                        if line.starts_with("<<<<<<< ") || line.starts_with(">>>>>>> ") {
                            lines.push(format!("[ERROR] {}:{}:1 — Unresolved merge conflict marker", rel, i + 1));
                        }
                    }
                    if full.extension().and_then(|e| e.to_str()) == Some("json") {
                        if let Err(err) = serde_json::from_str::<Value>(&text) {
                            lines.push(format!("[ERROR] {rel}:1:1 — Invalid JSON: {err}"));
                        }
                    }
                }
            }
        }

        if lines.is_empty() {
            Ok(ToolOutcome::ok("No diagnostics reported."))
        } else {
            lines.truncate(100);
            Ok(ToolOutcome::ok(lines.join("\n")))
        }
    }
}

// -----------------------------------------------------------------------------
// 2. find_symbol (Go to definition / Find symbol)
// -----------------------------------------------------------------------------

pub struct FindSymbolTool;

#[async_trait]
impl Tool for FindSymbolTool {
    fn name(&self) -> &str {
        "find_symbol"
    }

    fn description(&self) -> &str {
        "Find symbol definitions (functions, structs, traits, enums, classes, interfaces, types, constants) by name across Rust, TypeScript/JavaScript, Python, Go, and Java files."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "symbol": {
                    "type": "string",
                    "description": "Exact or partial symbol name to locate (e.g. `AgentLoop`, `parse_openai_models`)."
                },
                "exact": {
                    "type": "boolean",
                    "description": "Require exact identifier match (default true)."
                }
            },
            "required": ["symbol"]
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let sym = arguments
            .get("symbol")
            .or_else(|| arguments.get("name"))
            .or_else(|| arguments.get("query"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if sym.is_empty() {
            return Err(ToolError::Message("`symbol` must not be empty".into()));
        }
        let exact = arguments.get("exact").and_then(Value::as_bool).unwrap_or(true);
        let root = cx.workspace_root.clone();

        let hits = tokio::task::spawn_blocking(move || search_symbol_definitions(&root, &sym, exact))
            .await
            .map_err(|e| ToolError::Message(e.to_string()))??;

        if hits.is_empty() {
            Ok(ToolOutcome::ok(format!("No symbol definitions found for `{}`.", arguments["symbol"].as_str().unwrap_or(""))))
        } else {
            Ok(ToolOutcome::ok(hits.join("\n")))
        }
    }
}

fn search_symbol_definitions(root: &Path, sym: &str, exact: bool) -> Result<Vec<String>, ToolError> {
    let escaped = regex::escape(sym);
    let name_pat = if exact {
        format!(r"{escaped}\b")
    } else {
        format!(r"\w*{escaped}\w*")
    };
    let pattern = format!(
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+|export\s+|default\s+|static\s+|abstract\s+)*(?:fn|struct|enum|trait|type|mod|const|static|class|interface|function|def|func)\s+{name_pat}"
    );
    let re = Regex::new(&pattern).map_err(|e| ToolError::Message(e.to_string()))?;

    let mut results = Vec::new();
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !e.file_type().is_dir() || should_visit_dir(&e.file_name().to_string_lossy()))
        .flatten()
    {
        if !entry.file_type().is_file() || !is_source_file(entry.path()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        for (idx, line) in text.lines().enumerate() {
            if re.is_match(line) {
                results.push(format!("{}:{}: {}", rel_slash(root, entry.path()), idx + 1, line.trim()));
                if results.len() >= 60 {
                    return Ok(results);
                }
            }
        }
    }
    Ok(results)
}

// -----------------------------------------------------------------------------
// 3. find_references (Search usages / Find references)
// -----------------------------------------------------------------------------

pub struct FindReferencesTool;

#[async_trait]
impl Tool for FindReferencesTool {
    fn name(&self) -> &str {
        "find_references"
    }

    fn description(&self) -> &str {
        "Find all identifier usages, call sites, and imports of a symbol across the workspace."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "symbol": {
                    "type": "string",
                    "description": "Identifier to find references for."
                },
                "include_glob": {
                    "type": "string",
                    "description": "Optional path substring or extension filter (e.g. `.rs`, `src/workbench`)."
                }
            },
            "required": ["symbol"]
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let sym = arguments
            .get("symbol")
            .or_else(|| arguments.get("query"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if sym.is_empty() {
            return Err(ToolError::Message("`symbol` must not be empty".into()));
        }
        let filter = arguments.get("include_glob").and_then(Value::as_str).map(str::to_owned);
        let root = cx.workspace_root.clone();

        let hits = tokio::task::spawn_blocking(move || -> Result<Vec<String>, ToolError> {
            let re = Regex::new(&format!(r"\b{}\b", regex::escape(&sym))).map_err(|e| ToolError::Message(e.to_string()))?;
            let mut out = Vec::new();
            for entry in WalkDir::new(&root)
                .into_iter()
                .filter_entry(|e| !e.file_type().is_dir() || should_visit_dir(&e.file_name().to_string_lossy()))
                .flatten()
            {
                if !entry.file_type().is_file() || !is_source_file(entry.path()) {
                    continue;
                }
                let rel = rel_slash(&root, entry.path());
                if let Some(ref f) = filter {
                    if !rel.contains(f.trim_start_matches('*')) {
                        continue;
                    }
                }
                let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
                for (idx, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        let snippet: String = line.trim().chars().take(140).collect();
                        out.push(format!("{rel}:{}: {snippet}", idx + 1));
                        if out.len() >= 100 {
                            return Ok(out);
                        }
                    }
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| ToolError::Message(e.to_string()))??;

        if hits.is_empty() {
            Ok(ToolOutcome::ok("No references found."))
        } else {
            Ok(ToolOutcome::ok(hits.join("\n")))
        }
    }
}

// -----------------------------------------------------------------------------
// 4. analyze_imports (Analyze imports & module dependencies)
// -----------------------------------------------------------------------------

pub struct AnalyzeImportsTool;

#[async_trait]
impl Tool for AnalyzeImportsTool {
    fn name(&self) -> &str {
        "analyze_imports"
    }

    fn description(&self) -> &str {
        "Inspect outgoing imports/dependencies of `target_file` and find incoming files in the workspace that import or declare it."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target_file": {
                    "type": "string",
                    "description": "Workspace-relative path to analyze (e.g. `agent/crates/agent-core/src/loop_.rs`)."
                }
            },
            "required": ["target_file"]
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let rel = arguments
            .get("target_file")
            .or_else(|| arguments.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if rel.is_empty() {
            return Err(ToolError::Message("`target_file` is required".into()));
        }
        let full = cx.ensure_inside_workspace(Path::new(&rel))?;
        let text = tokio::fs::read_to_string(&full)
            .await
            .map_err(|e| ToolError::Message(format!("cannot read `{rel}`: {e}")))?;

        let outgoing: Vec<String> = text
            .lines()
            .enumerate()
            .filter_map(|(idx, line)| {
                let t = line.trim();
                let is_imp = t.starts_with("use ")
                    || t.starts_with("pub use ")
                    || t.starts_with("mod ")
                    || t.starts_with("pub mod ")
                    || t.starts_with("import ")
                    || t.starts_with("export ") && t.contains(" from ")
                    || t.starts_with("from ") && t.contains(" import ")
                    || t.contains("require(");
                is_imp.then(|| format!("  L{}: {}", idx + 1, t))
            })
            .take(60)
            .collect();

        let stem = full.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
        let root = cx.workspace_root.clone();
        let rel_clone = rel.clone();
        let incoming = if stem.is_empty() || stem == "mod" || stem == "lib" || stem == "index" || stem == "main" {
            Vec::new()
        } else {
            tokio::task::spawn_blocking(move || {
                let re = Regex::new(&format!(r"(?:use|mod|import|from|require).*?\b{}\b", regex::escape(&stem))).ok();
                let mut dependents = Vec::new();
                let Some(re) = re else { return dependents };
                for entry in WalkDir::new(&root)
                    .into_iter()
                    .filter_entry(|e| !e.file_type().is_dir() || should_visit_dir(&e.file_name().to_string_lossy()))
                    .flatten()
                {
                    if !entry.file_type().is_file() || !is_source_file(entry.path()) {
                        continue;
                    }
                    let candidate_rel = rel_slash(&root, entry.path());
                    if candidate_rel == rel_clone {
                        continue;
                    }
                    let Ok(body) = std::fs::read_to_string(entry.path()) else { continue };
                    for (idx, line) in body.lines().enumerate() {
                        if re.is_match(line) {
                            dependents.push(format!("  {candidate_rel}:{}: {}", idx + 1, line.trim()));
                            break;
                        }
                    }
                    if dependents.len() >= 40 {
                        break;
                    }
                }
                dependents
            })
            .await
            .unwrap_or_default()
        };

        let mut report = format!("## Dependency Map for `{rel}`\n\n### Outgoing Imports ({})\n", outgoing.len());
        if outgoing.is_empty() {
            report.push_str("  (none)\n");
        } else {
            report.push_str(&outgoing.join("\n"));
            report.push('\n');
        }
        report.push_str(&format!("\n### Incoming Importers / Dependents ({})\n", incoming.len()));
        if incoming.is_empty() {
            report.push_str("  (none detected or barrel file)\n");
        } else {
            report.push_str(&incoming.join("\n"));
            report.push('\n');
        }
        Ok(ToolOutcome::ok(report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::AgentMode;

    #[tokio::test]
    async fn find_symbol_and_imports_work_on_rust_files() {
        let dir = std::env::temp_dir().join(format!("orca-ci-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/engine.rs"), "pub struct HyperEngine {\n    pub speed: usize,\n}\n").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "mod engine;\nuse crate::engine::HyperEngine;\npub fn boot() -> HyperEngine { HyperEngine { speed: 1 } }\n").unwrap();

        let cx = ToolContext::new(&dir, AgentMode::Ask);
        let sym = FindSymbolTool.call(json!({ "symbol": "HyperEngine" }), &cx).await.unwrap();
        assert!(sym.content.contains("src/engine.rs:1:"));

        let refs = FindReferencesTool.call(json!({ "symbol": "HyperEngine" }), &cx).await.unwrap();
        assert!(refs.content.contains("src/lib.rs:2:"));
        assert!(refs.content.contains("src/lib.rs:3:"));

        let imps = AnalyzeImportsTool.call(json!({ "target_file": "src/engine.rs" }), &cx).await.unwrap();
        assert!(imps.content.contains("src/lib.rs"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
