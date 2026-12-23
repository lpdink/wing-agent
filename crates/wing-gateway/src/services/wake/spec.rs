use std::fmt::Write;
use std::sync::LazyLock;

use chrono::{
    DateTime, Datelike, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone,
};
use regex::Regex;

use crate::boundary::Result;

use super::invalid;

const HINT: &str = "in:30m | at:2026-03-01T09:00 | every:30m | daily:07:00";
const UNITS: [(char, i64); 4] = [('d', 86_400), ('h', 3600), ('m', 60), ('s', 1)];
static DURATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)\s*([smhd])").unwrap());
static DAILY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A([0-9]{1,2}):([0-9]{2})\z").unwrap());
static TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A([0-9]{2})(?:(:?)([0-9]{2})(?::?([0-9]{2}))?)?(?:[.,]([0-9]+))?\z").unwrap()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Spec {
    In(i64),
    At(i64),
    Every(i64),
    Daily(NaiveTime),
}

impl Spec {
    pub(super) fn parse(text: &str) -> Result<Self> {
        let (kind, body) = text
            .trim()
            .split_once(':')
            .map(|(kind, body)| (kind.trim(), body.trim()))
            .filter(|(_, body)| !body.is_empty())
            .ok_or_else(|| invalid(format!("invalid wake spec {text:?} (expected {HINT})")))?;
        match kind {
            "in" => Ok(Self::In(duration(body)?)),
            "every" => Ok(Self::Every(duration(body)?)),
            "at" => parse_at(body).map(Self::At).ok_or_else(|| {
                invalid(format!(
                    "invalid at time {body:?} (expected local ISO, e.g. 2026-03-01T09:00)"
                ))
            }),
            "daily" => {
                let time = DAILY.captures(body).and_then(|matched| {
                    NaiveTime::from_hms_opt(matched[1].parse().ok()?, matched[2].parse().ok()?, 0)
                });
                time.map(Self::Daily).ok_or_else(|| {
                    invalid(format!("invalid daily time {body:?} (expected HH:MM, 24h)"))
                })
            }
            _ => Err(invalid(format!(
                "unknown wake spec kind {kind:?} (expected {HINT})"
            ))),
        }
    }

    pub(super) fn kind(self) -> &'static str {
        match self {
            Self::In(_) => "in",
            Self::At(_) => "at",
            Self::Every(_) => "every",
            Self::Daily(_) => "daily",
        }
    }

    pub(super) fn one_shot(self) -> bool {
        matches!(self, Self::In(_) | Self::At(_))
    }

    pub(super) fn text(self) -> Result<String> {
        let body = match self {
            Self::In(seconds) | Self::Every(seconds) => format_duration(seconds),
            Self::At(ms) => local_iso(ms).ok_or_else(out_of_range)?,
            Self::Daily(time) => time.format("%H:%M").to_string(),
        };
        Ok(format!("{}:{body}", self.kind()))
    }

    pub(super) fn schedule(self, now: i64) -> Result<i64> {
        let next = match self {
            Self::In(seconds) | Self::Every(seconds) => {
                seconds.checked_mul(1000).and_then(|ms| now.checked_add(ms))
            }
            Self::At(ms) => Some(ms),
            Self::Daily(time) => daily_after(now, time),
        };
        next.filter(|ms| local_datetime(*ms).is_some())
            .ok_or_else(out_of_range)
    }
}

fn out_of_range() -> crate::boundary::GatewayError {
    invalid("wake time is outside the supported date range")
}

fn duration(text: &str) -> Result<i64> {
    let invalid_duration = || {
        invalid(format!(
            "invalid duration {text:?} (expected e.g. 30s / 10m / 2h / 1d / 1h30m)"
        ))
    };
    let mut end = 0;
    let mut total = 0_i64;
    for part in DURATION.captures_iter(text) {
        let matched = part.get(0).unwrap();
        if matched.start() != end {
            return Err(invalid_duration());
        }
        end = matched.end();
        let amount = part[1]
            .chars()
            .try_fold(0_i64, |num, ch| {
                num.checked_mul(10)?.checked_add(decimal_digit(ch))
            })
            .ok_or_else(out_of_range)?;
        let unit = UNITS
            .iter()
            .find(|(unit, _)| part[2].starts_with(*unit))
            .unwrap()
            .1;
        total = amount
            .checked_mul(unit)
            .and_then(|n| total.checked_add(n))
            .ok_or_else(out_of_range)?;
    }
    if end != text.len() {
        return Err(invalid_duration());
    }
    if total == 0 {
        return Err(invalid(format!("duration must be > 0, got {text:?}")));
    }
    Ok(total)
}

fn decimal_digit(ch: char) -> i64 {
    if let Some(digit) = ch.to_digit(10) {
        return i64::from(digit);
    }
    static DECIMAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\d\z").unwrap());
    let mut previous = ch as u32;
    let mut distance = 0_i64;
    while let Some(next) = previous.checked_sub(1).and_then(char::from_u32) {
        if !DECIMAL.is_match(next.encode_utf8(&mut [0; 4])) {
            break;
        }
        previous -= 1;
        distance += 1;
    }
    distance % 10
}

fn format_duration(mut seconds: i64) -> String {
    let mut text = String::new();
    for (unit, size) in UNITS {
        let count = seconds / size;
        seconds %= size;
        if count != 0 {
            let _ = write!(text, "{count}{unit}");
        }
    }
    text
}

fn parse_at(text: &str) -> Option<i64> {
    let (date, remainder) = [
        (10, "%Y-%m-%d"),
        (8, "%Y%m%d"),
        (10, "%G-W%V-%u"),
        (8, "%GW%V%u"),
        (8, "%G-W%V"),
        (7, "%GW%V"),
    ]
    .iter()
    .find_map(|&(length, format)| {
        let (date, rest) = text.split_at_checked(length)?;
        let date = match format {
            "%G-W%V" => NaiveDate::parse_from_str(&format!("{date}-1"), "%G-W%V-%u"),
            "%GW%V" => NaiveDate::parse_from_str(&format!("{date}1"), "%GW%V%u"),
            _ => NaiveDate::parse_from_str(date, format),
        }
        .ok()?;
        (1..=9999).contains(&date.year()).then_some((date, rest))
    })?;
    if remainder.is_empty() {
        return local_epoch_ms(date.and_hms_opt(0, 0, 0)?, false);
    }
    let rest = remainder.get(remainder.chars().next()?.len_utf8()..)?;
    let offset_start = rest.find(['+', '-', 'Z']).unwrap_or(rest.len());
    let (clock, offset) = rest.split_at(offset_start);
    let (hour, minute, second, micros) = time_fields(clock)?;
    let wall = date.and_hms_micro_opt(hour, minute, second, micros)?;
    match offset {
        "" => local_epoch_ms(wall, false),
        "Z" => Some(wall.and_utc().timestamp_micros() / 1000),
        _ => {
            let (hour, minute, second, micros) = time_fields(offset.get(1..)?)?;
            let time = NaiveTime::from_hms_micro_opt(hour, minute, second, micros)?;
            let offset_us = time
                .signed_duration_since(NaiveTime::MIN)
                .num_microseconds()?;
            let signed = if offset.starts_with('-') {
                -offset_us
            } else {
                offset_us
            };
            Some((wall.and_utc().timestamp_micros() - signed) / 1000)
        }
    }
}

fn time_fields(text: &str) -> Option<(u32, u32, u32, u32)> {
    let parts = TIME.captures(text)?;
    let hms = parts
        .get(5)
        .map_or(text, |fraction| &text[..fraction.start() - 1]);
    if hms.len() == 7 {
        return None;
    }
    let number = |i| -> Option<u32> {
        parts
            .get(i)
            .map_or(Some(0), |item| item.as_str().parse().ok())
    };
    let micros = parts.get(5).map_or(0, |item| {
        let digits = item.as_str();
        let length = digits.len().min(6);
        digits[..length].parse::<u32>().unwrap() * 10_u32.pow(6 - length as u32)
    });
    Some((number(1)?, number(3)?, number(4)?, micros))
}

fn daily_after(now: i64, time: NaiveTime) -> Option<i64> {
    let local = local_datetime(now)?.naive_local();
    if time <= local.time() {
        return local_epoch_ms(local.date().succ_opt()?.and_time(time), false);
    }
    let fold = match Local.from_local_datetime(&local) {
        LocalResult::Ambiguous(first, second) => now >= first.max(second).timestamp_millis(),
        _ => false,
    };
    local_epoch_ms(local.date().and_time(time), fold)
}

fn local_epoch_ms(wall: NaiveDateTime, fold: bool) -> Option<i64> {
    match Local.from_local_datetime(&wall) {
        LocalResult::Single(instant) => return Some(instant.timestamp_micros() / 1000),
        LocalResult::Ambiguous(first, second) => {
            let instant = if fold {
                first.max(second)
            } else {
                first.min(second)
            };
            return Some(instant.timestamp_micros() / 1000);
        }
        LocalResult::None => {}
    }
    // Python uses the old offset for fold=0 and the new offset for fold=1 in a wall-clock gap.
    let adjacent = wall.checked_add_signed(Duration::days(if fold { 1 } else { -1 }))?;
    let offset = Local
        .from_local_datetime(&adjacent)
        .single()?
        .offset()
        .local_minus_utc();
    Some((wall.and_utc().timestamp_micros() - i64::from(offset) * 1_000_000) / 1000)
}

fn local_datetime(ms: i64) -> Option<DateTime<Local>> {
    let instant = DateTime::from_timestamp_millis(ms)?;
    if !(0..=10_000).contains(&instant.year()) {
        return None;
    }
    let local = instant.with_timezone(&Local);
    (1..=9999).contains(&local.year()).then_some(local)
}

pub(super) fn local_iso(ms: i64) -> Option<String> {
    let local = local_datetime(ms)?;
    let format = if ms % 1000 == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    };
    Some(local.format(format).to_string())
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
