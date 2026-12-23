use std::{num::ParseIntError, str};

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

        #[test]
        fn directive_names_are_case_insensitive() {
            for (raw, expected) in [
                ("No-Store", CacheDirective::NoStore),
                ("PRIVATE", CacheDirective::Private),
                ("Max-Age=60", CacheDirective::MaxAge(60)),
                ("S-MaxAge=\"60\"", CacheDirective::SMaxAge(60)),
                // extension names and arguments keep their original case
                (
                    "Community=UCI",
                    CacheDirective::Extension("Community".to_owned(), Some("UCI".to_owned())),
                ),
            ] {
                assert_eq!(raw.parse::<CacheDirective>(), Ok(expected), "{raw}");
            }
        }

        common_header_test!(no_headers, [b""; 0], None);
        common_header_test!(empty_header, [b""; 1], None);
        common_header_test!(bad_syntax, [b"foo="], None);

        #[test]
        fn reject_empty_list_on_encode() {
            CacheControl(vec![]).try_into_value().unwrap_err();
        }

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
        fn delta_seconds_overflow() {
            use CacheDirective::*;

            for (raw, expected) in [
                ("max-age=4294967296, private", vec![MaxAge(u32::MAX), Private]),
                ("s-maxage=4294967296", vec![SMaxAge(u32::MAX)]),
                ("max-stale=4294967296", vec![MaxStale(u32::MAX)]),
                ("min-fresh=18446744073709551616", vec![MinFresh(u32::MAX)]),
            ] {
                let req = test::TestRequest::default()
                    .insert_header((header::CACHE_CONTROL, raw))
                    .finish();

                assert_eq!(CacheControl::parse(&req).unwrap().0, expected, "{raw}");
            }

            for invalid in [r#"max-age="""#, "max-age=42949672960x"] {
                assert!(invalid.parse::<CacheDirective>().is_err(), "{invalid}");
            }
        }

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
    Extension(name, Some(arg)) => ("{name}={}", header::display_parameter_value(arg)),
}

fn parse_delta_seconds(value: &str) -> Result<u32, Option<ParseIntError>> {
    match value.parse() {
        Ok(seconds) => Ok(seconds),

        // Clamp overflow only if the entire value matches 1*DIGIT (RFC 9111 §1.2.2).
        Err(_) if !value.is_empty() && value.as_bytes().iter().all(u8::is_ascii_digit) => {
            Ok(u32::MAX)
        }

        Err(err) => Err(Some(err)),
    }
}

impl str::FromStr for CacheDirective {
    /// `Some` carries the integer parse error for a numeric directive. `None` indicates invalid
    /// directive or argument syntax.
    type Err = Option<ParseIntError>;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        use self::CacheDirective::*;

        // directive names are case-insensitive (RFC 9111 §5.2)
        match s {
            "" => Err(None),

            s if s.eq_ignore_ascii_case("no-cache") => Ok(NoCache),
            s if s.eq_ignore_ascii_case("no-store") => Ok(NoStore),
            s if s.eq_ignore_ascii_case("no-transform") => Ok(NoTransform),
            s if s.eq_ignore_ascii_case("only-if-cached") => Ok(OnlyIfCached),
            s if s.eq_ignore_ascii_case("must-revalidate") => Ok(MustRevalidate),
            s if s.eq_ignore_ascii_case("public") => Ok(Public),
            s if s.eq_ignore_ascii_case("private") => Ok(Private),
            s if s.eq_ignore_ascii_case("proxy-revalidate") => Ok(ProxyRevalidate),

            _ => match s.split_once('=') {
                Some((name, arg)) if header::is_token(name.as_bytes()) => {
                    let arg = header::parse_parameter_value(arg).ok_or(None)?;

                    match name {
                        n if n.eq_ignore_ascii_case("max-age") => {
                            parse_delta_seconds(&arg).map(MaxAge)
                        }
                        n if n.eq_ignore_ascii_case("max-stale") => {
                            parse_delta_seconds(&arg).map(MaxStale)
                        }
                        n if n.eq_ignore_ascii_case("min-fresh") => {
                            parse_delta_seconds(&arg).map(MinFresh)
                        }
                        n if n.eq_ignore_ascii_case("s-maxage") => {
                            parse_delta_seconds(&arg).map(SMaxAge)
                        }
                        _ => Ok(Extension(name.to_owned(), Some(arg.into_owned()))),
                    }
                }
                None if header::is_token(s.as_bytes()) => Ok(Extension(s.to_owned(), None)),
                _ => Err(None),
            },
        }
    }
}
