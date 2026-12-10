//! A plan is a list of subtasks with dependencies. The planner writes it as JSON; this module reads and checks it.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::lease::normalize_path;
use crate::role::AgentRole;

/// Most subtasks one plan may hold.
pub const MAX_TASKS: usize = 12;

const MAX_ID_LEN: usize = 40;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubTask {
    pub id: String,
    pub role: AgentRole,
    pub title: String,
    /// Self-contained instruction for the member.
    pub instruction: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Workspace-relative files or folders this subtask may change. It can change nothing else.
    #[serde(default)]
    pub write_paths: Vec<String>,
    /// Overrides the role's model for this subtask.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("the plan has no tasks")]
    Empty,
    #[error("a plan has at most {MAX_TASKS} tasks, got {0}")]
    TooMany(usize),
    #[error("task id `{0}` must be 1 to {MAX_ID_LEN} lowercase letters, digits, `-` or `_`")]
    BadId(String),
    #[error("task id `{0}` is used twice")]
    Duplicate(String),
    #[error("task `{task}` depends on unknown task `{dep}`")]
    UnknownDependency { task: String, dep: String },
    #[error("task `{0}` depends on itself")]
    SelfDependency(String),
    #[error("tasks depend on each other in a cycle: {0}")]
    Cycle(String),
    #[error("task `{task}` names a path outside the workspace: `{path}`")]
    BadPath { task: String, path: String },
    #[error("could not read the plan: {0}")]
    Parse(String),
    #[error("the planner did not finish: {0}")]
    Planner(String),
}

/// Checks a plan: size, ids, dependencies (known, not self, acyclic) and write paths (inside the workspace).
/// Returns the plan with its write paths in canonical form.
pub fn validate_plan(tasks: &[SubTask]) -> Result<Vec<SubTask>, PlanError> {
    if tasks.is_empty() {
        return Err(PlanError::Empty);
    }
    if tasks.len() > MAX_TASKS {
        return Err(PlanError::TooMany(tasks.len()));
    }
    let mut ids: HashSet<&str> = HashSet::new();
    for task in tasks {
        if !valid_id(&task.id) {
            return Err(PlanError::BadId(task.id.clone()));
        }
        if !ids.insert(task.id.as_str()) {
            return Err(PlanError::Duplicate(task.id.clone()));
        }
    }
    let mut checked = Vec::with_capacity(tasks.len());
    for task in tasks {
        for dep in &task.depends_on {
            if dep == &task.id {
                return Err(PlanError::SelfDependency(task.id.clone()));
            }
            if !ids.contains(dep.as_str()) {
                return Err(PlanError::UnknownDependency { task: task.id.clone(), dep: dep.clone() });
            }
        }
        let mut write_paths = Vec::new();
        for path in &task.write_paths {
            let normalized = normalize_path(path).ok_or_else(|| PlanError::BadPath { task: task.id.clone(), path: path.clone() })?;
            if !write_paths.contains(&normalized) {
                write_paths.push(normalized);
            }
        }
        checked.push(SubTask { write_paths, ..task.clone() });
    }
    if let Some(cycle) = find_cycle(&checked) {
        return Err(PlanError::Cycle(cycle.join(" -> ")));
    }
    Ok(checked)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Depth-first search; returns one cycle as a list of ids, closed on its first id.
fn find_cycle(tasks: &[SubTask]) -> Option<Vec<String>> {
    let deps: HashMap<&str, &[String]> = tasks.iter().map(|task| (task.id.as_str(), task.depends_on.as_slice())).collect();
    let mut done: HashSet<&str> = HashSet::new();
    for task in tasks {
        let mut stack: Vec<&str> = Vec::new();
        if let Some(cycle) = visit(task.id.as_str(), &deps, &mut stack, &mut done) {
            return Some(cycle);
        }
    }
    None
}

fn visit<'a>(id: &'a str, deps: &HashMap<&'a str, &'a [String]>, stack: &mut Vec<&'a str>, done: &mut HashSet<&'a str>) -> Option<Vec<String>> {
    if done.contains(id) {
        return None;
    }
    if let Some(start) = stack.iter().position(|item| *item == id) {
        let mut cycle: Vec<String> = stack[start..].iter().map(|item| (*item).to_owned()).collect();
        cycle.push(id.to_owned());
        return Some(cycle);
    }
    stack.push(id);
    for dep in deps.get(id).copied().unwrap_or(&[]) {
        if let Some(cycle) = visit(dep.as_str(), deps, stack, done) {
            return Some(cycle);
        }
    }
    stack.pop();
    done.insert(id);
    None
}

/// Reads a plan from a planner's reply: a ```` ```json ```` block, or the first JSON object in the text.
/// Accepts `{"tasks": [...]}` or a bare array. The result is validated.
pub fn parse_plan(text: &str) -> Result<Vec<SubTask>, PlanError> {
    let json = plan_json(text).ok_or_else(|| PlanError::Parse("no JSON object in the reply".into()))?;
    let value: serde_json::Value = serde_json::from_str(json).map_err(|error| PlanError::Parse(error.to_string()))?;
    let tasks_value = match value {
        serde_json::Value::Array(_) => value,
        other => other.get("tasks").cloned().ok_or_else(|| PlanError::Parse("the object has no `tasks` array".into()))?,
    };
    let tasks: Vec<SubTask> = serde_json::from_value(tasks_value).map_err(|error| PlanError::Parse(error.to_string()))?;
    validate_plan(&tasks)
}

fn plan_json(text: &str) -> Option<&str> {
    if let Some(start) = text.find("```json") {
        let after = &text[start + "```json".len()..];
        if let Some(end) = after.find("```") {
            return Some(after[..end].trim());
        }
    }
    let start = text.find(['{', '['])?;
    let end = text.rfind(['}', ']'])?;
    (end > start).then(|| &text[start..=end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, deps: &[&str]) -> SubTask {
        SubTask {
            id: id.into(),
            role: AgentRole::Research,
            title: id.into(),
            instruction: "do it".into(),
            depends_on: deps.iter().map(|dep| (*dep).to_owned()).collect(),
            write_paths: Vec::new(),
            model: None,
        }
    }

    #[test]
    fn reads_a_fenced_plan_and_canonicalizes_paths() {
        let reply = "Here is the plan:\n```json\n{\"tasks\": [{\"id\": \"api\", \"role\": \"backend\", \"title\": \"API\", \"instruction\": \"add it\", \"write_paths\": [\"./src/api/\"]}]}\n```\nGood luck.";
        let tasks = parse_plan(reply).expect("plan");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].role, AgentRole::Backend);
        assert_eq!(tasks[0].write_paths, vec!["src/api".to_owned()]);
        assert!(tasks[0].depends_on.is_empty());
    }

    #[test]
    fn a_bare_array_and_an_unfenced_object_are_plans_too() {
        assert!(parse_plan("[{\"id\":\"a\",\"role\":\"research\",\"title\":\"A\",\"instruction\":\"x\"}]").is_ok());
        assert!(parse_plan("Plan: {\"tasks\":[{\"id\":\"a\",\"role\":\"reviewer\",\"title\":\"A\",\"instruction\":\"x\"}]} done").is_ok());
    }

    #[test]
    fn broken_plans_are_refused_with_the_reason() {
        assert_eq!(validate_plan(&[]), Err(PlanError::Empty));
        assert_eq!(validate_plan(&[task("a", &[]), task("a", &[])]), Err(PlanError::Duplicate("a".into())));
        assert_eq!(validate_plan(&[task("Bad Id", &[])]), Err(PlanError::BadId("Bad Id".into())));
        assert_eq!(validate_plan(&[task("a", &["zzz"])]), Err(PlanError::UnknownDependency { task: "a".into(), dep: "zzz".into() }));
        assert_eq!(validate_plan(&[task("a", &["a"])]), Err(PlanError::SelfDependency("a".into())));
        let cycle = validate_plan(&[task("a", &["b"]), task("b", &["a"])]);
        assert!(matches!(cycle, Err(PlanError::Cycle(_))), "{cycle:?}");
        let many: Vec<SubTask> = (0..=MAX_TASKS).map(|i| task(&format!("t{i}"), &[])).collect();
        assert_eq!(validate_plan(&many), Err(PlanError::TooMany(MAX_TASKS + 1)));
        let mut escaping = task("a", &[]);
        escaping.write_paths = vec!["../outside".into()];
        assert!(matches!(validate_plan(&[escaping]), Err(PlanError::BadPath { .. })));
    }
}
