use std::{fmt, io::Write, str::FromStr, time::SystemTime};

use bytes::BytesMut;
use http::header::{HeaderValue, InvalidHeaderValue};

use crate::{
    date::DATE_VALUE_LENGTH, error::ParseError, header::TryIntoHeaderValue, helpers::MutWriter,
};

/// A timestamp with HTTP-style formatting and parsing.
///
/// For dates before 1970 or after 9999, [`try_into_value()`](TryIntoHeaderValue::try_into_value)
/// returns an error and [`Display`](fmt::Display) prints `<invalid HTTP date>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HttpDate(SystemTime);

impl_more::impl_newtype_from_into!(HttpDate [<=>] SystemTime);

impl HttpDate {
    fn checked_date(self) -> Option<httpdate::HttpDate> {
        // httpdate panics before the Unix epoch and from 10000-01-01 00:00:00 UTC.
        let elapsed = self.0.duration_since(SystemTime::UNIX_EPOCH).ok()?;

        if elapsed.as_secs() >= 253_402_300_800 {
            return None;
        }

        Some(httpdate::HttpDate::from(self.0))
    }
}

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
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.checked_date() {
            Some(date) => date.fmt(f),
            None => f.write_str("<invalid HTTP date>"),
        }
    }
}

impl TryIntoHeaderValue for HttpDate {
    type Error = InvalidHeaderValue;

    fn try_into_value(self) -> Result<HeaderValue, Self::Error> {
        let Some(date) = self.checked_date() else {
            // InvalidHeaderValue has no public constructor. A NUL byte always fails validation.
            return HeaderValue::from_bytes(b"\0");
        };

        let mut buf = BytesMut::with_capacity(DATE_VALUE_LENGTH);
        let mut wrt = MutWriter(&mut buf);

        // unwrap: date output is known to be well formed and of known length
        write!(wrt, "{date}").unwrap();

        HeaderValue::from_maybe_shared(buf.split().freeze())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn before_epoch() {
        let date = HttpDate::from(UNIX_EPOCH - Duration::from_secs(1));

        assert!(date.try_into_value().is_err());
        assert_eq!(date.to_string(), "<invalid HTTP date>");
    }

    #[test]
    fn year_10000() {
        let date = HttpDate::from(UNIX_EPOCH + Duration::from_secs(253_402_300_800));

        assert!(date.try_into_value().is_err());
        assert_eq!(date.to_string(), "<invalid HTTP date>");
    }

    #[test]
    fn supported_date_bounds() {
        let last = UNIX_EPOCH + Duration::from_secs(253_402_300_799);

        for (time, expected) in [
            (UNIX_EPOCH, "Thu, 01 Jan 1970 00:00:00 GMT"),
            (last, "Fri, 31 Dec 9999 23:59:59 GMT"),
        ] {
            let date = HttpDate::from(time);

            assert_eq!(date.try_into_value().unwrap(), expected);
            assert_eq!(date.to_string(), expected);
        }
    }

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
}
