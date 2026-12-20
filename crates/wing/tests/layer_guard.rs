//! Layering guard: the neutral layer stays neutral, and the UI never reaches up
//! into the App.
//!
//! The crate is layered `ui → shared → (render / protocol / config / util)`,
//! with `app → ui + shared`: the UI renders what the App orchestrates, so a
//! `ui → app` reference — or a `shared → app / ui / cmd / stdio / gateway / tui`
//! one — is a dependency cycle by construction. The neutral layer must not
//! reach for the render library either: the panels are pure state, rendering
//! lives in `ui`.
//!
//! `tui` and `cmd` sit *above* `ui` (the terminal lifecycle owns the frames it
//! sends and normalizes them — `tui::draw_frame` → `ui::emoji_width`; the wizard
//! draws its own screen), so those edges are legal and the layer rules do not
//! scan them. The second rule in this file is about that ownership instead: only
//! `tui/mod.rs` may hand a frame to a terminal.
//!
//! Rust cannot express "this module must not name that one" for modules inside
//! a single crate (`pub(crate)` / private modules only narrow visibility, they
//! cannot forbid a direction), and a custom lint would add a toolchain
//! dependency — so the rule is pinned here, by scanning the real source tree.
//! `cargo test` runs this on every build.
//!
//! The scan is **textual and whitespace-insensitive**: every whitespace
//! character is dropped before matching, so `crate :: app`, `crate::{ app` and
//! a path split across lines are all seen as the single path they are; the
//! reported line is the original one the path starts on. Comments count too — a
//! reverse dependency must not exist in any form, and a stale doc pointer is
//! exactly how the next code pointer gets written.
//!
//! Per side the needles are `crate::NAME`, `crate::{NAME` (a nested import's
//! first member) and `super::NAME` (substring matching covers the whole
//! `super::super::NAME` chain); the neutral layer additionally forbids the path
//! form of the render library.
//!
//! **Outside the coverage by design**: a forbidden name that is *not* the first
//! member of a `crate::{…}` import group (`use crate::{ui, app};`), and
//! whatever macro expansion or `include!` produces — both need a Rust parser
//! rather than a text scan, and both are absent from this tree. (`wing-math`'s
//! `tests/vendor_guard.rs` walks `std::{…}` members for its own rule; the two
//! walks do not know about each other, and this rule has not adopted that one.)
//!
//! **Two scanning domains, on purpose.** The two layer rules judge the **whole
//! file** — `#[cfg(test)]` code included. What they forbid is a name, and a test
//! that reaches up into the layer above is the same reverse dependency; this is
//! also what keeps the promise that even a stale doc pointer counts. The frame
//! rule below is the opposite: a `TestBackend` draw in a test is legitimate, so
//! it scans production code only (see [`common::guard::production_sources`]).
//!
//! There are no exemptions (`#[allow]`-style skips, whitelists and env switches
//! are all absent): the rule is "zero occurrences" on both sides, so the only
//! fix is to reference the neutral layer instead.

use std::collections::BTreeSet;
use std::path::PathBuf;

mod common;

use common::guard::{
    Hit, SRC, Scanner, Source, collect, hits as scan, is_test_file, production_sources,
    production_text, squashed_text, test_only_files,
};

/// The layer needles are paths (`crate::app`, `super::ui`): a match must not be
/// part of a longer name (`crate::app_ui`, `mycrate::app`).
const WHOLE_WORD: bool = true;

/// Lines of `text` where `needle` appears as a whole path.
fn hits(text: &str, needle: &str) -> Vec<Hit> {
    scan(text, needle, WHOLE_WORD)
}

/// Every `.rs` file under `src/<layer>`, recursively (relative paths).
fn layer_sources(layer: &str) -> Vec<Source> {
    let root = PathBuf::from(SRC).join(layer);
    assert!(
        root.is_dir(),
        "layer `{layer}` is missing at {} — the guard must scan the real tree",
        root.display()
    );
    let mut sources = Vec::new();
    collect(&root, &mut sources);
    assert!(
        !sources.is_empty(),
        "layer `{layer}` holds no Rust sources — the guard would pass vacuously"
    );
    sources
}

// ── The rules ───────────────────────────────────────────────────

/// Spellings of a **crate-internal** module reference: the plain path, the
/// first member of a nested import, and the parent-relative form.
fn layer_needles(layers: &[&str]) -> Vec<String> {
    let mut needles = Vec::new();
    for name in layers {
        needles.push(format!("crate::{name}"));
        needles.push(format!("crate::{{{name}"));
        needles.push(format!("super::{name}"));
    }
    needles
}

/// Spellings of an **external crate** reference: its path form.
fn crate_needles(crates: &[&str]) -> Vec<String> {
    crates.iter().map(|name| format!("{name}::")).collect()
}

/// `ui/` renders what the App orchestrates: it must never name the App layer.
const UI_FORBIDDEN_LAYERS: &[&str] = &["app"];

/// The neutral layer must not name any layer above it, nor the render library
/// (panels are pure state; rendering belongs to `ui`).
const SHARED_FORBIDDEN_LAYERS: &[&str] = &["app", "ui", "cmd", "stdio", "gateway", "tui"];
const SHARED_FORBIDDEN_CRATES: &[&str] = &["ratatui"];

/// Anchor files the guard must actually see (`assert_scanned` panics when one is
/// missing): every layer directory registers a few of its files here, so a walk
/// that stopped early cannot let the rules pass vacuously.
const UI_ANCHORS: &[&str] = &[
    "ui/panel.rs",
    "ui/aside_card.rs",
    "ui/chat_view/cell.rs",
    "ui/cells/ask_msg.rs",
    "ui/session_row.rs",
    "ui/session_sidebar.rs",
];

/// The neutral layer's anchors — same contract; every panel package registers
/// its files here (the settings package included).
const SHARED_ANCHORS: &[&str] = &[
    "shared/mod.rs",
    "shared/constants.rs",
    "shared/tips.rs",
    "shared/doc_edit.rs",
    "shared/session_list.rs",
    "shared/session_tree.rs",
    "shared/panels/mod.rs",
    "shared/panels/ask.rs",
    "shared/panels/picker.rs",
    // The settings panel package (07).
    "shared/panels/settings/mod.rs",
    "shared/panels/settings/doc.rs",
    "shared/panels/settings/tree.rs",
    "shared/panels/settings/edit.rs",
    "shared/panels/settings/list.rs",
    "shared/panels/settings/search.rs",
    "shared/panels/settings/problems.rs",
];

#[derive(Clone, Copy)]
struct HighLevelEdge {
    source: &'static str,
    target: &'static str,
    reason: &'static str,
    disposition: &'static str,
    migration: &'static str,
}

const HIGH_LEVEL_MODULES: &[&str] = &[
    "acp", "app", "cmd", "config", "gateway", "protocol", "render", "shared", "stdio", "tui", "ui",
    "util",
];

const HIGH_LEVEL_EDGE_REGISTRY: &[HighLevelEdge] = &[
    HighLevelEdge {
        source: "acp",
        target: "cmd",
        reason: "ACP uses shared headless command setup",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "acp",
        target: "shared",
        reason: "ACP reuses shared prompt constants",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "cmd",
        reason: "draft and settings use command startup helpers",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "shared",
        reason: "app orchestrates shared state and panels",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "tui",
        reason: "app owns terminal interaction lifecycle",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "acp",
        reason: "CLI dispatches the ACP entry point",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "app",
        reason: "CLI starts and configures the app",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "shared",
        reason: "CLI consumes shared presentation data",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "stdio",
        reason: "CLI dispatches stdio mode",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "tui",
        reason: "CLI owns terminal setup and rendering",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "acp",
        target: "gateway",
        reason: "ACP connects through gateway client",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "acp",
        target: "protocol",
        reason: "ACP translates protocol events",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "config",
        reason: "app applies configuration models",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "gateway",
        reason: "app uses gateway transport",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "protocol",
        reason: "app consumes gateway protocol values",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "render",
        reason: "app uses render state",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "ui",
        reason: "app coordinates UI panels",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "app",
        target: "util",
        reason: "app uses shared utility helpers",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "config",
        reason: "CLI exposes config commands",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "gateway",
        reason: "CLI starts gateway connections",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "protocol",
        reason: "CLI consumes protocol responses",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "render",
        reason: "CLI renders command output",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "ui",
        reason: "CLI routes UI interactions",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "cmd",
        target: "util",
        reason: "CLI uses utility helpers",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "config",
        target: "util",
        reason: "config uses utility helpers",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "gateway",
        target: "protocol",
        reason: "gateway serves protocol frames",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "render",
        target: "config",
        reason: "render reads display configuration",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "shared",
        target: "config",
        reason: "shared panels read configuration",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "shared",
        target: "protocol",
        reason: "shared state uses protocol values",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "stdio",
        target: "protocol",
        reason: "stdio serializes protocol messages",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "stdio",
        target: "cmd",
        reason: "stdio reuses CLI argument parsing",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "stdio",
        target: "gateway",
        reason: "stdio connects through gateway client",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "tui",
        target: "config",
        reason: "terminal reads interface configuration",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "tui",
        target: "ui",
        reason: "terminal renders UI state",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "tui",
        target: "util",
        reason: "terminal uses utility helpers",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "ui",
        target: "config",
        reason: "UI reads display configuration",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "ui",
        target: "protocol",
        reason: "UI displays protocol values",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "ui",
        target: "render",
        reason: "UI uses render primitives",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "ui",
        target: "shared",
        reason: "UI consumes shared panel state",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "ui",
        target: "util",
        reason: "UI uses utility helpers",
        disposition: "keep",
        migration: "",
    },
    HighLevelEdge {
        source: "util",
        target: "render",
        reason: "utility supports rendering",
        disposition: "keep",
        migration: "",
    },
];

fn high_level_sources() -> Vec<Source> {
    production_sources(
        &[
            "app/mod.rs",
            "cmd/mod.rs",
            "config/mod.rs",
            "gateway/mod.rs",
            "protocol/mod.rs",
            "render/mod.rs",
            "stdio/mod.rs",
            "acp/mod.rs",
            "tui/mod.rs",
            "shared/mod.rs",
            "ui/mod.rs",
            "util/mod.rs",
        ],
        &["app/tests/mod.rs"],
    )
}

fn raw_string_opening(characters: &[char], index: usize) -> Option<(usize, usize)> {
    let mut cursor = index;
    if characters.get(cursor) == Some(&'b') && characters.get(cursor + 1) == Some(&'r') {
        cursor += 2;
    } else if characters.get(cursor) == Some(&'r') {
        cursor += 1;
    } else {
        return None;
    }
    let hash_start = cursor;
    while characters.get(cursor) == Some(&'#') {
        cursor += 1;
    }
    if characters.get(cursor) != Some(&'"') {
        return None;
    }
    Some((cursor - index + 1, cursor - hash_start))
}

fn char_literal_start(characters: &[char], index: usize) -> bool {
    if characters.get(index) != Some(&'\'') {
        return false;
    }
    if characters.get(index + 1) == Some(&'\\') {
        return characters.get(index + 3) == Some(&'\'');
    }
    characters.get(index + 2) == Some(&'\'')
}

fn strip_comments_and_literals(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut output = String::new();
    let mut index = 0;
    let mut block_depth = 0;
    let mut in_line_comment = false;
    let mut in_string = false;
    let mut in_char = false;
    let mut in_raw_string = None;
    let mut escaped = false;
    while index < characters.len() {
        let character = characters[index];
        let next = characters.get(index + 1).copied();
        if let Some(hashes) = in_raw_string {
            output.push(if character == '\n' { '\n' } else { ' ' });
            if character == '"'
                && characters.len() >= index + 1 + hashes
                && characters[index + 1..]
                    .iter()
                    .take(hashes)
                    .all(|candidate| *candidate == '#')
            {
                for _ in 0..hashes {
                    output.push(' ');
                }
                index += hashes + 1;
                in_raw_string = None;
            } else {
                index += 1;
            }
            continue;
        }
        if in_line_comment {
            if character == '\n' {
                in_line_comment = false;
                output.push(character);
            }
            index += 1;
            continue;
        }
        if block_depth > 0 {
            if character == '/' && next == Some('*') {
                block_depth += 1;
                index += 2;
            } else if character == '*' && next == Some('/') {
                block_depth -= 1;
                index += 2;
            } else {
                if character == '\n' {
                    output.push('\n');
                }
                index += 1;
            }
            continue;
        }
        if in_string || in_char {
            output.push(if character == '\n' { '\n' } else { ' ' });
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if (in_string && character == '"') || (in_char && character == '\'') {
                in_string = false;
                in_char = false;
            }
            index += 1;
            continue;
        }
        if let Some((opening, hashes)) = raw_string_opening(&characters, index) {
            output.extend(std::iter::repeat_n(' ', opening));
            index += opening;
            in_raw_string = Some(hashes);
        } else if character == '/' && next == Some('/') {
            in_line_comment = true;
            index += 2;
        } else if character == '/' && next == Some('*') {
            block_depth = 1;
            index += 2;
        } else {
            if character == '"' || char_literal_start(&characters, index) {
                output.push(' ');
            } else {
                output.push(character);
            }
            if character == '"' {
                in_string = true;
                escaped = false;
            } else if char_literal_start(&characters, index) {
                in_char = true;
                escaped = false;
            }
            index += 1;
        }
    }
    output
}

fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn has_group_member(text: &str, prefix: &str, target: &str) -> bool {
    let mut offset = 0;
    while let Some(relative) = text[offset..].find(prefix) {
        let start = offset + relative + prefix.len();
        let mut depth = 1;
        let mut end = None;
        for (relative_end, character) in text[start..].char_indices() {
            match character {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(relative_end);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            return false;
        };
        let body = &text[start..start + end];
        if body
            .split(|character: char| !is_identifier_character(character))
            .any(|member| member == target)
        {
            return true;
        }
        offset = start + end + 1;
    }
    false
}

fn has_root_reference(source: &str, squashed: &str, target: &str, module_depth: usize) -> bool {
    let crate_path = format!("crate::{target}");
    if !hits(source, &crate_path).is_empty() || has_group_member(squashed, "crate::{", target) {
        return true;
    }
    let super_prefix = "super::".repeat(module_depth);
    let super_path = format!("{super_prefix}{target}");
    !hits(source, &super_path).is_empty()
        || has_group_member(squashed, &format!("{super_prefix}{{"), target)
}

fn declared_root_modules(sources: &[Source]) -> BTreeSet<String> {
    let lib = sources
        .iter()
        .find(|source| source.path == "lib.rs")
        .expect("guard is not scanning lib.rs");
    let mut modules = BTreeSet::new();
    let mut cfg_test = false;
    for line in lib.text.lines().map(str::trim) {
        if line.starts_with("#[cfg(test)]") {
            cfg_test = true;
            continue;
        }
        let module = line
            .strip_prefix("pub(crate) mod ")
            .or_else(|| line.strip_prefix("pub mod "))
            .or_else(|| line.strip_prefix("mod "));
        let Some(module) = module else {
            continue;
        };
        if cfg_test {
            cfg_test = false;
            continue;
        }
        let name = module
            .split([';', '{'])
            .next()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(name) = name {
            modules.insert(name.to_owned());
        }
    }
    modules
}

fn high_level_relations(sources: &[Source]) -> BTreeSet<(String, String)> {
    let mut relations = BTreeSet::new();
    for source in sources {
        let Some(source_module) = source.path.split('/').next() else {
            continue;
        };
        if !HIGH_LEVEL_MODULES.contains(&source_module) {
            continue;
        }
        let module_depth = source.path.matches('/').count();
        let text = strip_comments_and_literals(&source.text);
        let squashed = squashed_text(&text);
        for target_module in HIGH_LEVEL_MODULES {
            if *target_module == source_module {
                continue;
            }
            if has_root_reference(&text, &squashed, target_module, module_depth) {
                relations.insert((source_module.to_owned(), (*target_module).to_owned()));
            }
        }
    }
    relations
}

fn high_level_registry_problems(
    actual: &BTreeSet<(String, String)>,
    registry: &[HighLevelEdge],
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut registered = BTreeSet::new();
    for edge in registry {
        let key = (edge.source.to_owned(), edge.target.to_owned());
        if !registered.insert(key.clone()) {
            problems.push(format!(
                "duplicate high-level edge: {} → {}",
                edge.source, edge.target
            ));
        }
        if edge.reason.trim().is_empty() {
            problems.push(format!(
                "high-level edge has empty reason: {} → {}",
                edge.source, edge.target
            ));
        }
        if !["keep", "remove"].contains(&edge.disposition) {
            problems.push(format!(
                "high-level edge has invalid disposition: {} → {}",
                edge.source, edge.target
            ));
        }
        if edge.disposition == "remove" && edge.migration.trim().is_empty() {
            problems.push(format!(
                "remove high-level edge has no migration: {} → {}",
                edge.source, edge.target
            ));
        }
        if edge.disposition == "remove" && !actual.contains(&key) {
            problems.push(format!(
                "remove high-level edge is cleared, delete transition entry: {} → {}",
                edge.source, edge.target
            ));
        }
    }
    for (source, target) in actual.difference(&registered) {
        problems.push(format!("unregistered high-level edge: {source} → {target}"));
    }
    for (source, target) in registered.difference(actual) {
        problems.push(format!("stale high-level edge: {source} → {target}"));
    }
    problems
}

/// Scan `sources` for `needles`, panicking with every offending site.
fn assert_clean(layer: &str, sources: &[Source], needles: &[String]) {
    let mut report = String::new();
    for source in sources {
        let scanner = Scanner::new(&source.text);
        for needle in needles {
            for offense in scanner.hits(needle, WHOLE_WORD) {
                report.push_str(&format!(
                    "\n  {}:{}  `{}`  →  {}",
                    source.path, offense.line, needle, offense.text
                ));
            }
        }
    }
    assert!(
        report.is_empty(),
        "layering violation under src/{layer}/ (dependency direction is \
         ui → shared, app → ui + shared):{report}\n\
         Reference the neutral layer (`crate::shared::…`) instead."
    );
}

/// The scan must reach these files, otherwise the rules below pass vacuously.
fn assert_scanned(sources: &[Source], anchors: &[&str]) {
    let seen: Vec<&str> = sources.iter().map(|s| s.path.as_str()).collect();
    for anchor in anchors {
        assert!(
            seen.contains(anchor),
            "guard is not scanning {anchor} (walk stopped early?)"
        );
    }
}

#[test]
fn ui_never_reaches_up_into_the_app_layer() {
    let sources = layer_sources("ui");
    assert_scanned(&sources, UI_ANCHORS);
    assert_clean("ui", &sources, &layer_needles(UI_FORBIDDEN_LAYERS));
}

#[test]
fn the_neutral_layer_never_reaches_up() {
    let sources = layer_sources("shared");
    assert_scanned(&sources, SHARED_ANCHORS);
    let mut needles = layer_needles(SHARED_FORBIDDEN_LAYERS);
    needles.extend(crate_needles(SHARED_FORBIDDEN_CRATES));
    assert_clean("shared", &sources, &needles);
}

#[test]
fn high_level_directions_are_registered() {
    let sources = high_level_sources();
    let actual = high_level_relations(&sources);
    let problems = high_level_registry_problems(&actual, HIGH_LEVEL_EDGE_REGISTRY);
    assert!(
        problems.is_empty(),
        "high-level architecture registry failed: {problems:?}"
    );
}

#[test]
fn high_level_scope_tracks_lib_root_modules() {
    let sources = high_level_sources();
    let declared = declared_root_modules(&sources);
    let registered: BTreeSet<String> = HIGH_LEVEL_MODULES
        .iter()
        .map(|name| (*name).into())
        .collect();
    assert_eq!(
        registered, declared,
        "high-level root module scope is stale"
    );
    for module in declared {
        let anchor = format!("{module}/mod.rs");
        assert!(
            sources.iter().any(|source| source.path == anchor),
            "high-level root has no source anchor: {anchor}"
        );
    }
}

#[test]
fn high_level_registry_rejects_unregistered_path_shapes() {
    for text in [
        "use crate::stdio::run_stdio;\n",
        "use crate::{shared, stdio};\n",
        "use crate::{app::{self, App}, stdio::run_stdio};\n",
        "use super::stdio::run_stdio;\n",
        "use super::super::stdio::run_stdio;\n",
    ] {
        let sources = vec![source("app/mod.rs", text)];
        let actual = high_level_relations(&sources);
        let problems = high_level_registry_problems(&actual, HIGH_LEVEL_EDGE_REGISTRY);
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("unregistered high-level edge")),
            "synthetic path shape was not rejected: {text:?} {problems:?}"
        );
    }
}

#[test]
fn high_level_scanner_ignores_comments_and_literals() {
    let sources = vec![source(
        "app/mod.rs",
        "// use crate::stdio::run_stdio\nlet raw = r#\"crate::stdio\"#;\n",
    )];
    let actual = high_level_relations(&sources);
    assert!(!actual.contains(&("app".to_owned(), "stdio".to_owned())));
}

#[test]
fn high_level_registry_rejects_stale_and_empty_entries() {
    let registry = [HighLevelEdge {
        source: "app",
        target: "shared",
        reason: "",
        disposition: "keep",
        migration: "",
    }];
    let problems = high_level_registry_problems(&BTreeSet::new(), &registry);
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("empty reason"))
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("stale high-level edge"))
    );

    let pending = [HighLevelEdge {
        source: "app",
        target: "shared",
        reason: "temporary migration",
        disposition: "remove",
        migration: "move through shared facade",
    }];
    let actual = BTreeSet::from([("app".to_owned(), "shared".to_owned())]);
    assert!(high_level_registry_problems(&actual, &pending).is_empty());
    let cleared = high_level_registry_problems(&BTreeSet::new(), &pending);
    assert!(cleared.iter().any(|problem| problem.contains("cleared")));
}

// The frame entry point: `ui::emoji_width` normalizes a finished frame before ratatui diffs it, and
// `tui::draw_frame` is the one function that does both. A second path calling `Terminal::draw` loses
// that silently (emoji drift #181; `TestBackend` copies cells). Rule: only `tui/mod.rs`; text scan.

/// The one file allowed to hand a frame to a terminal.
const FRAME_ENTRY_POINT: &str = "tui/mod.rs";

/// A test-only file the frame rule must **not** scan (`app/mod.rs`'s `#[cfg(test)] mod
/// tests;` owns the whole directory): it proves the filter step really ran, in the same
/// way the two other guards prove it with their own anchor.
const TEST_ONLY_SAMPLE: &str = "app/tests/mod.rs";

/// The calls that hand a frame to a terminal: `Terminal::draw` and its
/// `try_draw` sibling both end in `flush`, i.e. in the buffer diff.
const DRAW_CALLS: [&str; 2] = [".draw(", ".try_draw("];

/// The names a terminal goes by in this tree — one of the two signals that a
/// `.draw(` call is a frame going to the screen.
const TERMINAL_NAMES: [&str; 2] = ["terminal", "term"];

/// Production text the guard must really be scanning: `(path, anchor)`.
///
/// [`assert_scanned`] proves the walk reached the files; these prove the
/// production/test split did not swallow their production code, which would
/// turn the guard into a no-op that still passes.
const FRAME_ANCHORS: &[(&str, &str)] = &[
    ("tui/mod.rs", "pub fn draw_frame<B, F>"),
    ("app/mod.rs", "crate::tui::draw_frame(terminal"),
    ("cmd/setup.rs", "fn draw_setup_frame<B: Backend>("),
    // A file whose `#[cfg(test)]` markers sit on single items before its test
    // module: the production code around them must stay in the scan.
    (
        "ui/chat_view/model.rs",
        "pub fn push_pending(&mut self, request_id: String",
    ),
];

/// Whether the draw call at `at` hands a frame to a terminal.
///
/// Two signals, either one enough: the receiver says `terminal` / `term` (the
/// tree's naming), or the call is handed a render callback — a closure literal,
/// which is what both ratatui entry points take and nothing else in this tree
/// does. A call that says neither is somebody else's `.draw(`: `app.draw(terminal)`
/// (the app's own frame builder) or `self.inner.borrow_mut().draw(content)` (a
/// `Backend::draw` delegation).
///
/// The limit is deliberate: a terminal bound to a name carrying neither signal
/// (`t.draw(render)`) would be missed. The scan is coarse by contract — it leans
/// on how the tree writes things down, and review polices the rest.
fn draws_a_frame(production: &str, at: usize, call: &str) -> bool {
    let line_start = production[..at]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    TERMINAL_NAMES
        .iter()
        .any(|name| production[line_start..at].contains(name))
        || production[at + call.len()..].trim_start().starts_with('|')
}

/// `(line, text)` of every frame draw in the production part of `text`.
///
/// `text` may be a whole file (the synthetic self-checks feed one) or a production
/// text already cut by `production_sources` — cutting twice is a no-op.
fn draw_offenses(text: &str) -> Vec<(usize, String)> {
    let production = production_text(text);
    let mut offenses: Vec<(usize, String)> = DRAW_CALLS
        .iter()
        .flat_map(|call| {
            production.match_indices(call).filter_map(|(at, _)| {
                if !draws_a_frame(production, at, call) {
                    return None;
                }
                let line = production[..at].matches('\n').count() + 1;
                let start = production[..at]
                    .rfind('\n')
                    .map_or(0, |newline| newline + 1);
                let end = production[at..]
                    .find('\n')
                    .map_or(production.len(), |newline| at + newline);
                Some((line, production[start..end].trim().to_owned()))
            })
        })
        .collect();
    offenses.sort();
    offenses.dedup();
    offenses
}

#[test]
fn only_the_frame_entry_point_draws_a_frame() {
    let sources = production_sources(
        &[FRAME_ENTRY_POINT, "app/mod.rs", "cmd/setup.rs"],
        &[TEST_ONLY_SAMPLE],
    );

    // The scan must really see the production code it is about (`Source.text`
    // is already the production part).
    for (path, anchor) in FRAME_ANCHORS {
        let source = sources
            .iter()
            .find(|source| source.path == *path)
            .unwrap_or_else(|| panic!("guard is not scanning {path}"));
        assert!(
            source.text.contains(anchor),
            "guard is not scanning the production part of {path} (`{anchor}`)"
        );
    }

    let mut report = String::new();
    for source in &sources {
        if source.path == FRAME_ENTRY_POINT {
            continue;
        }
        for (line, text) in draw_offenses(&source.text) {
            report.push_str(&format!("\n  {}:{line}  {text}", source.path));
        }
    }
    assert!(
        report.is_empty(),
        "a frame is drawn outside `tui::draw_frame`, so it never gets the wire \
         pass (`ui::emoji_width`) and can shift a row on the terminal:{report}\n\
         Draw it through `crate::tui::draw_frame(terminal, |frame| …)` instead."
    );
}

// ── The frame-entry scan (synthetic inputs) ─────────────────────

fn source(path: &str, text: &str) -> Source {
    Source {
        path: path.to_owned(),
        text: text.to_owned(),
    }
}

#[test]
fn the_draw_scan_sees_production_code_and_skips_test_modules() {
    let production = "fn f(terminal: &mut Terminal<B>) {\n    terminal.draw(|frame| {});\n}\n";
    assert_eq!(
        draw_offenses(production),
        vec![(2, "terminal.draw(|frame| {});".to_owned())]
    );

    // The tail test module, with the same call inside it, is out of scope.
    let with_tests = "fn f() {}\n\n#[cfg(test)]\nmod tests {\n    fn t(term: &mut Terminal<TestBackend>) {\n        term.draw(|frame| {});\n    }\n}\n";
    assert_eq!(draw_offenses(with_tests), Vec::new());

    // `#[cfg(test)]` on a single item does not open a module: what follows it is
    // production code, and a draw call there is an offense.
    let single_item = "#[cfg(test)]\nfn helper() {}\n\nfn f(terminal: &mut Terminal<B>) {\n    terminal.draw(|frame| {});\n}\n";
    assert_eq!(draw_offenses(single_item).len(), 1);

    // `try_draw` ends in the same flush, and is caught too — through the
    // callback signal, the receiver here is named neither `terminal` nor `term`.
    let try_draw = "fn f(t: &mut Terminal<B>) {\n    t.try_draw(|frame| Ok(()));\n}\n";
    assert_eq!(draw_offenses(try_draw).len(), 1);

    // A terminal draw whose argument is a named function is caught by the
    // receiver signal instead.
    let named_argument = "fn f(term: &mut Terminal<B>) {\n    term.draw(render)?;\n}\n";
    assert_eq!(draw_offenses(named_argument).len(), 1);

    // The two shapes that are *not* frame draws: the app's own frame builder
    // (whose argument is the terminal) and a `Backend::draw` delegation.
    let app_draw =
        "fn f() {\n    if let Err(e) = app.draw(terminal) {\n        log(e);\n    }\n}\n";
    assert_eq!(draw_offenses(app_draw), Vec::new());
    let backend_draw = "impl Backend for Wrapper {\n    fn draw<'a, I>(&mut self, content: I) {\n        self.inner.borrow_mut().draw(content);\n    }\n}\n";
    assert_eq!(draw_offenses(backend_draw), Vec::new());

    // The production part of a file whose test module has an attribute in front.
    let attributed = "fn f() {}\n\n#[cfg(test)]\n#[allow(clippy::too_many_lines)]\nmod tests {\n    fn t(term: &mut Terminal<TestBackend>) {\n        term.draw(|frame| {});\n    }\n}\n";
    assert_eq!(draw_offenses(attributed), Vec::new());
}

#[test]
fn a_file_owned_by_a_test_module_is_test_code() {
    let sources = vec![
        source(
            "app/mod.rs",
            "pub fn run() {}\n\n#[cfg(test)]\nmod tests;\n",
        ),
        source("app/tests/mod.rs", "mod core;\nmod wire;\n"),
        source(
            "app/tests/core.rs",
            "fn t(terminal: &mut Terminal<TestBackend>) {}\n",
        ),
        source(
            "app/tests/wire.rs",
            "fn t(term: &mut Terminal<TestBackend>) {}\n",
        ),
        source(
            "ui/settings/mod.rs",
            "pub fn build() {}\n\n#[cfg(test)]\nmod test_support;\n\n#[cfg(test)]\nmod tests;\n",
        ),
        source("ui/settings/test_support.rs", "pub(super) fn view() {}\n"),
        source(
            "ui/settings/tests.rs",
            "fn t(term: &mut Terminal<TestBackend>) {}\n",
        ),
        source("app/runner.rs", "pub fn run() {}\n"),
    ];
    let test_only = test_only_files(&sources);
    for path in [
        "app/tests/mod.rs",
        "app/tests/core.rs",
        "app/tests/wire.rs",
        "ui/settings/test_support.rs",
        "ui/settings/tests.rs",
    ] {
        assert!(is_test_file(path, &test_only), "{path} is test code");
    }
    for path in ["app/mod.rs", "app/runner.rs", "ui/settings/mod.rs"] {
        assert!(!is_test_file(path, &test_only), "{path} is production code");
    }
}

// ── The scanner itself (synthetic inputs) ───────────────────────

/// Does any of `needles` hit `source`?
fn any_hit(needles: &[String], source: &str) -> bool {
    needles
        .iter()
        .any(|needle| !hits(source, needle).is_empty())
}

#[test]
fn scanner_catches_every_spelling_of_a_reverse_dependency() {
    let needles = layer_needles(&["app"]);
    let spellings = [
        // The plain forms.
        "use crate::app::App;\n",
        "use crate::app;\n",
        "fn cell() -> Role {\n    Role::from(crate::app::App::default())\n}\n",
        // Nested import groups.
        "use crate::{app::App};\n",
        "use crate::{\n    app::constants::TOOL_BASH,\n};\n",
        // Whitespace inside the path is not significant to Rust.
        "use crate :: app :: App;\n",
        "use crate\n    ::app::App;\n",
        // Parent-relative spellings, including the chained form.
        "use super::app::App;\n",
        "use super::super::app::App;\n",
        // Doc comments are references too.
        "//! the snapshot mirrors `crate :: app::App`\n",
    ];
    for spelling in spellings {
        assert!(any_hit(&needles, spelling), "not caught: {spelling}");
    }
}

#[test]
fn scanner_catches_an_external_crate_path() {
    let needles = crate_needles(&["ratatui"]);
    for spelling in [
        "use ratatui::style::Style;\n",
        "use ratatui :: Style;\n",
        "Style::default().fg(palette.text) // ratatui::style relies on it\n",
    ] {
        assert!(any_hit(&needles, spelling), "not caught: {spelling}");
    }
    // Naming the crate in prose is not a reference — only its path form is.
    assert!(!any_hit(&needles, "//! never reaches for ratatui\n"));
}

#[test]
fn scanner_reports_the_original_line() {
    // Single line: the line and its text.
    let inline = "fn f() {\n    let r = crate::app::intent::AppIntent::Quit;\n}\n";
    assert_eq!(
        hits(inline, "crate::app"),
        vec![Hit {
            line: 2,
            text: "let r = crate::app::intent::AppIntent::Quit;".into(),
        }]
    );
    // A path split across lines is reported at the line it starts on.
    let split = "line one\nuse crate\n    ::app::App;\nline four\n";
    assert_eq!(
        hits(split, "crate::app"),
        vec![Hit {
            line: 2,
            text: "use crate".into(),
        }]
    );
    // A line is reported once, however many hits it holds.
    let twice = "use crate::app::x; use crate::app::y;\n";
    assert_eq!(hits(twice, "crate::app").len(), 1);
    let doc = "//! State lives in `crate::app::ask_panel::AskPanel`.\n";
    assert_eq!(hits(doc, "crate::app").len(), 1);
}

#[test]
fn scanner_ignores_lookalikes() {
    let benign = [
        "use crate::shared::panels::ask::AskPanel;",
        "use crate::app_ui::Thing;", // same prefix, different path segment
        "use crate::application::Launch;",
        "// the app keeps the live panel", // the word alone is not a reference
        "// a struct field named app",     // nor is an identifier
        "use crate::protocol::AskQuestion;",
    ]
    .join("\n");
    for needle in layer_needles(&["app", "ui", "gateway"]) {
        assert_eq!(hits(&benign, &needle), Vec::new(), "{needle}");
    }
    // The same text under a needle it does contain.
    let found = hits(&benign, "crate::shared");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].line, 1);
    // …and a longer name is not a path either, whichever side the extra
    // characters are on.
    for lookalike in ["use mycrate::app::App;", "use crate::app_ui::Thing;"] {
        for needle in layer_needles(&["app"]) {
            assert_eq!(
                hits(lookalike, &needle),
                Vec::new(),
                "{needle} in {lookalike}"
            );
        }
    }
}
