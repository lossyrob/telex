//! Visual theme: symbols and colors for attention levels, disposition states, and
//! occupancy, plus a time-of-day formatter for feed timestamps (local by default).

use std::sync::OnceLock;

use ratatui::style::Color;

use crate::data::Occ;

/// One-character marker for an attention level.
pub fn attn_symbol(attention: &str) -> char {
    match attention {
        "interrupt" => '!',
        "next-checkpoint" => '^',
        "background" => '·',
        "fyi" => '°',
        _ => ' ',
    }
}

/// Color for an attention level (warmer = more urgent).
pub fn attn_color(attention: &str) -> Color {
    match attention {
        "interrupt" => Color::Red,
        "next-checkpoint" => Color::Yellow,
        "background" => Color::Gray,
        "fyi" => Color::DarkGray,
        _ => Color::Gray,
    }
}

/// Short label for a disposition state, or `-` when absent.
pub fn disp_label(disposition: Option<&str>) -> &str {
    disposition.unwrap_or("-")
}

/// Color for a disposition state.
pub fn disp_color(disposition: Option<&str>) -> Color {
    match disposition {
        Some("handled") | Some("closed") => Color::Green,
        Some("rejected") => Color::Red,
        Some("escalated") => Color::Magenta,
        Some("deferred") => Color::Yellow,
        Some("acknowledged") => Color::Cyan,
        _ => Color::DarkGray,
    }
}

/// Occupancy dot + color.
pub fn occ_symbol(occ: Occ) -> char {
    match occ {
        Occ::Live => '●',
        Occ::Idle => '○',
        Occ::Unknown => '?',
    }
}

pub fn occ_color(occ: Occ) -> Color {
    match occ {
        Occ::Live => Color::Green,
        Occ::Idle => Color::DarkGray,
        Occ::Unknown => Color::Yellow,
    }
}

/// Consume-state badge symbol: a delivery row is either consumed (`consumed_at_ms` set) or still
/// pending. `true` = consumed (✓), `false` = pending (⧗). Consumption is distinct from
/// "dispositioned/acted-on".
pub fn delivered_symbol(consumed: bool) -> char {
    if consumed {
        '✓'
    } else {
        '⧗'
    }
}

pub fn delivered_color(consumed: bool) -> Color {
    if consumed {
        Color::Green
    } else {
        Color::Yellow
    }
}

/// Marker for a watch: its health, or its terminal/removed lifecycle.
pub fn watch_symbol(lifecycle: &str, health: &str) -> char {
    match (lifecycle, health) {
        ("removed", _) => '✕',
        ("terminal", _) => '■',
        ("paused", _) => '‖',
        (_, "ready") => '●',
        (_, "degraded") => '◐',
        (_, "blocked") => '✖',
        (_, "inactive") => '○',
        _ => '?',
    }
}

pub fn watch_color(lifecycle: &str, health: &str) -> Color {
    match (lifecycle, health) {
        (_, "blocked") => Color::Red,
        ("removed", _) | ("terminal", _) => Color::DarkGray,
        ("paused", _) => Color::Yellow,
        (_, "ready") => Color::Green,
        (_, "degraded") => Color::Yellow,
        _ => Color::Gray,
    }
}

/// Human age of `ms` relative to `now_ms`: `12s ago`, `in 5m`, `3h ago`, `4d ago`.
pub fn age(ms: i64, now_ms: i64) -> String {
    let delta = now_ms - ms;
    let secs = delta.unsigned_abs() / 1000;
    let span = match secs {
        0 => return "now".into(),
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    };
    if delta >= 0 {
        format!("{span} ago")
    } else {
        format!("in {span}")
    }
}

/// A compact duration: `850ms`, `3.2s`, `4m10s`.
pub fn duration(ms: u64) -> String {
    match ms {
        m if m < 1000 => format!("{m}ms"),
        m if m < 60_000 => format!("{:.1}s", m as f64 / 1000.0),
        m => format!("{}m{:02}s", m / 60_000, (m / 1000) % 60),
    }
}

/// The timezone used to render timestamps. Resolved once at startup from `--utc` and the
/// system local offset, so every rendered time is consistent and cheap to format.
enum DisplayTz {
    Utc,
    /// Local time, as a fixed offset (seconds east of UTC) captured at startup. A fixed
    /// offset can drift across a DST boundary mid-session, which is acceptable for a console.
    Local(i64),
}

static DISPLAY_TZ: OnceLock<DisplayTz> = OnceLock::new();

/// Resolve the display timezone once at startup. With `utc`, timestamps render in UTC;
/// otherwise the system local UTC offset is captured (one `chrono` call) and applied.
pub fn init_time_zone(utc: bool) {
    let tz = if utc {
        DisplayTz::Utc
    } else {
        let offset = chrono::Local::now().offset().local_minus_utc() as i64;
        DisplayTz::Local(offset)
    };
    let _ = DISPLAY_TZ.set(tz);
}

fn offset_secs() -> i64 {
    match DISPLAY_TZ.get() {
        Some(DisplayTz::Local(secs)) => *secs,
        _ => 0,
    }
}

/// Short label for the active display timezone, for the header.
pub fn tz_label() -> &'static str {
    match DISPLAY_TZ.get() {
        Some(DisplayTz::Local(_)) => "local",
        _ => "UTC",
    }
}

/// Format an epoch-millisecond timestamp as `HH:MM:SS` in the configured display timezone
/// (local by default; UTC with `--utc`).
pub fn hms(ms: i64) -> String {
    hms_utc(ms + offset_secs() * 1000)
}

/// Format an epoch-millisecond timestamp as a `HH:MM:SS` UTC time-of-day. The primitive
/// behind [`hms`]; kept pure (no timezone) so it is trivially testable.
pub fn hms_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let s = secs.rem_euclid(60);
    let m = secs.div_euclid(60).rem_euclid(60);
    let h = secs.div_euclid(3600).rem_euclid(24);
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hms_formats_utc_time_of_day() {
        // 1_000 ms = 00:00:01; 3_661_000 ms = 01:01:01.
        assert_eq!(hms_utc(1_000), "00:00:01");
        assert_eq!(hms_utc(3_661_000), "01:01:01");
    }

    #[test]
    fn age_and_duration_are_compact() {
        assert_eq!(age(10_000, 10_400), "now");
        assert_eq!(age(0, 12_000), "12s ago");
        assert_eq!(age(0, 3 * 3_600_000), "3h ago");
        assert_eq!(age(300_000, 0), "in 5m");
        assert_eq!(duration(850), "850ms");
        assert_eq!(duration(3_175), "3.2s");
        assert_eq!(duration(250_000), "4m10s");
    }

    #[test]
    fn hms_utc_wraps_and_handles_negative() {
        // Exactly one day wraps back to 00:00:00.
        assert_eq!(hms_utc(86_400_000), "00:00:00");
        // A negative instant (offset pushing below epoch) still formats a valid time of day.
        assert_eq!(hms_utc(-1_000), "23:59:59");
    }
}
