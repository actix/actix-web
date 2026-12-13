use std::{borrow::Cow, fmt, str};

use super::common_header;
use crate::http::header;

common_header! {
    /// `Cache-Control` header, defined
    /// in [RFC 7234 §5.2](https://www.rfc-editor.org/info/rfc7234/#section-5.2).
    ///
    /// The `Cache-Control` header field is used to specify directives for
    /// caches along the request/response chain.  Such cache directives are
    /// unidirectional in that the presence of a directive in a request does
    /// not imply that the same directive is to be given in the response.
    ///
    /// # ABNF
    /// ```text
    /// Cache-Control   = 1#cache-directive
    /// cache-directive = token [ "=" ( token / quoted-string ) ]
    /// ```
    ///
    /// # Example Values
    /// * `no-cache`
    /// * `private, community="UCI"`
    /// * `max-age=30`
    ///
    /// # Examples
    /// ```
    /// use actix_web::HttpResponse;
    /// use actix_web::http::header::{CacheControl, CacheDirective};
    ///
    /// let mut builder = HttpResponse::Ok();
    /// builder.insert_header(CacheControl(vec![CacheDirective::MaxAge(86400u32)]));
    /// ```
    ///
    /// ```
    /// use actix_web::HttpResponse;
    /// use actix_web::http::header::{CacheControl, CacheDirective};
    ///
    /// let mut builder = HttpResponse::Ok();
    /// builder.insert_header(CacheControl(vec![
    ///     CacheDirective::NoCache,
    ///     CacheDirective::Private,
    ///     CacheDirective::MaxAge(360u32),
    ///     CacheDirective::Extension("foo".to_owned(), Some("bar".to_owned())),
    /// ]));
    /// ```
    (CacheControl, header::CACHE_CONTROL) => (CacheDirective)+

    test_parse_and_format {
        common_header_test!(
            quoted_utf8_argument,
            [r#"example="café", no-store"#.as_bytes()],
            Some(CacheControl(vec![
                CacheDirective::Extension("example".into(), Some("café".into())),
                CacheDirective::NoStore,
            ]))
        );

        #[test]
        fn extension_arguments_preserve_quoted_text() {
            for raw in [
                r#"example="café""#,
                r#"foo="a, \"b\"\\""#,
                r#"foo="\"\\é\\\"""#,
                r#"empty="""#,
            ] {
                let parsed = raw.parse::<CacheDirective>().unwrap();
                assert_eq!(parsed.to_string(), raw);
            }
        }

        #[test]
        fn directive_names_and_unquoted_arguments_must_be_tokens() {
            for invalid in ["télé", "télé=1", "a b", "a=b c", "a=café", "a=\"unterminated"] {
                assert!(invalid.parse::<CacheDirective>().is_err(), "{invalid}");
            }
        }

        common_header_test!(no_headers, [b""; 0], None);
        common_header_test!(empty_header, [b""; 1], None);
        common_header_test!(bad_syntax, [b"foo="], None);

        common_header_test!(
            multiple_headers,
            [&b"no-cache"[..], &b"private"[..]],
            Some(CacheControl(vec![
                CacheDirective::NoCache,
                CacheDirective::Private,
            ]))
        );

        common_header_test!(
            argument,
            [b"max-age=100, private"],
            Some(CacheControl(vec![
                CacheDirective::MaxAge(100),
                CacheDirective::Private,
            ]))
        );

        common_header_test!(
            extension,
            [b"foo, bar=baz"],
            Some(CacheControl(vec![
                CacheDirective::Extension("foo".to_owned(), None),
                CacheDirective::Extension("bar".to_owned(), Some("baz".to_owned())),
            ]))
        );

        #[test]
        fn parse_quote_form() {
            let req = test::TestRequest::default()
                .insert_header((header::CACHE_CONTROL, "max-age=\"200\""))
                .finish();

            assert_eq!(
                Header::parse(&req).ok(),
                Some(CacheControl(vec![CacheDirective::MaxAge(200)]))
            )
        }
    }
}

/// `CacheControl` contains a list of these directives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheDirective {
    /// "no-cache"
    NoCache,
    /// "no-store"
    NoStore,
    /// "no-transform"
    NoTransform,
    /// "only-if-cached"
    OnlyIfCached,

    // request directives
    /// "max-age=delta"
    MaxAge(u32),
    /// "max-stale=delta"
    MaxStale(u32),
    /// "min-fresh=delta"
    MinFresh(u32),

    // response directives
    /// "must-revalidate"
    MustRevalidate,
    /// "public"
    Public,
    /// "private"
    Private,
    /// "proxy-revalidate"
    ProxyRevalidate,
    /// "s-maxage=delta"
    SMaxAge(u32),

    /// Extension directives. Optionally include an argument.
    Extension(String, Option<String>),
}

impl_more::impl_display_enum! {
    CacheDirective:
    NoCache => "no-cache",
    NoStore => "no-store",
    NoTransform => "no-transform",
    OnlyIfCached => "only-if-cached",
    MaxAge(secs) => "max-age={secs}",
    MaxStale(secs) => "max-stale={secs}",
    MinFresh(secs) => "min-fresh={secs}",
    MustRevalidate => "must-revalidate",
    Public => "public",
    Private => "private",
    ProxyRevalidate => "proxy-revalidate",
    SMaxAge(secs) => "s-maxage={secs}",
    Extension(name, None) => "{name}",
    Extension(name, Some(arg)) => ("{name}={}", DirectiveArgument(arg)),
}

/// Writes tokens unchanged and quotes other arguments directly into the formatter.
struct DirectiveArgument<'a>(&'a str);

impl fmt::Display for DirectiveArgument<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let arg = self.0;

        if header::is_token(arg.as_bytes()) {
            return f.write_str(arg);
        }

        f.write_str("\"")?;

        let mut start = 0;
        for (idx, _) in arg.match_indices(['"', '\\']) {
            f.write_str(&arg[start..idx])?;
            f.write_str("\\")?;
            // Include the escaped character at the start of the next slice.
            start = idx;
        }

        f.write_str(&arg[start..])?;
        f.write_str("\"")
    }
}

/// Parses the argument after `=`. Returns `Some` with a borrowed token or an owned, unescaped
/// string for a quoted argument. The quoted argument `""` yields an empty string.
///
/// Returns `None` for invalid syntax, including an empty bare argument, an unescaped double
/// quote inside a quoted string, or a trailing escape.
fn parse_argument(arg: &str) -> Option<Cow<'_, str>> {
    if header::is_token(arg.as_bytes()) {
        return Some(Cow::Borrowed(arg));
    }

    let inner = arg.strip_prefix('"')?.strip_suffix('"')?;
    let mut chars = inner.chars();
    let mut value = String::with_capacity(inner.len());

    while let Some(ch) = chars.next() {
        let ch = match ch {
            '"' => return None,
            '\\' => chars.next()?,
            ch => ch,
        };

        if ch.is_ascii_control() && ch != '\t' {
            return None;
        }

        value.push(ch);
    }

    Some(Cow::Owned(value))
}

impl str::FromStr for CacheDirective {
    /// `Some` carries the integer parse error for a numeric directive. `None` indicates invalid
    /// directive or argument syntax.
    type Err = Option<<u32 as str::FromStr>::Err>;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        use self::CacheDirective::*;

        match s {
            "" => Err(None),

            "no-cache" => Ok(NoCache),
            "no-store" => Ok(NoStore),
            "no-transform" => Ok(NoTransform),
            "only-if-cached" => Ok(OnlyIfCached),
            "must-revalidate" => Ok(MustRevalidate),
            "public" => Ok(Public),
            "private" => Ok(Private),
            "proxy-revalidate" => Ok(ProxyRevalidate),

            _ => match s.split_once('=') {
                Some((name, arg)) if header::is_token(name.as_bytes()) => {
                    let arg = parse_argument(arg).ok_or(None)?;

                    match name {
                        "max-age" => arg.parse().map(MaxAge).map_err(Some),
                        "max-stale" => arg.parse().map(MaxStale).map_err(Some),
                        "min-fresh" => arg.parse().map(MinFresh).map_err(Some),
                        "s-maxage" => arg.parse().map(SMaxAge).map_err(Some),
                        _ => Ok(Extension(name.to_owned(), Some(arg.into_owned()))),
                    }
                }
                None if header::is_token(s.as_bytes()) => Ok(Extension(s.to_owned(), None)),
                _ => Err(None),
            },
        }
    }
}
