//! 源码扫描原语：`layer_guard`（分层规则）、`session_guard`（终端时序规则）与
//! `program_status_guard`（OSC 7501 的 kind 门禁）共用。
//!
//! 三份门禁的规则表完全不同，但「怎么读真实 `src/**`」只有一份：白空格处理、测试模块
//! 与测试专用文件的判定、行号映射这些约定如果各写一遍，修 bug 只会修到一半。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::path::PathBuf;

/// 包内源码根（`crates/wing/src`）。
pub const SRC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");

/// 逐文件扫描的产物：`path`（相对 `SRC`、斜杠分隔）+ **该门禁要扫的那份正文**。
///
/// `collect` 给原文（「整份文件」域的规则用它，见 `layer_guard` 头部）；`production_sources`
/// 给生产正文（「生产正文」域）。同一个类型两种产出，所以用它取数的一方要说清自己在哪个域。
#[derive(Debug)]
pub struct Source {
    pub path: String,
    pub text: String,
}

/// 深度优先收集 `dir` 下全部 `*.rs`（排序，报告稳定）。
pub fn collect(dir: &Path, out: &mut Vec<Source>) {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    paths.sort();
    for path in paths {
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

/// `SRC` 相对、斜杠分隔的路径（如 `ui/cells/ask_msg.rs`）。
pub fn relative(path: &Path) -> String {
    path.strip_prefix(SRC)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// 文件的生产正文：**文件尾部**的测试模块（`#[cfg(test)]` + 紧随的 `mod …`）之前的部分。
///
/// 只切「标记后面跟着模块声明」的那一处：`#[cfg(test)]` 也能标在单个 item 上（测试专用
/// 访问器），其后仍然是生产代码，切在那里会把生产代码藏起来。
pub fn production_text(text: &str) -> &str {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut offset = 0;
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with("#[cfg(test)]")
            && lines[index + 1..]
                .iter()
                .find(|next| !is_insignificant(next))
                .is_some_and(|next| opens_inline_module(next))
        {
            return &text[..offset];
        }
        offset += line.len();
    }
    text
}

/// 一行 `mod` 声明可以躲在什么后面：空行、注释、属性。
pub fn is_insignificant(line: &str) -> bool {
    let line = line.trim();
    line.is_empty() || line.starts_with("//") || line.starts_with("#[")
}

/// 这一行是否声明了模块（`mod tests {` / `pub(crate) mod x;`）。
pub fn opens_a_module(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("mod ") || line.starts_with("pub mod ") || line.starts_with("pub(crate) mod ")
}

fn opens_inline_module(line: &str) -> bool {
    opens_a_module(line) && line.contains('{')
}

/// 白空格压缩后的源码：逐字符记「压缩串偏移 → 原始字节偏移 + 原始行号」。
///
/// 源码里有中文注释（多字节），命中偏移是**字节**偏移，所以映射必须按字节走。
/// Rust 的 token 流不在乎路径里的空白（`crate :: app`、跨行的 `crate::{`），
/// 门禁也不该在乎；但报告仍要给出真实行号。
///
/// `crates/wing-math/tests/vendor_guard.rs` 的 `Flattened` 是同一件事的跨 crate 版本
/// （按**字节**建表）。改这里的语义请同时看那边。
pub struct Squashed {
    pub text: String,
    /// 每个保留字符的 `(压缩串偏移, 原始字节偏移, 1 起的行号)`；只经 `origin` 读取。
    at: Vec<(usize, usize, usize)>,
}

pub fn squashed_text(source: &str) -> String {
    Squashed::new(source).text
}

impl Squashed {
    pub fn new(source: &str) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut at = Vec::with_capacity(source.len());
        let mut line = 1;
        for (offset, ch) in source.char_indices() {
            if ch == '\n' {
                line += 1;
                continue;
            }
            if ch.is_whitespace() {
                continue;
            }
            at.push((text.len(), offset, line));
            text.push(ch);
        }
        Self { text, at }
    }

    /// 压缩串偏移 `offset` 处字符的 `(原始字节偏移, 1 起行号)`。
    pub fn origin(&self, offset: usize) -> (usize, usize) {
        match self
            .at
            .binary_search_by_key(&offset, |(squashed, _, _)| *squashed)
        {
            Ok(i) => (self.at[i].1, self.at[i].2),
            // needle 总从保留字符起止；越界只可能是末尾的边界查询。
            Err(i) => self
                .at
                .get(i.saturating_sub(1))
                .map_or((0, 1), |&(_, o, l)| (o, l)),
        }
    }
}

/// 生产源码：整棵 `SRC` 树 → 「必须是生产文件」的锚点 → 测试专用文件过滤 → 生产正文。
///
/// 这是门禁装配的**唯一**实现：「哪些文件算生产代码」的判断只要有一份忘了跟着改，
/// 那份门禁就会在合法代码上变红（或永远绿）——两种都不是能靠 review 看住的东西。
///
/// 两串锚点都是契约的一部分：
///
/// - `production_anchors`：必须存在于树里、且**留在**生产集里（既证明 walk 没提前停，
///   也证明生产正文的切法没把它的生产代码切掉）；
/// - `test_only_anchors`：必须存在于树里、且被**排除**（证明那些文件确实被识别成测试
///   专用，而不是碰巧没扫到）。
///
/// 返回的 `Source.text` 已是生产正文（文件尾部内联 `#[cfg(test)] mod …` 之前的部分）。
pub fn production_sources(production_anchors: &[&str], test_only_anchors: &[&str]) -> Vec<Source> {
    let root = PathBuf::from(SRC);
    assert!(root.is_dir(), "源码根不存在：{}", root.display());
    let mut all = Vec::new();
    collect(&root, &mut all);
    assert!(
        !all.is_empty(),
        "扫描没有命中任何 `.rs` 文件（walk 提前停了？）"
    );
    production_of(&all, production_anchors, test_only_anchors)
}

/// [`production_sources`] 的纯函数内核：从一棵**已读入**的树装配生产源码（锚点契约同它）。
///
/// 拆出来是为了让「不许空转」的四个契约能拿合成树直接测：真树上验「锚点缺席会 panic」
/// 得先删掉真实源码文件。
pub fn production_of(
    all: &[Source],
    production_anchors: &[&str],
    test_only_anchors: &[&str],
) -> Vec<Source> {
    for anchor in production_anchors.iter().chain(test_only_anchors) {
        assert!(
            all.iter().any(|source| source.path == *anchor),
            "{anchor} 不在源码树里（文件被改名 / 移动？请同步本门禁的锚点）"
        );
    }
    let test_only = test_only_files(all);
    let production: Vec<Source> = all
        .iter()
        .filter(|source| !is_test_file(&source.path, &test_only))
        .map(|source| Source {
            path: source.path.clone(),
            text: production_text(&source.text).to_owned(),
        })
        .collect();
    for anchor in production_anchors {
        assert!(
            production.iter().any(|source| source.path == *anchor),
            "{anchor} 必须留在生产树里（测试代码过滤吞掉了生产文件？）"
        );
    }
    for anchor in test_only_anchors {
        assert!(
            !production.iter().any(|source| source.path == *anchor),
            "{anchor} 是测试代码（`#[cfg(test)] mod x;` 拥有），必须排除在生产树之外"
        );
    }
    production
}

// ── 命中扫描（三份源码门禁共用）────────────────────────────────
// 「这段针在哪些行出现」只有一份实现：白空格不敏感、注释也算（引用也是引用）、同一行只报一次、整词口径可选。
// 三份门禁各自再写一遍的话，「整词」这类修正只会修到其中一处——它们**已经**行为不同过。

/// 一条命中：文件内 1 起的行号 + 该行原文（已 trim）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub line: usize,
    pub text: String,
}

/// 预处理单份源码，供同一文件的多条规则复用行号映射。
pub struct Scanner<'a> {
    text: &'a str,
    squashed: Squashed,
    lines: Vec<&'a str>,
}

impl<'a> Scanner<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            squashed: Squashed::new(text),
            lines: text.lines().collect(),
        }
    }

    /// 非空 ASCII `needle` 在原文里的全部命中。
    ///
    /// `whole_word` 开启时两侧都不能是标识符字符（`mycrate::app`、`crate::app_ui`、
    /// `CodeBlockKind::` 都不算命中那个针）；判定读**原文**两侧的字符 —— 白空格压缩只是为了
    /// 让跨行 / 跨空格的写法也能命中，若在压缩串上判左边界，`use std::fs` 压成
    /// `usestd::fs` 后 `use` 的 `e` 会被当成名字的一部分。
    ///
    /// 形状型针（`stdin_proxy::install(`、`State::Blocked(BlockKind::`）不需要整词：
    /// 它们的记号本身就不像长名字的前缀。
    pub fn hits(&self, needle: &str, whole_word: bool) -> Vec<Hit> {
        fn ident(ch: char) -> bool {
            ch.is_alphanumeric() || ch == '_'
        }
        let mut out: Vec<Hit> = Vec::new();
        let mut from = 0;
        while let Some(offset) = self.squashed.text[from..].find(needle) {
            let start = from + offset;
            let end = start + needle.len();
            let (first, line) = self.squashed.origin(start);
            let (last, _) = self.squashed.origin(end - 1);
            // ASCII 针：命中最后一个字符后面一个字节就是边界。
            let head_ok =
                !whole_word || !needle.starts_with(ident) || !self.text[..first].ends_with(ident);
            let tail_ok = !whole_word
                || !needle.ends_with(ident)
                || !self.text[last + 1..].starts_with(ident);
            if head_ok && tail_ok && !out.iter().any(|hit| hit.line == line) {
                out.push(Hit {
                    line,
                    text: self.lines.get(line - 1).unwrap_or(&"").trim().to_owned(),
                });
            }
            from = start + 1;
        }
        out
    }
}

/// 单次匹配，适用于函数体和合成样例。
pub fn hits(text: &str, needle: &str, whole_word: bool) -> Vec<Hit> {
    Scanner::new(text).hits(needle, whole_word)
}

/// 按登记的 needle 保存命中，每条结果保留输入文件与文件内行号顺序。
pub struct BatchHits<'a> {
    by_needle: BTreeMap<&'a str, Vec<(String, Hit)>>,
}

impl<'a> BatchHits<'a> {
    /// 搜索词遵循 [`Scanner::hits`] 的约定，整批查询共用一个 `whole_word` 口径。
    pub fn new(
        sources: &[Source],
        needles: impl IntoIterator<Item = &'a str>,
        whole_word: bool,
    ) -> Self {
        let mut by_needle: BTreeMap<_, Vec<_>> = needles
            .into_iter()
            .map(|needle| (needle, Vec::new()))
            .collect();
        for source in sources {
            let scanner = Scanner::new(&source.text);
            for (needle, found) in &mut by_needle {
                found.extend(
                    scanner
                        .hits(needle, whole_word)
                        .into_iter()
                        .map(|hit| (source.path.clone(), hit)),
                );
            }
        }
        Self { by_needle }
    }

    /// 已登记但零命中时返回空切片，未登记表示门禁配置出错。
    pub fn get(&self, needle: &str) -> &[(String, Hit)] {
        self.by_needle
            .get(needle)
            .unwrap_or_else(|| panic!("unregistered guard needle: `{needle}`"))
    }
}

/// 命中清单 → 失败报告里的逐行清单（`\n  app/mod.rs:12  <原文>`）。
pub fn describe(hits: &[(String, Hit)]) -> String {
    hits.iter()
        .map(|(path, hit)| format!("\n  {path}:{}  {}", hit.line, hit.text))
        .collect()
}

// ── 哪些文件是「测试代码」 ────────────────────────────────────────
// `production_text` 只切**文件尾部**的内联测试模块；本树还有第二种形态：`#[cfg(test)] mod tests;` 声明一个
// **目录**（`app/tests/` 下十几个文件），那些文件自己不带任何标记。两种形态都得认。

/// 一个模块的顶层声明：`(test_only, name)`（`#[cfg(test)]` 标在模块前 = 测试专用）。
///
/// 对 `mod X;` 来说，前面的 `#[cfg(test)]` **就是**这个模块的配置，所以标了就是测试
/// 专用；内联模块（`mod x {`）没有自己的文件，调用方按"解析不到"过滤掉。
pub fn declared_modules(text: &str) -> Vec<(bool, String)> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut modules = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let (marked, line) = if line.starts_with("#[cfg(test)]") {
            match lines[index + 1..]
                .iter()
                .find(|next| !is_insignificant(next))
            {
                Some(next) => (true, *next),
                None => break,
            }
        } else {
            (false, *line)
        };
        if let Some(name) = module_name(line) {
            modules.push((marked, name.to_owned()));
        }
    }
    modules
}

/// 模块行声明的名字（`mod tests;`、`pub mod planner {`）。
fn module_name(line: &str) -> Option<&str> {
    let line = line.trim();
    let line = line
        .strip_prefix("pub(crate) ")
        .or_else(|| line.strip_prefix("pub "))
        .unwrap_or(line)
        .strip_prefix("mod ")?
        .trim_start();
    let end = line
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(line.len());
    let (name, tail) = line.split_at(end);
    (!name.is_empty() && tail.trim_start().starts_with([';', '{'])).then_some(name)
}

/// `mod NAME;` 可能指向的两个路径，按 Rust 自己的解析顺序。
fn module_candidates(declaring: &str, name: &str) -> [String; 2] {
    let dir = declaring.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    [
        format!("{prefix}{name}.rs"),
        format!("{prefix}{name}/mod.rs"),
    ]
}

/// 属于测试代码的文件：`#[cfg(test)] mod` 点名的那些，以及它们继续声明的
/// （`mod tests;` 拥有整个目录，目录里的文件自己不带标记）。
pub fn test_only_files(sources: &[Source]) -> BTreeSet<String> {
    let present: BTreeSet<&str> = sources.iter().map(|source| source.path.as_str()).collect();
    let mut test_only = BTreeSet::new();
    let mut pending: Vec<String> = sources
        .iter()
        .flat_map(|source| {
            declared_modules(&source.text)
                .into_iter()
                .filter(|(test_only, _)| *test_only)
                .flat_map(|(_, name)| module_candidates(&source.path, &name))
        })
        .filter(|path| present.contains(path.as_str()))
        .collect();
    while let Some(path) = pending.pop() {
        if !test_only.insert(path.clone()) {
            continue;
        }
        let Some(source) = sources.iter().find(|source| source.path == path) else {
            continue;
        };
        for (_, name) in declared_modules(&source.text) {
            pending.extend(
                module_candidates(&source.path, &name)
                    .into_iter()
                    .filter(|child| present.contains(child.as_str())),
            );
        }
    }
    test_only
}

/// `path` 是不是测试代码：测试模块本身，或由它拥有的文件。
pub fn is_test_file(path: &str, test_only: &BTreeSet<String>) -> bool {
    let mut current = path.to_owned();
    loop {
        if test_only.contains(&current) {
            return true;
        }
        match owner_module(&current) {
            Some(owner) => current = owner,
            None => return false,
        }
    }
}

/// 拥有 `path` 的 `mod.rs`：`a/b/c.rs` 与 `a/b/c/mod.rs` 都由 `a/b/mod.rs` 拥有
/// （每一层都有 `mod.rs`，所以这条链会终止）。
fn owner_module(path: &str) -> Option<String> {
    let dir = match path.strip_suffix("/mod.rs") {
        // `a/b/mod.rs` is owned by `a/mod.rs`.
        Some(module_dir) => module_dir.rsplit_once('/').map(|(up, _)| up).unwrap_or(""),
        None => path.rsplit_once('/').map(|(dir, _)| dir)?,
    };
    Some(if dir.is_empty() {
        "mod.rs".to_owned()
    } else {
        format!("{dir}/mod.rs")
    })
}

// ── 装配契约（合成树）：门禁不许空转 ────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Vec<Source> {
        vec![
            source("mod.rs", "pub mod a;\n\n#[cfg(test)]\nmod tests;\n"),
            source(
                "a.rs",
                "fn production() {}\n\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n}\n",
            ),
            source("tests/mod.rs", "mod x;\n"),
            source("tests/x.rs", "fn helper() {}\n"),
        ]
    }

    fn source(path: &str, text: &str) -> Source {
        Source {
            path: path.to_owned(),
            text: text.to_owned(),
        }
    }

    fn paths(sources: &[Source]) -> Vec<&str> {
        sources.iter().map(|source| source.path.as_str()).collect()
    }

    /// 测试专用文件（`#[cfg(test)] mod tests;` 拥有的整个目录）被整份排除，生产文件的内联
    /// 测试尾部被切掉，锚点在两个方向上都核过。
    #[test]
    fn the_assembly_keeps_production_files_and_drops_test_code() {
        let production = production_of(
            &tree(),
            &["mod.rs", "a.rs"],
            &["tests/mod.rs", "tests/x.rs"],
        );
        assert_eq!(paths(&production), ["mod.rs", "a.rs"]);
        let a = production
            .iter()
            .find(|source| source.path == "a.rs")
            .expect("a.rs is production");
        assert!(a.text.contains("fn production()"));
        assert!(
            !a.text.contains("fn helper()"),
            "the inline test tail must be cut: {}",
            a.text
        );
    }

    #[test]
    fn an_external_test_module_does_not_hide_following_production() {
        let text = "before();\n#[cfg(test)]\npub(crate) mod test_support;\nafter();\n";
        assert!(production_text(text).contains("after();"));
    }

    #[test]
    #[should_panic(expected = "不在源码树里")]
    fn a_missing_anchor_panics_instead_of_passing_vacuously() {
        let _ = production_of(&tree(), &["nope.rs"], &[]);
    }

    /// 生产锚点被测试代码过滤吞掉 = 规则会扫一个空的正文（「永远绿」），必须响亮地失败。
    #[test]
    #[should_panic(expected = "必须留在生产树里")]
    fn a_production_anchor_that_is_test_code_panics() {
        let _ = production_of(&tree(), &["tests/x.rs"], &[]);
    }

    /// 测试专用锚点没被识别成测试代码 = 那份门禁的「已排除」断言是假的。
    #[test]
    #[should_panic(expected = "必须排除在生产树之外")]
    fn a_test_only_anchor_that_is_not_excluded_panics() {
        let _ = production_of(&tree(), &[], &["a.rs"]);
    }
}
