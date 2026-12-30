use std::{fmt::Write, fs::DirEntry, io, path::PathBuf};

use actix_web::{dev::ServiceResponse, HttpRequest, HttpResponse};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use crate::PathFilter;

/// A directory; responds with the generated directory listing.
#[derive(Debug)]
pub struct Directory {
    /// Base directory.
    pub base: PathBuf,

    /// Path of subdirectory to generate listing for.
    pub path: PathBuf,
}

impl Directory {
    /// Create a new directory
    pub fn new(base: PathBuf, path: PathBuf) -> Directory {
        Directory { base, path }
    }

    /// Is this entry visible from this directory?
    pub fn is_visible(&self, entry: &io::Result<DirEntry>) -> bool {
        if let Ok(ref entry) = *entry {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with('.') {
                    return false;
                }
            }
            if let Ok(ref md) = entry.metadata() {
                let ft = md.file_type();
                return ft.is_dir() || ft.is_file() || ft.is_symlink();
            }
        }
        false
    }
}

pub(crate) type DirectoryRenderer =
    dyn Fn(&Directory, &HttpRequest, Option<&PathFilter>) -> Result<ServiceResponse, io::Error>;

// Leave only RFC 3986 unreserved characters unencoded within each path segment.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(crate) fn directory_listing(
    dir: &Directory,
    req: &HttpRequest,
    path_filter: Option<&PathFilter>,
) -> Result<ServiceResponse, io::Error> {
    let display_path = percent_decode_str(req.path()).decode_utf8_lossy();
    let index_of = format!("Index of {}", v_html5escape::escape_fmt(&display_path));
    let mut body = String::new();

    // The request path is already URL-encoded. Only the entry name needs percent-encoding.
    // Start with at most one slash so links stay on the same origin. Browsers also treat a
    // leading backslash as a slash in HTTP URLs.
    let path = req.path().trim_matches('/');
    let (prefix, rest) = match path.strip_prefix('\\') {
        Some(rest) => ("/%5C", rest),
        None if path.is_empty() => ("", ""),
        None => ("/", path),
    };
    let rest = v_html5escape::escape_fmt(rest);

    for entry in dir.path.read_dir()? {
        if dir.is_visible(&entry) {
            let entry = entry.unwrap();

            if let Some(filter) = path_filter {
                let entry_path = entry.path();
                let Ok(relative_path) = entry_path.strip_prefix(&dir.base) else {
                    continue;
                };

                if !filter(relative_path, req.head()) {
                    continue;
                }
            }

            let Ok(metadata) = entry.metadata() else {
                continue;
            };

            let name = entry.file_name();
            let name = name.to_string_lossy();
            let encoded_name = utf8_percent_encode(&name, PATH_SEGMENT);
            let display_name = v_htmlescape::escape_fmt(&name);
            let suffix = if metadata.is_dir() { "/" } else { "" };

            let _ = write!(
                body,
                "<li><a href=\"{prefix}{rest}/{encoded_name}\">{display_name}{suffix}</a></li>",
            );
        }
    }

    let html = format!(
        "<html>\
         <head><title>{}</title></head>\
         <body><h1>{}</h1>\
         <ul>\
         {}\
         </ul></body>\n</html>",
        index_of, index_of, body
    );
    Ok(ServiceResponse::new(
        req.clone(),
        HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .body(html),
    ))
}
