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
    let error = discover(
        Some(&config),
        &Settings::default(),
        &CancellationToken::new(),
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("exceeds 256 hosts"), "{error}");
}

#[test]
fn wildcard_matching_keeps_glob_classes_unicode_and_work_limits() {
    let stop = CancellationToken::new();
    let mut budget = Budget::new(&stop);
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
        let compiled = NamePattern::compile(pattern, classes, &mut budget).unwrap();
        assert_eq!(
            compiled.matches(text, &mut budget).unwrap(),
            matched,
            "{pattern} {text}"
        );
    }
    assert!(NamePattern::compile(&format!("{}*", "a".repeat(4096)), true, &mut budget).is_err());
    let candidate = NamePattern::compile("*needle*tail", true, &mut budget).unwrap();
    budget.steps = 50;
    let error = candidate
        .matches("aaaaaaaaaaaaaaaaaaatail", &mut budget)
        .unwrap_err();
    assert!(error.to_string().contains("work budget"));
    budget.steps = 4096;
    let detailed_class = format!("*[{}]x*tail", "a".repeat(256));
    let detailed_class = NamePattern::compile(&detailed_class, true, &mut budget).unwrap();
    budget.steps = 300;
    let error = detailed_class
        .matches("baaaaaaaaaaaaaaaaatail", &mut budget)
        .unwrap_err();
    assert!(error.to_string().contains("work budget"));
    stop.cancel();
    assert_eq!(
        candidate
            .matches("needle-tail", &mut budget)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
fn include_enumerates_sparse_matches_under_shared_directory_limit() {
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().join("parts");
    fs::create_dir(&dir).unwrap();
    let config = folder.path().join("config");
    fs::write(
        &config,
        format!("Include {}/selected-*.ssh\n", dir.display()),
    )
    .unwrap();
    for n in 0..32 {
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
    let mut budget = Budget::new(&stop);
    budget.entries = 33;
    let error = include_paths(&dir.join("no-matches-*.ssh"), &mut budget).unwrap_err();
    assert!(error.to_string().contains("directory scan limit"));
    assert_eq!(budget.entries, 0);
    stop.cancel();
    let error = discover(Some(&config), &Settings::default(), &stop)
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn included_path_depth_budget_reports_before_walking() {
    let stop = CancellationToken::new();
    let mut budget = Budget::new(&stop);
    let input = PathBuf::from("nested/".repeat(MAX_PATH_DEPTH + 1));
    let error = include_paths(&input, &mut budget).unwrap_err();
    assert!(error.to_string().contains("path depth limit"));
}
