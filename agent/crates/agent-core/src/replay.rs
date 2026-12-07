//! Deterministic trace replay (Phase 6): a run's JSONL trace reduced to the lines that must not change between runs.
//!
//! Timestamps, durations and execution ids are left out, so the same mock run gives the same text every time. A golden
//! file holds that text; a test fails when a change alters the order of states, the tools that ran, or what they returned.

use std::path::Path;

use crate::runtime::TraceRecord;

/// How much of a tool's result the trace keeps for comparison.
const DETAIL_CHARS: usize = 160;

/// The canonical text of `records`: one line per state change or tool result.
pub fn canonical_trace(records: &[TraceRecord]) -> String {
    records
        .iter()
        .map(|record| match (&record.tool, &record.state) {
            (Some(tool), _) => format!("{} {} error={} {}", record.event, tool, record.is_error, one_line(&record.detail)),
            (None, Some(state)) => format!("{} {}", record.event, state.label()),
            (None, None) => record.event.clone(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reads a JSONL trace file. Blank lines are skipped; a malformed line is an error.
pub fn read_trace(path: &Path) -> std::io::Result<Vec<TraceRecord>> {
    let text = std::fs::read_to_string(path)?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)))
        .collect()
}

/// `text` on one line, cut to `DETAIL_CHARS` characters.
fn one_line(text: &str) -> String {
    let flat = text.replace("\r\n", "\\n").replace(['\n', '\r'], "\\n");
    if flat.chars().count() > DETAIL_CHARS {
        let cut: String = flat.chars().take(DETAIL_CHARS).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::AgentRunState;

    fn tool_record(detail: &str) -> TraceRecord {
        TraceRecord {
            execution_id: "x".into(),
            timestamp_ms: 1,
            event: "tool_finished".into(),
            state: None,
            tool: Some("read_file".into()),
            duration_ms: Some(9),
            is_error: false,
            detail: detail.into(),
        }
    }

    #[test]
    fn timestamps_durations_and_ids_are_left_out() {
        let state = TraceRecord {
            execution_id: "other-id".into(),
            timestamp_ms: 999,
            event: "state_changed".into(),
            state: Some(AgentRunState::Completed),
            tool: None,
            duration_ms: None,
            is_error: false,
            detail: String::new(),
        };
        let text = canonical_trace(&[state, tool_record("line one\nline two")]);
        assert_eq!(text, "state_changed Completed\ntool_finished read_file error=false line one\\nline two");
    }

    #[test]
    fn long_results_are_cut_to_the_compared_prefix() {
        let long = "a".repeat(DETAIL_CHARS + 10);
        let text = canonical_trace(&[tool_record(&long)]);
        assert!(text.ends_with(&format!("{}…", "a".repeat(DETAIL_CHARS))));
    }
}
