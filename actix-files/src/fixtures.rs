use std::{
    fs,
    path::{Component, Path},
};

use err_report::Report;
use tempfile::TempDir;

pub(crate) struct Entry<'a>(&'a str, Kind<'a>);

enum Kind<'a> {
    /// A regular file with the given contents.
    File(&'a str),

    /// A directory.
    Dir,

    /// A named pipe that delivers data in first-in, first-out order.
    #[cfg(unix)]
    Fifo,

    /// A symbolic link to the given target path.
    #[cfg(unix)]
    Symlink(&'a str),
}

pub(crate) fn file<'a>(path: &'a str, contents: &'a str) -> Entry<'a> {
    Entry(path, Kind::File(contents))
}

pub(crate) fn dir(path: &str) -> Entry<'_> {
    Entry(path, Kind::Dir)
}

#[cfg(unix)]
pub(crate) fn fifo(path: &str) -> Entry<'_> {
    Entry(path, Kind::Fifo)
}

#[cfg(unix)]
pub(crate) fn symlink<'a>(path: &'a str, target: &'a str) -> Entry<'a> {
    Entry(path, Kind::Symlink(target))
}

/// Creates the entries in order, including any missing parent directories.
#[track_caller]
pub(crate) fn temp_dir<'a>(entries: impl IntoIterator<Item = Entry<'a>>) -> TempDir {
    let root = tempfile::tempdir().unwrap();

    for Entry(name, kind) in entries {
        assert!(
            Path::new(name)
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
            "Expected a relative fixture path without '.' or '..', got {name:?}"
        );

        let path = root.path().join(name);

        fs::create_dir_all(path.parent().unwrap())
            .map_err(Report::new)
            .unwrap_or_else(|err| {
                panic!("Failed to create parent directories for {name:?}: {err}")
            });

        match kind {
            Kind::File(contents) => fs::write(&path, contents),
            Kind::Dir => fs::create_dir(&path),

            #[cfg(unix)]
            Kind::Fifo => std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .map(|status| {
                    assert!(status.success(), "Failed to create FIFO {name:?}: {status}")
                }),

            #[cfg(unix)]
            Kind::Symlink(target) => std::os::unix::fs::symlink(target, &path),
        }
        .map_err(Report::new)
        .unwrap_or_else(|err| panic!("Failed to create {name:?}: {err}"));
    }

    root
}
