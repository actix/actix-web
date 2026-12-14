use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;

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

    validate_format(&format_lit.value(), format_lit.span())?;

    Ok(quote! {
        ::actix_web::middleware::Logger::new(#format_lit)
    })
}

fn validate_format(input: &str, span: Span) -> syn::Result<()> {
    let bytes = input.as_bytes();
    let mut idx = 0;

    while idx < bytes.len() {
        if bytes[idx] != b'%' {
            idx += 1;
            continue;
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
            '%' | 'a' | 't' | 'r' | 's' | 'b' | 'U' | 'T' | 'D' => {
                idx += 1;
            }
            '{' => {
                idx = validate_keyed_specifier(input, idx, span)?;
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
    }

    Ok(())
}

fn validate_keyed_specifier(input: &str, open_brace_idx: usize, span: Span) -> syn::Result<usize> {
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
            if key == "redacted" || key.starts_with("redacted:") {
                Ok(suffix_idx + 1)
            } else {
                Err(syn::Error::new(
                    span,
                    format!(
                        "invalid key '{key}' for '%{{...}}{suffix_ch}'; only '%{{redacted}}{suffix_ch}' and '%{{redacted:...}}{suffix_ch}' are supported"
                    ),
                ))
            }
        }
        'a' => {
            validate_key_chars(key, span)?;

            if key == "r" {
                Ok(suffix_idx + 1)
            } else {
                Err(syn::Error::new(
                    span,
                    format!("invalid key '{key}' for '%{{...}}a'; only '%{{r}}a' is supported"),
                ))
            }
        }
        'i' | 'o' => {
            validate_key_chars(key, span)?;
            validate_header_len(key, span)?;
            Ok(suffix_idx + 1)
        }
        'e' => {
            validate_key_chars(key, span)?;
            Ok(suffix_idx + 1)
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
                'i' | 'o' => Ok(next_idx + 1),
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
    // http::header::HeaderName enforces a maximum length of 32768 bytes.
    if key.len() > 32768 {
        return Err(syn::Error::new(
            span,
            format!("header name '{key}' exceeds maximum length of 32768 bytes"),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(s: &str) -> syn::Result<()> {
        validate_format(s, Span::call_site())
    }

    #[test]
    fn accept_valid_formats() {
        assert!(validate("").is_ok());
        assert!(validate("plain text").is_ok());
        assert!(validate(r#"%a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T"#).is_ok());
        assert!(validate(
            "%% %a %t %r %s %b %T %D %U %{r}a %{X-Req}i %{X-Res}o %{HOME}e %{REQ}xi %{RES}xo"
        )
        .is_ok());
        assert!(validate("%%{r}a").is_ok());
        assert!(validate(
            "%{redacted}r %{redacted:[hidden]}r %{redacted}U %{redacted:}U %{redacted:a:b}U"
        )
        .is_ok());
    }

    #[test]
    fn reject_invalid_formats() {
        assert!(validate("%").is_err());
        assert!(validate("%a %").is_err());
        assert!(validate("%z").is_err());
        assert!(validate("%P").is_err());
        assert!(validate("%{User-Agent").is_err());
        assert!(validate("%{}i").is_err());
        assert!(validate("%{Bad Key}i").is_err());
        assert!(validate("%{User-Agent}").is_err());
        assert!(validate("%{User-Agent}z").is_err());
        assert!(validate("%{User-Agent}x").is_err());
        assert!(validate("%{User-Agent}xz").is_err());
        assert!(validate("%{x}a").is_err());
        assert!(validate("%{other}r").is_err());
        assert!(validate("%{other}U").is_err());
    }
}
