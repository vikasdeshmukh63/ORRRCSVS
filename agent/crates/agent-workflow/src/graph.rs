//! Immutable workflow DAG graph (nodes + labeled edges).

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{WorkflowError, WorkflowResult};

/// Node kinds supported by the Phase 7 engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Trigger,
    Action,
    If,
    Switch,
    Loop,
    Parallel,
    Join,
    Delay,
    HumanApproval,
    Set,
}

impl NodeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Trigger => "trigger",
            Self::Action => "action",
            Self::If => "if",
            Self::Switch => "switch",
            Self::Loop => "loop",
            Self::Parallel => "parallel",
            Self::Join => "join",
            Self::Delay => "delay",
            Self::HumanApproval => "human_approval",
            Self::Set => "set",
        }
    }

    pub fn parse(raw: &str) -> WorkflowResult<Self> {
        match raw.trim() {
            "trigger" => Ok(Self::Trigger),
            "action" => Ok(Self::Action),
            "if" => Ok(Self::If),
            "switch" => Ok(Self::Switch),
            "loop" => Ok(Self::Loop),
            "parallel" => Ok(Self::Parallel),
            "join" => Ok(Self::Join),
            "delay" => Ok(Self::Delay),
            "human_approval" => Ok(Self::HumanApproval),
            "set" => Ok(Self::Set),
            other => Err(WorkflowError::InvalidGraph(format!(
                "unknown node kind `{other}`"
            ))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowNode {
    pub id: String,
    pub kind: NodeKind,
    #[serde(default)]
    pub config: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowEdge {
    pub from: String,
    pub to: String,
    /// Branch label for If/Switch (`true`/`false` or case key). Empty = unconditional.
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowGraph {
    pub nodes: Vec<WorkflowNode>,
    pub edges: Vec<WorkflowEdge>,
}

impl WorkflowGraph {
    pub fn parse(json: &Value) -> WorkflowResult<Self> {
        let graph: Self = serde_json::from_value(json.clone())?;
        graph.validate()?;
        Ok(graph)
    }

    pub fn validate(&self) -> WorkflowResult<()> {
        if self.nodes.is_empty() {
            return Err(WorkflowError::InvalidGraph(
                "graph must contain at least one node".into(),
            ));
        }

        let mut ids = HashSet::new();
        let mut triggers = 0usize;
        for node in &self.nodes {
            if node.id.trim().is_empty() {
                return Err(WorkflowError::InvalidGraph(
                    "node id must be non-empty".into(),
                ));
            }
            if !ids.insert(node.id.clone()) {
                return Err(WorkflowError::InvalidGraph(format!(
                    "duplicate node id `{}`",
                    node.id
                )));
            }
            if node.kind == NodeKind::Trigger {
                triggers += 1;
            }
        }
        if triggers != 1 {
            return Err(WorkflowError::InvalidGraph(format!(
                "graph must have exactly one trigger node, found {triggers}"
            )));
        }

        for edge in &self.edges {
            if !ids.contains(&edge.from) {
                return Err(WorkflowError::InvalidGraph(format!(
                    "edge from unknown node `{}`",
                    edge.from
                )));
            }
            if !ids.contains(&edge.to) {
                return Err(WorkflowError::InvalidGraph(format!(
                    "edge to unknown node `{}`",
                    edge.to
                )));
            }
            if edge.from == edge.to {
                return Err(WorkflowError::InvalidGraph(format!(
                    "self-edge on `{}` is not allowed",
                    edge.from
                )));
            }
        }

        // Acyclicity via Kahn (loops are modeled as Loop nodes, not cyclic edges).
        let mut indegree: HashMap<&str, usize> =
            self.nodes.iter().map(|n| (n.id.as_str(), 0usize)).collect();
        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for edge in &self.edges {
            *indegree.get_mut(edge.to.as_str()).unwrap() += 1;
            adj.entry(edge.from.as_str())
                .or_default()
                .push(edge.to.as_str());
        }
        let mut q: VecDeque<&str> = indegree
            .iter()
            .filter(|(_, d)| **d == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut seen = 0usize;
        while let Some(n) = q.pop_front() {
            seen += 1;
            if let Some(nexts) = adj.get(n) {
                for nxt in nexts {
                    let d = indegree.get_mut(*nxt).unwrap();
                    *d -= 1;
                    if *d == 0 {
                        q.push_back(*nxt);
                    }
                }
            }
        }
        if seen != self.nodes.len() {
            return Err(WorkflowError::InvalidGraph(
                "graph contains a cycle".into(),
            ));
        }
        Ok(())
    }

    pub fn node(&self, id: &str) -> Option<&WorkflowNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn trigger_id(&self) -> &str {
        self.nodes
            .iter()
            .find(|n| n.kind == NodeKind::Trigger)
            .map(|n| n.id.as_str())
            .expect("validated graph has a trigger")
    }

    pub fn outbound(&self, from: &str) -> Vec<&WorkflowEdge> {
        self.edges.iter().filter(|e| e.from == from).collect()
    }

    pub fn inbound(&self, to: &str) -> Vec<&WorkflowEdge> {
        self.edges.iter().filter(|e| e.to == to).collect()
    }

    pub fn predecessors(&self, node_id: &str) -> Vec<&str> {
        self.inbound(node_id)
            .into_iter()
            .map(|e| e.from.as_str())
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TriggerSpec {
    #[serde(default = "default_manual")]
    pub kind: String,
    #[serde(default)]
    pub config: Value,
}

fn default_manual() -> String {
    "manual".into()
}

impl Default for TriggerSpec {
    fn default() -> Self {
        Self {
            kind: "manual".into(),
            config: Value::Object(Default::default()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetryPolicy {
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_backoff_ms")]
    pub backoff_ms: u64,
}

fn default_max_attempts() -> u32 {
    1
}
fn default_backoff_ms() -> u64 {
    0
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 1,
            backoff_ms: 0,
        }
    }
}
