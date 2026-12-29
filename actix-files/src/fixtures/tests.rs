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
