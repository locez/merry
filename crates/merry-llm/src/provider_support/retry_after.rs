//! Parsing of provider retry-after delays from HTTP headers and 429 JSON error bodies.

use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_PARSED_RETRY_AFTER_SECS: u64 = 7 * 24 * 60 * 60;
const UNIX_EPOCH_SECONDS_THRESHOLD: u64 = 1_000_000_000;
const UNIX_EPOCH_MILLIS_THRESHOLD: u64 = 1_000_000_000_000;

/// Paired `(remaining_header, reset_header)` rate-limit header names inspected
/// when explicit `Retry-After` headers are absent.
const PAIRED_RESET_HEADERS: [(&str, &str); 7] = [
    (
        "anthropic-ratelimit-requests-remaining",
        "anthropic-ratelimit-requests-reset",
    ),
    (
        "anthropic-ratelimit-tokens-remaining",
        "anthropic-ratelimit-tokens-reset",
    ),
    (
        "anthropic-ratelimit-input-tokens-remaining",
        "anthropic-ratelimit-input-tokens-reset",
    ),
    (
        "anthropic-ratelimit-output-tokens-remaining",
        "anthropic-ratelimit-output-tokens-reset",
    ),
    (
        "x-ratelimit-remaining-requests",
        "x-ratelimit-reset-requests",
    ),
    ("x-ratelimit-remaining-tokens", "x-ratelimit-reset-tokens"),
    ("x-ratelimit-remaining", "x-ratelimit-reset"),
];

const STANDALONE_RESET_HEADERS: [&str; 3] = [
    "anthropic-ratelimit-unified-reset",
    "x-ratelimit-reset-after",
    "ratelimit-reset",
];

/// Parses a `Retry-After` header value: integer seconds, fractional seconds, or
/// an RFC 9110 HTTP-date (IMF-fixdate).
#[must_use]
pub fn parse_retry_after_seconds(value: &str) -> Option<Duration> {
    parse_retry_after_value_at(value, SystemTime::now())
}

/// Deterministic variant of [`parse_retry_after_seconds`] evaluated against `now`.
#[must_use]
pub fn parse_retry_after_value_at(value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(clamp_duration(Duration::from_secs(seconds)));
    }
    if let Some(duration) = parse_non_negative_fractional_seconds(trimmed) {
        return Some(clamp_duration(duration));
    }
    parse_http_date_delay(trimmed, now).map(clamp_duration)
}

/// Parses a `retry-after-ms` header value in milliseconds.
#[must_use]
pub fn parse_retry_after_ms(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(millis) = trimmed.parse::<u64>() {
        return Some(clamp_duration(Duration::from_millis(millis)));
    }
    let float_ms = trimmed.parse::<f64>().ok()?;
    if !float_ms.is_finite() || float_ms < 0.0 {
        return None;
    }
    let millis = float_ms.ceil().min(u64::MAX as f64) as u64;
    Some(clamp_duration(Duration::from_millis(millis)))
}

/// Parses a reset-time hint from rate-limit headers or JSON fields:
/// compound durations (`6m0s`, `1h2m3s`, `250ms`), RFC3339 timestamps,
/// HTTP-dates, Unix epoch timestamps (seconds or milliseconds), or relative
/// seconds.
#[must_use]
pub fn parse_reset_duration_hint_at(value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(duration) = parse_compound_duration(trimmed) {
        return Some(clamp_duration(duration));
    }
    if let Some(duration) = parse_rfc3339_delay(trimmed, now) {
        return Some(clamp_duration(duration));
    }
    if let Some(duration) = parse_http_date_delay(trimmed, now) {
        return Some(clamp_duration(duration));
    }
    if let Ok(number) = trimmed.parse::<u64>() {
        return Some(clamp_duration(duration_from_numeric_reset(number, now)));
    }
    parse_non_negative_fractional_seconds(trimmed).map(clamp_duration)
}

/// Extracts a retry delay from standard `Retry-After` / `retry-after-ms` HTTP
/// headers only. Use this for non-429 error statuses (such as `503` or `408`)
/// so routine rate-limit window reset headers do not delay transient retries.
#[must_use]
pub fn extract_retry_after_from_headers_only<'a, I>(headers: I) -> Option<Duration>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    extract_retry_after_from_headers_only_at(headers, SystemTime::now())
}

/// Deterministic variant of [`extract_retry_after_from_headers_only`].
#[must_use]
pub fn extract_retry_after_from_headers_only_at<'a, I>(
    headers: I,
    now: SystemTime,
) -> Option<Duration>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let collected: Vec<(&'a str, &'a str)> = headers.into_iter().collect();
    extract_standard_retry_after_headers(&collected, now)
}

/// Extracts a retry/reset delay from HTTP 429 response headers and an optional
/// JSON error body.
#[must_use]
pub fn extract_retry_after_from_headers_and_body<'a, I>(headers: I, body: &[u8]) -> Option<Duration>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    extract_retry_after_from_headers_and_body_at(headers, body, SystemTime::now())
}

/// Deterministic variant of [`extract_retry_after_from_headers_and_body`].
#[must_use]
pub fn extract_retry_after_from_headers_and_body_at<'a, I>(
    headers: I,
    body: &[u8],
    now: SystemTime,
) -> Option<Duration>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let collected: Vec<(&'a str, &'a str)> = headers.into_iter().collect();
    if let Some(delay) = extract_standard_retry_after_headers(&collected, now) {
        return Some(delay);
    }

    let find_header = |target: &str| -> Option<&'a str> {
        collected
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(target))
            .map(|(_, value)| *value)
    };

    let mut exhausted_reset: Option<Duration> = None;
    let mut missing_remaining_reset: Option<Duration> = None;
    for (remaining_name, reset_name) in PAIRED_RESET_HEADERS {
        let Some(reset_raw) = find_header(reset_name) else {
            continue;
        };
        let Some(reset_delay) = parse_reset_duration_hint_at(reset_raw, now) else {
            continue;
        };
        match find_header(remaining_name).and_then(|value| value.trim().parse::<i64>().ok()) {
            Some(remaining) if remaining <= 0 => {
                exhausted_reset =
                    Some(exhausted_reset.map_or(reset_delay, |cur| cur.max(reset_delay)));
            }
            Some(_) => {
                // Bucket still has remaining capacity; ignore its reset window.
            }
            None => {
                missing_remaining_reset =
                    Some(missing_remaining_reset.map_or(reset_delay, |cur| cur.max(reset_delay)));
            }
        }
    }
    if let Some(delay) = exhausted_reset {
        return Some(delay);
    }

    let mut standalone_reset: Option<Duration> = None;
    for reset_name in STANDALONE_RESET_HEADERS {
        if let Some(reset_raw) = find_header(reset_name)
            && let Some(delay) = parse_reset_duration_hint_at(reset_raw, now)
        {
            standalone_reset = Some(standalone_reset.map_or(delay, |cur| cur.max(delay)));
        }
    }
    if let Some(delay) = standalone_reset {
        return Some(delay);
    }

    if !body.is_empty()
        && let Ok(json) = serde_json::from_slice::<Value>(body)
        && let Some(delay) = extract_retry_after_from_json_value_at(&json, now)
    {
        return Some(delay);
    }

    missing_remaining_reset
}

fn extract_standard_retry_after_headers(
    headers: &[(&str, &str)],
    now: SystemTime,
) -> Option<Duration> {
    let find_header = |target: &str| -> Option<&str> {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(target))
            .map(|(_, value)| *value)
    };
    if let Some(ms_value) = find_header("retry-after-ms")
        && let Some(delay) = parse_retry_after_ms(ms_value)
    {
        return Some(delay);
    }
    if let Some(retry_after) = find_header("retry-after")
        && let Some(delay) = parse_retry_after_value_at(retry_after, now)
    {
        return Some(delay);
    }
    None
}

/// Extracts a retry/reset delay hint from a parsed JSON error payload (HTTP body
/// or SSE error frame).
#[must_use]
pub fn extract_retry_after_from_json_value(value: &Value) -> Option<Duration> {
    extract_retry_after_from_json_value_at(value, SystemTime::now())
}

/// Deterministic variant of [`extract_retry_after_from_json_value`].
#[must_use]
pub fn extract_retry_after_from_json_value_at(value: &Value, now: SystemTime) -> Option<Duration> {
    let candidates = [value.get("error"), value.get("detail"), Some(value)];
    for candidate in candidates.into_iter().flatten() {
        let Some(object) = candidate.as_object() else {
            continue;
        };
        for key in [
            "resets_in_seconds",
            "retry_after_seconds",
            "retry_after",
            "reset_after",
            "reset_seconds",
        ] {
            if let Some(field) = object.get(key)
                && let Some(delay) = parse_relative_json_delay(field, now)
            {
                return Some(clamp_duration(delay));
            }
        }
        for key in ["resets_at", "reset_at", "retry_at"] {
            if let Some(field) = object.get(key)
                && let Some(delay) = parse_absolute_json_delay(field, now)
            {
                return Some(clamp_duration(delay));
            }
        }
    }
    None
}

fn parse_relative_json_delay(field: &Value, now: SystemTime) -> Option<Duration> {
    match field {
        Value::Number(number) => {
            if let Some(secs) = number.as_u64() {
                Some(Duration::from_secs(secs))
            } else {
                let secs = number.as_f64()?;
                if !secs.is_finite() || secs < 0.0 {
                    return None;
                }
                let millis = (secs * 1000.0).ceil().min(u64::MAX as f64) as u64;
                Some(Duration::from_millis(millis))
            }
        }
        Value::String(text) => parse_reset_duration_hint_at(text, now),
        _ => None,
    }
}

fn parse_absolute_json_delay(field: &Value, now: SystemTime) -> Option<Duration> {
    match field {
        Value::Number(number) => {
            if let Some(raw) = number.as_u64() {
                Some(duration_from_numeric_reset(raw, now))
            } else {
                let raw = number.as_f64()?;
                if !raw.is_finite() || raw < 0.0 {
                    return None;
                }
                Some(duration_from_numeric_reset(raw.ceil() as u64, now))
            }
        }
        Value::String(text) => parse_reset_duration_hint_at(text, now),
        _ => None,
    }
}

fn duration_from_numeric_reset(raw: u64, now: SystemTime) -> Duration {
    if raw >= UNIX_EPOCH_SECONDS_THRESHOLD {
        duration_from_unix_timestamp(raw, now)
    } else {
        Duration::from_secs(raw)
    }
}

fn duration_from_unix_timestamp(raw: u64, now: SystemTime) -> Duration {
    let target = if raw >= UNIX_EPOCH_MILLIS_THRESHOLD {
        UNIX_EPOCH.checked_add(Duration::from_millis(raw))
    } else {
        UNIX_EPOCH.checked_add(Duration::from_secs(raw))
    };
    let Some(target) = target else {
        return Duration::from_secs(MAX_PARSED_RETRY_AFTER_SECS);
    };
    delay_until_system_time(target, now)
}

fn delay_until_system_time(target: SystemTime, now: SystemTime) -> Duration {
    match target.duration_since(now) {
        Ok(delta) => {
            // Add a 1-second safety margin so retries do not fire just before
            // the provider's quota window rolls over due to subsecond skew.
            let ceil_secs = delta.as_secs().saturating_add(1);
            Duration::from_secs(ceil_secs)
        }
        Err(_) => Duration::from_secs(1),
    }
}

fn parse_non_negative_fractional_seconds(text: &str) -> Option<Duration> {
    if !text.contains('.') {
        return None;
    }
    let secs = text.parse::<f64>().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    let millis = (secs * 1000.0).ceil().min(u64::MAX as f64) as u64;
    Some(Duration::from_millis(millis))
}

/// Parses Go/OpenAI-style compound durations like `250ms`, `1s`, `6m0s`,
/// `1h2m3.5s`, or sub-millisecond `500us` / `500µs` / `100ns`.
fn parse_compound_duration(text: &str) -> Option<Duration> {
    let mut rest = text;
    let mut total_ms: u128 = 0;
    let mut saw_positive_sub_ms = false;
    let mut matched_any = false;

    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        if num_end == 0 || num_end == rest.len() {
            return None;
        }
        let number: f64 = rest[..num_end].parse().ok()?;
        if !number.is_finite() || number < 0.0 {
            return None;
        }
        rest = &rest[num_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit = &rest[..unit_end];
        rest = &rest[unit_end..];

        let multiplier_ms: f64 = match unit {
            "ns" => {
                if number > 0.0 {
                    saw_positive_sub_ms = true;
                }
                1e-6
            }
            "us" | "µs" | "μs" => {
                if number > 0.0 {
                    saw_positive_sub_ms = true;
                }
                1e-3
            }
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            "d" => 86_400_000.0,
            _ => return None,
        };
        let part_ms = (number * multiplier_ms).ceil();
        if !part_ms.is_finite() || part_ms < 0.0 {
            return None;
        }
        total_ms = total_ms.saturating_add(part_ms.min(u128::from(u64::MAX) as f64) as u128);
        matched_any = true;
    }

    if !matched_any {
        return None;
    }
    if total_ms == 0 && saw_positive_sub_ms {
        total_ms = 1;
    }
    Some(Duration::from_millis(
        total_ms.min(u128::from(u64::MAX)) as u64
    ))
}

/// Parses an RFC 9110 IMF-fixdate such as `Sun, 14 Dec 2026 14:30:00 GMT`.
fn parse_http_date_delay(text: &str, now: SystemTime) -> Option<Duration> {
    let (_, rest) = text.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month = parse_month_abbrev(parts[1])?;
    let year: i32 = parts[2].parse().ok()?;
    let (hour, minute, second) = parse_hms(parts[3])?;
    let unix_secs = civil_to_unix_seconds(year, month, day, hour, minute, second)?;
    let target = UNIX_EPOCH.checked_add(Duration::from_secs(unix_secs))?;
    Some(delay_until_system_time(target, now))
}

/// Parses an RFC3339 timestamp such as `2026-12-14T14:30:00Z` or `2026-12-14T22:30:00+08:00`.
fn parse_rfc3339_delay(text: &str, now: SystemTime) -> Option<Duration> {
    let (date_part, time_and_tz) = text.split_once('T').or_else(|| text.split_once('t'))?;
    let mut date_iter = date_part.split('-');
    let year: i32 = date_iter.next()?.parse().ok()?;
    let month: u32 = date_iter.next()?.parse().ok()?;
    let day: u32 = date_iter.next()?.parse().ok()?;
    if date_iter.next().is_some() {
        return None;
    }

    let (time_part, offset_secs): (&str, i64) =
        if let Some(stripped) = time_and_tz.strip_suffix(['Z', 'z']) {
            (stripped, 0)
        } else {
            let tz_idx = time_and_tz.rfind(['+', '-'])?;
            let (time_part, tz_part) = time_and_tz.split_at(tz_idx);
            let sign: i64 = if tz_part.starts_with('+') { 1 } else { -1 };
            let (tz_h, tz_m) = tz_part[1..].split_once(':')?;
            if tz_h.len() != 2
                || tz_m.len() != 2
                || !tz_h.bytes().all(|b| b.is_ascii_digit())
                || !tz_m.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let tz_h: i64 = tz_h.parse().ok()?;
            let tz_m: i64 = tz_m.parse().ok()?;
            if !(0..=23).contains(&tz_h) || !(0..=59).contains(&tz_m) {
                return None;
            }
            (time_part, sign * (tz_h * 3600 + tz_m * 60))
        };

    let hms_part = if let Some((hms, frac)) = time_part.split_once('.') {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        hms
    } else {
        time_part
    };
    let (hour, minute, second) = parse_hms(hms_part)?;
    let local_unix = civil_to_unix_seconds(year, month, day, hour, minute, second)?;
    let utc_unix = i64::try_from(local_unix).ok()?.checked_sub(offset_secs)?;
    let target = UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(utc_unix).ok()?))?;
    Some(delay_until_system_time(target, now))
}

fn parse_hms(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second.min(59)))
}

fn parse_month_abbrev(month: &str) -> Option<u32> {
    match month {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Converts a validated Gregorian UTC date-time (year >= 1970) into Unix epoch seconds.
fn civil_to_unix_seconds(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<u64> {
    if year < 1970 || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }

    // Howard Hinnant's civil-from-days inverse algorithm.
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3600 + u64::from(minute) * 60 + u64::from(second))?;
    Some(secs)
}

const fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn clamp_duration(duration: Duration) -> Duration {
    duration.min(Duration::from_secs(MAX_PARSED_RETRY_AFTER_SECS))
}
