//! 文档 ↔ 代码的命令表同步：`docs/{zh,en}/magic-commands.md` 的「命令一览」表必须与
//! 代码里那两份手写清单逐项相等（名字 + 别名）。
//!
//! 事实来源有两个，缺一不可：`app::commands::COMMANDS` 是**路由器**（一行命令能不能被
//! 执行），`ui::popup::command::TUI_ONLY_COMMANDS` 是**补全兜底表**（`/` 面板里能不能
//! 看到它）。两者都是人肉维护的；文档这第三份清单同样只能靠人同步，本文件把它变成断言。
//!
//! 文档的比对口径是**双向相等**：少了是漂移，多了也是（删掉的命令还挂在文档里同样会
//! 误导调用方）。
//!
//! **条件中立**：文档缺席（读不到，或是空文件）就跳过 —— 后续消融实验会删掉大部分
//! 面向 agent 的 md，同一套检查代码在三种文本状态下都必须绿。文档**有内容**但找不到
//! 标题 / 表格则红：改名标题不该悄悄关掉检查。

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

/// 被检查的两份文档：`(路径, 命令表所在节的标题)`。
const DOC_TABLES: &[(&str, &str)] = &[
    ("docs/zh/magic-commands.md", "## 命令一览"),
    ("docs/en/magic-commands.md", "## Command reference"),
];

/// 仓库根（`crates/wing` 往上两级）。
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// 一行表格 → `(命令列, 别名列)` 里的反引号片段。
///
/// 表格行是 `| `/clear` | | | 清空聊天视图 |`：切完首尾空片段后固定四列，只取前两列。
fn row_tokens(line: &str) -> Option<(Vec<String>, Vec<String>)> {
    let cells = split_row(line);
    // `| a | b |` → ["", "a", "b", ""].
    let cells = cells.get(1..cells.len().saturating_sub(1))?;
    if cells.len() != 4 {
        return None;
    }
    Some((backticked(&cells[0]), backticked(&cells[1])))
}

/// 按**未转义**的 `|` 切一行表格。
///
/// 单元格里的 `\|` 是字面竖线：参数列写 `on\|off\|low\|…`（不然表格自己就断了），
/// 所以 `str::split('|')` 会把一行切成七八个格子。转义只影响切分，反引号片段照常取。
fn split_row(line: &str) -> Vec<String> {
    let mut cells = vec![String::new()];
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(escaped) = chars.next() {
                    cells
                        .last_mut()
                        .expect("cells is never empty")
                        .push(escaped);
                }
            }
            '|' => cells.push(String::new()),
            _ => cells.last_mut().expect("cells is never empty").push(ch),
        }
    }
    cells
}

/// 一段文本里的全部反引号片段。
fn backticked(cell: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = cell;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else { break };
        out.push(after[..end].to_owned());
        rest = &after[end + 1..];
    }
    out
}

/// 命令表（`heading` 那一节里的表格）→ 名字 + 别名的集合，统一成带 `/` 的形态。
///
/// 只看 `heading` 到下一个二级标题之间的表格：同页上面的「三条路径」表也带反引号
/// （`/compact` `/model` …），混进来比对就永远不等。
fn table_tokens(markdown: &str, heading: &str) -> BTreeSet<String> {
    let mut lines = markdown.lines().skip_while(|line| line.trim() != heading);
    assert!(
        lines.next().is_some(),
        "文档里找不到标题 `{heading}`：命令表被挪走或改了标题（本检查靠它定位表格）"
    );
    let section: Vec<&str> = lines.take_while(|line| !line.starts_with("## ")).collect();

    let mut tokens = BTreeSet::new();
    let mut rows = 0;
    for line in section {
        if !line.starts_with('|') {
            continue;
        }
        let Some((names, aliases)) = row_tokens(line) else {
            continue;
        };
        // 表头（`| 命令 |` / `| Command |`）与分隔行（`|---|---|`）不带反引号。
        if names.is_empty() {
            continue;
        }
        rows += 1;
        assert_eq!(
            names.len(),
            1,
            "命令列必须恰好一个反引号片段（别名写进别名列）：{line}"
        );
        for token in names.into_iter().chain(aliases) {
            tokens.insert(normalize(&token));
        }
    }
    assert!(rows > 1, "`{heading}` 节里没有表格行，检查会空转");
    tokens
}

/// `clear` 与 `/clear` 是同一个命令：统一成带 `/` 的形态。
fn normalize(token: &str) -> String {
    format!("/{}", token.trim_start_matches('/'))
}

/// 读文档并解析命令表；文档不存在（或被截断成空文件）→ `None`。
///
/// 「缺席」的两种形态都要认：消融实验既可能 `rm` 掉整份文档，也可能把它截断成空文件——
/// 后者不该被当成「文档在但表格被删」。
fn load_table(root: &Path, rel: &str, heading: &str) -> Option<BTreeSet<String>> {
    let path = root.join(rel);
    let text = std::fs::read_to_string(&path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(table_tokens(&text, heading))
}

/// 代码侧的口径：路由器 ∪ 补全兜底表，名字与别名都算。
fn code_tokens() -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    for (name, aliases) in wing::app::routed_commands() {
        tokens.insert(normalize(name));
        tokens.extend(aliases.iter().map(|alias| normalize(alias)));
    }
    for (name, aliases) in wing::ui::popup::command::tui_only_table() {
        tokens.insert(normalize(name));
        tokens.extend(aliases.iter().map(|alias| normalize(alias)));
    }
    tokens
}

#[test]
fn the_documented_command_table_matches_the_code() {
    let root = repo_root();
    let code = code_tokens();
    assert!(
        code.contains("/settings") && code.contains("/recover") && code.contains("/sync"),
        "代码侧取数漏了命令：{code:?}"
    );
    for (rel, heading) in DOC_TABLES {
        let Some(doc) = load_table(&root, rel, heading) else {
            // 条件中立：B/C 条件会删掉产品文档。
            continue;
        };
        let missing: Vec<&String> = code.difference(&doc).collect();
        let extra: Vec<&String> = doc.difference(&code).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{rel} 的命令表与代码不同步：\n  文档缺：{missing:?}\n  文档多：{extra:?}\n\
             （代码侧 = COMMANDS ∪ TUI_ONLY_COMMANDS，名字与别名都算）"
        );
    }
}

// ── 解析器自检（合成输入）：条件中立与「改名标题不静默通过」都在这儿 ──────

fn synthetic() -> String {
    [
        "# 参考",
        "",
        "| 路径 | 行为 | 例子 |",
        "|------|------|------|",
        "| **前端 → HTTP** | 拦截 | `/compact`、`/model` |",
        "",
        "## 命令一览",
        "",
        "| 命令 | 别名 | 参数 | 说明 |",
        "|------|------|------|------|",
        "| `/clear` | | | 清空聊天视图 |",
        "| `/session` | `/ss` | `[id]` | 切换 |",
        "| `/think` | `/t` | `on\\|off` | 开关 thinking（参数列里是转义竖线） |",
        "| `/settings` | `/config` `/set` | | 设置面板 |",
        "",
        "## 会话管理",
        "",
        "```",
        "/clear   # 不是表格行",
        "```",
    ]
    .join("\n")
}

#[test]
fn the_parser_reads_the_table_under_its_heading_only() {
    let tokens = table_tokens(&synthetic(), "## 命令一览");
    assert_eq!(
        tokens,
        [
            "/clear",
            "/config",
            "/session",
            "/set",
            "/settings",
            "/ss",
            "/t",
            "/think"
        ]
        .map(String::from)
        .into_iter()
        .collect::<BTreeSet<_>>(),
        "只取命令表：上面的「三条路径」表与下面的代码块都不算；参数列的转义竖线不切断行"
    );
}

#[test]
fn an_absent_document_skips_the_check() {
    let root = std::env::temp_dir().join(format!(
        "wing-doc-command-table-absent-{}",
        std::process::id()
    ));
    assert!(
        load_table(&root, "docs/zh/magic-commands.md", "## 命令一览").is_none(),
        "文档缺席必须是 None（条件中立），不是 panic"
    );
}

/// 空文件与「文档不存在」同义（消融实验可能用截断而不是 `rm` 来表达"删掉这份文档"）。
#[test]
fn an_empty_document_counts_as_absent() {
    let root = std::env::temp_dir().join(format!(
        "wing-doc-command-table-empty-{}",
        std::process::id()
    ));
    let doc = root.join("docs/zh/magic-commands.md");
    std::fs::create_dir_all(doc.parent().expect("has a parent")).expect("create the temp home");
    std::fs::write(&doc, "  \n\t\n").expect("write the empty doc");
    assert!(
        load_table(&root, "docs/zh/magic-commands.md", "## 命令一览").is_none(),
        "空白文档必须被当成缺席，而不是「文档在但表格被删」"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[should_panic(expected = "找不到标题")]
fn a_renamed_heading_fails_instead_of_passing_vacuously() {
    // 文档还在、标题没了：改名不该悄悄关掉检查。
    let _ = table_tokens(&synthetic(), "## Command reference");
}
