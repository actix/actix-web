use std::{cmp::Ordering, fmt};

use derive_more::Error;

#[derive(Debug, Clone)]
enum HttpRangeParseError {
    InvalidRange,
    NoOverlap,
}

#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub struct ParseRangeErr(#[error(not(source))] HttpRangeParseError);

impl fmt::Display for ParseRangeErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Invalid Range header: ")?;
        f.write_str(match self.0 {
            HttpRangeParseError::InvalidRange => "invalid syntax",
            HttpRangeParseError::NoOverlap => "range starts after end of content",
        })
    }
}

/// HTTP Range header representation.
#[derive(Debug, Clone, Copy)]
pub struct HttpRange {
    /// Start of range.
    pub start: u64,

    /// Length of range.
    pub length: u64,
}

enum ParsedPos {
    Value(u64),
    Overflow,
}

fn parse_pos(digits: &str) -> ParsedPos {
    match digits.parse::<u64>() {
        Ok(val) => ParsedPos::Value(val),
        // Callers guarantee `digits` is non-empty ASCII digits, so parse failure is overflow.
        Err(_) => ParsedPos::Overflow,
    }
}

fn cmp_decimal(a: &str, b: &str) -> Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

impl HttpRange {
    /// Parses a Range HTTP header string as specified in [RFC 9110 §14.1.1].
    ///
    /// `header` is HTTP Range header (e.g. `bytes=0-9`).
    /// `size` is full size of response (file).
    ///
    /// [RFC 9110 §14.1.1]: https://www.rfc-editor.org/info/rfc9110/#section-14.1.1
    pub fn parse(header: &str, size: u64) -> Result<Vec<HttpRange>, ParseRangeErr> {
        let (unit, ranges_str) = header
            .split_once('=')
            .ok_or(ParseRangeErr(HttpRangeParseError::InvalidRange))?;

        if !unit.eq_ignore_ascii_case("bytes") {
            return Err(ParseRangeErr(HttpRangeParseError::InvalidRange));
        }

        let mut ranges = Vec::new();
        let mut has_spec = false;

        for raw in ranges_str.split(',') {
            let raw = raw.trim_matches([' ', '\t']);
            if raw.is_empty() {
                continue;
            }

            has_spec = true;

            if let Some(range) = Self::parse_single_range(raw, size).map_err(ParseRangeErr)? {
                ranges.push(range);
            }
        }

        // RFC 9110 §14.1.1: range-set = 1#range-spec requires at least one range-spec.
        if !has_spec {
            return Err(ParseRangeErr(HttpRangeParseError::InvalidRange));
        }

        if ranges.is_empty() {
            return Err(ParseRangeErr(HttpRangeParseError::NoOverlap));
        }

        Ok(ranges)
    }

    fn parse_single_range(raw: &str, size: u64) -> Result<Option<HttpRange>, HttpRangeParseError> {
        let (start_str, end_str) = raw
            .split_once('-')
            .ok_or(HttpRangeParseError::InvalidRange)?;

        if (start_str.is_empty() && end_str.is_empty())
            || !start_str.bytes().all(|b| b.is_ascii_digit())
            || !end_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(HttpRangeParseError::InvalidRange);
        }

        // Suffix-range: "-suffix-length"
        if start_str.is_empty() {
            return match parse_pos(end_str) {
                ParsedPos::Value(0) => Ok(None),
                ParsedPos::Value(n) => {
                    let length = n.min(size);
                    Ok(Some(HttpRange {
                        start: size - length,
                        length,
                    }))
                }
                ParsedPos::Overflow => Ok(Some(HttpRange {
                    start: 0,
                    length: size,
                })),
            };
        }

        // Open-ended int-range: "first-pos-"
        if end_str.is_empty() {
            return match parse_pos(start_str) {
                ParsedPos::Value(start) if start < size => Ok(Some(HttpRange {
                    start,
                    length: size - start,
                })),
                ParsedPos::Value(_) | ParsedPos::Overflow => Ok(None),
            };
        }

        // Bounded int-range: "first-pos-last-pos"
        if cmp_decimal(start_str, end_str).is_gt() {
            return Err(HttpRangeParseError::InvalidRange);
        }

        let start = match parse_pos(start_str) {
            ParsedPos::Value(start) if start < size => start,
            ParsedPos::Value(_) | ParsedPos::Overflow => return Ok(None),
        };

        let end = match parse_pos(end_str) {
            ParsedPos::Value(end) => end.min(size - 1),
            ParsedPos::Overflow => size - 1,
        };

        Ok(Some(HttpRange {
            start,
            length: end - start + 1,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T(&'static str, u64, Vec<HttpRange>);

    #[test]
    fn test_parse_rejects_malformed_positions() {
        for header in [
            "bytes=+0-+1",
            "bytes=+0-1",
            "bytes=0-+1",
            "bytes=+0-",
            "bytes=-+1",
            "bytes=0 - 1",
            "bytes=0 -1",
            "bytes=0- 1",
            "bytes=0 -",
            "bytes=- 1",
            "bytes=-\t1",
            "bytes=0\t-\t1",
            "bytes=0-1, +2-3",
            "bytes=0-1, 2 -3",
            "bytes=20 -30, 0-1",
            "bytes=20-+30, 0-1",
            "bytes=20--30, 0-1",
            "bytes=\u{a0}0-1",
            "bytes=0-\u{a0}1",
            "bytes=\u{660}-\u{661}",
        ] {
            HttpRange::parse(header, 10)
                .expect_err(&format!("Range {header:?} should be rejected"));
        }
    }

    #[test]
    fn test_parse_large_decimal_numerals() {
        let huge = "99999999999999999999999999999";
        let z50 = "0".repeat(50);

        // Large last-pos clamps to size - 1.
        let ranges = HttpRange::parse(&format!("bytes=0-{huge}"), 10).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 10));

        // Large suffix-length clamps to size.
        let ranges = HttpRange::parse(&format!("bytes=-{huge}"), 10).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 10));

        // Large first-pos is unsatisfiable (skipped when another valid range exists).
        let ranges = HttpRange::parse(&format!("bytes={huge}-,0-5"), 10).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 6));

        // Valid large bounded range beyond file is skipped; subsequent valid range is served.
        let ranges = HttpRange::parse(
            &format!("bytes=999999999999999999998-{z50}999999999999999999999,0-5"),
            10,
        )
        .unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 6));

        // Reversed large int-range is still invalid syntax (first-pos > last-pos).
        let err = HttpRange::parse(
            &format!("bytes={z50}999999999999999999999-999999999999999999998"),
            10,
        )
        .unwrap_err();
        assert!(matches!(err.0, HttpRangeParseError::InvalidRange));

        // Equal and standalone large ranges return NoOverlap (not InvalidRange).
        for header in [format!("bytes={huge}-"), format!("bytes={huge}-{huge}")] {
            let err = HttpRange::parse(&header, 10).unwrap_err();
            assert!(matches!(err.0, HttpRangeParseError::NoOverlap));
        }

        // Boundaries near u64::MAX do not overflow end - start + 1.
        let ranges = HttpRange::parse(&format!("bytes=0-{}", u64::MAX - 1), u64::MAX).unwrap();
        assert_eq!((ranges[0].start, ranges[0].length), (0, u64::MAX));

        let ranges =
            HttpRange::parse(&format!("bytes={}-{}", u64::MAX - 1, u64::MAX), u64::MAX).unwrap();
        assert_eq!((ranges[0].start, ranges[0].length), (u64::MAX - 1, 1));

        let err =
            HttpRange::parse(&format!("bytes={}-{}", u64::MAX, u64::MAX), u64::MAX).unwrap_err();
        assert!(matches!(err.0, HttpRangeParseError::NoOverlap));
    }

    #[test]
    fn test_parse_rejects_empty_range_set() {
        for header in ["", "bytes=", "bytes=   ", "bytes= , , "] {
            let err = HttpRange::parse(header, 10).unwrap_err();
            assert!(
                matches!(err.0, HttpRangeParseError::InvalidRange),
                "Range {header:?} should fail with InvalidRange"
            );
        }
    }

    #[test]
    fn test_parse_rfc_syntax_and_error_kinds() {
        let z50 = "0".repeat(50);

        // Case-insensitive unit and leading zeros.
        let ranges = HttpRange::parse(&format!("ByTeS={z50}0-{z50}5"), 10).unwrap();
        assert_eq!((ranges[0].start, ranges[0].length), (0, 6));

        let ranges = HttpRange::parse(&format!("bytes=-{z50}3"), 10).unwrap();
        assert_eq!((ranges[0].start, ranges[0].length), (7, 3));

        // Zero suffix is unsatisfiable (skipped when paired with valid range; NoOverlap alone).
        let ranges = HttpRange::parse("bytes=-000,0-1", 10).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 2));

        for header in [
            "bytes=-0".to_owned(),
            format!("bytes=-{z50}0"),
            "bytes=10-".to_owned(),
            "bytes=10-15".to_owned(),
        ] {
            let err = HttpRange::parse(&header, 10).unwrap_err();
            assert!(
                matches!(err.0, HttpRangeParseError::NoOverlap),
                "Range {header:?} should fail with NoOverlap"
            );
        }

        // Invalid syntax anywhere in the list poisons the whole header with InvalidRange.
        for header in [
            "items=0-1",
            " bytes=0-1",
            "bytes =0-1",
            "bytes=-",
            "bytes=005-002",
            "bytes=20-10, 0-1",
            "bytes=0-1, bytes=2-3",
            "bytes=0-1\r",
            "bytes=0-1\n",
            "bytes=0-1\0",
            "bytes=0-1\x0b",
            "bytes=0-1\x0c",
        ] {
            let err = HttpRange::parse(header, 10).unwrap_err();
            assert!(
                matches!(err.0, HttpRangeParseError::InvalidRange),
                "Range {header:?} should fail with InvalidRange"
            );
        }
    }

    #[test]
    fn test_parse() {
        let tests = vec![
            T("", 0, vec![]),
            T("", 1000, vec![]),
            T("foo", 0, vec![]),
            T("bytes=", 0, vec![]),
            T("bytes=7", 10, vec![]),
            T("bytes= 7 ", 10, vec![]),
            T("bytes=1-", 0, vec![]),
            T("bytes=5-4", 10, vec![]),
            T("bytes=0-2,5-4", 10, vec![]),
            T("bytes=2-5,4-3", 10, vec![]),
            T("bytes=--5,4--3", 10, vec![]),
            T("bytes=A-", 10, vec![]),
            T("bytes=A- ", 10, vec![]),
            T("bytes=A-Z", 10, vec![]),
            T("bytes= -Z", 10, vec![]),
            T("bytes=5-Z", 10, vec![]),
            T("bytes=Ran-dom, garbage", 10, vec![]),
            T("bytes=0x01-0x02", 10, vec![]),
            T("bytes=         ", 10, vec![]),
            T("bytes= , , ,   ", 10, vec![]),
            T(
                "bytes=0-9",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=0-",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=5-",
                10,
                vec![HttpRange {
                    start: 5,
                    length: 5,
                }],
            ),
            T(
                "bytes=0-20",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=15-,0-5",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 6,
                }],
            ),
            T(
                "bytes=1-2,5-",
                10,
                vec![
                    HttpRange {
                        start: 1,
                        length: 2,
                    },
                    HttpRange {
                        start: 5,
                        length: 5,
                    },
                ],
            ),
            T(
                "bytes=-2 , 7-",
                11,
                vec![
                    HttpRange {
                        start: 9,
                        length: 2,
                    },
                    HttpRange {
                        start: 7,
                        length: 4,
                    },
                ],
            ),
            T(
                "bytes=0-0 ,2-2, 7-",
                11,
                vec![
                    HttpRange {
                        start: 0,
                        length: 1,
                    },
                    HttpRange {
                        start: 2,
                        length: 1,
                    },
                    HttpRange {
                        start: 7,
                        length: 4,
                    },
                ],
            ),
            T(
                "bytes=-5",
                10,
                vec![HttpRange {
                    start: 5,
                    length: 5,
                }],
            ),
            T(
                "bytes=-15",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=0-499",
                10000,
                vec![HttpRange {
                    start: 0,
                    length: 500,
                }],
            ),
            T(
                "bytes=500-999",
                10000,
                vec![HttpRange {
                    start: 500,
                    length: 500,
                }],
            ),
            T(
                "bytes=-500",
                10000,
                vec![HttpRange {
                    start: 9500,
                    length: 500,
                }],
            ),
            T(
                "bytes=9500-",
                10000,
                vec![HttpRange {
                    start: 9500,
                    length: 500,
                }],
            ),
            T(
                "bytes=0-0,-1",
                10000,
                vec![
                    HttpRange {
                        start: 0,
                        length: 1,
                    },
                    HttpRange {
                        start: 9999,
                        length: 1,
                    },
                ],
            ),
            T(
                "bytes=500-600,601-999",
                10000,
                vec![
                    HttpRange {
                        start: 500,
                        length: 101,
                    },
                    HttpRange {
                        start: 601,
                        length: 399,
                    },
                ],
            ),
            T(
                "bytes=500-700,601-999",
                10000,
                vec![
                    HttpRange {
                        start: 500,
                        length: 201,
                    },
                    HttpRange {
                        start: 601,
                        length: 399,
                    },
                ],
            ),
            // Allow whitespace and empty elements in the range list.
            T(
                "bytes=   1-2   ,  4-5, 7-8 , ,,",
                11,
                vec![
                    HttpRange {
                        start: 1,
                        length: 2,
                    },
                    HttpRange {
                        start: 4,
                        length: 2,
                    },
                    HttpRange {
                        start: 7,
                        length: 2,
                    },
                ],
            ),
        ];

        for t in tests {
            let header = t.0;
            let size = t.1;
            let expected = t.2;

            let res = HttpRange::parse(header, size);

            if let Err(err) = res {
                if expected.is_empty() {
                    continue;
                } else {
                    panic!("parse({header}, {size}) returned error {err:?}");
                }
            }

            let got = res.unwrap();

            if got.len() != expected.len() {
                panic!(
                    "len(parseRange({}, {})) = {}, want {}",
                    header,
                    size,
                    got.len(),
                    expected.len()
                );
            }

            for i in 0..expected.len() {
                if got[i].start != expected[i].start {
                    panic!(
                        "parseRange({}, {})[{}].start = {}, want {}",
                        header, size, i, got[i].start, expected[i].start
                    )
                }
                if got[i].length != expected[i].length {
                    panic!(
                        "parseRange({}, {})[{}].length = {}, want {}",
                        header, size, i, got[i].length, expected[i].length
                    )
                }
            }
        }
    }
}
