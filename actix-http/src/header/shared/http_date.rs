use std::{fmt, io::Write, str::FromStr, time::SystemTime};

use bytes::BytesMut;
use http::header::{HeaderValue, InvalidHeaderValue};

use crate::{
    date::DATE_VALUE_LENGTH, error::ParseError, header::TryIntoHeaderValue, helpers::MutWriter,
};

/// A timestamp with HTTP-style formatting and parsing.
///
/// # Supported range
///
/// Formatting and header conversion support dates from the Unix epoch (1970-01-01 00:00:00 UTC)
/// up to, but not including, 10000-01-01 00:00:00 UTC. Values outside this range cause a panic
/// when formatted with `Display` or converted with `try_into_value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HttpDate(SystemTime);

impl_more::impl_newtype_from_into!(HttpDate [<=>] SystemTime);

impl FromStr for HttpDate {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<HttpDate, ParseError> {
        match httpdate::parse_http_date(s) {
            Ok(sys_time) => Ok(HttpDate(sys_time)),
            Err(_) => Err(ParseError::Header),
        }
    }
}

impl fmt::Display for HttpDate {
    /// Formats the date as an HTTP-date.
    ///
    /// # Panics
    ///
    /// Panics if the date is before the Unix epoch or at or after 10000-01-01 UTC.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        httpdate::HttpDate::from(self.0).fmt(f)
    }
}

impl TryIntoHeaderValue for HttpDate {
    type Error = InvalidHeaderValue;

    /// Converts the date to a header value.
    ///
    /// # Panics
    ///
    /// Panics if the date is before the Unix epoch or at or after 10000-01-01 UTC.
    fn try_into_value(self) -> Result<HeaderValue, Self::Error> {
        let mut buf = BytesMut::with_capacity(DATE_VALUE_LENGTH);
        let mut wrt = MutWriter(&mut buf);

        // unwrap: date output is known to be well formed and of known length
        write!(wrt, "{}", self).unwrap();

        HeaderValue::from_maybe_shared(buf.split().freeze())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn date_header() {
        macro_rules! assert_parsed_date {
            ($case:expr, $exp:expr) => {
                assert_eq!($case.parse::<HttpDate>().unwrap(), $exp);
            };
        }

        // 784198117 = SystemTime::from(datetime!(1994-11-07 08:48:37).assume_utc()).duration_since(SystemTime::UNIX_EPOCH));
        let nov_07 = HttpDate(SystemTime::UNIX_EPOCH + Duration::from_secs(784198117));

        assert_parsed_date!("Mon, 07 Nov 1994 08:48:37 GMT", nov_07);
        assert_parsed_date!("Monday, 07-Nov-94 08:48:37 GMT", nov_07);
        assert_parsed_date!("Mon Nov  7 08:48:37 1994", nov_07);

        assert!("this-is-no-date".parse::<HttpDate>().is_err());
    }

    #[test]
    #[should_panic]
    fn formatting_pre_epoch_date_panics() {
        let before_epoch = HttpDate(SystemTime::UNIX_EPOCH - Duration::from_secs(1));
        let _ = before_epoch.to_string();
    }

    /// Seconds from the Unix epoch to 10000-01-01 00:00:00 UTC.
    const END_OF_RANGE_SECS: u64 = 253_402_300_800;

    #[test]
    fn try_into_value_converts_a_valid_date() {
        let nov_07 = HttpDate(SystemTime::UNIX_EPOCH + Duration::from_secs(784198117));

        let value = nov_07.try_into_value().unwrap();

        assert_eq!(value, "Mon, 07 Nov 1994 08:48:37 GMT");
    }

    #[test]
    fn try_into_value_converts_the_last_valid_second() {
        let last = HttpDate(SystemTime::UNIX_EPOCH + Duration::from_secs(END_OF_RANGE_SECS - 1));

        assert!(last.try_into_value().is_ok());
    }

    #[test]
    #[should_panic]
    fn try_into_value_panics_before_epoch() {
        let before_epoch = HttpDate(SystemTime::UNIX_EPOCH - Duration::from_secs(1));

        let _ = before_epoch.try_into_value();
    }

    #[test]
    #[should_panic]
    fn try_into_value_panics_at_end_of_range() {
        let at_end = HttpDate(SystemTime::UNIX_EPOCH + Duration::from_secs(END_OF_RANGE_SECS));

        let _ = at_end.try_into_value();
    }
}
