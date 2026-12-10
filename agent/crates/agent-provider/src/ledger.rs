use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::types::ProviderResult;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpendRecord {
    pub provider: String,
    pub tool_id: String,
    pub timestamp_unix_ms: u64,
    pub success: bool,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default)]
    pub actual_cost_usd: Option<f64>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub error_code: Option<String>,
}

/// Append-only JSONL spend ledger under `.orca/providers/<id>/usage.jsonl`.
pub struct SpendLedger {
    path: PathBuf,
    lock: Mutex<()>,
}

impl SpendLedger {
    pub fn open(path: impl Into<PathBuf>) -> ProviderResult<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !path.exists() {
            File::create(&path)?;
        }
        Ok(Self {
            path,
            lock: Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, record: &SpendRecord) -> ProviderResult<()> {
        let _guard = self.lock.lock().expect("spend ledger");
        let mut file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        serde_json::to_writer(&mut file, record)?;
        file.write_all(b"\n")?;
        Ok(())
    }

    pub fn records(&self) -> ProviderResult<Vec<SpendRecord>> {
        let _guard = self.lock.lock().expect("spend ledger");
        let file = File::open(&self.path)?;
        let mut out = Vec::new();
        for line in BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(row) = serde_json::from_str(&line) {
                out.push(row);
            }
        }
        Ok(out)
    }

    fn cost_of(record: &SpendRecord) -> f64 {
        if !record.success {
            return 0.0;
        }
        record.actual_cost_usd.or(record.estimated_cost_usd).unwrap_or(0.0)
    }

    pub fn spent_total(&self, provider: &str) -> f64 {
        self.records()
            .unwrap_or_default()
            .iter()
            .filter(|r| r.provider == provider)
            .map(Self::cost_of)
            .sum()
    }

    pub fn spent_task(&self, provider: &str, task_id: &str) -> f64 {
        self.records()
            .unwrap_or_default()
            .iter()
            .filter(|r| r.provider == provider && r.task_id.as_deref() == Some(task_id))
            .map(Self::cost_of)
            .sum()
    }

    pub fn spent_today(&self, provider: &str) -> f64 {
        let now = now_ms();
        let day_start = now - (now % 86_400_000);
        self.records()
            .unwrap_or_default()
            .iter()
            .filter(|r| r.provider == provider && r.timestamp_unix_ms >= day_start)
            .map(Self::cost_of)
            .sum()
    }

    pub fn spent_month(&self, provider: &str) -> f64 {
        // Approximate: last 30 days rolling window (UTC ms).
        let cutoff = now_ms().saturating_sub(30 * 86_400_000);
        self.records()
            .unwrap_or_default()
            .iter()
            .filter(|r| r.provider == provider && r.timestamp_unix_ms >= cutoff)
            .map(Self::cost_of)
            .sum()
    }
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
