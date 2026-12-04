//! `wing-math` 的两条打包契约：**纯计算**（零 I/O）与**内联出处可查**。
//!
//! 这个 crate 的定位是「LaTeX 子集 → 字符网格」的纯函数引擎：给它一段文本、一个宽度，
//! 它返回网格。它**不该**知道文件、终端、进程、套接字与环境变量的存在 —— 一旦某个
//! 内联模块或适配层偷偷读了个文件 / 探测了个 tty，公式渲染就变成能挂住一帧的操作，
//! 而「公式渲染是纯的」这件事没有任何编译器或运行期测试看得见（渲染结果照样正确，
//! 只是偶尔慢一下、或者在 UI 线程上读盘）。
//!
//! 另一半是法务：`src/latex/` 与 `src/grid/` 是**借鉴内联**（source vendoring）的
//! 上游源码，许可与出处必须随包走。文件被删 / 清空 / NOTICE 丢了出处串，cargo 打包与
//! `cargo test` 都不会有任何反应 —— 这正是它需要一条门禁的原因。
//!
//! 手法与 `crates/wing/tests/layer_guard.rs`、`tests/session_guard.rs` 同构：扫描真实
//! 源码树（白空格不敏感），零豁免；扫不到该扫的文件就 panic（门禁不许空转）。

use std::fs;
use std::path::Path;
use std::path::PathBuf;

/// crate 根（`crates/wing-math`）。
const CRATE: &str = env!("CARGO_MANIFEST_DIR");

/// 纯计算门禁的扫描根。
const SRC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");

/// 碰外部世界的标准库模块：文件 / 控制台 / 进程 / 套接字 / 环境变量。前三条是这条门禁
/// 的原始动机（内联模块或适配层偷偷读盘、探测 tty、拉起子进程），后两条是同一类入口。
const IO_MODULES: &[&str] = &["fs", "io", "process", "net", "env"];

/// 时钟读数单独点名：`Duration` 是纯值，`Instant::now()` 是系统调用。
const CLOCK_NEEDLE: &str = "std::time::Instant";

/// 全部 I/O 针：`std::<模块>` 与嵌套导入的首成员 `std::{<模块>`。
///
/// 后一种是 `use std::{fs, path::PathBuf};` 的形状（白空格压缩后是 `std::{fs,`）；
/// 它同样覆盖 `std::{fs}`。首成员之外的位置（`use std::{fmt, io};`）**不在覆盖内** ——
/// 那需要 Rust 解析器，本树的写法用不到（与 `tests/layer_guard.rs` 同一已知边界）。
fn io_needles() -> Vec<String> {
    let mut needles = vec![CLOCK_NEEDLE.to_owned()];
    for module in IO_MODULES {
        needles.push(format!("std::{module}"));
        needles.push(format!("std::{{{module}"));
    }
    needles
}

/// 内联出处必须存在的文件：`(名字, 至少含有的串)`。
///
/// 许可原文的全文比对没有意义（换行 / 年份差异），这里钉的是「文件在、有内容、且是
/// 那份许可」——清空或塞错文件都会红。
const PAPERWORK: &[(&str, &str)] = &[
    ("LICENSE-MIT", "MIT"),
    ("LICENSE-APACHE", "Apache License"),
    ("LICENSE-MIT-rust-latex-parser", "MIT"),
];

/// NOTICE 必须点名的出处串：两个上游 crate 的发布名 + 两份许可文件名。
const NOTICE_ANCHORS: &[&str] = &[
    "term-maths",
    "rust-latex-parser",
    "LICENSE-MIT-rust-latex-parser",
    "LICENSE-APACHE",
];

/// 走查必须覆盖到的文件（否则「零命中」可能只是没扫到）。
const ANCHORS: &[&str] = &[
    "api.rs",
    "guard.rs",
    "normalize.rs",
    "environments.rs",
    "scan.rs",
    "latex/parser.rs",
    "grid/layout.rs",
];

/// 逐文件扫描的产物：`src` 相对路径 + 原文。
struct Source {
    path: String,
    text: String,
}

fn collect(dir: &Path, out: &mut Vec<Source>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
            out.push(Source {
                path: relative(&path),
                text,
            });
        }
    }
}

/// `SRC` 相对、斜杠分隔的路径。
fn relative(path: &Path) -> String {
    path.strip_prefix(SRC)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn sources() -> Vec<Source> {
    let root = PathBuf::from(SRC);
    assert!(root.is_dir(), "源码根不存在：{}", root.display());
    let mut out = Vec::new();
    collect(&root, &mut out);
    assert!(
        !out.is_empty(),
        "扫描没有命中任何 `.rs` 文件（walk 提前停了？）"
    );
    let seen: Vec<&str> = out.iter().map(|s| s.path.as_str()).collect();
    for anchor in ANCHORS {
        assert!(
            seen.contains(anchor),
            "门禁没有扫到 {anchor}（walk 提前停了？）"
        );
    }
    out
}

/// 白空格压缩后的文本 + 每个字节的 `(原始字节偏移, 1 起行号)`（针是 ASCII，命中总在字符
/// 边界上；按字节建表才能用匹配偏移直接索引）。
struct Flattened<'a> {
    text: &'a str,
    flat: String,
    at: Vec<(usize, usize)>,
}

impl<'a> Flattened<'a> {
    fn new(text: &'a str) -> Self {
        let mut flat = String::with_capacity(text.len());
        let mut at: Vec<(usize, usize)> = Vec::with_capacity(text.len());
        let mut line = 1;
        for (offset, ch) in text.char_indices() {
            if ch == '\n' {
                line += 1;
                continue;
            }
            if ch.is_whitespace() {
                continue;
            }
            for _ in 0..ch.len_utf8() {
                at.push((offset, line));
            }
            flat.push(ch);
        }
        Self { text, flat, at }
    }

    /// 压缩串偏移上的 1 起行号。
    fn line(&self, offset: usize) -> usize {
        self.at[offset].1
    }

    /// 该行原文（trim）。
    fn line_text(&self, line: usize) -> String {
        self.text
            .lines()
            .nth(line - 1)
            .unwrap_or("")
            .trim()
            .to_owned()
    }
}

/// `needle` 在 `text` 里作为**整段路径**的全部命中行。
///
/// 整段判定：两侧都不能是标识符字符 —— `mystd::fs` / `std::fsx` 不是同一个名空间。
/// 判定读**原文**两侧的字符（白空格压缩只是为了跨行 / 跨空格的写法也能命中：
/// `use std::fs` 压成 `usestd::fs`，若在压缩串上判左边界，`use` 的 `e` 会被当成
/// 名字的一部分）。注释也算（引用也是引用）：门禁的目标是「这个 crate 的源码里不
/// 出现这些名字」，而不是「编译器看不见它们」。
fn hits(text: &str, needle: &str) -> Vec<(usize, String)> {
    fn ident(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_'
    }
    let flat = Flattened::new(text);
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut from = 0;
    while let Some(offset) = flat.flat[from..].find(needle) {
        let start = from + offset;
        let end = start + needle.len();
        let origin = flat.at[start].0;
        let last = flat.at[end - 1].0;
        let after = last + text[last..].chars().next().map_or(0, char::len_utf8);
        let head_ok = !needle.starts_with(ident) || !text[..origin].ends_with(ident);
        let tail_ok = !needle.ends_with(ident) || !text[after..].starts_with(ident);
        let line = flat.line(start);
        if head_ok && tail_ok && !out.iter().any(|(seen, _)| *seen == line) {
            out.push((line, flat.line_text(line)));
        }
        from = start + 1;
    }
    out
}

/// `std::{…}` 导入组里**任意位置**的成员（`use std::{fmt, io};` 的 `io` 不是首成员，
/// 裸 `std::io` 针抓不到它）。
///
/// 定位在压缩串上做（`std :: {` 也算），成员判定回到**原文**做：压缩会吃掉 `io as _io`
/// 里的空白，把别名导入粘成一个 token；原文里「成员的首个标识符」是干净的。
/// 只认顶层成员的首段（`std::{io::Write}` 报 `io`），嵌套组（`std::{fmt::{self}, io}`）
/// 靠深度计数跳到顶层。注释在 use 组里不是合法位置，不处理。
fn grouped_hits(text: &str) -> Vec<(usize, String)> {
    fn ident(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_'
    }
    const OPEN: &str = "std::{";
    let flat = Flattened::new(text);
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut from = 0;
    while let Some(offset) = flat.flat[from..].find(OPEN) {
        let group = from + offset + OPEN.len();
        from = group;
        // 回到原文：从组的 `{` 开始走（`group` 是 `{` 之后那个字节）。
        let origin = flat.at[group - 1].0;
        let bytes = text.as_bytes();
        let mut cursor = origin + 1; // past '{'
        let mut depth = 1usize;
        let mut expect_member = true;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            match byte {
                b'{' => {
                    depth += 1;
                    expect_member = false;
                    cursor += 1;
                }
                b'}' => {
                    depth -= 1;
                    cursor += 1;
                    if depth == 0 {
                        break;
                    }
                }
                b',' if depth == 1 => {
                    expect_member = true;
                    cursor += 1;
                }
                _ if byte.is_ascii_whitespace() || byte == b',' => cursor += 1,
                _ if expect_member && depth == 1 && (byte as char).is_alphanumeric()
                    || (expect_member && depth == 1 && byte == b'_') =>
                {
                    let end = bytes[cursor..]
                        .iter()
                        .position(|b| !ident(*b as char))
                        .map_or(bytes.len(), |len| cursor + len);
                    let member = &text[cursor..end];
                    if IO_MODULES.contains(&member) {
                        let line = text[..cursor].matches('\n').count() + 1;
                        if !out.iter().any(|(seen, _)| *seen == line) {
                            out.push((line, flat.line_text(line)));
                        }
                    }
                    expect_member = false;
                    cursor = end;
                }
                _ => cursor += 1,
            }
        }
    }
    out
}

/// 一个文件里全部「碰外部世界」的命中：名空间针 + 导入组成员，按行去重。
fn io_violations(text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for needle in io_needles() {
        found.extend(hits(text, &needle));
    }
    found.extend(grouped_hits(text));
    found.sort();
    found.dedup();
    found
}

// ── 规则 1：src/** 是纯计算，不碰外部世界 ───────────────────────

#[test]
fn the_engine_never_touches_the_outside_world() {
    let mut report = String::new();
    for source in sources() {
        for (line, text) in io_violations(&source.text) {
            report.push_str(&format!("\n  src/{}:{line}  {text}", source.path));
        }
    }
    assert!(
        report.is_empty(),
        "wing-math 必须是纯计算（输入字符串 + 宽度 → 网格），这些源码引用了外部世界：{report}\n\
         渲染路径上的一次读盘 / 探测会挂住调用方的一帧；把 I/O 留在 crate 外面。"
    );
}

#[test]
fn the_scanner_sees_a_planted_reference_and_ignores_lookalikes() {
    for planted in [
        "use std::fs;\n",
        "use std :: fs :: metadata;\n",
        "use std::{\n    fs,\n    path::PathBuf,\n};\n",
        "fn f() -> std::io::Result<()> { Ok(()) }\n",
        "let t = std::time::Instant::now();\n",
        "// 注释里也算引用：std::process::exit(1)\n",
        // 导入组里的**非首成员**位置：裸 `std::io` 针抓不到这一种。
        "use std::{fmt, io};\n",
        "use std::{cmp::Ordering, process};\n",
        "use std::{fmt, io::Write};\n",
    ] {
        assert!(!io_violations(planted).is_empty(), "漏掉了：{planted}");
    }
    // 长名字不是同名空间。
    for lookalike in [
        "use mystd::fs::File;\n",
        "use std::fstree::Thing;\n",
        "let Instant = 1;\n",
    ] {
        assert!(io_violations(lookalike).is_empty(), "误报：{lookalike}");
    }
    // 行号与原文：跨行路径报在它起始的那一行。
    let split = "line one\nuse std\n    ::fs;\n";
    assert_eq!(
        hits(split, "std::fs"),
        vec![(2, "use std".to_owned())],
        "跨行写法必须报在起始行"
    );
}

/// 规则 1 的补充：`src/**` 里不许出现 `unsafe` 块。
///
/// 纯计算 crate 不需要它；一旦出现，`std` 之外的 FFI / 系统调用就能绕过上面那条
/// 名空间扫描（例如直接 `libc::read`）。
#[test]
fn the_engine_uses_no_unsafe() {
    let mut report = String::new();
    for source in sources() {
        for (line, text) in hits(&source.text, "unsafe") {
            report.push_str(&format!("\n  src/{}:{line}  {text}", source.path));
        }
    }
    assert!(
        report.is_empty(),
        "wing-math 不允许 unsafe（纯计算，无系统调用）：{report}"
    );
}

// ── 规则 2：内联出处与许可随包走 ─────────────────────────────────

#[test]
fn the_vendoring_paperwork_is_present() {
    let root = PathBuf::from(CRATE);
    for (name, anchor) in PAPERWORK {
        let path = root.join(name);
        let text = fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "{} 不见了（内联源码的许可原文必须随包走）：{e}",
                path.display()
            )
        });
        assert!(
            !text.trim().is_empty(),
            "{} 是空的：许可原文不能只留一个占位文件",
            path.display()
        );
        assert!(
            text.contains(anchor),
            "{} 里没有 `{anchor}` —— 这不像那份许可（塞错文件了？）",
            path.display()
        );
    }

    let notice_path = root.join("NOTICE");
    let notice = fs::read_to_string(&notice_path)
        .unwrap_or_else(|e| panic!("{} 不见了（内联出处登记表）:{e}", notice_path.display()));
    for anchor in NOTICE_ANCHORS {
        assert!(
            notice.contains(anchor),
            "NOTICE 必须点名 `{anchor}`：出处串是内联源码的唯一可查记录"
        );
    }
}

#[test]
fn the_vendored_modules_keep_their_provenance_header() {
    // 每个内联文件顶部都写着「来源」块（见 NOTICE 的「内联范围」表）：文件被整体重写
    // 时这行最先丢，而丢了以后 `grep` 再也找不到它的出处。
    let root = PathBuf::from(CRATE);
    for path in ["src/latex/parser.rs", "src/grid/layout.rs"] {
        let text =
            fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path} 读不到：{e}"));
        let head: String = text.lines().take(20).collect::<Vec<_>>().join("\n");
        assert!(
            head.contains("rust-latex-parser") || head.contains("term-maths"),
            "{path} 顶部没有出处头（NOTICE 的「内联范围」表指向它）"
        );
    }
}
