#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use err_report::Report;
use tempfile::TempDir;

pub(crate) struct Entry<'a> {
    name: &'a str,
    kind: Kind<'a>,
    #[cfg(unix)]
    mode: Option<u32>,
}

impl<'a> Entry<'a> {
    fn new(name: &'a str, kind: Kind<'a>) -> Self {
        Self {
            name,
            kind,
            #[cfg(unix)]
            mode: None,
        }
    }

    /// Sets the Unix permissions after all entries have been created.
    #[cfg(unix)]
    #[track_caller]
    pub(crate) fn mode(mut self, mode: u32) -> Self {
        assert!(
            !matches!(self.kind, Kind::Symlink(_)),
            "Cannot set permissions on a symbolic link"
        );

        self.mode = Some(mode);
        self
    }
}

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
    Entry::new(path, Kind::File(contents))
}

pub(crate) fn dir(path: &str) -> Entry<'_> {
    Entry::new(path, Kind::Dir)
}

#[cfg(unix)]
pub(crate) fn fifo(path: &str) -> Entry<'_> {
    Entry::new(path, Kind::Fifo)
}

#[cfg(unix)]
pub(crate) fn symlink<'a>(path: &'a str, target: &'a str) -> Entry<'a> {
    Entry::new(path, Kind::Symlink(target))
}

/// A temporary directory that restores access to restricted subdirectories before cleanup.
pub(crate) struct FixtureDir {
    root: TempDir,
    #[cfg(unix)]
    restore: Vec<(fs::File, fs::Permissions)>,
}

impl FixtureDir {
    pub(crate) fn path(&self) -> &Path {
        self.root.path()
    }

    #[track_caller]
    pub(crate) fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        let name = name.as_ref();

        assert!(
            !name.as_os_str().is_empty()
                && name
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "Expected a relative fixture path without '.' or '..', got {name:?}"
        );

        self.path().join(name)
    }

    /// Writes a file, creating any missing parent directories.
    #[track_caller]
    pub(crate) fn write(&self, name: impl AsRef<Path>, contents: &str) {
        self.create(name.as_ref(), Kind::File(contents));
    }

    #[track_caller]
    fn create(&self, name: &Path, kind: Kind<'_>) {
        let path = self.join(name);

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

    #[track_caller]
    fn populate<'a>(&mut self, entries: impl IntoIterator<Item = Entry<'a>>) {
        #[cfg(unix)]
        let mut modes = Vec::new();

        for entry in entries {
            self.create(Path::new(entry.name), entry.kind);

            #[cfg(unix)]
            if let Some(mode) = entry.mode {
                modes.push((entry.name, mode));
            }
        }

        // Apply child modes before a parent can block access to its contents.
        #[cfg(unix)]
        for (name, mode) in modes.into_iter().rev() {
            self.set_mode(name, mode);
        }
    }

    #[cfg(unix)]
    #[track_caller]
    fn set_mode(&mut self, name: &str, mode: u32) {
        let path = self.join(name);
        let metadata = path.symlink_metadata().unwrap();
        assert!(
            !metadata.is_symlink(),
            "Cannot set permissions on a symbolic link"
        );

        if metadata.is_dir() {
            let dir = fs::File::open(&path).unwrap();
            self.restore.push((dir, metadata.permissions()));
        }

        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .unwrap_or_else(|err| panic!("Failed to set permissions on {path:?}: {err}"));
    }
}

#[cfg(unix)]
impl Drop for FixtureDir {
    fn drop(&mut self) {
        // Open handles still work when a parent directory is inaccessible.
        for (dir, permissions) in self.restore.drain(..) {
            let _ = dir.set_permissions(permissions);
        }
    }
}

/// Creates the entries in order, including any missing parent directories.
#[track_caller]
pub(crate) fn temp_dir<'a>(entries: impl IntoIterator<Item = Entry<'a>>) -> FixtureDir {
    let mut dir = FixtureDir {
        root: tempfile::tempdir().unwrap(),
        #[cfg(unix)]
        restore: Vec::new(),
    };

    dir.populate(entries);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_fixture_matches_std_fs() {
        let dir = temp_dir([dir("empty"), file("index.html", "home")]);
        dir.write("nested/file.txt", "hello");

        let expected = tempfile::tempdir().unwrap();
        fs::create_dir(expected.path().join("empty")).unwrap();
        fs::write(expected.path().join("index.html"), "home").unwrap();
        fs::create_dir_all(expected.path().join("nested")).unwrap();
        fs::write(expected.path().join("nested/file.txt"), "hello").unwrap();

        for name in ["empty", "index.html", "nested", "nested/file.txt"] {
            let actual = dir.join(name);
            let reference = expected.path().join(name);
            let kind = fs::metadata(&reference).unwrap().file_type();

            assert_eq!(actual, dir.path().join(name));
            assert_eq!(fs::metadata(&actual).unwrap().file_type(), kind, "{name}");

            if kind.is_file() {
                assert_eq!(
                    fs::read(actual).unwrap(),
                    fs::read(reference).unwrap(),
                    "{name}"
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "Expected a relative fixture path")]
    fn join_rejects_parent_components() {
        temp_dir([]).join("../outside");
    }

    #[cfg(unix)]
    #[test]
    fn modes_allow_nested_entries_and_cleanup_on_panic() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let dir = temp_dir([
            dir("outer").mode(0o500),
            dir("outer/locked").mode(0o000),
            file("outer/locked/child", ""),
            file("outer/secret", "").mode(0o400),
        ]);
        let path = dir.path().to_owned();
        let mode = |name| fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777;

        assert_eq!(mode("outer"), 0o500);
        assert_eq!(mode("outer/locked"), 0o000);
        assert_eq!(mode("outer/secret"), 0o400);

        let result = std::panic::catch_unwind(move || {
            let _dir = dir;
            panic!("Simulated test failure");
        });

        assert!(result.is_err());
        assert!(!path.try_exists().unwrap());
    }

    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "Cannot set permissions on a symbolic link")]
    fn mode_rejects_symlinks() {
        symlink("link", "target").mode(0o600);
    }
}
