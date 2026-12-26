use std::{fmt::Write, fs::DirEntry, fs::Metadata, io, path::PathBuf};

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

/// A visible entry in a directory listing.
#[derive(Debug)]
#[non_exhaustive]
pub struct DirectoryEntry {
    /// File name.
    pub name: String,

    /// Percent-encoded URL for this entry, relative to the request base path.
    pub url: String,

    /// Whether this entry is a directory.
    pub is_dir: bool,

    /// File metadata.
    pub metadata: Metadata,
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

    /// Returns visible directory entries in read-dir order.
    ///
    /// Entries use the same visibility rules as the default directory listing. Each URL is
    /// percent-encoded and is not HTML-escaped. Hidden files and entries with unreadable metadata
    /// are omitted.
    pub fn entries(&self, req: &HttpRequest) -> io::Result<Vec<DirectoryEntry>> {
        let base = req.path().trim_end_matches('/');
        let mut entries = Vec::new();

        for entry in self.path.read_dir()? {
            if !self.is_visible(&entry) {
                continue;
            }

            let entry = entry?;
            let Ok(metadata) = entry.metadata() else {
                continue;
            };

            let name = entry.file_name().to_string_lossy().into_owned();
            let encoded_name = utf8_percent_encode(&name, PATH_SEGMENT);
            let url = format!("{base}/{encoded_name}");

            entries.push(DirectoryEntry {
                name,
                url,
                is_dir: metadata.is_dir(),
                metadata,
            });
        }

        Ok(entries)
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

    for entry in dir.entries(req)? {
        if let Some(filter) = path_filter {
            let entry_path = dir.path.join(&entry.name);
            let Ok(relative_path) = entry_path.strip_prefix(&dir.base) else {
                continue;
            };

            if !filter(relative_path, req.head()) {
                continue;
            }
        }

        let suffix = if entry.is_dir { "/" } else { "" };

        let _ = write!(
            body,
            "<li><a href=\"{}\">{}{suffix}</a></li>",
            v_html5escape::escape_fmt(&entry.url),
            v_htmlescape::escape_fmt(&entry.name),
        );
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
