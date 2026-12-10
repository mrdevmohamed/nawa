//! Small human-readable formatters (durations, dates, sizes).
//!
//! `format_duration` and `plural` live in `adapters::humanize` — pure
//! functions over numbers that build/fetch/install reporting uses too —
//! and are re-exported here for the command layer.

// The duration/plural helpers are pure number formatters, not rendering:
// they live in adapters so non-presentation layers can use them without
// importing presentation (see scripts/check-layering.py).
pub(crate) use crate::adapters::humanize::{format_duration, plural};

/// Unix seconds -> "YYYY-MM-DD" (UTC). 0 (never recorded) renders as "-".
pub(crate) fn format_date(secs: u64) -> String {
    if secs == 0 {
        return "-".to_string();
    }
    // Howard Hinnant's civil_from_days: valid for the whole u64 seconds range
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Unix seconds -> "YYYY-MM-DD HH:MM" (UTC), for transaction history.
pub(crate) fn format_datetime(secs: u64) -> String {
    if secs == 0 {
        return "-".to_string();
    }
    let time = secs % 86_400;
    format!(
        "{} {:02}:{:02}",
        format_date(secs),
        time / 3600,
        (time % 3600) / 60
    )
}

// ---- shell completions (hand-written; no extra crates) ---------------------
// Package names complete dynamically via `nawa __complete_pkgs`.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_formatting() {
        assert_eq!(format_date(0), "-");
        assert_eq!(format_date(86_400), "1970-01-02");
        assert_eq!(format_date(1_700_000_000), "2023-11-14");
        assert_eq!(format_date(1_704_067_200), "2024-01-01");
        assert_eq!(format_date(951_782_400), "2000-02-29"); // leap day
    }
}
