// SPDX-License-Identifier: EUPL-1.2
//! DateTimes as instants: one parser and one spelling for every crate.

use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime, UtcOffset};

/// The last instant a broker DateTime can name; stands for "no end".
pub const MAX: OffsetDateTime = time::PrimitiveDateTime::MAX.assume_utc();
/// The first instant a broker DateTime can name; stands for "no start".
pub const MIN: OffsetDateTime = time::PrimitiveDateTime::MIN.assume_utc();

/// An RFC 3339 DateTime, `None` when `s` is none.
///
/// `T`, `t` or a space separates date and time. Second 60 is read in every
/// minute and is the first second of the next one, as PostgreSQL reads it.
pub fn parse(s: &str) -> Option<OffsetDateTime> {
    if !matches!(s.as_bytes().get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    match (s.get(..17), s.get(17..19), s.get(19..)) {
        (Some(minute), Some("60"), Some(rest)) => {
            OffsetDateTime::parse(&format!("{minute}59{rest}"), &Rfc3339)
                .ok()?
                .checked_add(Duration::SECOND)
        }
        _ => OffsetDateTime::parse(s, &Rfc3339).ok(),
    }
}

/// What the broker asks of an instant beyond [`OffsetDateTime`] itself.
pub trait DateTimeExt {
    /// `YYYY-MM-DDThh:mm:ss.mmmZ`, the finer digits cut off (4.6.3).
    fn to_utc_millis(self) -> String;
    /// Milliseconds since 1970, rounded down.
    fn unix_millis(self) -> i64;
    /// How long after `earlier` this is; negative when it is before.
    fn since(self, earlier: OffsetDateTime) -> Duration;
}

impl DateTimeExt for OffsetDateTime {
    fn to_utc_millis(self) -> String {
        // an offset can carry an instant out of the years RFC 3339 can spell
        let t = match self.checked_to_offset(UtcOffset::UTC) {
            Some(t) if t.year() < 0 => return "0000-01-01T00:00:00.000Z".into(),
            Some(t) => t,
            None => MAX,
        };
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            t.year(),
            u8::from(t.month()),
            t.day(),
            t.hour(),
            t.minute(),
            t.second(),
            t.millisecond()
        )
    }

    fn unix_millis(self) -> i64 {
        let ms = self.unix_timestamp_nanos().div_euclid(1_000_000);
        // years -9999..=9999 fit
        i64::try_from(ms).unwrap_or(i64::MAX)
    }

    fn since(self, earlier: OffsetDateTime) -> Duration {
        let nanos = self
            .unix_timestamp_nanos()
            .saturating_sub(earlier.unix_timestamp_nanos());
        Duration::nanoseconds_i128(nanos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_rfc_3339_and_the_stores_read() {
        for (s, utc) in [
            ("2026-01-02T03:04:05Z", "2026-01-02T03:04:05.000Z"),
            ("2026-01-02t03:04:05.6789z", "2026-01-02T03:04:05.678Z"),
            ("2026-01-02 03:04:05+02:00", "2026-01-02T01:04:05.000Z"),
            ("2026-01-02T03:04:60Z", "2026-01-02T03:05:00.000Z"),
            ("2016-12-31T23:59:60Z", "2017-01-01T00:00:00.000Z"),
            ("1969-12-31T23:59:59.9999Z", "1969-12-31T23:59:59.999Z"),
        ] {
            assert_eq!(
                parse(s).map(DateTimeExt::to_utc_millis).as_deref(),
                Some(utc),
                "{s}"
            );
        }
        for s in [
            "",
            "2026-01-02",
            "2026-01-02T03:04:05",
            "2026-01-02_03:04:05Z",
            "2026-13-02T03:04:05Z",
            "2026-02-30T03:04:05Z",
            "2026-01-02T24:00:00Z",
            "2026-01-02T03:04:61Z",
            "2026-01-02T03:04:05,5Z",
            "2026-01-02T03:04:05ZZ",
        ] {
            assert_eq!(parse(s), None, "{s:?}");
        }
    }

    #[test]
    fn the_edges_of_time_do_not_panic() {
        let late = parse("9999-12-31T23:59:59-05:00").expect("a DateTime");
        assert_eq!(late.to_utc_millis(), "9999-12-31T23:59:59.999Z");
        let early = parse("0000-01-01T00:00:00+05:00").expect("a DateTime");
        assert_eq!(early.to_utc_millis(), "0000-01-01T00:00:00.000Z");
        assert_eq!(parse("9999-12-31T23:59:60Z"), None);
        assert!(MAX.since(MIN) > Duration::ZERO && MIN.since(MAX) < Duration::ZERO);
        assert!(MIN.unix_millis() < 0 && MAX.unix_millis() > 0);
        assert_eq!(
            parse("1969-12-31T23:59:59.9999Z").map(DateTimeExt::unix_millis),
            Some(-1)
        );
    }
}
