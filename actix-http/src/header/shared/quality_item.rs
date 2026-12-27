use std::{borrow::Cow, cmp, fmt, iter, str};

use super::Quality;
use crate::error::ParseError;

/// Represents an item with a quality value as defined
/// in [RFC 7231 §5.3.1](https://www.rfc-editor.org/info/rfc7231/#section-5.3.1).
///
/// # Parsing and Formatting
/// This wrapper be used to parse header value items that have a q-factor annotation as well as
/// serialize items with a their q-factor.
///
/// When parsing, the `q` parameter is recognized at any position outside quoted parameter values.
/// Other parameters are preserved for the wrapped item's parser. Quoted values can contain
/// non-ASCII text. Parsing fails if a quoted string is not closed.
///
/// # Ordering
/// Since this context of use for this type is header value items, ordering is defined for
/// `QualityItem`s but _only_ considers the item's quality. Order of appearance should be used as
/// the secondary sorting parameter; i.e., a stable sort over the quality values will produce a
/// correctly sorted sequence.
///
/// # Examples
/// ```
/// # use actix_http::header::{QualityItem, q};
/// let q_item: QualityItem<String> = "hello;q=0.3".parse().unwrap();
/// assert_eq!(&q_item.item, "hello");
/// assert_eq!(q_item.quality, q(0.3));
///
/// // note that format is normalized compared to parsed item
/// assert_eq!(q_item.to_string(), "hello; q=0.3");
///
/// // item with q=0.3 is greater than item with q=0.1
/// let q_item_fallback: QualityItem<String> = "abc;q=0.1".parse().unwrap();
/// assert!(q_item > q_item_fallback);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityItem<T> {
    /// The wrapped contents of the field.
    pub item: T,

    /// The quality (client or server preference) for the value.
    pub quality: Quality,
}

impl<T> QualityItem<T> {
    /// Constructs a new `QualityItem` from an item and a quality value.
    ///
    /// The item can be of any type. The quality should be a value in the range [0, 1].
    pub fn new(item: T, quality: Quality) -> Self {
        QualityItem { item, quality }
    }

    /// Constructs a new `QualityItem` from an item, using the maximum q-value.
    pub fn max(item: T) -> Self {
        Self::new(item, Quality::MAX)
    }

    /// Constructs a new `QualityItem` from an item, using the minimum, non-zero q-value.
    pub fn min(item: T) -> Self {
        Self::new(item, Quality::MIN)
    }

    /// Constructs a new `QualityItem` from an item, using zero q-value of zero.
    pub fn zero(item: T) -> Self {
        Self::new(item, Quality::ZERO)
    }
}

impl<T: PartialEq> PartialOrd for QualityItem<T> {
    fn partial_cmp(&self, other: &QualityItem<T>) -> Option<cmp::Ordering> {
        self.quality.partial_cmp(&other.quality)
    }
}

impl<T: fmt::Display> fmt::Display for QualityItem<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.item, f)?;

        match self.quality {
            // q-factor value is implied for max value
            Quality::MAX => Ok(()),

            // fast path for zero
            Quality::ZERO => f.write_str("; q=0"),

            // quality formatting is already using itoa
            q => write!(f, "; q={}", q),
        }
    }
}

impl<T: str::FromStr> str::FromStr for QualityItem<T> {
    type Err = ParseError;

    fn from_str(q_item_str: &str) -> Result<Self, Self::Err> {
        let mut parameter_start = None;
        let mut quality_parameter = None;
        let mut quoted = false;
        let mut escaped = false;

        // Only unquoted semicolons delimit parameters; quoted-pairs escape the next byte.
        for (index, byte) in q_item_str.bytes().chain(iter::once(b';')).enumerate() {
            if escaped {
                // skip escaped char
                escaped = false;
                continue;
            }

            match byte {
                // Only quoted parameter values can contain obs-text.
                0x80..=0xff if !quoted => return Err(ParseError::Header),

                b'\\' if quoted => escaped = true,

                b'"' => quoted = !quoted,

                b';' if !quoted => {
                    if let Some(start) = parameter_start {
                        let attribute = q_item_str[start + 1..index].trim();

                        // Retain the existing rejection of a short final attribute.
                        if index == q_item_str.len() && attribute.len() < 2 {
                            return Err(ParseError::Header);
                        }

                        if attribute.starts_with("q=") || attribute.starts_with("Q=") {
                            // Preserve the existing last-quality-parameter behavior.
                            quality_parameter = Some((start, index, &attribute[2..]));
                        }
                    }

                    parameter_start = Some(index);
                }

                _ => {}
            }
        }

        if quoted {
            return Err(ParseError::Header);
        }

        let mut raw_item = Cow::Borrowed(q_item_str);
        let mut quality = Quality::MAX;

        if let Some((start, end, value)) = quality_parameter {
            // Parse decimal digits directly to preserve the specified precision.
            quality = match value.as_bytes() {
                [b'0'] => Quality::ZERO,
                [b'1'] => Quality::MAX,

                [b'0', b'.', digits @ ..]
                    if digits.len() <= 3 && digits.iter().all(u8::is_ascii_digit) =>
                {
                    let mut value = 0;
                    let mut place = 100;

                    for &digit in digits {
                        value += u16::from(digit - b'0') * place;
                        place /= 10;
                    }

                    Quality(value)
                }

                [b'1', b'.', digits @ ..]
                    if digits.len() <= 3 && digits.iter().all(|&digit| digit == b'0') =>
                {
                    Quality::MAX
                }

                _ => return Err(ParseError::Header),
            };

            raw_item = if end == q_item_str.len() {
                Cow::Borrowed(q_item_str[..start].trim())
            } else {
                Cow::Owned([&q_item_str[..start], &q_item_str[end..]].concat())
            };
        }

        let item = raw_item.parse::<T>().map_err(|_| ParseError::Header)?;

        Ok(QualityItem::new(item, quality))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obs_text_in_quoted_parameter() {
        let parsed =
            r#"text/plain; note="café; q=0.8"; q=0.2"#.parse::<QualityItem<mime::Mime>>().unwrap();

        assert_eq!(parsed.item.get_param("note").unwrap(), "café; q=0.8");
        assert_eq!(parsed.quality, Quality(200));

        for input in ["café", "text/plain; note=café", "text/plain; q=0.é"] {
            assert!(input.parse::<QualityItem<String>>().is_err(), "{input}");
        }
    }

    #[test]
    fn quality_parameter_position() {
        for input in [
            "text/plain; q=0.2; charset=utf-8; format=flowed",
            "text/plain; charset=utf-8; Q=0.2; format=flowed",
            "text/plain; charset=utf-8; format=flowed; q=0.2",
        ] {
            let parsed = input.parse::<QualityItem<mime::Mime>>().unwrap();

            assert_eq!(parsed.quality, Quality(200), "{input}");
            assert_eq!(
                parsed.item,
                "text/plain; charset=utf-8; format=flowed"
                    .parse::<mime::Mime>()
                    .unwrap(),
                "{input}"
            );
        }
    }

    #[test]
    fn unterminated_quote_rejects_quality_item() {
        let original = QualityItem::new(String::from(r#"a"b"#), Quality(500));
        let shown = original.to_string();

        assert_eq!(shown, r#"a"b; q=0.5"#);
        shown.parse::<QualityItem<String>>().unwrap_err();
    }

    #[test]
    fn quoted_quality_is_not_parameter() {
        for input in [
            r#"text/plain; note="x; q=0.2""#,
            r#"text/plain; note="x; q=invalid""#,
            r#"text/plain; note="x;Q=0""#,
            r#"text/plain; note="x\";q=0.2""#,
            r#"text/plain; note="x\\;q=0.2""#,
        ] {
            let parsed = input.parse::<QualityItem<String>>().unwrap();

            assert_eq!(parsed.item, input);
            assert_eq!(parsed.quality, Quality::MAX, "{input}");
        }
    }

    #[test]
    fn quality_parameter_with_quoted_parameters() {
        for input in [
            r#"text/plain; q=0.2; note="x; q=0.8"; format=flowed"#,
            r#"text/plain; note="x; q=0.8"; q=0.2; format=flowed"#,
            r#"text/plain; note="x; q=0.8"; format=flowed; q=0.2"#,
        ] {
            let parsed = input.parse::<QualityItem<mime::Mime>>().unwrap();

            assert_eq!(parsed.quality, Quality(200), "{input}");
            assert_eq!(parsed.item.get_param("note").unwrap(), "x; q=0.8");
            assert_eq!(parsed.item.get_param("format").unwrap(), "flowed");
            assert!(parsed.item.get_param("q").is_none(), "{input}");
        }
    }

    #[test]
    fn invalid_quality_not_last() {
        for quality in ["2", "invalid", "0.2739999", "NaN", "", "-1"] {
            for input in [
                format!("text/plain; q={quality}; charset=utf-8"),
                format!("text/plain; charset=utf-8; Q={quality}; format=flowed"),
            ] {
                assert!(
                    input.parse::<QualityItem<mime::Mime>>().is_err(),
                    "accepted invalid quality in {input}"
                );
            }
        }
    }

    #[test]
    fn ordinary_parameters_keep_default_quality() {
        for input in [
            "text/plain; charset=utf-8",
            "text/plain; charset=utf-8; format=flowed",
            "text/plain; quality=0.2; query=yes",
        ] {
            let parsed = input.parse::<QualityItem<mime::Mime>>().unwrap();
            assert_eq!(parsed.quality, Quality::MAX, "{input}");
            assert_eq!(parsed.item, input.parse::<mime::Mime>().unwrap());
        }
    }

    #[test]
    fn generic_item_keeps_unrelated_parameters() {
        for (input, expected) in [
            ("hello; q=0.2; extension=yes", "hello; extension=yes"),
            (
                r#"hello; note="x; q=invalid"; q=0.2; extension=yes"#,
                r#"hello; note="x; q=invalid"; extension=yes"#,
            ),
            ("  hello  ; q=0.2  ", "hello"),
            ("hello; q=0.1; q=0.2", "hello; q=0.1"),
        ] {
            let parsed = input.parse::<QualityItem<String>>().unwrap();
            assert_eq!(parsed.item, expected, "{input}");
            assert_eq!(parsed.quality, Quality(200), "{input}");
        }
    }

    // copy of encoding from actix-web headers
    #[allow(clippy::enum_variant_names)] // allow Encoding prefix on EncodingExt
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Encoding {
        Chunked,
        Brotli,
        Gzip,
        Deflate,
        Compress,
        Identity,
        Trailers,
        EncodingExt(String),
    }

    impl_more::impl_display_enum! {
        Encoding:
        Chunked => "chunked",
        Brotli => "br",
        Gzip => "gzip",
        Deflate => "deflate",
        Compress => "compress",
        Identity => "identity",
        Trailers => "trailers",
        EncodingExt(s) => "{s}",
    }

    impl str::FromStr for Encoding {
        type Err = crate::error::ParseError;

        fn from_str(s: &str) -> Result<Encoding, crate::error::ParseError> {
            use Encoding::*;

            match s {
                "chunked" => Ok(Chunked),
                "br" => Ok(Brotli),
                "deflate" => Ok(Deflate),
                "gzip" => Ok(Gzip),
                "compress" => Ok(Compress),
                "identity" => Ok(Identity),
                "trailers" => Ok(Trailers),
                _ => Ok(EncodingExt(s.to_owned())),
            }
        }
    }

    #[test]
    fn test_quality_item_fmt_q() {
        assert_eq!(QualityItem::max(Encoding::Chunked).to_string(), "chunked");

        assert_eq!(
            QualityItem::new(Encoding::Chunked, Quality(1)).to_string(),
            "chunked; q=0.001",
        );
    }

    #[test]
    fn test_quality_item_fmt_q_05() {
        let x = QualityItem {
            item: Encoding::EncodingExt("identity".to_owned()),
            quality: Quality(500),
        };

        assert_eq!(x.to_string(), "identity; q=0.5");
    }

    #[test]
    fn test_quality_item_fmt_q_0() {
        let x = QualityItem {
            item: Encoding::EncodingExt("identity".to_owned()),
            quality: Quality::ZERO,
        };

        assert_eq!(x.to_string(), "identity; q=0");
    }

    #[test]
    fn test_quality_item_from_str1() {
        let x = "chunked".parse::<QualityItem<Encoding>>().unwrap();

        assert_eq!(
            x,
            QualityItem {
                item: Encoding::Chunked,
                quality: Quality(1000),
            }
        );
    }

    #[test]
    fn test_quality_item_from_str2() {
        let x = "chunked; q=1".parse::<QualityItem<Encoding>>().unwrap();

        assert_eq!(
            x,
            QualityItem {
                item: Encoding::Chunked,
                quality: Quality(1000),
            }
        );
    }

    #[test]
    fn test_quality_item_from_str3() {
        let x = "gzip; q=0.5".parse::<QualityItem<Encoding>>().unwrap();

        assert_eq!(
            x,
            QualityItem {
                item: Encoding::Gzip,
                quality: Quality(500),
            }
        );
    }

    #[test]
    fn test_quality_item_from_str4() {
        let x = "gzip; q=0.273".parse::<QualityItem<Encoding>>().unwrap();

        assert_eq!(
            x,
            QualityItem {
                item: Encoding::Gzip,
                quality: Quality(273),
            }
        );
    }

    #[test]
    fn test_quality_item_from_str5() {
        "gzip; q=0.2739999"
            .parse::<QualityItem<Encoding>>()
            .unwrap_err();
    }

    #[test]
    fn test_quality_item_from_str6() {
        "gzip; q=2".parse::<QualityItem<Encoding>>().unwrap_err();
    }

    #[test]
    fn quality_value_rejects_invalid_numeric_syntax() {
        for value in [
            "", ".5", ".0001", "+0.5", "-0", "-0.0", "00.5", "00001", "1e-1", "1e-4", "0.0000",
            "1.0000", "1.001", "0.0.1", "NaN", "inf", " 0.5", "\"0.5\"",
        ] {
            let input = format!("gzip; q={value}");

            assert!(
                input.parse::<QualityItem<Encoding>>().is_err(),
                "accepted invalid quality in {input:?}"
            );
        }
    }

    #[test]
    fn quality_value_accepts_valid_numeric_syntax() {
        for (value, expected) in [
            ("0", Quality::ZERO),
            ("0.", Quality::ZERO),
            ("0.0", Quality::ZERO),
            ("0.00", Quality::ZERO),
            ("0.000", Quality::ZERO),
            ("0.001", Quality::MIN),
            ("0.01", Quality(10)),
            ("0.1", Quality(100)),
            ("0.10", Quality(100)),
            ("0.100", Quality(100)),
            ("0.999", Quality(999)),
            ("1", Quality::MAX),
            ("1.", Quality::MAX),
            ("1.0", Quality::MAX),
            ("1.00", Quality::MAX),
            ("1.000", Quality::MAX),
        ] {
            let input = format!("gzip; q={value}");
            let parsed = input.parse::<QualityItem<Encoding>>().unwrap();

            assert_eq!(parsed.quality, expected, "{input}");
        }
    }

    #[test]
    fn quality_value_preserves_thousandths() {
        for value in 0..1000 {
            let input = format!("gzip; q=0.{value:03}");
            let parsed = input.parse::<QualityItem<Encoding>>().unwrap();

            assert_eq!(parsed.quality, Quality(value), "{input}");
        }
    }

    #[test]
    fn test_quality_item_ordering() {
        let x = "gzip; q=0.5".parse::<QualityItem<Encoding>>().unwrap();
        let y = "gzip; q=0.273".parse::<QualityItem<Encoding>>().unwrap();

        assert!(x > y);
    }

    #[test]
    fn test_fuzzing_bugs() {
        "99999;".parse::<QualityItem<String>>().unwrap_err();

        "\x0d;;;=\u{d6aa}=="
            .parse::<QualityItem<String>>()
            .unwrap_err();
    }
}
