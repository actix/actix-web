use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;

const DEFAULT_REDACTION: &str = "***";

#[derive(Debug, PartialEq, Eq)]
enum FormatUnit {
    Str(String),
    Percent,
    RequestLine,
    RedactedRequestLine(String),
    RequestTime,
    ResponseStatus,
    ResponseSize,
    Time,
    TimeMillis,
    RemoteAddr,
    RealIpRemoteAddr,
    UrlPath,
    RedactedUrlPath(String),
    RequestHeader(String),
    ResponseHeader(String),
    EnvironHeader(String),
    CustomRequest(String),
    CustomResponse(String),
}

pub fn expand_logger(input: TokenStream) -> TokenStream {
    match expand_logger_inner(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn expand_logger_inner(input: TokenStream) -> syn::Result<TokenStream2> {
    if input.is_empty() {
        return Err(syn::Error::new(
            Span::call_site(),
            "missing format string literal for logger macro; expected: logger!(\"%a \\\"%r\\\" %s\")",
        ));
    }

    let format_lit = syn::parse::<syn::LitStr>(input).map_err(|err| {
        syn::Error::new(
            err.span(),
            "argument to logger macro must be a string literal",
        )
    })?;

    let units = parse_format(&format_lit.value(), format_lit.span())?;
    let unit_tokens = units.iter().map(FormatUnit::to_tokens);

    Ok(quote! {
        ::actix_web::middleware::Logger::__from_format_units(&[
            #(#unit_tokens),*
        ])
    })
}

fn parse_format(input: &str, span: Span) -> syn::Result<Vec<FormatUnit>> {
    let mut units = Vec::new();
    let mut literal_start = 0;
    let bytes = input.as_bytes();
    let mut idx = 0;

    while idx < bytes.len() {
        if bytes[idx] != b'%' {
            idx += 1;
            continue;
        }

        if idx > literal_start {
            units.push(FormatUnit::Str(input[literal_start..idx].to_owned()));
        }

        idx += 1;

        if idx >= bytes.len() {
            return Err(syn::Error::new(
                span,
                "incomplete format specifier at end of logger format string; use '%%' for a literal '%'",
            ));
        }

        let ch = input[idx..].chars().next().unwrap();

        match ch {
            '%' => {
                units.push(FormatUnit::Percent);
                idx += 1;
            }
            'a' => {
                units.push(FormatUnit::RemoteAddr);
                idx += 1;
            }
            't' => {
                units.push(FormatUnit::RequestTime);
                idx += 1;
            }
            'r' => {
                units.push(FormatUnit::RequestLine);
                idx += 1;
            }
            's' => {
                units.push(FormatUnit::ResponseStatus);
                idx += 1;
            }
            'b' => {
                units.push(FormatUnit::ResponseSize);
                idx += 1;
            }
            'U' => {
                units.push(FormatUnit::UrlPath);
                idx += 1;
            }
            'T' => {
                units.push(FormatUnit::Time);
                idx += 1;
            }
            'D' => {
                units.push(FormatUnit::TimeMillis);
                idx += 1;
            }
            '{' => {
                let (unit, next_idx) = parse_keyed_specifier(input, idx, span)?;
                units.push(unit);
                idx = next_idx;
            }
            other => {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "unknown logger format specifier '%{other}'; valid specifiers are %%, %a, %t, %r, %s, %b, %T, %D, %U, or %{{...}}a/i/o/e/r/U/xi/xo"
                    ),
                ));
            }
        }

        literal_start = idx;
    }

    if literal_start < bytes.len() {
        units.push(FormatUnit::Str(input[literal_start..].to_owned()));
    }

    Ok(units)
}

fn parse_keyed_specifier(
    input: &str,
    open_brace_idx: usize,
    span: Span,
) -> syn::Result<(FormatUnit, usize)> {
    let key_start = open_brace_idx + 1;

    let close_brace_rel = input[key_start..]
        .find('}')
        .ok_or_else(|| syn::Error::new(span, "unclosed '{' in logger format specifier"))?;

    let close_brace_idx = key_start + close_brace_rel;
    let key = &input[key_start..close_brace_idx];

    if key.is_empty() {
        return Err(syn::Error::new(
            span,
            "empty key in logger format specifier",
        ));
    }

    let suffix_idx = close_brace_idx + 1;

    if suffix_idx >= input.len() {
        return Err(syn::Error::new(
            span,
            format!("missing specifier suffix after '%{{{key}}}'"),
        ));
    }

    let suffix_ch = input[suffix_idx..].chars().next().unwrap();

    match suffix_ch {
        'r' | 'U' => {
            let replacement = if key == "redacted" {
                DEFAULT_REDACTION.to_owned()
            } else if let Some(custom) = key.strip_prefix("redacted:") {
                custom.to_owned()
            } else {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "invalid key '{key}' for '%{{...}}{suffix_ch}'; only '%{{redacted}}{suffix_ch}' and '%{{redacted:...}}{suffix_ch}' are supported"
                    ),
                ));
            };

            let unit = match suffix_ch {
                'r' => FormatUnit::RedactedRequestLine(replacement),
                'U' => FormatUnit::RedactedUrlPath(replacement),
                _ => unreachable!(),
            };

            Ok((unit, suffix_idx + 1))
        }
        'a' => {
            validate_key_chars(key, span)?;

            if key == "r" {
                Ok((FormatUnit::RealIpRemoteAddr, suffix_idx + 1))
            } else {
                Err(syn::Error::new(
                    span,
                    format!("invalid key '{key}' for '%{{...}}a'; only '%{{r}}a' is supported"),
                ))
            }
        }
        'i' => {
            validate_key_chars(key, span)?;
            validate_header_len(key, span)?;
            Ok((
                FormatUnit::RequestHeader(key.to_ascii_lowercase()),
                suffix_idx + 1,
            ))
        }
        'o' => {
            validate_key_chars(key, span)?;
            validate_header_len(key, span)?;
            Ok((
                FormatUnit::ResponseHeader(key.to_ascii_lowercase()),
                suffix_idx + 1,
            ))
        }
        'e' => {
            validate_key_chars(key, span)?;
            Ok((FormatUnit::EnvironHeader(key.to_owned()), suffix_idx + 1))
        }
        'x' => {
            validate_key_chars(key, span)?;

            let next_idx = suffix_idx + 1;

            if next_idx >= input.len() {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "incomplete logger format suffix 'x' for '%{{{key}}}'; expected 'xi' or 'xo'"
                    ),
                ));
            }

            let next_ch = input[next_idx..].chars().next().unwrap();

            match next_ch {
                'i' => Ok((FormatUnit::CustomRequest(key.to_owned()), next_idx + 1)),
                'o' => Ok((FormatUnit::CustomResponse(key.to_owned()), next_idx + 1)),
                other => Err(syn::Error::new(
                    span,
                    format!(
                        "unknown logger format suffix 'x{other}' for '%{{{key}}}'; expected one of: a, i, o, e, r, U, xi, xo"
                    ),
                )),
            }
        }
        other => {
            validate_key_chars(key, span)?;
            Err(syn::Error::new(
                span,
                format!(
                    "unknown logger format suffix '{other}' for '%{{{key}}}'; expected one of: a, i, o, e, r, U, xi, xo"
                ),
            ))
        }
    }
}

fn validate_key_chars(key: &str, span: Span) -> syn::Result<()> {
    if let Some(bad_ch) = key
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_'))
    {
        return Err(syn::Error::new(
            span,
            format!(
                "invalid character '{bad_ch}' in logger format key '{key}'; only ASCII letters, digits, '-', and '_' are allowed"
            ),
        ));
    }

    Ok(())
}

fn validate_header_len(key: &str, span: Span) -> syn::Result<()> {
    // http::header::HeaderName::from_static enforces a maximum length of 32768 bytes.
    if key.len() > 32768 {
        return Err(syn::Error::new(
            span,
            format!("header name '{key}' exceeds maximum length of 32768 bytes"),
        ));
    }

    Ok(())
}

impl FormatUnit {
    fn to_tokens(&self) -> TokenStream2 {
        match self {
            FormatUnit::Str(s) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::Str(#s) }
            }
            FormatUnit::Percent => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::Percent }
            }
            FormatUnit::RequestLine => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::RequestLine }
            }
            FormatUnit::RedactedRequestLine(replacement) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::RedactedRequestLine(#replacement) }
            }
            FormatUnit::RequestTime => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::RequestTime }
            }
            FormatUnit::ResponseStatus => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::ResponseStatus }
            }
            FormatUnit::ResponseSize => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::ResponseSize }
            }
            FormatUnit::Time => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::Time }
            }
            FormatUnit::TimeMillis => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::TimeMillis }
            }
            FormatUnit::RemoteAddr => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::RemoteAddr }
            }
            FormatUnit::RealIpRemoteAddr => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::RealIpRemoteAddr }
            }
            FormatUnit::UrlPath => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::UrlPath }
            }
            FormatUnit::RedactedUrlPath(replacement) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::RedactedUrlPath(#replacement) }
            }
            FormatUnit::RequestHeader(name) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::RequestHeader(#name) }
            }
            FormatUnit::ResponseHeader(name) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::ResponseHeader(#name) }
            }
            FormatUnit::EnvironHeader(name) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::EnvironHeader(#name) }
            }
            FormatUnit::CustomRequest(label) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::CustomRequest(#label) }
            }
            FormatUnit::CustomResponse(label) => {
                quote! { ::actix_web::middleware::__LoggerFormatUnit::CustomResponse(#label) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> syn::Result<Vec<FormatUnit>> {
        parse_format(s, Span::call_site())
    }

    #[test]
    fn parse_default_format() {
        let units = parse(r#"%a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T"#).unwrap();

        assert_eq!(
            units,
            vec![
                FormatUnit::RemoteAddr,
                FormatUnit::Str(" \"".to_owned()),
                FormatUnit::RequestLine,
                FormatUnit::Str("\" ".to_owned()),
                FormatUnit::ResponseStatus,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::ResponseSize,
                FormatUnit::Str(" \"".to_owned()),
                FormatUnit::RequestHeader("referer".to_owned()),
                FormatUnit::Str("\" \"".to_owned()),
                FormatUnit::RequestHeader("user-agent".to_owned()),
                FormatUnit::Str("\" ".to_owned()),
                FormatUnit::Time,
            ]
        );
    }

    #[test]
    fn parse_all_specifiers() {
        let units = parse(
            "%% %a %t %r %s %b %T %D %U %{r}a %{X-Req}i %{X-Res}o %{HOME}e %{REQ}xi %{RES}xo",
        )
        .unwrap();

        assert_eq!(
            units,
            vec![
                FormatUnit::Percent,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RemoteAddr,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RequestTime,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RequestLine,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::ResponseStatus,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::ResponseSize,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::Time,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::TimeMillis,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::UrlPath,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RealIpRemoteAddr,
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RequestHeader("x-req".to_owned()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::ResponseHeader("x-res".to_owned()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::EnvironHeader("HOME".to_owned()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::CustomRequest("REQ".to_owned()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::CustomResponse("RES".to_owned()),
            ]
        );
    }

    #[test]
    fn parse_escaped_percent_before_braces() {
        let units = parse("%%{r}a").unwrap();

        assert_eq!(
            units,
            vec![FormatUnit::Percent, FormatUnit::Str("{r}a".to_owned())]
        );
    }

    #[test]
    fn parse_empty_and_literal_only() {
        assert_eq!(parse("").unwrap(), vec![]);
        assert_eq!(
            parse("plain text").unwrap(),
            vec![FormatUnit::Str("plain text".to_owned())]
        );
    }

    #[test]
    fn parse_redacted_specifiers() {
        let units =
            parse("%{redacted}r %{redacted:[hidden]}r %{redacted}U %{redacted:}U %{redacted:a:b}U")
                .unwrap();

        assert_eq!(
            units,
            vec![
                FormatUnit::RedactedRequestLine("***".to_owned()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RedactedRequestLine("[hidden]".to_owned()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RedactedUrlPath("***".to_owned()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RedactedUrlPath(String::new()),
                FormatUnit::Str(" ".to_owned()),
                FormatUnit::RedactedUrlPath("a:b".to_owned()),
            ]
        );
    }

    #[test]
    fn reject_invalid_formats() {
        assert!(parse("%").is_err());
        assert!(parse("%a %").is_err());
        assert!(parse("%z").is_err());
        assert!(parse("%P").is_err());
        assert!(parse("%{User-Agent").is_err());
        assert!(parse("%{}i").is_err());
        assert!(parse("%{Bad Key}i").is_err());
        assert!(parse("%{User-Agent}").is_err());
        assert!(parse("%{User-Agent}z").is_err());
        assert!(parse("%{User-Agent}x").is_err());
        assert!(parse("%{User-Agent}xz").is_err());
        assert!(parse("%{x}a").is_err());
        assert!(parse("%{other}r").is_err());
        assert!(parse("%{other}U").is_err());
    }
}
