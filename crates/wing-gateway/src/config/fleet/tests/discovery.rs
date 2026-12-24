use std::fmt::Write as _;

use serde_json::json;

use super::*;

fn settings(fleet: serde_json::Value) -> Settings {
    Settings::parse(json!({"fleet": fleet}).as_object().unwrap()).unwrap()
}

#[test]
fn large_host_declaration_filters_before_evaluation_without_quadratic_matching() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let mut contents = String::from("Host");
    for i in 0..25_000 {
        write!(contents, " h{i:05}").unwrap();
    }
    contents.push_str(" !h00001 !h2499?\n HostName %h.loopback\n User builder\n");
    fs::write(&config, contents).unwrap();
    let selected = settings(
        json!({"include": ["h2498?", "h2499?", "h00001", "h00002"], "exclude": ["h24989"]}),
    );
    let hosts = discover(Some(&config), &selected, &CancellationToken::new()).unwrap();
    assert_eq!(hosts.len(), 10);
    assert_eq!(hosts[0].alias, "h00002");
    assert_eq!(hosts[9].hostname, "h24988.loopback");
    let all = discover(
        Some(&config),
        &Settings::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(all.len(), 24_989);
    assert_eq!(all.last().unwrap().alias, "h24989");
}

#[test]
fn wildcard_matching_keeps_glob_classes_unicode_and_cancellation() {
    let stop = CancellationToken::new();
    for (pattern, text, classes, matched) in [
        ("**a*[!0-9]?é", "a_界é", true, true),
        ("a[[]?", "a[z", true, true),
        ("a[!?]", "a?", true, false),
        ("a[!?]", "aX", true, true),
        ("abcd[", "abcd[", true, true),
        ("[xy]", "[xy]", false, true),
        ("?*界?*z", "éprefix界雪123z", true, true),
        ("a*b*c", "a_b_x", true, false),
        ("prefix*longsuffix", "pre", true, false),
        ("*notsuffix", "xwrong", true, false),
    ] {
        let compiled = NamePattern::compile(pattern, classes, &stop).unwrap();
        assert_eq!(
            compiled.matches(text, &stop).unwrap(),
            matched,
            "{pattern} {text}"
        );
    }
    let large = "a".repeat(4096);
    let long = NamePattern::compile(&format!("{large}*"), true, &stop).unwrap();
    assert!(long.matches(&format!("{large}tail"), &stop).unwrap());
    let candidate = NamePattern::compile("*needle*tail", true, &stop).unwrap();
    assert!(!candidate.matches("aaaaaaaaaaaaaaaaaaatail", &stop).unwrap());
    let detailed_class = format!("*[{}]x*tail", "a".repeat(256));
    let detailed_class = NamePattern::compile(&detailed_class, true, &stop).unwrap();
    assert!(
        !detailed_class
            .matches("baaaaaaaaaaaaaaaaatail", &stop)
            .unwrap()
    );
    stop.cancel();
    assert_eq!(
        candidate.matches("needle-tail", &stop).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
fn include_enumerates_sparse_matches_beyond_old_scan_limit() {
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().join("parts");
    fs::create_dir(&dir).unwrap();
    let config = folder.path().join("config");
    fs::write(
        &config,
        format!("Include {}/selected-*.ssh\n", dir.display()),
    )
    .unwrap();
    for n in 0..8200 {
        fs::write(dir.join(format!("irrelevant-{n}")), "").unwrap();
    }
    for (suffix, value) in [("20", "late"), ("10", "early")] {
        fs::write(
            dir.join(format!("selected-{suffix}.ssh")),
            format!("Host dev\n HostName {value}.test\n"),
        )
        .unwrap();
    }
    let stop = CancellationToken::new();
    assert_eq!(
        discover(Some(&config), &Settings::default(), &stop).unwrap()[0].hostname,
        "early.test"
    );
    assert!(
        include_paths(&dir.join("no-matches-*.ssh"), &stop)
            .unwrap()
            .is_empty()
    );
    stop.cancel();
    let error = discover(Some(&config), &Settings::default(), &stop)
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn included_path_beyond_old_depth_limit_is_read() {
    let temp = tempfile::tempdir().unwrap();
    let deep = temp.path().join("nested/".repeat(65));
    fs::create_dir_all(&deep).unwrap();
    let selected = deep.join("target");
    fs::write(&selected, "Host deep\n HostName deep.test\n").unwrap();
    let input = temp.path().join("config");
    fs::write(&input, format!("Include {}/*\n", deep.display())).unwrap();
    let hosts = discover(
        Some(&input),
        &Settings::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(hosts[0].alias, "deep");
}

#[test]
fn discovery_reads_over_the_old_include_count_and_aggregate_byte_limits() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("parts");
    fs::create_dir(&dir).unwrap();
    for index in 0..1030 {
        let contents = if index < 9 {
            format!("#{}\n", "x".repeat(1024 * 1024 + 1))
        } else {
            String::new()
        };
        fs::write(dir.join(format!("{index:04}.ssh")), contents).unwrap();
    }
    fs::write(
        dir.join("last.ssh"),
        "Host expected\n HostName expected.test\n",
    )
    .unwrap();
    let config = temp.path().join("config");
    fs::write(&config, format!("Include {}/*.ssh\n", dir.display())).unwrap();
    let hosts = discover(
        Some(&config),
        &Settings::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].hostname, "expected.test");
}
