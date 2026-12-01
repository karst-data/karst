//! Half-open UTC `[start_ts, end_ts)` interval algebra and timestamp helpers.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeInterval {
    pub start_ts: i64,
    pub end_ts: i64,
}

impl TimeInterval {
    #[must_use]
    pub const fn new(start_ts: i64, end_ts: i64) -> Option<Self> {
        if start_ts < end_ts {
            Some(Self { start_ts, end_ts })
        } else {
            None
        }
    }

    #[must_use]
    pub const fn duration_secs(self) -> i64 {
        self.end_ts - self.start_ts
    }

    #[must_use]
    pub const fn contains_point(self, ts: i64) -> bool {
        ts >= self.start_ts && ts < self.end_ts
    }

    #[must_use]
    pub const fn overlaps_or_adjacent(self, other: Self) -> bool {
        self.start_ts <= other.end_ts && other.start_ts <= self.end_ts
    }
}

impl fmt::Display for TimeInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{} .. {})",
            format_utc_timestamp(self.start_ts),
            format_utc_timestamp(self.end_ts)
        )
    }
}

/// Sorted, non-overlapping, coalesced set of half-open UTC intervals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntervalSet {
    ranges: Vec<TimeInterval>,
}

impl IntervalSet {
    #[must_use]
    pub fn from_ranges(mut input: Vec<TimeInterval>) -> Self {
        input.retain(|r| r.start_ts < r.end_ts);
        input.sort_by_key(|r| (r.start_ts, r.end_ts));

        let mut merged: Vec<TimeInterval> = Vec::with_capacity(input.len());
        for r in input {
            if let Some(last) = merged.last_mut() {
                if last.overlaps_or_adjacent(r) {
                    last.end_ts = last.end_ts.max(r.end_ts);
                    continue;
                }
            }
            merged.push(r);
        }
        Self { ranges: merged }
    }

    #[must_use]
    pub fn ranges(&self) -> &[TimeInterval] {
        &self.ranges
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    #[must_use]
    pub fn covers(&self, target: TimeInterval) -> bool {
        self.ranges
            .iter()
            .any(|r| r.start_ts <= target.start_ts && r.end_ts >= target.end_ts)
    }

    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut combined = Vec::with_capacity(self.ranges.len() + other.ranges.len());
        combined.extend_from_slice(&self.ranges);
        combined.extend_from_slice(&other.ranges);
        Self::from_ranges(combined)
    }

    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        let mut out = Vec::new();
        let (mut i, mut j) = (0usize, 0usize);
        while i < self.ranges.len() && j < other.ranges.len() {
            let a = self.ranges[i];
            let b = other.ranges[j];
            let start = a.start_ts.max(b.start_ts);
            let end = a.end_ts.min(b.end_ts);
            if let Some(iv) = TimeInterval::new(start, end) {
                out.push(iv);
            }
            if a.end_ts < b.end_ts {
                i += 1;
            } else {
                j += 1;
            }
        }
        Self { ranges: out }
    }

    #[must_use]
    pub fn subtract(&self, sub: &Self) -> Self {
        if sub.is_empty() || self.is_empty() {
            return self.clone();
        }
        let mut out = Vec::new();
        for &a in &self.ranges {
            let mut cur_start = a.start_ts;
            for &b in &sub.ranges {
                if b.end_ts <= cur_start {
                    continue;
                }
                if b.start_ts >= a.end_ts {
                    break;
                }
                if b.start_ts > cur_start {
                    if let Some(iv) = TimeInterval::new(cur_start, b.start_ts) {
                        out.push(iv);
                    }
                }
                cur_start = cur_start.max(b.end_ts);
                if cur_start >= a.end_ts {
                    break;
                }
            }
            if cur_start < a.end_ts {
                if let Some(iv) = TimeInterval::new(cur_start, a.end_ts) {
                    out.push(iv);
                }
            }
        }
        Self { ranges: out }
    }

    /// Snap each interval inward to aligned `step_secs` boundaries so partial buckets are excluded.
    #[must_use]
    pub fn quantize_down(&self, step_secs: i64) -> Self {
        if step_secs <= 0 {
            return self.clone();
        }
        let mut out = Vec::new();
        for &r in &self.ranges {
            let aligned_start = (r.start_ts + step_secs - 1).div_euclid(step_secs) * step_secs;
            let aligned_end = r.end_ts.div_euclid(step_secs) * step_secs;
            if let Some(iv) = TimeInterval::new(aligned_start, aligned_end) {
                out.push(iv);
            }
        }
        Self::from_ranges(out)
    }

    #[must_use]
    pub fn split_batches(&self, batch_secs: i64) -> Vec<TimeInterval> {
        if batch_secs <= 0 {
            return self.ranges.clone();
        }
        let mut out = Vec::new();
        for &r in &self.ranges {
            let mut cur = r.start_ts;
            while cur < r.end_ts {
                let next = (cur + batch_secs).min(r.end_ts);
                if let Some(iv) = TimeInterval::new(cur, next) {
                    out.push(iv);
                }
                cur = next;
            }
        }
        out
    }
}

/// Compute missing (plus lookback) batches for `target` respecting upstream readiness.
#[must_use]
pub fn compute_missing_batches(
    target: TimeInterval,
    filled: &IntervalSet,
    upstream_filled: &[IntervalSet],
    batch_secs: i64,
    lookback_batches: u32,
    allow_partials: bool,
) -> Vec<TimeInterval> {
    let target_set = IntervalSet::from_ranges(vec![target]);
    let ready = if upstream_filled.is_empty() || allow_partials {
        target_set.clone()
    } else {
        let mut acc = upstream_filled[0].clone();
        for u in &upstream_filled[1..] {
            acc = acc.intersect(u);
        }
        acc.quantize_down(batch_secs)
    };

    let effective_target = target_set.intersect(&ready);
    let mut missing = effective_target.subtract(filled);

    if lookback_batches > 0 && batch_secs > 0 {
        let lb_start = target
            .end_ts
            .saturating_sub(i64::from(lookback_batches) * batch_secs);
        if let Some(lb_iv) = TimeInterval::new(lb_start, target.end_ts) {
            let lb_set = IntervalSet::from_ranges(vec![lb_iv]).intersect(&effective_target);
            missing = missing.union(&lb_set);
        }
    }

    missing.split_batches(batch_secs)
}

/// Parse `YYYY-MM-DD HH:MM:SS`, `YYYY-MM-DDTHH:MM:SS[Z]`, or `YYYY-MM-DD` as UTC epoch seconds.
pub fn parse_utc_timestamp(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim().trim_end_matches('Z');
    let (date_part, time_part) = if let Some(pair) = trimmed.split_once(' ') {
        (pair.0, Some(pair.1))
    } else if let Some(pair) = trimmed.split_once('T') {
        (pair.0, Some(pair.1))
    } else {
        (trimmed, None)
    };

    let mut d_parts = date_part.split('-');
    let year: i64 = d_parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid UTC date `{raw}`"))?;
    let month: u32 = d_parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid UTC month in `{raw}`"))?;
    let day: u32 = d_parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid UTC day in `{raw}`"))?;
    if d_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("invalid UTC calendar date `{raw}`"));
    }

    let (hour, min, sec) = if let Some(t) = time_part {
        let mut t_parts = t.split(':');
        let h: u32 = t_parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("invalid UTC hour in `{raw}`"))?;
        let m: u32 = t_parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("invalid UTC minute in `{raw}`"))?;
        let s: u32 = t_parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("invalid UTC second in `{raw}`"))?;
        if t_parts.next().is_some() || h > 23 || m > 59 || s > 59 {
            return Err(format!("invalid UTC time in `{raw}`"));
        }
        (h, m, s)
    } else {
        (0, 0, 0)
    };

    let days = days_from_civil(year, month, day);
    Ok(days * 86_400 + i64::from(hour) * 3_600 + i64::from(min) * 60 + i64::from(sec))
}

/// Format UTC epoch seconds as `YYYY-MM-DD HH:MM:SS`.
#[must_use]
pub fn format_utc_timestamp(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs_of_day = ts.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

const fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let d = d as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}
