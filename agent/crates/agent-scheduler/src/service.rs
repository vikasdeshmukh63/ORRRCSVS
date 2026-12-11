//! Automation scheduler: persists schedules and fires due workflow triggers.

use agent_storage::{AgentStorage, ProjectId, ScheduleId, WorkflowId, now_unix_ms};
use agent_workflow::{StartExecutionRequest, WorkflowEngine};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use crate::cron::CronExpr;
use crate::error::{SchedulerError, SchedulerResult};
use crate::model::{
    ConcurrencyPolicy, CreateScheduleRequest, FireReport, MissedRunPolicy, ScheduleKind,
    ScheduleRecord,
};

/// Timezone-aware (UTC Phase 7) automation scheduler.
#[derive(Clone)]
pub struct SchedulerService {
    storage: AgentStorage,
    workflows: WorkflowEngine,
}

impl SchedulerService {
    pub fn new(storage: AgentStorage, workflows: WorkflowEngine) -> Self {
        Self {
            storage,
            workflows,
        }
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.storage
    }

    pub fn workflows(&self) -> &WorkflowEngine {
        &self.workflows
    }

    pub async fn create_schedule(
        &self,
        request: CreateScheduleRequest,
    ) -> SchedulerResult<ScheduleRecord> {
        let now = now_unix_ms();
        let next = compute_initial_next(&request, now)?;
        let target = json!({
            "workflow_id": request.workflow_id.as_str(),
            "input": request.input,
        });
        let storage = self.storage.clone();
        storage
            .write_tx_err(move |tx| {
                let id = ScheduleId::new();
                tx.execute(
                    "INSERT INTO schedules (
                        id, project_id, name, target_kind, target_spec_json,
                        schedule_kind, cron_or_spec, timezone,
                        concurrency_policy, missed_run_policy, enabled,
                        next_fire_ms, last_fire_ms, last_status,
                        created_at_ms, updated_at_ms
                    ) VALUES (
                        ?1, ?2, ?3, 'workflow', ?4,
                        ?5, ?6, ?7,
                        ?8, ?9, ?10,
                        ?11, NULL, NULL,
                        ?12, ?12
                    )",
                    params![
                        id.as_str(),
                        request.project_id.as_str(),
                        request.name,
                        target.to_string(),
                        request.schedule_kind.as_str(),
                        request.cron_or_spec,
                        request.timezone,
                        request.concurrency_policy.as_str(),
                        request.missed_run_policy.as_str(),
                        if request.enabled { 1 } else { 0 },
                        next,
                        now,
                    ],
                )?;
                load_schedule_tx(tx, &id)?
                    .ok_or_else(|| SchedulerError::Invalid("insert vanished".into()))
            })
            .await
    }

    pub async fn get_schedule(
        &self,
        id: &ScheduleId,
    ) -> SchedulerResult<Option<ScheduleRecord>> {
        let id = id.clone();
        self.storage
            .read_err(move |conn| load_schedule_conn(conn, &id))
            .await
    }

    pub async fn list_due(&self, now_ms: i64) -> SchedulerResult<Vec<ScheduleRecord>> {
        self.storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id FROM schedules
                     WHERE enabled = 1 AND next_fire_ms IS NOT NULL AND next_fire_ms <= ?1
                     ORDER BY next_fire_ms ASC",
                )?;
                let rows = stmt.query_map(params![now_ms], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for row in rows {
                    let id = ScheduleId::from_string(row?)?;
                    if let Some(rec) = load_schedule_conn(conn, &id)? {
                        out.push(rec);
                    }
                }
                Ok(out)
            })
            .await
    }

    /// Fire all due schedules at `now_ms`. Returns per-schedule reports.
    pub async fn tick(&self, now_ms: i64) -> SchedulerResult<Vec<FireReport>> {
        let due = self.list_due(now_ms).await?;
        let mut reports = Vec::new();
        for schedule in due {
            reports.push(self.fire_schedule(&schedule, now_ms).await?);
        }
        Ok(reports)
    }

    async fn fire_schedule(
        &self,
        schedule: &ScheduleRecord,
        now_ms: i64,
    ) -> SchedulerResult<FireReport> {
        let workflow_id = schedule
            .target_spec_json
            .get("workflow_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SchedulerError::Invalid("schedule target missing workflow_id".into()))?;
        let workflow_id = WorkflowId::from_string(workflow_id)?;
        let input = schedule
            .target_spec_json
            .get("input")
            .cloned()
            .unwrap_or_else(|| json!({}));

        // Concurrency: forbid if a prior run is still active for this schedule correlation.
        if schedule.concurrency_policy == ConcurrencyPolicy::Forbid {
            let sid = schedule.id.to_string();
            let active: i64 = self
                .storage
                .read_err(move |conn| -> SchedulerResult<i64> {
                    let count = conn.query_row(
                        "SELECT COUNT(*) FROM workflow_executions
                         WHERE correlation_id = ?1
                           AND status IN ('queued','running','paused','waiting_for_approval')",
                        params![sid],
                        |r| r.get(0),
                    )?;
                    Ok(count)
                })
                .await?;
            if active > 0 {
                // Push next fire forward without starting another run.
                let next = compute_next_fire(schedule, now_ms, /*fired*/ false)?;
                self.persist_fire_result(&schedule.id, now_ms, next, "skipped_concurrency")
                    .await?;
                return Ok(FireReport {
                    schedule_id: schedule.id.clone(),
                    fired_count: 0,
                    skipped: true,
                    execution_ids: vec![],
                    next_fire_ms: next,
                });
            }
        }

        let fire_times = collect_fire_times(schedule, now_ms)?;
        let mut execution_ids = Vec::new();
        for fire_at in &fire_times {
            let mut payload = input.clone();
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("scheduled_fire_ms".into(), json!(fire_at));
                obj.insert("schedule_id".into(), json!(schedule.id.as_str()));
            }
            let exec = self
                .workflows
                .start_and_run(StartExecutionRequest::scheduled(
                    workflow_id.clone(),
                    schedule.id.as_str(),
                    payload,
                ))
                .await?;
            execution_ids.push(exec.id.to_string());
        }

        let next = compute_next_fire(schedule, now_ms, true)?;
        self.persist_fire_result(
            &schedule.id,
            now_ms,
            next,
            if execution_ids.is_empty() {
                "skipped"
            } else {
                "fired"
            },
        )
        .await?;

        Ok(FireReport {
            schedule_id: schedule.id.clone(),
            fired_count: execution_ids.len(),
            skipped: execution_ids.is_empty(),
            execution_ids,
            next_fire_ms: next,
        })
    }

    async fn persist_fire_result(
        &self,
        id: &ScheduleId,
        now_ms: i64,
        next: Option<i64>,
        status: &str,
    ) -> SchedulerResult<()> {
        let storage = self.storage.clone();
        let sid = id.clone();
        let status = status.to_owned();
        storage
            .write_tx_err(move |tx| {
                tx.execute(
                    "UPDATE schedules
                     SET last_fire_ms = ?1, next_fire_ms = ?2, last_status = ?3, updated_at_ms = ?1
                     WHERE id = ?4",
                    params![now_ms, next, status, sid.as_str()],
                )?;
                Ok::<(), SchedulerError>(())
            })
            .await
    }
}

fn compute_initial_next(request: &CreateScheduleRequest, now: i64) -> SchedulerResult<Option<i64>> {
    match request.schedule_kind {
        ScheduleKind::Once => {
            let at = request
                .first_fire_ms
                .or_else(|| request.cron_or_spec.parse().ok())
                .ok_or_else(|| SchedulerError::Invalid("once schedule needs fire time".into()))?;
            Ok(Some(at))
        }
        ScheduleKind::Interval => {
            Ok(Some(request.first_fire_ms.unwrap_or(now)))
        }
        ScheduleKind::Cron => {
            let cron = CronExpr::parse(&request.cron_or_spec)?;
            Ok(cron.next_after(now.saturating_sub(1)))
        }
        ScheduleKind::AfterTask
        | ScheduleKind::Condition
        | ScheduleKind::FileChange
        | ScheduleKind::AppEvent => {
            // Event-driven: no wall-clock next_fire until armed by an adapter.
            Ok(None)
        }
    }
}

fn collect_fire_times(schedule: &ScheduleRecord, now_ms: i64) -> SchedulerResult<Vec<i64>> {
    let Some(due_at) = schedule.next_fire_ms else {
        return Ok(vec![]);
    };
    if due_at > now_ms {
        return Ok(vec![]);
    }

    match schedule.missed_run_policy {
        MissedRunPolicy::Skip => {
            // Skip missed slots: only fire if we're still within the same minute window.
            if now_ms - due_at > 60_000 {
                Ok(vec![])
            } else {
                Ok(vec![due_at])
            }
        }
        MissedRunPolicy::FireOnce => Ok(vec![due_at]),
        MissedRunPolicy::CatchUp => match schedule.schedule_kind {
            ScheduleKind::Interval => {
                let every: i64 = schedule
                    .cron_or_spec
                    .parse()
                    .map_err(|_| SchedulerError::Invalid("interval spec must be ms".into()))?;
                if every <= 0 {
                    return Err(SchedulerError::Invalid("interval must be > 0".into()));
                }
                let mut times = Vec::new();
                let mut t = due_at;
                while t <= now_ms {
                    times.push(t);
                    t += every;
                    if times.len() > 100 {
                        break;
                    }
                }
                Ok(times)
            }
            ScheduleKind::Cron => {
                let cron = CronExpr::parse(&schedule.cron_or_spec)?;
                let mut times = Vec::new();
                let mut t = due_at;
                while t <= now_ms {
                    times.push(t);
                    match cron.next_after(t) {
                        Some(n) => t = n,
                        None => break,
                    }
                    if times.len() > 100 {
                        break;
                    }
                }
                Ok(times)
            }
            _ => Ok(vec![due_at]),
        },
    }
}

fn compute_next_fire(
    schedule: &ScheduleRecord,
    now_ms: i64,
    fired: bool,
) -> SchedulerResult<Option<i64>> {
    match schedule.schedule_kind {
        ScheduleKind::Once => Ok(None),
        ScheduleKind::Interval => {
            let every: i64 = schedule
                .cron_or_spec
                .parse()
                .map_err(|_| SchedulerError::Invalid("interval spec must be ms".into()))?;
            if every <= 0 {
                return Err(SchedulerError::Invalid("interval must be > 0".into()));
            }
            let base = if fired {
                now_ms
            } else {
                schedule.next_fire_ms.unwrap_or(now_ms)
            };
            Ok(Some(base + every))
        }
        ScheduleKind::Cron => {
            let cron = CronExpr::parse(&schedule.cron_or_spec)?;
            Ok(cron.next_after(now_ms))
        }
        ScheduleKind::AfterTask
        | ScheduleKind::Condition
        | ScheduleKind::FileChange
        | ScheduleKind::AppEvent => Ok(None),
    }
}

fn load_schedule_tx(
    tx: &rusqlite::Transaction<'_>,
    id: &ScheduleId,
) -> SchedulerResult<Option<ScheduleRecord>> {
    load_schedule_conn(tx, id)
}

fn load_schedule_conn(
    conn: &Connection,
    id: &ScheduleId,
) -> SchedulerResult<Option<ScheduleRecord>> {
    let row = conn
        .query_row(
            "SELECT id, project_id, name, target_kind, target_spec_json, schedule_kind,
                    cron_or_spec, timezone, concurrency_policy, missed_run_policy, enabled,
                    next_fire_ms, last_fire_ms, last_status, created_at_ms, updated_at_ms
             FROM schedules WHERE id = ?1",
            params![id.as_str()],
            |r| {
                let kind_s: String = r.get(5)?;
                let conc_s: String = r.get(8)?;
                let miss_s: String = r.get(9)?;
                Ok(ScheduleRecord {
                    id: ScheduleId::from_string(r.get::<_, String>(0)?).unwrap(),
                    project_id: ProjectId::from_string(r.get::<_, String>(1)?).unwrap(),
                    name: r.get(2)?,
                    target_kind: r.get(3)?,
                    target_spec_json: serde_json::from_str(&r.get::<_, String>(4)?)
                        .unwrap_or(json!({})),
                    schedule_kind: ScheduleKind::parse(&kind_s).unwrap_or(ScheduleKind::Cron),
                    cron_or_spec: r.get(6)?,
                    timezone: r.get(7)?,
                    concurrency_policy: ConcurrencyPolicy::parse(&conc_s)
                        .unwrap_or(ConcurrencyPolicy::Forbid),
                    missed_run_policy: MissedRunPolicy::parse(&miss_s)
                        .unwrap_or(MissedRunPolicy::FireOnce),
                    enabled: r.get::<_, i64>(10)? != 0,
                    next_fire_ms: r.get(11)?,
                    last_fire_ms: r.get(12)?,
                    last_status: r.get(13)?,
                    created_at_ms: r.get(14)?,
                    updated_at_ms: r.get(15)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}
