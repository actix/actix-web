use std::{
    borrow::Cow,
    fmt::{self, Display},
    str::FromStr,
};

use bytes::Bytes;

use super::{HeaderValue, InvalidHeaderValue, TryIntoHeaderValue};
use crate::error::ParseError;

// RFC 9110 §8.8.3: etagc = %x21 / %x23-7E / obs-text
fn entity_validate_char(c: u8) -> bool {
    c == 0x21 || (0x23..=0x7e).contains(&c) || (c >= 0x80)
}

/// An entity tag, defined in [RFC 7232 §2.3].
///
/// An entity tag consists of a string enclosed by two literal double quotes.
/// Preceding the first double quote is an optional weakness indicator,
/// which always looks like `W/`. Examples for valid tags are `"xyzzy"` and
/// `W/"xyzzy"`.
///
/// # ABNF
/// ```plain
/// entity-tag = [ weak ] opaque-tag
/// weak       = %x57.2F ; "W/", case-sensitive
/// opaque-tag = DQUOTE *etagc DQUOTE
/// etagc      = %x21 / %x23-7E / obs-text
///            ; VCHAR except double quotes, plus obs-text
/// ```
///
/// # Comparison
/// To check if two entity tags are equivalent in an application always use the
/// `strong_eq` or `weak_eq` methods based on the context of the Tag. Only use
/// `==` to check if two tags are identical.
///
/// The example below shows the results for a set of entity-tag pairs and
/// both the weak and strong comparison function results:
///
/// | `ETag 1`| `ETag 2`| Strong Comparison | Weak Comparison |
/// |---------|---------|-------------------|-----------------|
/// | `W/"1"` | `W/"1"` | no match          | match           |
/// | `W/"1"` | `W/"2"` | no match          | no match        |
/// | `W/"1"` | `"1"`   | no match          | match           |
/// | `"1"`   | `"1"`   | match             | match           |
///
/// [RFC 7232 §2.3](https://www.rfc-editor.org/info/rfc7232/#section-2.3)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityTag {
    /// Weakness indicator for the tag
    pub weak: bool,

    // Keep the original bytes when the tag cannot be represented as UTF-8.
    tag: String,
    raw: Option<Box<[u8]>>,
}

impl EntityTag {
    /// Constructs a new `EntityTag`.
    ///
    /// # Panics
    /// If the tag contains invalid characters.
    pub fn new(weak: bool, tag: String) -> EntityTag {
        assert!(
            tag.bytes().all(entity_validate_char),
            "Invalid tag: {tag:?}"
        );

        EntityTag {
            weak,
            tag,
            raw: None,
        }
    }

    /// Constructs a new weak EntityTag.
    ///
    /// # Panics
    /// If the tag contains invalid characters.
    pub fn new_weak(tag: String) -> EntityTag {
        EntityTag::new(true, tag)
    }

    #[deprecated(since = "3.0.0", note = "Renamed to `new_weak`.")]
    pub fn weak(tag: String) -> EntityTag {
        Self::new_weak(tag)
    }

    /// Constructs a new strong EntityTag.
    ///
    /// # Panics
    /// If the tag contains invalid characters.
    pub fn new_strong(tag: String) -> EntityTag {
        EntityTag::new(false, tag)
    }

    #[deprecated(since = "3.0.0", note = "Renamed to `new_strong`.")]
    pub fn strong(tag: String) -> EntityTag {
        Self::new_strong(tag)
    }

    /// Returns the tag as text. Like `Display`, this replaces invalid UTF-8 with U+FFFD.
    ///
    /// Use [`strong_eq`](Self::strong_eq) or [`weak_eq`](Self::weak_eq) to compare the
    /// original bytes and [`TryIntoHeaderValue`] to serialize them.
    pub fn tag(&self) -> &str {
        self.tag.as_ref()
    }

    /// Sets tag.
    ///
    /// # Panics
    /// If the tag contains invalid characters.
    pub fn set_tag(&mut self, tag: impl Into<String>) {
        *self = Self::new(self.weak, tag.into());
    }

    fn as_bytes(&self) -> &[u8] {
        self.raw.as_deref().unwrap_or(self.tag.as_bytes())
    }

    /// For strong comparison two entity-tags are equivalent if both are not weak and their
    /// opaque-tags match character-by-character.
    pub fn strong_eq(&self, other: &EntityTag) -> bool {
        !self.weak && !other.weak && self.weak_eq(other)
    }

    /// For weak comparison two entity-tags are equivalent if their opaque-tags match
    /// character-by-character, regardless of either or both being tagged as "weak".
    pub fn weak_eq(&self, other: &EntityTag) -> bool {
        self.as_bytes() == other.as_bytes()
    }

    /// Returns the inverse of `strong_eq()`.
    pub fn strong_ne(&self, other: &EntityTag) -> bool {
        !self.strong_eq(other)
    }

    /// Returns inverse of `weak_eq()`.
    pub fn weak_ne(&self, other: &EntityTag) -> bool {
        !self.weak_eq(other)
    }

    pub(super) fn from_header(value: Option<&HeaderValue>) -> Result<Self, ParseError> {
        Self::from_bytes(value.ok_or(ParseError::Header)?.as_bytes())
    }

    fn from_bytes(value: &[u8]) -> Result<Self, ParseError> {
        let (weak, bytes) = match value {
            [b'"', tag @ .., b'"'] => (false, tag),
            [b'W', b'/', b'"', tag @ .., b'"'] => (true, tag),
            _ => return Err(ParseError::Header),
        };

        if !bytes.iter().copied().all(entity_validate_char) {
            return Err(ParseError::Header);
        }

        let (tag, raw) = match String::from_utf8_lossy(bytes) {
            Cow::Borrowed(s) => (s.to_owned(), None),
            Cow::Owned(s) => (s, Some(bytes.into())),
        };

        Ok(Self { weak, tag, raw })
    }

    /// Returns `None` only when a wildcard occurs without any valid entity tags.
    pub(super) fn parse_list<'a>(
        headers: impl Iterator<Item = &'a HeaderValue>,
    ) -> Option<Vec<Self>> {
        let mut tags = Vec::new();
        let mut wildcard = false;

        for header in headers {
            let mut rest = header.as_bytes();

            while !rest.is_empty() {
                let bytes = rest.trim_ascii_start();
                let mut quoted = false;

                // Only a leading quote or W/" opens a tag. The next quote always closes it,
                // since backslashes are literal in opaque tags (RFC 9110 §8.8.3).
                let end = bytes
                    .iter()
                    .enumerate()
                    .position(|(idx, &byte)| {
                        if byte == b'"' {
                            quoted = matches!(&bytes[..idx], b"" | b"W/");
                        }

                        byte == b',' && !quoted
                    })
                    .unwrap_or(bytes.len());

                let item = bytes[..end].trim_ascii_end();
                rest = bytes.get(end + 1..).unwrap_or_default();

                if item == b"*" {
                    wildcard = true;
                } else if let Ok(tag) = Self::from_bytes(item) {
                    tags.push(tag);
                }
            }
        }

        if wildcard && tags.is_empty() {
            None
        } else {
            Some(tags)
        }
    }

    pub(super) fn list_value(tags: &[Self]) -> Result<HeaderValue, InvalidHeaderValue> {
        let mut buf = Vec::new();

        for tag in tags {
            if !buf.is_empty() {
                buf.extend_from_slice(b", ");
            }

            if tag.weak {
                buf.extend_from_slice(b"W/");
            }

            buf.push(b'"');
            buf.extend_from_slice(tag.as_bytes());
            buf.push(b'"');
        }

        HeaderValue::from_maybe_shared(Bytes::from(buf))
    }
}

impl Display for EntityTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.weak {
            write!(f, "W/\"{}\"", self.tag)
        } else {
            write!(f, "\"{}\"", self.tag)
        }
    }
}

impl FromStr for EntityTag {
    type Err = ParseError;

    fn from_str(slice: &str) -> Result<Self, Self::Err> {
        Self::from_bytes(slice.as_bytes())
    }
}

impl TryIntoHeaderValue for EntityTag {
    type Error = InvalidHeaderValue;

    fn try_into_value(self) -> Result<HeaderValue, Self::Error> {
        Self::list_value(&[self])
    }
}

#[cfg(test)]
mod tests {
    use actix_http::test::TestRequest;
    use test_case::test_case;

    use super::EntityTag;
    use crate::http::header::{Header, IfMatch, IfNoneMatch, IF_MATCH, IF_NONE_MATCH};

    fn parse_conditions(lines: &[&str]) -> (IfMatch, IfNoneMatch) {
        let mut req = TestRequest::default();

        for &line in lines {
            req.append_header((IF_MATCH, line));
            req.append_header((IF_NONE_MATCH, line));
        }

        let req = req.finish();

        (
            IfMatch::parse(&req).unwrap(),
            IfNoneMatch::parse(&req).unwrap(),
        )
    }

    #[test]
    fn wildcard_matches_any_without_valid_tags() {
        for lines in [
            &["*", "*"][..],
            &["*, *"],
            &[" *\t,\t* "],
            &["*, foo"],
            &["foo", "*"],
        ] {
            assert_eq!(
                parse_conditions(lines),
                (IfMatch::Any, IfNoneMatch::Any),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn valid_entity_tags_take_precedence_over_wildcards() {
        for lines in [
            &["*", "\"a\""][..],
            &["\"a\"", "*"],
            &["*, \"a\""],
            &["\"a\", *"],
            &["*, foo", "\"a\", *"],
            &[r#"*, x", "a""#],
        ] {
            let tags = vec![EntityTag::new_strong("a".to_owned())];

            assert_eq!(
                parse_conditions(lines),
                (IfMatch::Items(tags.clone()), IfNoneMatch::Items(tags)),
                "{lines:?}"
            );
        }
    }

    #[test_case(r#"x", "a""#, EntityTag::new_strong("a".to_owned()); "strong tag")]
    #[test_case(r#"x", W/"a""#, EntityTag::new_weak("a".to_owned()); "weak tag")]
    #[test_case(r#"*, x", W/"a,b""#, EntityTag::new_weak("a,b".to_owned()); "weak tag with comma")]
    fn stray_quote_does_not_hide_later_tags(line: &str, tag: EntityTag) {
        let tags = vec![tag];

        assert_eq!(
            parse_conditions(&[line]),
            (IfMatch::Items(tags.clone()), IfNoneMatch::Items(tags)),
            "{line:?}"
        );
    }

    #[test]
    fn quoted_asterisks_are_entity_tags() {
        let tags = vec![
            EntityTag::new_strong("*".to_owned()),
            EntityTag::new_weak("a,*,b".to_owned()),
        ];

        assert_eq!(
            parse_conditions(&[r#"*, "*""#, r#"W/"a,*,b", *"#]),
            (IfMatch::Items(tags.clone()), IfNoneMatch::Items(tags))
        );
    }

    #[test]
    fn invalid_members_without_a_wildcard_keep_the_empty_list() {
        assert_eq!(
            parse_conditions(&["*foo, foo"]),
            (IfMatch::Items(vec![]), IfNoneMatch::Items(vec![]))
        );
    }

    #[test]
    fn test_etag_parse_success() {
        // Expected success
        assert_eq!(
            "\"foobar\"".parse::<EntityTag>().unwrap(),
            EntityTag::new_strong("foobar".to_owned())
        );
        assert_eq!(
            "\"\"".parse::<EntityTag>().unwrap(),
            EntityTag::new_strong("".to_owned())
        );
        assert_eq!(
            "W/\"weaktag\"".parse::<EntityTag>().unwrap(),
            EntityTag::new_weak("weaktag".to_owned())
        );
        assert_eq!(
            "W/\"\x65\x62\"".parse::<EntityTag>().unwrap(),
            EntityTag::new_weak("\x65\x62".to_owned())
        );
        assert_eq!(
            "W/\"\"".parse::<EntityTag>().unwrap(),
            EntityTag::new_weak("".to_owned())
        );
    }

    #[test]
    fn test_etag_parse_failures() {
        // Expected failures
        assert!("no-dquotes".parse::<EntityTag>().is_err());
        assert!("w/\"the-first-w-is-case-sensitive\""
            .parse::<EntityTag>()
            .is_err());
        assert!("".parse::<EntityTag>().is_err());
        assert!("\"unmatched-dquotes1".parse::<EntityTag>().is_err());
        assert!("unmatched-dquotes2\"".parse::<EntityTag>().is_err());
        assert!("matched-\"dquotes\"".parse::<EntityTag>().is_err());
    }

    #[test]
    fn test_etag_fmt() {
        assert_eq!(
            format!("{}", EntityTag::new_strong("foobar".to_owned())),
            "\"foobar\""
        );
        assert_eq!(format!("{}", EntityTag::new_strong("".to_owned())), "\"\"");
        assert_eq!(
            format!("{}", EntityTag::new_weak("weak-etag".to_owned())),
            "W/\"weak-etag\""
        );
        assert_eq!(
            format!("{}", EntityTag::new_weak("\u{0065}".to_owned())),
            "W/\"\x65\""
        );
        assert_eq!(format!("{}", EntityTag::new_weak("".to_owned())), "W/\"\"");
    }

    #[test]
    fn test_cmp() {
        // | ETag 1  | ETag 2  | Strong Comparison | Weak Comparison |
        // |---------|---------|-------------------|-----------------|
        // | `W/"1"` | `W/"1"` | no match          | match           |
        // | `W/"1"` | `W/"2"` | no match          | no match        |
        // | `W/"1"` | `"1"`   | no match          | match           |
        // | `"1"`   | `"1"`   | match             | match           |
        let mut etag1 = EntityTag::new_weak("1".to_owned());
        let mut etag2 = EntityTag::new_weak("1".to_owned());
        assert!(!etag1.strong_eq(&etag2));
        assert!(etag1.weak_eq(&etag2));
        assert!(etag1.strong_ne(&etag2));
        assert!(!etag1.weak_ne(&etag2));

        etag1 = EntityTag::new_weak("1".to_owned());
        etag2 = EntityTag::new_weak("2".to_owned());
        assert!(!etag1.strong_eq(&etag2));
        assert!(!etag1.weak_eq(&etag2));
        assert!(etag1.strong_ne(&etag2));
        assert!(etag1.weak_ne(&etag2));

        etag1 = EntityTag::new_weak("1".to_owned());
        etag2 = EntityTag::new_strong("1".to_owned());
        assert!(!etag1.strong_eq(&etag2));
        assert!(etag1.weak_eq(&etag2));
        assert!(etag1.strong_ne(&etag2));
        assert!(!etag1.weak_ne(&etag2));

        etag1 = EntityTag::new_strong("1".to_owned());
        etag2 = EntityTag::new_strong("1".to_owned());
        assert!(etag1.strong_eq(&etag2));
        assert!(etag1.weak_eq(&etag2));
        assert!(!etag1.strong_ne(&etag2));
        assert!(!etag1.weak_ne(&etag2));
    }
}
