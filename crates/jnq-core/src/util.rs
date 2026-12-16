//! Small helpers that exist to match JavaScript's numeric / date behaviour exactly.

/// JavaScript's `Math.round`: halves round toward +infinity (`-2.5 -> -2`), unlike Rust's `f64::round`
/// (half away from zero, `-2.5 -> -3`). Shindo values are often negative, so this matters.
pub fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 {
        f + 1.0
    } else {
        f
    }
}

/// Days since 1970-01-01 for a proleptic-Gregorian civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Inverse of [`days_from_civil`].
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `Date.UTC(y, m, d, h, mi, s)` in milliseconds (month is 1-based here).
pub fn utc_ms(y: i64, m: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    (days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + s) * 1000
}

/// `new Date(ms).toISOString()`, e.g. `2026-11-24T12:34:56.789Z`.
pub fn iso_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let milli = ms.rem_euclid(1000);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86400));
    let sod = secs.rem_euclid(86400);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y,
        mo,
        d,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60,
        milli
    )
}

/// Wall clock in milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_round_matches_javascript() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(-2.5), -2.0); // Rust's round() gives -3
        assert_eq!(js_round(-2.4), -2.0);
        assert_eq!(js_round(-2.6), -3.0);
        assert_eq!(js_round(0.49999999999999994), 0.0);
        assert_eq!(js_round(-0.0), -0.0);
    }

    #[test]
    fn civil_roundtrip_and_iso() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(days_from_civil(2026, 11, 24)), (2026, 11, 24));
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
        // 2026-11-24T12:34:56.789Z
        assert_eq!(iso_utc(utc_ms(2026, 11, 24, 12, 34, 56) + 789), "2026-11-24T12:34:56.789Z");
        assert_eq!(iso_utc(utc_ms(2000, 2, 29, 23, 59, 59)), "2000-02-29T23:59:59.000Z");
    }
}
