//! OSC 7501（Program Status Protocol）的 `kind` 门禁：wing 只报 `question`，一个块只由
//! 一处生产代码产生。
//!
//! `State::Blocked(BlockKind)` 的取值是终端的"这个程序在等什么"：`permission`（等批准）、
//! `question`（等一个答案）、`auth`（等登录）。wing 的 ask 全是**类型化问答**，没有批准
//! 流程（拆危险命令的审阅也走 ask 面板），所以 `permission` / `auth` 只剩枚举里的两个
//! 变体，生产代码一处都不许构造 —— 一旦有人给某个流程报上 `permission`，终端徽章与
//! agent 收件箱会显示一个根本不存在的阻塞类型。
//!
//! 这条只活在源码文本里：`Permission` / `Auth` 两个变体留在枚举里（它们补全协议词汇表，
//! 也让 `as_str` 的映射表完整），编译器不会因为"没人构造"报错，而**枚举值仍可用**正是
//! 下一个漂移的入口。
//!
//! 两条断言，零豁免：
//!
//! 1. 生产源码里不出现 `BlockKind::Permission` / `BlockKind::Auth`；
//! 2. `State::Blocked(BlockKind::` 这个**生产者形状**恰好一处，且是 `Question`。
//!
//! 口径三件事：
//!
//! - **整词匹配**：`CodeBlockKind::`（pulldown-cmark 的）只是子串撞车，靠两侧边界排掉；
//!   另一个真同名的枚举 `stdio/stream.rs::BlockKind`（流式块状态机）靠**变体名**避开 ——
//!   它的变体是 `Text` / `Thinking` / `ToolUse`，与 `permission` / `auth` 不重名。
//! - **文本口径**：规则 1 判的是「这段文本不出现」，所以比较 / 模式匹配
//!   （`kind == BlockKind::Permission`）同样报红 —— 本树一个都不需要。
//! - **测试代码不算生产源码**：文件尾部的内联 `mod tests` 由 `production_text` 切掉；
//!   由 `#[cfg(test)] mod tests;` 拥有的整个目录（`app/tests/`）由 `is_test_file` 排除。
//!   `util/program_status.rs` 的单测要构造 `Permission` 来验证格式化，那是合法的。

use std::sync::OnceLock;

mod common;

use common::guard::{
    BatchHits, Hit, Source, describe, hits as scan, production_sources, production_text,
};

/// 唯一允许产生 blocked 记录的文件。
const APP_FILE: &str = "app/mod.rs";

/// 一个**测试专用**的文件：它由 `app/mod.rs` 的 `#[cfg(test)] mod tests;` 拥有，自己不带
/// 标记。排除它是**规则 2** 的需要 —— 该文件里有 `State::Blocked(BlockKind::Question)` 的
/// 构造（合法测试数据）；`Permission` 的那几处构造在 `util/program_status.rs` 的内联
/// `mod tests` 里，由生产正文的切法处理，与这里无关。同时它也是「排除不是扫漏了」的锚。
const TEST_FILE: &str = "app/tests/program_status.rs";

/// 本文件的针是**变体名 / 生产者形状**：`CodeBlockKind::Fenced` 只是子串撞车，必须靠整词边界
/// 排掉（另一个真同名的 `stdio/stream.rs::BlockKind` 靠变体名避开）。
const WHOLE_WORD: bool = true;

/// 生产者形状：只有 `State::Blocked(BlockKind::…` 构造 blocked 记录的 kind。
const PRODUCER: &str = "State::Blocked(BlockKind::";

/// 已停发的 kind：构造它们就是漂移。
const RETIRED_KINDS: &[&str] = &["BlockKind::Permission", "BlockKind::Auth"];

/// `needle` 在 `text` 里的全部命中（整词口径，见 [`common::guard::hits`]）。
fn hits(text: &str, needle: &str) -> Vec<Hit> {
    scan(text, needle, WHOLE_WORD)
}

/// 全生产树（生产文件的生产正文）里的命中，附文件路径。
fn hits_in_sources(needle: &str) -> &'static [(String, Hit)] {
    // 批量命中缓存的是首访时的生产源码快照，测试进程内源码须保持稳定。
    static HITS: OnceLock<BatchHits<'static>> = OnceLock::new();
    HITS.get_or_init(|| {
        let sources = production_sources(&[APP_FILE], &[TEST_FILE]);
        let needles = std::iter::once(PRODUCER).chain(RETIRED_KINDS.iter().copied());
        BatchHits::new(&sources, needles, WHOLE_WORD)
    })
    .get(needle)
}

/// 规则 1：`permission` / `auth` 两种 blocked kind 在生产代码里没有生产者。
#[test]
fn the_retired_block_kinds_have_no_producer() {
    for kind in RETIRED_KINDS {
        let found = hits_in_sources(kind);
        assert!(
            found.is_empty(),
            "`{kind}` 在生产代码里出现了（构造 / 比较 / 模式匹配都算；wing 没有批准 / 登录\
             流程，报出去的类型是假的）：{}\n继续用 `BlockKind::Question`（ask 面板就是唯一的阻塞来源）。",
            describe(found)
        );
    }
}

/// 规则 2：blocked 记录的唯一生产者是 `run_app` 的 `Question`。
#[test]
fn the_blocked_record_has_exactly_one_producer() {
    let producers = hits_in_sources(PRODUCER);
    assert_eq!(
        producers.len(),
        1,
        "`{PRODUCER}` 必须恰好一处（blocked 记录只有一个生产者）：{}",
        describe(producers)
    );
    let (path, hit) = &producers[0];
    assert_eq!(path, APP_FILE, "生产者必须在 {APP_FILE}");
    assert!(
        hit.text.contains("BlockKind::Question"),
        "唯一的 blocked 生产者必须是 `Question`（ask 面板）：{}:{}  {}",
        path,
        hit.line,
        hit.text
    );
}

// ── 扫描器自检（合成输入）：整词口径与"测试代码不算"都在这儿 ─────────────

#[test]
fn the_scanner_is_whole_word_and_skips_test_modules() {
    // 整词：`CodeBlockKind::` 不是一次 `BlockKind::` 使用。
    assert!(hits("let k = CodeBlockKind::Fenced(info);\n", "BlockKind::").is_empty());
    assert_eq!(hits("let k = BlockKind::Text;\n", "BlockKind::").len(), 1);
    // 白空格不敏感：跨行的生产者形状也算。
    let split = "fn f() {\n    set(State::Blocked(\n        BlockKind::Question,\n    ));\n}\n";
    assert_eq!(hits(split, PRODUCER).len(), 1);
    // 测试模块里的构造不算生产代码（`program_status` 自己的单测要构造 Permission）。
    let text = "\
fn f() {}

#[cfg(test)]
mod tests {
    fn t() {
        format(State::Blocked(BlockKind::Permission), None);
    }
}
";
    assert!(hits(production_text(text), "BlockKind::Permission").is_empty());
    assert_eq!(hits(text, "BlockKind::Permission").len(), 1);
}

// 批量扫描器的契约自检在这一套门禁运行一次。
#[test]
fn batch_matches_single_queries_in_source_order() {
    let sources = [
        Source {
            path: "z.rs".into(),
            text: "// 中文\n    BlockKind ::\n        Auth; BlockKind::Auth; BlockKind::Auth;\nCodeBlockKind::Auth;\nBlockKind::AuthExtra;\nBlockKind::Permission;\n".into(),
        },
        Source {
            path: "a.rs".into(),
            text: "BlockKind::Auth;\nBlockKind::Permission;\n".into(),
        },
    ];
    let needles = [
        "BlockKind::Auth",
        "BlockKind::Permission",
        "BlockKind::Question",
    ];
    for whole_word in [false, true] {
        let batch = BatchHits::new(&sources, needles, whole_word);
        for needle in needles {
            let expected: Vec<_> = sources
                .iter()
                .flat_map(|source| {
                    scan(&source.text, needle, whole_word)
                        .into_iter()
                        .map(|hit| (source.path.clone(), hit))
                })
                .collect();
            assert_eq!(
                batch.get(needle),
                expected,
                "{needle}, whole_word={whole_word}"
            );
        }
        let found = batch.get("BlockKind::Auth");
        assert_eq!(found.len(), if whole_word { 3 } else { 5 });
        assert_eq!(found[0].0, "z.rs");
        assert_eq!(found[0].1.line, 2);
        assert_eq!(found[0].1.text, "BlockKind ::");
        assert_eq!(found.last().unwrap().0, "a.rs");
        assert_eq!(batch.get("BlockKind::Permission").len(), 2);
        assert!(batch.get("BlockKind::Question").is_empty());
    }
}

#[test]
#[should_panic(expected = "unregistered guard needle: `BlockKind::Auth`")]
fn batch_rejects_an_unregistered_query() {
    let batch = BatchHits::new(&[], [PRODUCER], WHOLE_WORD);
    batch.get("BlockKind::Auth");
}
