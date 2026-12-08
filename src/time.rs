//! Date/time helpers built on `jiff`.

use jiff::civil::Date;
use jiff::tz::{Offset, TimeZone, TimeZoneDatabase};
use jiff::{Span, Timestamp};
use std::sync::OnceLock;

/// Looks up an IANA timezone name in the system tzdata first (freshest rules),
/// then in the tzdb bundled into the binary. The fallback keeps legacy alias
/// names (e.g. `US/Eastern`) working on hosts whose tzdata omits them, such as
/// Debian/Ubuntu without `tzdata-legacy`.
fn lookup_timezone(name: &str) -> Option<TimeZone> {
    static BUNDLED: OnceLock<TimeZoneDatabase> = OnceLock::new();
    jiff::tz::db()
        .get(name)
        .or_else(|_| BUNDLED.get_or_init(TimeZoneDatabase::bundled).get(name))
        .ok()
}

/// Resolves an IANA timezone name, falling back to UTC when it is unknown.
pub fn timezone_or_utc(name: &str) -> TimeZone {
    lookup_timezone(name).unwrap_or(TimeZone::UTC)
}

/// Returns `true` when `name` is a known IANA timezone.
pub fn is_valid_timezone(name: &str) -> bool {
    lookup_timezone(name).is_some()
}

/// Today's civil date in the given IANA timezone (UTC if the name is unknown).
pub fn today_in_tz(name: &str) -> Date {
    Timestamp::now()
        .to_zoned_datetime(timezone_or_utc(name))
        .date()
}

/// Today's civil date in UTC.
#[cfg(test)]
pub fn today_utc() -> Date {
    Timestamp::now().to_zoned_datetime(TimeZone::UTC).date()
}

/// `date` minus `days` days, saturating at the minimum supported date.
pub fn days_before(date: Date, days: i64) -> Date {
    date.saturating_sub(Span::new().days(days))
}

/// Current UTC time as an RFC 3339 string with a `+00:00` offset,
/// compatible with timestamps already stored in SQLite (trailing zeros in
/// the fractional seconds are trimmed, which does not affect ordering).
pub fn now_rfc3339() -> String {
    Timestamp::now()
        .display_with_offset(Offset::UTC)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_timezone_falls_back_to_utc() {
        assert!(is_valid_timezone("America/New_York"));
        assert!(is_valid_timezone("UTC"));
        assert!(!is_valid_timezone("Invalid/Timezone"));
        // Legacy aliases resolve via the bundled tzdb even if the host lacks them.
        assert!(is_valid_timezone("US/Eastern"));
        assert!(is_valid_timezone("Asia/Calcutta"));
        assert_eq!(timezone_or_utc("Invalid/Timezone"), TimeZone::UTC);
    }

    #[test]
    fn days_before_formats_as_iso_date() {
        let d = jiff::civil::date(2026, 3, 2);
        assert_eq!(days_before(d, 2).to_string(), "2026-02-28");
        assert_eq!(days_before(d, 0).to_string(), "2026-03-02");
    }

    #[test]
    fn now_rfc3339_uses_utc_offset() {
        let s = now_rfc3339();
        assert!(s.ends_with("+00:00"), "{s}");
        assert!(s.parse::<Timestamp>().is_ok(), "{s}");
    }
}
