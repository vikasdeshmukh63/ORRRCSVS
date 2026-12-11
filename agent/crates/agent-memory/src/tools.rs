//! The two tools a model uses to reach memory: `memory_search` (read-only, offered in Ask too) and
//! `memory_save` (offered in Agent and Debug).

use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{Tool, ToolContext, ToolError, ToolOutcome, ToolRegistry};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{MemoryEntry, MemoryError, MemoryScope, MemoryStore};

/// Adds `memory_search` and `memory_save` for one user home and chat session.
pub fn register_memory_tools(registry: &mut ToolRegistry, user_home: Option<PathBuf>, session_id: Option<String>) {
    registry.register(Arc::new(MemorySearchTool { user_home: user_home.clone(), session_id: session_id.clone() }));
    registry.register(Arc::new(MemorySaveTool { user_home, session_id }));
}

fn store_for(cx: &ToolContext, user_home: &Option<PathBuf>, session_id: &Option<String>) -> MemoryStore {
    MemoryStore::new(&cx.workspace_root, user_home.clone(), session_id.clone())
}

fn message(error: MemoryError) -> ToolError {
    ToolError::Message(error.to_string())
}

fn scopes_from(names: &[String], store: &MemoryStore) -> Result<Vec<MemoryScope>, ToolError> {
    let available = store.available_scopes();
    if names.is_empty() {
        return Ok(available);
    }
    let mut scopes = Vec::new();
    for name in names {
        let scope = MemoryScope::parse(name).ok_or_else(|| ToolError::Message(format!("unknown memory scope `{name}` (use project, user or task)")))?;
        if available.contains(&scope) && !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    Ok(scopes)
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct MemorySearchTool {
    pub user_home: Option<PathBuf>,
    pub session_id: Option<String>,
}

#[async_trait]
impl Tool for MemorySearchTool {
    fn name(&self) -> &str {
        "memory_search"
    }

    fn description(&self) -> &str {
        "Search saved memory by keywords: project conventions and decisions, user preferences, and notes from this chat. Use it to recall facts saved earlier before asking the user again."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Keywords to look for" },
                "scopes": { "type": "array", "items": { "type": "string", "enum": ["project", "user", "task"] }, "description": "Layers to search; all available layers when omitted" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
            },
            "required": ["query"]
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: SearchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let store = store_for(cx, &self.user_home, &self.session_id);
        let scopes = scopes_from(&args.scopes, &store)?;
        let hits = store.search(&args.query, &scopes, args.limit.unwrap_or(5).clamp(1, 20)).map_err(message)?;
        if hits.is_empty() {
            return Ok(ToolOutcome::ok("No saved memory matches."));
        }
        let mut out = String::new();
        for hit in hits {
            out.push_str(&render_hit(&hit.entry));
            out.push('\n');
        }
        Ok(ToolOutcome::ok(out.trim_end()))
    }
}

fn render_hit(entry: &MemoryEntry) -> String {
    let tags = if entry.tags.is_empty() { String::new() } else { format!(" [{}]", entry.tags.join(", ")) };
    let body: String = entry.body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(600).collect();
    format!("- ({}) {} (id: {}){}\n  {}", entry.scope.as_str(), entry.title, entry.id, tags, body)
}

#[derive(Deserialize)]
struct SaveArgs {
    title: String,
    body: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    scope: Option<String>,
    /// An existing id to overwrite (for example after the user asks to correct a note).
    #[serde(default)]
    id: Option<String>,
}

pub struct MemorySaveTool {
    pub user_home: Option<PathBuf>,
    pub session_id: Option<String>,
}

#[async_trait]
impl Tool for MemorySaveTool {
    fn name(&self) -> &str {
        "memory_save"
    }

    fn description(&self) -> &str {
        "Save a fact, decision or convention for later sessions. Scope `project` is shared by this workspace, `user` by all of the user's workspaces, and `task` is kept for this chat only. Save only durable, non-secret information."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "One line that says what the note is" },
                "body": { "type": "string", "description": "The note itself" },
                "tags": { "type": "array", "items": { "type": "string" } },
                "scope": { "type": "string", "enum": ["project", "user", "task"], "description": "Defaults to project" },
                "id": { "type": "string", "description": "Existing note id to replace" }
            },
            "required": ["title", "body"]
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: SaveArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let scope = match args.scope.as_deref() {
            Some(name) => MemoryScope::parse(name).ok_or_else(|| ToolError::Message(format!("unknown memory scope `{name}`")))?,
            None => MemoryScope::Project,
        };
        let store = store_for(cx, &self.user_home, &self.session_id);
        let entry = store.save(scope, &args.title, &args.body, &args.tags, args.id.as_deref()).map_err(message)?;
        Ok(ToolOutcome::ok(format!("Saved {} memory `{}` (id: {}).", entry.scope.as_str(), entry.title, entry.id)))
    }
}
