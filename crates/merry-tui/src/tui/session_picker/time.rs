//! Pure UTC timestamp grouping and human-readable relative time formatting.
//!
//! Zero external dependencies; every helper takes an explicit `now_unix_ms` so
//! tests and snapshots remain deterministic.

const MS_PER_MINUTE: u128 = 60_000;
const MS_PER_HOUR: u128 = 3_600_000;
const MS_PER_DAY: u128 = 86_400_000;

/// Coarse chronological bucket used to group session cards in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimeBucket {
    Today,
    Yesterday,
    Earlier,
}

impl TimeBucket {
    #[must_use]
    pub(crate) const fn heading(self) -> &'static str {
        match self {
            Self::Today => "TODAY",
            Self::Yesterday => "YESTERDAY",
            Self::Earlier => "EARLIER",
        }
    }
}

/// Classifies `ts_unix_ms` relative to `now_unix_ms` by UTC calendar day.
#[must_use]
pub(crate) fn time_bucket(ts_unix_ms: u128, now_unix_ms: u128) -> TimeBucket {
    let ts_day = ts_unix_ms / MS_PER_DAY;
    let now_day = now_unix_ms / MS_PER_DAY;
    if ts_day >= now_day {
        TimeBucket::Today
    } else if ts_day + 1 == now_day {
        TimeBucket::Yesterday
    } else {
        TimeBucket::Earlier
    }
}

/// Formats a compact right-aligned relative or calendar timestamp for list cards.
///
/// Under the `YESTERDAY` bucket header, displays the UTC `HH:MM` time instead
/// of repeating `"Yesterday"` on every row.
#[must_use]
pub(crate) fn relative_time_label(ts_unix_ms: u128, now_unix_ms: u128) -> String {
    if ts_unix_ms == 0 {
        return "-".to_owned();
    }
    let elapsed_ms = now_unix_ms.saturating_sub(ts_unix_ms);
    match time_bucket(ts_unix_ms, now_unix_ms) {
        TimeBucket::Today => {
            if elapsed_ms < MS_PER_MINUTE {
                "just now".to_owned()
            } else if elapsed_ms < MS_PER_HOUR {
                format!("{}m ago", elapsed_ms / MS_PER_MINUTE)
            } else {
                format!("{}h ago", elapsed_ms / MS_PER_HOUR)
            }
        }
        TimeBucket::Yesterday => {
            let (hour, minute) = utc_hour_minute(ts_unix_ms);
            format!("{hour:02}:{minute:02}")
        }
        TimeBucket::Earlier => {
            let (year, month, day) = civil_from_unix_days((ts_unix_ms / MS_PER_DAY) as i64);
            let (now_year, _, _) = civil_from_unix_days((now_unix_ms / MS_PER_DAY) as i64);
            if year == now_year {
                format!("{} {:02}", month_abbrev(month), day)
            } else {
                format!("{year:04}-{month:02}-{day:02}")
            }
        }
    }
}

/// Formats a compact UTC timestamp (`Today 12:25`, `Yesterday 18:10`,
/// `2026-11-30 09:15`) for the detail pane subtitle.
#[must_use]
pub(crate) fn detail_timestamp_label(ts_unix_ms: u128, now_unix_ms: u128) -> String {
    if ts_unix_ms == 0 {
        return "-".to_owned();
    }
    let (hour, minute) = utc_hour_minute(ts_unix_ms);
    match time_bucket(ts_unix_ms, now_unix_ms) {
        TimeBucket::Today => format!("Today {hour:02}:{minute:02}"),
        TimeBucket::Yesterday => format!("Yesterday {hour:02}:{minute:02}"),
        TimeBucket::Earlier => {
            let (year, month, day) = civil_from_unix_days((ts_unix_ms / MS_PER_DAY) as i64);
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
        }
    }
}

fn utc_hour_minute(ts_unix_ms: u128) -> (i64, i64) {
    let total_seconds = (ts_unix_ms / 1_000) as i64;
    let seconds_in_day = total_seconds.rem_euclid(86_400);
    (seconds_in_day / 3_600, (seconds_in_day % 3_600) / 60)
}

/// Howard Hinnant's civil-from-days algorithm converting days since 1970-01-01
/// to `(year, month, day)`.
fn civil_from_unix_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

const fn month_abbrev(month: u32) -> &'static str {
    match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "---",
    }
}
