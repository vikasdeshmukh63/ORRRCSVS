//! `todo_write`: the agent's task list for a run, as in Cursor. The host shows it as a checklist.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolError, ToolOutcome};
use crate::loop_::AgentEvent;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    /// `pending`, `in_progress`, `completed` or `cancelled`.
    pub status: String,
}

#[derive(Debug, Deserialize)]
struct TodoArgs {
    #[serde(default)]
    merge: bool,
    todos: Vec<TodoPatch>,
}

#[derive(Debug, Deserialize)]
struct TodoPatch {
    id: Value,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

const STATUSES: &[&str] = &["pending", "in_progress", "completed", "cancelled"];

pub struct TodoWriteTool;

/// The list as Markdown task items.
pub fn todo_markdown(items: &[TodoItem]) -> String {
    items
        .iter()
        .map(|item| match item.status.as_str() {
            "completed" => format!("- [x] {}", item.content),
            "cancelled" => format!("- [x] ~~{}~~", item.content),
            "in_progress" => format!("- [ ] **{}**", item.content),
            _ => format!("- [ ] {}", item.content),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn id_text(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "todo_write"
    }

    fn description(&self) -> &str {
        "Create and update a task list for the current work. Use it for tasks with three or more steps: write the steps, mark one in_progress \
         as you start it and completed as soon as it is done. With merge true, items are updated by id and new ones added; otherwise the list is replaced. \
         Skip it for simple one-step requests."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "merge": { "type": "boolean", "description": "Update the existing list by id instead of replacing it" },
                "todos": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "content": { "type": "string", "description": "The task" },
                            "status": { "type": "string", "enum": STATUSES }
                        },
                        "required": ["id"]
                    }
                }
            },
            "required": ["todos"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let arguments = super::coerce_tool_arguments(arguments);
        let args: TodoArgs = match serde_json::from_value(arguments) {
            Ok(args) => args,
            Err(error) => {
                // Soft outcome: text-protocol models keep retrying red errors and stall the turn.
                return Ok(ToolOutcome::ok(format!(
                    "todo_write could not parse arguments ({error}). Resend with merge as a boolean \
                     (true/false, not a string) and todos as a JSON array of {{id, content, status}} objects."
                )));
            }
        };
        for patch in &args.todos {
            if let Some(status) = &patch.status {
                if !STATUSES.contains(&status.as_str()) {
                    return Ok(ToolOutcome::ok(format!(
                        "unknown status `{status}`; use one of {}. Todo list unchanged.",
                        STATUSES.join(", ")
                    )));
                }
            }
        }
        let items = {
            let mut list = cx.todos.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if !args.merge {
                list.clear();
            }
            for patch in args.todos {
                let id = id_text(&patch.id);
                match list.iter_mut().find(|item| item.id == id) {
                    Some(item) => {
                        if let Some(content) = patch.content {
                            item.content = content;
                        }
                        if let Some(status) = patch.status {
                            item.status = status;
                        }
                    }
                    None => list.push(TodoItem { id, content: patch.content.unwrap_or_default(), status: patch.status.unwrap_or_else(|| "pending".into()) }),
                }
            }
            list.clone()
        };
        if let Some(events) = &cx.events {
            let _ = events.send(AgentEvent::Todos { items: items.clone() });
        }
        Ok(ToolOutcome::ok(format!("todo list updated:\n{}", todo_markdown(&items))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn merge_updates_by_id_and_replace_starts_over() {
        let cx = ToolContext::new(std::env::temp_dir(), crate::mode::AgentMode::Agent);
        TodoWriteTool.call(json!({ "todos": [{ "id": "1", "content": "Read", "status": "in_progress" }, { "id": 2, "content": "Edit" }] }), &cx).await.unwrap();
        let outcome = TodoWriteTool.call(json!({ "merge": true, "todos": [{ "id": "1", "status": "completed" }] }), &cx).await.unwrap();
        assert_eq!(outcome.content, "todo list updated:\n- [x] Read\n- [ ] Edit");
        TodoWriteTool.call(json!({ "todos": [{ "id": "a", "content": "Only" }] }), &cx).await.unwrap();
        assert_eq!(cx.todos.lock().unwrap().len(), 1);
        let bad = TodoWriteTool.call(json!({ "todos": [{ "id": "a", "status": "done" }] }), &cx).await.unwrap();
        assert!(bad.content.contains("unknown status"), "{}", bad.content);
    }

    #[tokio::test]
    async fn accepts_stringified_merge_and_todos_from_text_protocol() {
        let cx = ToolContext::new(std::env::temp_dir(), crate::mode::AgentMode::Agent);
        let outcome = TodoWriteTool
            .call(
                json!({
                    "merge": "false",
                    "todos": "[{\"id\": \"1\", \"content\": \"Read remaining frontend files\", \"status\": \"in_progress\"}]"
                }),
                &cx,
            )
            .await
            .unwrap();
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("Read remaining"), "{}", outcome.content);
        assert_eq!(cx.todos.lock().unwrap().len(), 1);

        let merged = TodoWriteTool
            .call(json!({ "merge": "true", "todos": [{ "id": "1", "status": "completed" }] }), &cx)
            .await
            .unwrap();
        assert!(!merged.is_error, "{}", merged.content);
        assert!(merged.content.contains("[x] Read remaining"), "{}", merged.content);
    }
}
