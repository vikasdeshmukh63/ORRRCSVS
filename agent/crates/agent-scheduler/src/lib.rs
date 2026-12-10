//! ORRRCSVS Agent OS automation scheduler (`agent-scheduler`, Phase 7):
//! - Cron / interval / once wall-clock triggers persisted in `schedules`
//! - Missed-run policies (`skip`, `fire_once`, `catch_up`) and concurrency (`allow`/`forbid`/`replace`)
//! - Fires durable workflow executions via `agent-workflow` with schedule correlation ids

#![forbid(unsafe_code)]

mod cron;
mod error;
mod model;
mod service;

pub use cron::CronExpr;
pub use error::{SchedulerError, SchedulerResult};
pub use model::{
    ConcurrencyPolicy, CreateScheduleRequest, FireReport, MissedRunPolicy, ScheduleKind,
    ScheduleRecord,
};
pub use service::SchedulerService;
