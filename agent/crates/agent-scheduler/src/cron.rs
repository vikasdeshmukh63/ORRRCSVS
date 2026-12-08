//! Minimal 5-field cron evaluator (`min hour dom month dow`), UTC epoch millis.

use crate::error::{SchedulerError, SchedulerResult};

#[derive(Clone, Debug)]
pub struct CronExpr {
    minutes: Field,
    hours: Field,
    dom: Field,
    months: Field,
    dow: Field,
}

#[derive(Clone, Debug)]
enum Field {
    Any,
    List(Vec<u8>),
}

impl CronExpr {
    /// Parse `m h dom mon dow` with `*`, lists, ranges, and `*/n` steps.
    pub fn parse(expr: &str) -> SchedulerResult<Self> {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(SchedulerError::InvalidCron(format!(
                "expected 5 fields, got {}",
                parts.len()
            )));
        }
        Ok(Self {
            minutes: parse_field(parts[0], 0, 59)?,
            hours: parse_field(parts[1], 0, 23)?,
            dom: parse_field(parts[2], 1, 31)?,
            months: parse_field(parts[3], 1, 12)?,
            dow: parse_field(parts[4], 0, 6)?,
        })
    }

    pub fn matches_ms(&self, epoch_ms: i64) -> bool {
        let (min, hour, dom, month, dow) = civil_utc(epoch_ms);
        self.minutes.contains(min)
            && self.hours.contains(hour)
            && self.dom.contains(dom)
            && self.months.contains(month)
            && self.dow.contains(dow)
    }

    /// Next fire at or after `from_ms`, searching minute-by-minute (bounded).
    pub fn next_after(&self, from_ms: i64) -> Option<i64> {
        // Align to the next whole minute.
        let mut t = ((from_ms / 60_000) + 1) * 60_000;
        // Search up to ~2 years of minutes.
        for _ in 0..(60 * 24 * 370 * 2) {
            if self.matches_ms(t) {
                return Some(t);
            }
            t += 60_000;
        }
        None
    }
}

impl Field {
    fn contains(&self, v: u8) -> bool {
        match self {
            Self::Any => true,
            Self::List(xs) => xs.contains(&v),
        }
    }
}

fn parse_field(raw: &str, min: u8, max: u8) -> SchedulerResult<Field> {
    if raw == "*" {
        return Ok(Field::Any);
    }
    if let Some(step_s) = raw.strip_prefix("*/") {
        let step: u8 = step_s
            .parse()
            .map_err(|_| SchedulerError::InvalidCron(format!("bad step `{raw}`")))?;
        if step == 0 {
            return Err(SchedulerError::InvalidCron("step cannot be 0".into()));
        }
        let vals: Vec<u8> = (min..=max).filter(|v| (v - min) % step == 0).collect();
        return Ok(Field::List(vals));
    }
    let mut vals = Vec::new();
    for part in raw.split(',') {
        if let Some((a, b)) = part.split_once('-') {
            let start: u8 = a
                .parse()
                .map_err(|_| SchedulerError::InvalidCron(format!("bad range `{part}`")))?;
            let end: u8 = b
                .parse()
                .map_err(|_| SchedulerError::InvalidCron(format!("bad range `{part}`")))?;
            if start > end || start < min || end > max {
                return Err(SchedulerError::InvalidCron(format!(
                    "range `{part}` out of bounds [{min},{max}]"
                )));
            }
            vals.extend(start..=end);
        } else {
            let v: u8 = part
                .parse()
                .map_err(|_| SchedulerError::InvalidCron(format!("bad value `{part}`")))?;
            if v < min || v > max {
                return Err(SchedulerError::InvalidCron(format!(
                    "value `{v}` out of bounds [{min},{max}]"
                )));
            }
            vals.push(v);
        }
    }
    vals.sort_unstable();
    vals.dedup();
    Ok(Field::List(vals))
}

/// Convert epoch millis → (minute, hour, day-of-month, month, day-of-week Sun=0).
fn civil_utc(epoch_ms: i64) -> (u8, u8, u8, u8, u8) {
    let secs = epoch_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400) as u32;
    let hour = (tod / 3600) as u8;
    let minute = ((tod % 3600) / 60) as u8;

    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 }.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let _y = if m <= 2 { y + 1 } else { y };
    let month = m as u8;
    let dom = d as u8;

    // 1970-01-01 was Thursday; Unix day 0 → weekday 4. We want Sun=0.
    let dow = ((days + 4).rem_euclid(7)) as u8;
    (minute, hour, dom, month, dow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_minute_and_matches() {
        let c = CronExpr::parse("* * * * *").unwrap();
        assert!(c.matches_ms(0));
        let next = c.next_after(0).unwrap();
        assert_eq!(next, 60_000);
    }

    #[test]
    fn step_minutes() {
        let c = CronExpr::parse("*/5 * * * *").unwrap();
        assert!(c.matches_ms(0));
        assert!(!c.matches_ms(60_000));
        assert!(c.matches_ms(300_000));
    }
}
