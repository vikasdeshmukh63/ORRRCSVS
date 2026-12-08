//! Schedule records and fire policies.

use agent_storage::{ProjectId, ScheduleId, WorkflowId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    Once,
    Interval,
    Cron,
    AfterTask,
    Condition,
    FileChange,
    AppEvent,
}

impl ScheduleKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Interval => "interval",
            Self::Cron => "cron",
            Self::AfterTask => "after_task",
            Self::Condition => "condition",
            Self::FileChange => "file_change",
            Self::AppEvent => "app_event",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "once" => Some(Self::Once),
            "interval" => Some(Self::Interval),
            "cron" => Some(Self::Cron),
            "after_task" => Some(Self::AfterTask),
            "condition" => Some(Self::Condition),
            "file_change" => Some(Self::FileChange),
            "app_event" => Some(Self::AppEvent),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyPolicy {
    Allow,
    Forbid,
    Replace,
}

impl ConcurrencyPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Forbid => "forbid",
            Self::Replace => "replace",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "allow" => Some(Self::Allow),
            "forbid" => Some(Self::Forbid),
            "replace" => Some(Self::Replace),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissedRunPolicy {
    Skip,
    FireOnce,
    CatchUp,
}

impl MissedRunPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::FireOnce => "fire_once",
            Self::CatchUp => "catch_up",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "skip" => Some(Self::Skip),
            "fire_once" => Some(Self::FireOnce),
            "catch_up" => Some(Self::CatchUp),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub id: ScheduleId,
    pub project_id: ProjectId,
    pub name: String,
    pub target_kind: String,
    pub target_spec_json: Value,
    pub schedule_kind: ScheduleKind,
    pub cron_or_spec: String,
    pub timezone: String,
    pub concurrency_policy: ConcurrencyPolicy,
    pub missed_run_policy: MissedRunPolicy,
    pub enabled: bool,
    pub next_fire_ms: Option<i64>,
    pub last_fire_ms: Option<i64>,
    pub last_status: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct CreateScheduleRequest {
    pub project_id: ProjectId,
    pub name: String,
    pub workflow_id: WorkflowId,
    pub schedule_kind: ScheduleKind,
    pub cron_or_spec: String,
    pub timezone: String,
    pub concurrency_policy: ConcurrencyPolicy,
    pub missed_run_policy: MissedRunPolicy,
    pub input: Value,
    pub enabled: bool,
    /// Absolute epoch ms for Once, or first fire hint for others.
    pub first_fire_ms: Option<i64>,
}

impl CreateScheduleRequest {
    pub fn cron(
        project_id: ProjectId,
        name: impl Into<String>,
        workflow_id: WorkflowId,
        cron: impl Into<String>,
    ) -> Self {
        Self {
            project_id,
            name: name.into(),
            workflow_id,
            schedule_kind: ScheduleKind::Cron,
            cron_or_spec: cron.into(),
            timezone: "UTC".into(),
            concurrency_policy: ConcurrencyPolicy::Forbid,
            missed_run_policy: MissedRunPolicy::FireOnce,
            input: serde_json::json!({}),
            enabled: true,
            first_fire_ms: None,
        }
    }

    pub fn interval(
        project_id: ProjectId,
        name: impl Into<String>,
        workflow_id: WorkflowId,
        every_ms: i64,
        first_fire_ms: i64,
    ) -> Self {
        Self {
            project_id,
            name: name.into(),
            workflow_id,
            schedule_kind: ScheduleKind::Interval,
            cron_or_spec: every_ms.to_string(),
            timezone: "UTC".into(),
            concurrency_policy: ConcurrencyPolicy::Forbid,
            missed_run_policy: MissedRunPolicy::FireOnce,
            input: serde_json::json!({}),
            enabled: true,
            first_fire_ms: Some(first_fire_ms),
        }
    }

    pub fn once(
        project_id: ProjectId,
        name: impl Into<String>,
        workflow_id: WorkflowId,
        fire_at_ms: i64,
    ) -> Self {
        Self {
            project_id,
            name: name.into(),
            workflow_id,
            schedule_kind: ScheduleKind::Once,
            cron_or_spec: fire_at_ms.to_string(),
            timezone: "UTC".into(),
            concurrency_policy: ConcurrencyPolicy::Forbid,
            missed_run_policy: MissedRunPolicy::FireOnce,
            input: serde_json::json!({}),
            enabled: true,
            first_fire_ms: Some(fire_at_ms),
        }
    }
}

#[derive(Clone, Debug)]
pub struct FireReport {
    pub schedule_id: ScheduleId,
    pub fired_count: usize,
    pub skipped: bool,
    pub execution_ids: Vec<String>,
    pub next_fire_ms: Option<i64>,
}
