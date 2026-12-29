use super::*;

fn patterns(include: &[&str], exclude: &[&str]) -> ScanPatterns {
    let owned = |patterns: &[&str]| patterns.iter().map(ToString::to_string).collect();
    ScanPatterns {
        include: owned(include),
        exclude: owned(exclude),
    }
}

#[test]
fn a_pattern_matches_the_paths_that_its_description_names() {
    for (pattern, path, expected) in [
        ("@Recently-Snapshot", "@Recently-Snapshot", true),
        (
            "@Recently-Snapshot",
            "a/@Recently-Snapshot/b/film.mkv",
            true,
        ),
        ("@Recently-Snapshot", "@Recently-Snapshot-2", false),
        ("@recently-snapshot", "@Recently-Snapshot", false),
        ("*.sample.mkv", "movies/a.sample.mkv", true),
        ("*.sample.mkv", "movies/a.mkv", false),
        ("*a*b*c", "xaxbxbxc", true),
        ("*a*b*c", "xaxcxb", false),
        ("?.mkv", "é.mkv", true),
        ("?.mkv", "ab.mkv", false),
        ("?.mkv", ".mkv", false),
        ("[a].mkv", "[a].mkv", true),
        ("[a].mkv", "a.mkv", false),
        ("movies/old", "movies/old", true),
        ("movies/old", "movies/old/a.mkv", true),
        ("movies/old", "movies/older/a.mkv", false),
        ("movies/old", "x/movies/old/a.mkv", false),
        ("movies/*", "movies", false),
        ("movies/*/extras", "movies/a/extras/x.mkv", true),
        ("movies/*/extras", "movies/a/b/extras/x.mkv", false),
        ("movies/**/extras", "movies/extras", true),
        ("movies/**/extras", "movies/a/b/extras/x.mkv", true),
        ("movies/**/extras", "movies/a/b/extra", false),
        ("**/a/**/b.mkv", "a/x/a/y/b.mkv", true),
        ("trash/**", "trash", true),
        ("trash/**", "trash2/a.mkv", false),
        ("**", "a/b.mkv", true),
    ] {
        assert_eq!(
            patterns(&[], &[pattern]).excludes(path),
            expected,
            "{pattern} {path}"
        );
    }
}

#[test]
fn a_file_is_selected_when_it_is_included_and_not_excluded() {
    assert!(patterns(&[], &[]).selects("a.mkv"));
    let both = patterns(&["movies", "series/*/s01"], &["*.sample.mkv"]);
    for (path, expected) in [
        ("movies/a.mkv", true),
        ("movies/x/a.mkv", true),
        ("movies/a.sample.mkv", false),
        ("series/x/s01/1.mkv", true),
        ("series/x/s02/1.mkv", false),
        ("a.mkv", false),
    ] {
        assert_eq!(both.selects(path), expected, "{path}");
    }
}

#[test]
fn a_long_pattern_does_not_take_long() {
    let pattern = "*a".repeat(200) + "b";
    let name = "a".repeat(250);
    let deep = "**/a/".repeat(60) + "b";
    let path = vec!["a"; 120].join("/");
    let started = std::time::Instant::now();
    assert!(!patterns(&[], &[&pattern]).excludes(&name));
    assert!(!patterns(&[], &[&deep]).excludes(&path));
    assert!(started.elapsed().as_secs() < 5);
}

#[test]
fn a_pattern_that_can_match_nothing_is_refused() {
    for pattern in ["", "/movies", "movies/", "a//b", "./a", "a/../b", "a\0"] {
        assert!(validate_scan_pattern(pattern).is_err(), "{pattern:?}");
        assert!(patterns(&[pattern], &[]).validate().is_err());
        assert!(patterns(&[], &[pattern]).validate().is_err());
    }
    for pattern in ["a", "a/b", "**", "...", "*"] {
        assert!(validate_scan_pattern(pattern).is_ok(), "{pattern:?}");
    }
}
