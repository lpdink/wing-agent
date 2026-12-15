//! `wing find` — 按内容找回会话。
//!
//! 一个词，一张表：**一个会话一行**，直接把会话 id 喂给 `wing tail` / `wing resume`。
//! 会话名认不出谁是谁（它是第一条 user 文本的前 100 个字符，44% 的会话彼此同名），
//! 所以这一行同时给：短状态、**最新一条命中记录**的时间与角色、该会话的命中条数、
//! 名字，以及**命中处前后各 40 字符的片段**——认会话靠片段，不靠名字。
//!
//! ```sh
//! wing find socksio                      # 人类表 + 尾部汇总
//! wing find 模型 --limit 50              # 最多 50 行（端点契约 1..=50）
//! wing find socksio --session "$SID"     # 只在这一个会话里找
//! wing find socksio --json               # 端点响应（机器面；经镜像字段重序列化）
//! ```
//!
//! 语义（都在网关侧，见 `GET /api/session/find`）：字面子串、**ASCII 大小写不敏感**
//! （不是正则——那是 `Grep` 的活）、**按行扫 `history.jsonl` 的原始字节**（所以 JSON 的
//! 键名与工具载荷同样算命中，不只是消息正文）、倒序扫 live 区（早停砍的是最旧的尾巴，
//! 撞上限的那一份会话整份丢弃——它只读了旧半场）。**归档区不在范围内**——尾部那行
//! `searched N live sessions (archive not included)` 就是这句实话；`truncated`、命中行被
//! `limit` 截了、超长被跳过的行、读不动的会话，全都在尾部如实报出来，绝不静默少给。

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

use anyhow::Result;
use chrono::Local;
use chrono::NaiveDateTime;
use ratatui::style::Style;
use wing_api_client::ApiClientError;
use wing_api_client::models::{SessionFindHit, SessionFindResponse};

use crate::config::AppConfig;
use crate::config::ThemePalette;
use crate::render::table::ColumnKind;
use crate::render::table::plain::{PlainCell, PlainColumn, PlainTable};
use crate::util::format;

use super::common;
use super::common::TableOutput;
use super::ps;

/// `--limit` 的默认值（与端点默认一致）。
pub const DEFAULT_LIMIT: u32 = 20;
/// `--limit` 的上界（端点契约：1..=50）。
pub const MAX_LIMIT: u32 = 50;
/// 检索词的长度上限（与后端 `wing/session/find.py` 的 `MAX_QUERY_CHARS` 同值）。
pub const MAX_QUERY_CHARS: usize = 256;

/// Entry point for `wing find`.
pub async fn run(query: &str, limit: u32, session: Option<&str>, json: bool) -> ExitCode {
    match run_inner(query, limit, session, json).await {
        Ok(code) => code,
        Err(e) => common::fail("find", e),
    }
}

async fn run_inner(query: &str, limit: u32, session: Option<&str>, json: bool) -> Result<ExitCode> {
    let query = validate_query(query)?;
    validate_limit(limit)?;

    let http = common::connect().await?;
    let response = http
        .find_sessions(query, limit, session)
        .await
        .map_err(|e| find_error(session, &e))?;

    if json {
        common::print_json_compact(&response);
        return Ok(ExitCode::SUCCESS);
    }
    let palette = ThemePalette::from_config(&AppConfig::load().colors);
    let out = TableOutput::detect();
    print!(
        "{}",
        format_response(&response, &palette, &out, Local::now().naive_local())
    );
    Ok(ExitCode::SUCCESS)
}

/// 检索词的闸门（与网关同一口径）：去空白后不得为空、不超过 256 个字符。
///
/// 本地先拦一道，省一次必然 400 的往返——错误文案因此直接来自 CLI。
fn validate_query(raw: &str) -> Result<&str> {
    let query = raw.trim();
    if query.is_empty() {
        anyhow::bail!(
            "the query must not be blank — pass a literal substring to search for \
             (e.g. `wing find socksio`)"
        );
    }
    let length = query.chars().count();
    if length > MAX_QUERY_CHARS {
        anyhow::bail!("the query must be at most {MAX_QUERY_CHARS} characters (got {length})");
    }
    Ok(query)
}

/// `--limit` 的闸门：1..=50（端点的契约范围）。
fn validate_limit(limit: u32) -> Result<()> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        anyhow::bail!("--limit must be between 1 and {MAX_LIMIT} (got {limit})");
    }
    Ok(())
}

/// 网关错误 → 一句能行动的话。
///
/// 404 只在给了 `--session` 时才有"这个会话"的含义（没给时它只说明路由对不上）：
/// 归档命中的 404 给恢复出口，盘上没有这份历史的 404 指向 `wing ps --all`。其余
/// 一律原样带出（状态码 + detail 才是有用的那部分）。
fn find_error(session: Option<&str>, error: &ApiClientError) -> anyhow::Error {
    if let Some(session_id) = session {
        if error.is_session_archived() {
            return anyhow::anyhow!(
                "session {session_id} is archived — find searches the live area only; \
                 restore it with `wing archive --restore {session_id}` \
                 (`wing archive --list` shows the archive)"
            );
        }
        if error.is_not_found() {
            return anyhow::anyhow!(
                "session {session_id} has no live history to search \
                 (`wing ps --all` lists every known session)"
            );
        }
    }
    anyhow::anyhow!("find failed: {error}")
}

// ============================================================
// 人类视图
// ============================================================

/// 渲染整份人类视图（纯函数：给定响应与输出环境 → 文本，便于快照式断言）。
fn format_response(
    response: &SessionFindResponse,
    palette: &ThemePalette,
    out: &TableOutput,
    now: NaiveDateTime,
) -> String {
    let mut text = String::new();
    if response.hits.is_empty() {
        // 被命中上限中止时不能反过来说"没找到"——那一轮是没扫完，不是没有。
        if response.truncated {
            text.push_str(
                "The scan stopped at the match cap before finishing a session — no rows to show.\n\n",
            );
        } else {
            text.push_str(&format!(
                "No live session history matches \"{}\".\n\n",
                common::single_line(&response.query)
            ));
        }
    } else {
        let columns = vec![
            // 会话 id 是逐字复制的句柄（`wing tail` / `wing resume` 收完整 id）：
            // 与 `wing ps` 同一条规矩，永不截断。
            PlainColumn::keep_natural("SESSION ID", ColumnKind::Compact),
            PlainColumn::new("STATUS", ColumnKind::Compact),
            PlainColumn::new("LAST", ColumnKind::Compact),
            PlainColumn::new("ROLE", ColumnKind::Compact),
            PlainColumn::new("HITS", ColumnKind::Compact),
            PlainColumn::capped("NAME", ColumnKind::Narrative, 40),
            PlainColumn::capped("SNIPPET", ColumnKind::Narrative, 80),
        ];
        let rows = response
            .hits
            .iter()
            .map(|hit| hit_cells(hit, palette, now))
            .collect();
        let table = PlainTable { columns, rows };
        text.push_str(&common::render_table(&table, palette, out));
        text.push('\n');
    }
    for line in footer_lines(response) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

fn hit_cells(hit: &SessionFindHit, palette: &ThemePalette, now: NaiveDateTime) -> Vec<PlainCell> {
    vec![
        PlainCell::styled(hit.session_id.clone(), Style::new().fg(palette.tool_result)),
        PlainCell::styled(
            common::single_line(&hit.status),
            ps::status_style(&hit.status, palette),
        ),
        PlainCell::styled(
            ps::format_last_interaction(stamp(&hit.ts), now),
            Style::new().fg(palette.dim),
        ),
        PlainCell::styled(
            common::single_line(&present(Some(&hit.role))),
            Style::new().fg(palette.tool_result),
        ),
        PlainCell::styled(
            format!("×{}", format::count(hit.count)),
            Style::new().fg(palette.text),
        ),
        PlainCell::styled(
            common::single_line(&present(hit.name.as_deref())),
            Style::new().fg(palette.text),
        ),
        PlainCell::styled(
            common::single_line(&hit.snippet),
            Style::new().fg(palette.dim),
        ),
    ]
}

/// 尾部汇总：**固定**先给一句"搜了哪些范围"的实话（归档不在里面），再按实际情况补
/// 两种截断的披露——`truncated`（扫描被命中上限中止）与命中行被 `--limit` 截。
fn footer_lines(response: &SessionFindResponse) -> Vec<String> {
    let scanned = &response.scanned;
    let sessions = scanned.sessions;
    let plural = if sessions == 1 { "" } else { "s" };
    let mut lines = vec![format!(
        "searched {sessions} live session{plural} (archive not included) · \
         {} matches in {} sessions · {} ms",
        format::count(scanned.matches),
        format::count(scanned.matched_sessions),
        scanned.elapsed_ms,
    )];
    if response.truncated {
        lines.push(format!(
            "scan stopped at the match cap after {sessions}/{} sessions — \
             results favour the newest sessions",
            scanned.sessions_total
        ));
    }
    if scanned.skipped_lines > 0 {
        lines.push(format!(
            "{} line(s) skipped: longer than the 8 MiB line cap — matches inside them are not counted",
            format::count(scanned.skipped_lines),
        ));
    }
    if scanned.unreadable > 0 {
        lines.push(format!(
            "{} session(s) dropped: their history could not be read (see the gateway log)",
            format::count(scanned.unreadable),
        ));
    }
    let shown = response.hits.len() as i64;
    if scanned.matched_sessions > shown {
        lines.push(format!(
            "showing {shown} of {} matching sessions (--limit {})",
            format::count(scanned.matched_sessions),
            response.limit,
        ));
    }
    lines
}

/// 空值 / 缺值统一给 `-`（与 `wing ps` 的 NAME 列同一记号）。
fn present(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => text.to_string(),
        None => "-".to_string(),
    }
}

/// 空时间串当作"没有时间"（`format_last_interaction` 的 `None` 分支）。
fn stamp(ts: &str) -> Option<&str> {
    (!ts.trim().is_empty()).then_some(ts)
}

// ============================================================
// Tests
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use wing_api_client::models::SessionFindScanned;

    fn hit(
        id: &str,
        name: Option<&str>,
        status: &str,
        count: i64,
        snippet: &str,
    ) -> SessionFindHit {
        SessionFindHit {
            session_id: id.into(),
            name: name.map(str::to_string),
            status: status.into(),
            ts: "2026-12-15T15:11:28.000001".into(),
            role: "assistant".into(),
            count,
            snippet: snippet.into(),
        }
    }

    fn response(hits: Vec<SessionFindHit>) -> SessionFindResponse {
        SessionFindResponse {
            query: "socksio".into(),
            limit: DEFAULT_LIMIT,
            truncated: false,
            scanned: SessionFindScanned {
                sessions: 260,
                sessions_total: 260,
                matches: 58,
                matched_sessions: hits.len() as i64,
                skipped_lines: 0,
                unreadable: 0,
                bytes: 204_194_605,
                elapsed_ms: 202,
            },
            hits,
        }
    }

    /// `now` 的固定锚点：`2026-12-15T<text>`（naive 本地时间）。
    fn naive(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(&format!("2026-12-15T{text}"), "%Y-%m-%dT%H:%M:%S").unwrap()
    }

    fn table_output() -> TableOutput {
        TableOutput {
            width: super::common::PIPE_WIDTH,
            color: false,
            agent: false,
        }
    }

    fn render(response: &SessionFindResponse) -> String {
        format_response(
            response,
            &ThemePalette::default(),
            &table_output(),
            naive("16:00:00"),
        )
    }

    #[test]
    fn the_row_carries_the_id_status_age_role_hits_name_and_snippet() {
        let text = render(&response(vec![hit(
            "20261214-231439-63c9078a",
            Some("the session name"),
            "inactive",
            3,
            "…前后各 40 字符的片段…",
        )]));

        for column in [
            "SESSION ID",
            "STATUS",
            "LAST",
            "ROLE",
            "HITS",
            "NAME",
            "SNIPPET",
        ] {
            assert!(text.contains(column), "缺列 {column}：\n{text}");
        }
        // 完整 id（逐字可复制，绝不截断）。
        assert!(text.contains("20261214-231439-63c9078a"), "{text}");
        assert!(text.contains("inactive"), "{text}");
        assert!(text.contains("×3"), "{text}");
        assert!(text.contains("the session name"), "{text}");
        assert!(text.contains("…前后各 40 字符的片段…"), "{text}");
        // ts 走与 `wing ps` 同一套年龄记法（15:11:28 距 now 48 分钟 → `48m`）。
        assert!(text.contains("48m"), "{text}");
    }

    /// 无名会话不写空串：与 `wing ps` 的 NAME 列同一记号（`-`）。
    #[test]
    fn a_missing_name_renders_as_a_dash() {
        let text = render(&response(vec![hit("sid", None, "inactive", 1, "x")]));
        assert!(text.contains(" - "), "{text}");
    }

    /// 尾部固定一句范围实话（归档不在里面），命中行被 `--limit` 截时如实报数。
    #[test]
    fn the_footer_states_the_scope_and_discloses_the_limit_cut() {
        let mut many = response(vec![hit("sid-1", None, "inactive", 1, "x")]);
        many.scanned.matched_sessions = 42;
        let text = render(&many);

        assert!(
            text.contains("searched 260 live sessions (archive not included)"),
            "{text}"
        );
        assert!(text.contains("58 matches in 42 sessions"), "{text}");
        assert!(text.contains("202 ms"), "{text}");
        assert!(
            text.contains("showing 1 of 42 matching sessions (--limit 20)"),
            "被 limit 截了必须说：\n{text}"
        );
        assert!(
            !text.contains("match cap"),
            "没被上限中止就不提它：\n{text}"
        );
    }

    /// 超长行被跳过、会话读不动时都要在人类视图里说一句（不静默丢）。
    #[test]
    fn the_footer_discloses_skipped_lines_and_unreadable_sessions() {
        let mut dirty = response(vec![hit("sid-1", None, "inactive", 1, "x")]);
        dirty.scanned.skipped_lines = 3;
        dirty.scanned.unreadable = 2;
        let text = render(&dirty);

        assert!(
            text.contains("3 line(s) skipped: longer than the 8 MiB line cap"),
            "{text}"
        );
        assert!(
            text.contains("2 session(s) dropped: their history could not be read"),
            "{text}"
        );
        // 干净的一轮不补这两句（没有就不说）。
        let clean = render(&response(vec![hit("sid-1", None, "inactive", 1, "x")]));
        assert!(!clean.contains("skipped"), "{clean}");
        assert!(!clean.contains("dropped"), "{clean}");
    }

    /// 一轮扫描被上限中止、又一行都没留下：不能说成"没找到"。
    #[test]
    fn an_empty_result_from_a_truncated_scan_does_not_claim_no_match() {
        let mut empty = response(vec![]);
        empty.truncated = true;
        empty.scanned.sessions = 0;
        empty.scanned.matches = 5000;
        empty.scanned.matched_sessions = 0;
        let text = render(&empty);

        assert!(text.contains("stopped at the match cap"), "{text}");
        assert!(!text.contains("No live session history matches"), "{text}");
        assert!(
            text.contains("scan stopped at the match cap after 0/260"),
            "{text}"
        );
    }

    /// 扫描被命中上限中止：明说是「砍了最旧的尾巴」，不是「只有这些」。
    #[test]
    fn a_truncated_scan_says_it_stopped_at_the_cap() {
        let mut stopped = response(vec![hit("sid-1", None, "inactive", 1, "x")]);
        stopped.truncated = true;
        stopped.scanned.sessions = 12;
        stopped.scanned.matched_sessions = 1;
        let text = render(&stopped);

        assert!(text.contains("searched 12 live sessions"), "{text}");
        assert!(
            text.contains("scan stopped at the match cap after 12/260 sessions"),
            "{text}"
        );
        assert!(text.contains("newest sessions"), "{text}");
    }

    /// 没有命中：说"没找到"，不打一张只有表头的空表；范围那句仍在。
    #[test]
    fn an_empty_result_explains_itself() {
        let text = render(&response(vec![]));
        assert!(
            text.contains("No live session history matches \"socksio\"."),
            "{text}"
        );
        assert!(
            text.contains("searched 260 live sessions (archive not included)"),
            "{text}"
        );
        assert!(!text.contains("SESSION ID"), "空结果不打表：\n{text}");
    }

    /// 检索词闸门：空 / 全空白 / 超 256 字符都不发请求；首尾空白先去掉。
    #[test]
    fn the_query_gate_matches_the_gateway() {
        assert_eq!(validate_query("  socksio \n").unwrap(), "socksio");
        assert!(validate_query("").is_err());
        assert!(validate_query("   ").is_err());
        assert!(validate_query(&"x".repeat(MAX_QUERY_CHARS)).is_ok());
        let err = validate_query(&"x".repeat(MAX_QUERY_CHARS + 1))
            .unwrap_err()
            .to_string();
        assert!(err.contains("at most 256"), "{err}");
    }

    /// `--limit` 闸门：1..=50（端点契约）。
    #[test]
    fn the_limit_gate_matches_the_gateway() {
        assert!(validate_limit(1).is_ok());
        assert!(validate_limit(MAX_LIMIT).is_ok());
        for bad in [0, MAX_LIMIT + 1] {
            let err = validate_limit(bad).unwrap_err().to_string();
            assert!(err.contains("between 1 and 50"), "{err}");
        }
    }

    /// `--json` 是端点响应**原样**（不重排、不裁字段）。
    #[test]
    fn json_passthrough_keeps_the_gateway_response_verbatim() {
        let response = response(vec![hit("sid-1", Some("find me"), "idle", 3, "片段")]);
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
        assert_eq!(value["query"], "socksio");
        assert_eq!(value["limit"], 20);
        assert_eq!(value["truncated"], false);
        assert_eq!(value["scanned"]["sessions_total"], 260);
        assert_eq!(value["scanned"]["elapsed_ms"], 202);
        assert_eq!(value["hits"][0]["session_id"], "sid-1");
        assert_eq!(value["hits"][0]["name"], "find me");
        assert_eq!(value["hits"][0]["count"], 3);
        assert_eq!(value["hits"][0]["snippet"], "片段");
    }

    /// 窄终端不撕行：表体每一行等宽（截断交给渲染引擎，不越预算）。
    #[test]
    fn a_narrow_terminal_still_renders_a_closed_grid() {
        let out = TableOutput {
            width: 100,
            color: false,
            agent: false,
        };
        let text = format_response(
            &response(vec![hit(
                "20261214-231439-63c9078a",
                Some("a fairly long session name that must be capped somewhere"),
                "working",
                12,
                "…a snippet that is long enough to need capping in a narrow terminal…",
            )]),
            &ThemePalette::default(),
            &out,
            naive("16:00:00"),
        );
        let grid: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with(['┏', '┃', '┣', '┠', '┗']))
            .collect();
        assert!(grid.len() >= 5, "{text}");
        let widths: Vec<usize> = grid
            .iter()
            .map(|line| unicode_width::UnicodeWidthStr::width(*line))
            .collect();
        assert!(
            widths.windows(2).all(|pair| pair[0] == pair[1]),
            "{widths:?}"
        );
        assert!(widths[0] <= 100, "不超预算：{widths:?}");
    }
}
