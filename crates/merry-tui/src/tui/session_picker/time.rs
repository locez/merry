//! Pure UTC timestamp grouping and formatting for the Session Picker.

const MS_PER_MIN: u128 = 60_000;
const MS_PER_HOUR: u128 = 3_600_000;
const MS_PER_DAY: u128 = 86_400_000;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimeBucket {
    Today,
    Yesterday,
    Earlier,
}

impl TimeBucket {
    pub(crate) const fn heading(self) -> &'static str {
        match self {
            Self::Today => "TODAY",
            Self::Yesterday => "YESTERDAY",
            Self::Earlier => "EARLIER",
        }
    }
}

pub(crate) fn time_bucket(ts_ms: u128, now_ms: u128) -> TimeBucket {
    let (ts_day, now_day) = (ts_ms / MS_PER_DAY, now_ms / MS_PER_DAY);
    if ts_day >= now_day {
        TimeBucket::Today
    } else if ts_day + 1 == now_day {
        TimeBucket::Yesterday
    } else {
        TimeBucket::Earlier
    }
}

pub(crate) fn relative_time_label(ts_ms: u128, now_ms: u128) -> String {
    if ts_ms == 0 {
        return "-".to_owned();
    }
    let elapsed = now_ms.saturating_sub(ts_ms);
    match time_bucket(ts_ms, now_ms) {
        TimeBucket::Today if elapsed < MS_PER_MIN => "just now".to_owned(),
        TimeBucket::Today if elapsed < MS_PER_HOUR => format!("{}m ago", elapsed / MS_PER_MIN),
        TimeBucket::Today => format!("{}h ago", elapsed / MS_PER_HOUR),
        TimeBucket::Yesterday => {
            let (h, m) = utc_hm(ts_ms);
            format!("{h:02}:{m:02}")
        }
        TimeBucket::Earlier => {
            let (y, m, d) = civil_from_unix_days((ts_ms / MS_PER_DAY) as i64);
            let (ny, _, _) = civil_from_unix_days((now_ms / MS_PER_DAY) as i64);
            if y == ny {
                format!("{} {d:02}", MONTHS.get((m - 1) as usize).unwrap_or(&"---"))
            } else {
                format!("{y:04}-{m:02}-{d:02}")
            }
        }
    }
}

pub(crate) fn detail_timestamp_label(ts_ms: u128, now_ms: u128) -> String {
    if ts_ms == 0 {
        return "-".to_owned();
    }
    let (h, m) = utc_hm(ts_ms);
    match time_bucket(ts_ms, now_ms) {
        TimeBucket::Today => format!("Today {h:02}:{m:02}"),
        TimeBucket::Yesterday => format!("Yesterday {h:02}:{m:02}"),
        TimeBucket::Earlier => {
            let (y, mo, d) = civil_from_unix_days((ts_ms / MS_PER_DAY) as i64);
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}")
        }
    }
}

fn utc_hm(ts_ms: u128) -> (i64, i64) {
    let sec = ((ts_ms / 1_000) as i64).rem_euclid(86_400);
    (sec / 3_600, (sec % 3_600) / 60)
}

fn civil_from_unix_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        yoe as i64 + era * 400 + i64::from(m <= 2),
        m as u32,
        d as u32,
    )
}
