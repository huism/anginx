//! # HTTP date parsing
//!
//! Mirrors nginx `src/core/ngx_parse_time.c`'s `ngx_parse_http_time`.
//!
//! # Simplification decisions
//!
//! - Only IMF-fixdate is supported (RFC 7231, e.g.
//!   `Sun, 27 Dec 2026 16:20:00 GMT`); nginx also accepts RFC 850 and
//!   asctime formats (modern clients always send IMF-fixdate for
//!   conditional requests; the others are left for later)
//! - Parse failure → `None` (callers fold this per nginx semantics:
//!   `ngx_parse_http_time` failure returns 0)
//! - UTC only (GMT/Z suffix; same as nginx)

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Civil date → days since 1970-01-01 (the inverse of
/// [`civil_from_days`], Howard Hinnant's days_from_civil algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m as i64 - 3 } else { m as i64 + 9 }; // [0, 11] (March-based)
    let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn month_index(name: &[u8]) -> Option<u32> {
    for (i, m) in MONTHS.iter().enumerate() {
        if name.len() >= 3 && name[..3].eq_ignore_ascii_case(m.as_bytes()) {
            return Some(i as u32 + 1);
        }
    }
    None
}

/// Parse an IMF-fixdate into Unix seconds (dates before 1970 →
/// `None`).
///
/// Tolerance (a subset of `ngx_parse_http_time`'s leniency): the
/// weekday prefix may be omitted, whitespace is tolerated, and the
/// month name is case-insensitive (first 3 characters only).
///
/// ```
/// use ngx_http::http_date::parse_http_time;
///
/// assert_eq!(parse_http_time("Sun, 27 Dec 2026 16:20:00 GMT"), Some(1_798_388_400));
/// assert_eq!(parse_http_time("27 Dec 2026 16:20:00 GMT"), Some(1_798_388_400));
/// assert_eq!(parse_http_time("not a date"), None);
/// ```
pub fn parse_http_time(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let mut i = 0;

    // optional weekday prefix: "Sun, " / "Sunday," (find the comma and skip; it must be within the first 10 bytes)
    if let Some(comma_pos) = b.iter().position(|&c| c == b',') {
        if comma_pos <= 9 {
            i = comma_pos + 1;
        }
    }
    // skip whitespace
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }

    // day: 1-2 digits
    let (day, ni) = parse_u32_range(b, i, 1, 31)?;
    i = ni;
    skip_spaces(b, &mut i);

    // month: 3-character name
    if i + 3 > b.len() {
        return None;
    }
    let month = month_index(&b[i..i + 3])?;
    i += 3;
    skip_spaces(b, &mut i);

    // year: 4 digits
    let (year, ni) = parse_u32_range(b, i, 1970, 9999)?;
    i = ni;
    skip_spaces(b, &mut i);

    // time: HH:MM:SS
    let (hh, ni) = parse_u32_range(b, i, 0, 23)?;
    i = ni;
    if i >= b.len() || b[i] != b':' {
        return None;
    }
    i += 1;
    let (mm, ni) = parse_u32_range(b, i, 0, 59)?;
    i = ni;
    if i >= b.len() || b[i] != b':' {
        return None;
    }
    i += 1;
    let (ss, ni) = parse_u32_range(b, i, 0, 59)?;
    i = ni;

    // trailing tolerance: whitespace + "GMT"/"Z"/empty (no offset validation on the zone suffix)
    skip_spaces(b, &mut i);
    let _ = i;

    let days = days_from_civil(year as i64, month, day);
    if days < 0 {
        return None;
    }
    Some(days as u64 * 86_400 + hh as u64 * 3600 + mm as u64 * 60 + ss as u64)
}

fn skip_spaces(b: &[u8], i: &mut usize) {
    while *i < b.len() && (b[*i] == b' ' || b[*i] == b'\t') {
        *i += 1;
    }
}

/// Parse 1-4 decimal digits and validate the range.
fn parse_u32_range(b: &[u8], mut i: usize, min: u32, max: u32) -> Option<(u32, usize)> {
    let mut v: u32 = 0;
    let mut digits = 0;
    while i < b.len() && b[i].is_ascii_digit() && digits < 4 {
        v = v * 10 + (b[i] - b'0') as u32;
        i += 1;
        digits += 1;
    }
    if digits == 0 || v < min || v > max {
        return None;
    }
    Some((v, i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ngx_core::log::civil_from_days;

    #[test]
    fn days_roundtrip_with_ngx_core() {
        // days_from_civil and the ngx-core civil_from_days are inverses
        for days in [-719_468i64, 0, 1, 19_000, 20_814, 25_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "days={}", days);
        }
    }

    #[test]
    fn parse_imf_fixdate() {
        assert_eq!(
            parse_http_time("Sun, 27 Dec 2026 16:20:00 GMT"),
            Some(1_798_329_600 + 58_800)
        );
        assert_eq!(parse_http_time("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
    }

    #[test]
    fn parse_tolerant_forms() {
        // no weekday prefix
        assert_eq!(
            parse_http_time("27 Dec 2026 16:20:00 GMT"),
            Some(1_798_329_600 + 58_800)
        );
        // extra whitespace
        assert_eq!(
            parse_http_time("  27  Dec  2026  16:20:00  GMT"),
            Some(1_798_329_600 + 58_800)
        );
        // month casing
        assert_eq!(
            parse_http_time("27 dec 2026 16:20:00 GMT"),
            Some(1_798_329_600 + 58_800)
        );
        // full weekday name
        assert_eq!(
            parse_http_time("Sunday, 27 Dec 2026 16:20:00 GMT"),
            Some(1_798_329_600 + 58_800)
        );
    }

    #[test]
    fn parse_failures() {
        assert_eq!(parse_http_time(""), None);
        assert_eq!(parse_http_time("not a date"), None);
        assert_eq!(parse_http_time("32 Dec 2026 00:00:00 GMT"), None); // day out of range
        assert_eq!(parse_http_time("27 Xxx 2026 00:00:00 GMT"), None); // illegal month name
        assert_eq!(parse_http_time("27 Dec 2026 25:00:00 GMT"), None); // hour out of range
        assert_eq!(parse_http_time("27 Dec 1969 00:00:00 GMT"), None); // before 1970
    }

    #[test]
    fn parse_known_values() {
        // inverse check against response.rs format_http_date
        let secs = 1_704_067_200; // 2024-01-01 00:00:00 UTC
        let formatted = crate::response::format_http_date(secs);
        assert_eq!(parse_http_time(&formatted), Some(secs));
    }
}
