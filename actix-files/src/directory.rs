use std::{
    fmt::Write,
    fs::{DirEntry, Metadata},
    io,
    path::PathBuf,
    rc::Rc,
};

use actix_web::{dev::ServiceResponse, HttpRequest, HttpResponse};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use crate::{HiddenFilesPolicy, PathFilter};

/// A directory; responds with the generated directory listing.
pub struct Directory {
    /// Base directory.
    pub base: PathBuf,

    /// Path of subdirectory to generate listing for.
    pub path: PathBuf,

    hidden_files: HiddenFilesPolicy,
    path_filter: Option<Rc<PathFilter>>,
}

impl std::fmt::Debug for Directory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Directory")
            .field("base", &self.base)
            .field("path", &self.path)
            .field("hidden_files", &self.hidden_files)
            .finish_non_exhaustive()
    }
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
        Self::with_options(base, path, HiddenFilesPolicy::default(), None)
    }

    pub(crate) fn with_options(
        base: PathBuf,
        path: PathBuf,
        hidden_files: HiddenFilesPolicy,
        path_filter: Option<Rc<PathFilter>>,
    ) -> Directory {
        Directory {
            base,
            path,
            hidden_files,
            path_filter,
        }
    }

    /// Is this entry visible from this directory?
    pub fn is_visible(&self, entry: &io::Result<DirEntry>) -> bool {
        if let Ok(ref entry) = *entry {
            if let Ok(ref md) = entry.metadata() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    return false;
                };
                return self.is_visible_name(name, md);
            }
        }
        false
    }

    fn is_visible_name(&self, name: &str, metadata: &Metadata) -> bool {
        let is_first = self
            .path
            .strip_prefix(&self.base)
            .unwrap_or(std::path::Path::new(""))
            .components()
            .next()
            .is_none();

        let ft = metadata.file_type();
        self.hidden_files.allows_segment(name, is_first)
            && (ft.is_dir() || ft.is_file() || ft.is_symlink())
    }

    /// Returns visible directory entries in read-dir order.
    ///
    /// Entries follow the configured hidden-file policy and path filter. Each URL is
    /// percent-encoded and is not HTML-escaped. Entries with unreadable metadata are omitted.
    pub fn entries(&self, req: &HttpRequest) -> io::Result<Vec<DirectoryEntry>> {
        // Start with at most one slash so links stay on the same origin.
        let path = req.path().trim_matches('/');
        let (prefix, rest) = match path.strip_prefix('\\') {
            Some(rest) => ("/%5C", rest),
            None if path.is_empty() => ("", ""),
            None => ("/", path),
        };
        let mut entries = Vec::new();

        for entry in self.path.read_dir()? {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(metadata) = entry.metadata() else {
                continue;
            };

            let name = entry.file_name().to_string_lossy().into_owned();
            if !self.is_visible_name(&name, &metadata) {
                continue;
            }

            if let Some(filter) = &self.path_filter {
                let entry_path = entry.path();
                let Ok(relative_path) = entry_path.strip_prefix(&self.base) else {
                    continue;
                };
                if !filter(relative_path, req.head()) {
                    continue;
                }
            }

            let encoded_name = utf8_percent_encode(&name, PATH_SEGMENT);
            let url = format!("{prefix}{rest}/{encoded_name}");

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
    _path_filter: Option<&PathFilter>,
) -> Result<ServiceResponse, io::Error> {
    let display_path = percent_decode_str(req.path()).decode_utf8_lossy();
    let index_of = format!("Index of {}", v_html5escape::escape_fmt(&display_path));
    let mut body = String::new();

    for entry in dir.entries(req)? {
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
