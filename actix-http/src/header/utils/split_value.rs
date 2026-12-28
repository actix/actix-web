/// Splits a header field value at delimiter bytes outside [quoted strings].
///
/// Each byte in `delimiters` matches independently. Use ASCII delimiters to keep UTF-8 characters
/// intact. A double quote (`"`) never acts as a delimiter, even if `delimiters` includes it.
///
/// A backslash escapes the next byte only inside quotes. An unclosed quote keeps the rest of the
/// value in the same slice.
///
/// The iterator preserves whitespace, quotes, backslash escapes, and empty elements. Use
/// [`parse_parameter_value()`](super::parse_parameter_value) to validate and decode a
/// parameter value.
///
/// # Examples
///
/// ```
/// use actix_http::header;
///
/// let value = br#"ext="a;b,c";proto=https, for=192.0.2.1"#;
/// let mut parts = header::split_value(value, ";,");
///
/// assert_eq!(parts.next().unwrap(), br#"ext="a;b,c""#);
/// assert_eq!(parts.next().unwrap(), b"proto=https");
/// assert_eq!(parts.next().unwrap(), b" for=192.0.2.1");
/// assert_eq!(parts.next(), None);
/// ```
///
/// [quoted strings]: https://www.rfc-editor.org/info/rfc9110#section-5.6.4
#[doc(
    alias = "split_outside_quotes",
    alias = "split_quoted",
    alias = "quoted-string"
)]
#[inline]
pub fn split_value(value: &[u8], delimiters: impl AsRef<[u8]>) -> impl Iterator<Item = &[u8]> {
    let mut quoted = false;
    let mut escaped = false;

    value.split(move |&byte| {
        if escaped {
            escaped = false;
            return false;
        }

        match byte {
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            _ if !quoted => return delimiters.as_ref().contains(&byte),
            _ => {}
        }

        false
    })
}

#[cfg(test)]
mod tests {
    use super::split_value;

    #[test]
    fn split_value_preserves_escapes_and_empty_elements() {
        let mut parts = split_value(br#";a="x\";y,z\\";, b,"#, ";,");

        assert_eq!(parts.next().unwrap(), b"");
        assert_eq!(parts.next().unwrap(), br#"a="x\";y,z\\""#);
        assert_eq!(parts.next().unwrap(), b"");
        assert_eq!(parts.next().unwrap(), b" b");
        assert_eq!(parts.next().unwrap(), b"");
        assert_eq!(parts.next(), None);
    }

    #[test]
    fn split_value_empty_input_and_delimiters() {
        let mut parts = split_value(b"", ",");
        assert_eq!(parts.next().unwrap(), b"");
        assert_eq!(parts.next(), None);

        let mut parts = split_value(b"a,b", "");
        assert_eq!(parts.next().unwrap(), b"a,b");
        assert_eq!(parts.next(), None);
    }

    #[test]
    fn split_value_matches_individual_bytes() {
        // The UTF-8 encodings of è and é share the first byte (0xC3).
        let mut parts = split_value("è".as_bytes(), "é");

        assert_eq!(parts.next().unwrap(), b"");
        assert_eq!(parts.next().unwrap(), b"\xa8");
        assert_eq!(parts.next(), None);
    }

    #[test]
    fn split_value_backslash_as_delimiter() {
        let mut parts = split_value(br#"a\"b\"c"\d"#, "\\");

        assert_eq!(parts.next().unwrap(), b"a");
        assert_eq!(parts.next().unwrap(), br#""b\"c""#);
        assert_eq!(parts.next().unwrap(), b"d");
        assert_eq!(parts.next(), None);
    }

    #[test]
    fn split_value_unquoted_backslash_does_not_escape_delimiter() {
        let mut parts = split_value(br"a\,b", ",,");

        assert_eq!(parts.next().unwrap(), br"a\");
        assert_eq!(parts.next().unwrap(), b"b");
        assert_eq!(parts.next(), None);
    }

    #[test]
    fn split_value_ignores_double_quote_as_delimiter() {
        let mut parts = split_value(br#"a"b,c"d,e"#, "\",");

        assert_eq!(parts.next().unwrap(), br#"a"b,c"d"#);
        assert_eq!(parts.next().unwrap(), b"e");
        assert_eq!(parts.next(), None);
    }

    #[test]
    fn split_value_unclosed_quote() {
        let mut parts = split_value(b"a|b=\"\xff|c|d\\", "|");

        assert_eq!(parts.next().unwrap(), b"a");
        assert_eq!(parts.next().unwrap(), b"b=\"\xff|c|d\\");
        assert_eq!(parts.next(), None);
    }
}
