//! `wing delete` — **永久**删除会话（live 或归档区，不可恢复）。
//!
//! 与 `wing archive` 的分工：归档是「换抽屉」（字节一个不少，可 `--restore`
//! 恢复），删除是**出口**——目录连同 media / files 一起消失，回执里回显
//! `freed_bytes` 让收益当场可见。
//!
//! 网关侧的语义与归档同一套顺序：**先逐出（封写）再动磁盘**，所以迟到的写
//! 不会把删掉的会话写回来（手工 `rm -rf` 会：下一轮 append 的
//! `mkdir(parents=True)` 会把目录复活成只有 history、没有 metadata 的半截
//! 鬼魂）。钉住条件也与归档同一套（忙碌 / 压缩在飞 / 旁路在飞 / 有待处理输入 /
//! 被订阅 → 409），但**不含「非持久后端」**：memory 会话删得掉（freed 0）。
//!
//! 只接受**显式 id**（不做按标签 / 时间的批量）；多 id 时单会话失败（404 /
//! 409）不阻断其余（与 `wing release` / `wing archive` 同款）。
//!
//! ```sh
//! wing delete 20261215-135621-c5bb2f16
//! wing delete "$SID1" "$SID2" --json
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

use anyhow::Result;
use serde::Serialize;

use super::common;

/// 单个会话的删除结果。
#[derive(Serialize, Clone)]
struct DeleteResult {
    session_id: String,
    /// 网关回执里"是否删掉了"；失败行没有回执 → 恒 false。
    deleted: bool,
    /// 从磁盘释放的字节数（只在内存里 / 失败行 = 0）。
    freed_bytes: u64,
    detail: String,
    is_error: bool,
}

/// `wing delete` 的输出。
#[derive(Serialize)]
struct DeleteOutput {
    results: Vec<DeleteResult>,
}

/// Entry point for `wing delete`.
pub async fn run(session_ids: &[String], json: bool) -> ExitCode {
    match run_inner(session_ids, json).await {
        Ok(code) => code,
        Err(e) => common::fail("delete", e),
    }
}

async fn run_inner(session_ids: &[String], json: bool) -> Result<ExitCode> {
    if session_ids.is_empty() {
        anyhow::bail!(
            "no session IDs provided; delete with: wing delete <session-id> \
             (permanent — `wing archive <session-id>` is the reversible move)"
        );
    }

    let http = common::connect().await?;

    let mut results: Vec<DeleteResult> = Vec::with_capacity(session_ids.len());
    for sid in session_ids {
        match http.delete_session(sid).await {
            Ok(resp) => results.push(DeleteResult {
                session_id: sid.clone(),
                deleted: resp.deleted,
                freed_bytes: resp.freed_bytes,
                detail: resp.detail,
                is_error: false,
            }),
            // 单会话失败（404 不存在 / 409 被钉住或磁盘失败）不阻断其余会话；
            // 文案走共享的会话错误（普通 404 有"怎么找"，归档 404 有"怎么恢复"）。
            Err(e) => results.push(DeleteResult {
                session_id: sid.clone(),
                deleted: false,
                freed_bytes: 0,
                detail: common::session_error(sid, &e).to_string(),
                is_error: true,
            }),
        }
    }

    let output = DeleteOutput { results };
    if json {
        common::print_json_compact(&output);
    } else {
        print_text(&output);
    }
    if output.results.iter().any(|r| r.is_error) {
        Ok(ExitCode::FAILURE)
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// 人类可读的字节数：`0 B` / `6.9 MB` / `1.7 GB`（1024 进制，一位小数）。
///
/// 保留为纯函数：回执的"收益看得见"是这个命令的存在理由，格式要能单测。
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// The RESULT column: what actually happened to this session.
fn result_label(result: &DeleteResult) -> &'static str {
    if result.is_error {
        return "error";
    }
    if result.deleted { "deleted" } else { "skipped" }
}

/// The delete result table (pure so the output contract is unit-testable
/// without a gateway).
fn format_results(results: &[DeleteResult]) -> String {
    let id_w = 30;
    let size_w = 10;
    let result_w = 10;
    let mut out = String::new();
    out.push_str(&format!(
        "{:id_w$} {:<size_w$} {:<result_w$} DETAIL\n",
        "SESSION ID", "SIZE", "RESULT"
    ));
    out.push_str(&"-".repeat(id_w + size_w + result_w + 30));
    out.push('\n');
    for r in results {
        out.push_str(&format!(
            "{:id_w$} {:<size_w$} {:<result_w$} {}\n",
            common::truncate_chars(&r.session_id, id_w),
            format_bytes(r.freed_bytes),
            result_label(r),
            r.detail
        ));
    }
    out
}

/// The summary line: how many were deleted and how many bytes came back.
///
/// Only counts the rows that really deleted something — a failed row's zero
/// must not read as "freed nothing".
fn summary_line(results: &[DeleteResult]) -> String {
    let deleted = results.iter().filter(|r| r.deleted && !r.is_error).count();
    let freed: u64 = results
        .iter()
        .filter(|r| !r.is_error)
        .map(|r| r.freed_bytes)
        .sum();
    let failed = results.iter().filter(|r| r.is_error).count();
    let noun = if deleted == 1 { "session" } else { "sessions" };
    let mut line = format!("{deleted} {noun} deleted · {} freed", format_bytes(freed));
    if failed > 0 {
        line.push_str(&format!(" · {failed} failed"));
    }
    line
}

fn print_text(output: &DeleteOutput) {
    print!("{}", format_results(&output.results));
    println!("{}", summary_line(&output.results));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(id: &str, freed: u64) -> DeleteResult {
        DeleteResult {
            session_id: id.into(),
            deleted: true,
            freed_bytes: freed,
            detail: "deleted".into(),
            is_error: false,
        }
    }

    fn failed(id: &str, detail: &str) -> DeleteResult {
        DeleteResult {
            session_id: id.into(),
            deleted: false,
            freed_bytes: 0,
            detail: detail.into(),
            is_error: true,
        }
    }

    #[test]
    fn bytes_are_human_readable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(7_241_728), "6.9 MB");
        assert_eq!(format_bytes(1_861_400_000), "1.7 GB");
    }

    #[test]
    fn result_label_reports_the_action() {
        assert_eq!(result_label(&ok("s1", 10)), "deleted");
        assert_eq!(result_label(&failed("s1", "boom")), "error");

        // 0 字节（只在内存里）也是成功行，不是 error / skipped。
        let nothing_on_disk = DeleteResult {
            detail: "nothing on disk".into(),
            ..ok("s1", 0)
        };
        assert_eq!(result_label(&nothing_on_disk), "deleted");
    }

    #[test]
    fn table_carries_size_and_detail() {
        let rendered = format_results(&[ok("s1", 7_241_728), ok("s2", 0)]);
        assert!(rendered.starts_with("SESSION ID"), "{rendered}");
        assert!(rendered.contains("SIZE"), "{rendered}");
        assert!(rendered.contains("6.9 MB"), "{rendered}");
        assert!(rendered.contains("deleted"), "{rendered}");
    }

    #[test]
    fn summary_counts_only_the_rows_that_deleted() {
        let line = summary_line(&[ok("s1", 7_241_728), ok("s2", 7_241_728)]);
        assert!(line.starts_with("2 sessions deleted"), "{line}");
        assert!(line.contains("13.8 MB freed"), "{line}");
        assert!(!line.contains("failed"), "{line}");

        let line = summary_line(&[ok("s1", 1024), failed("s2", "not found")]);
        assert!(line.starts_with("1 session deleted"), "{line}");
        assert!(line.contains("1 failed"), "{line}");

        let line = summary_line(&[failed("s2", "not found")]);
        assert!(line.starts_with("0 sessions deleted"), "{line}");
        assert!(line.contains("0 B freed"), "{line}");
    }

    /// 一行结果里没有回执（失败行）不得把 freed 算进来，也不得计入 deleted。
    #[test]
    fn failed_rows_are_never_counted_as_freed() {
        let line = summary_line(&[failed("s1", "boom"), ok("s2", 2048)]);
        assert!(line.starts_with("1 session deleted"), "{line}");
        assert!(line.contains("2.0 KB freed"), "{line}");
    }
}
