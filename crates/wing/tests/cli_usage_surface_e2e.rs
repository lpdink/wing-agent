//! 命令行的**用法面**（usage surface）：哪些旗标长在哪个子命令上，错了会怎样。
//!
//! 两条契约，只能用真进程证明 —— 单测能证明 clap 解析失败，证明不了调用方看到的东西
//! （退出码 + stderr 文案）：
//!
//! 1. `-w/--watch` 只长在真正消费它的子命令（`ps` / `usage`）上。写在别处是**用法错误**
//!    （clap 的 `UnknownArgument`，退出码 2），不是静默 no-op —— 静默忽略会让调用方以为
//!    自己在盯着一个会刷新的面板，而它其实是一张定格表格。
//! 2. `--resume-session-at`（编排器"把会话回退到某个点"的旗标）在 **任何** 调用形态下都
//!    被拒：cli 收下了它（顶层的 `Cli` 字段）就由 `dispatch` 的闸门拒（退出码 1，文案点名
//!    旗标与取值），写在子命令之后由 clap 拒（退出码 2）。wing 不能截断历史，静默接受会
//!    让调用方相信上下文已经回退。
//!
//! 所有用例都在任何网络副作用之前结束：clap 与 `dispatch` 的闸门都排在起网关 / 建会话之前，
//! 所以这里不需要假网关（也绝不能真的碰上一个在跑的网关）。

mod common;

use std::path::Path;

use common::e2e::{run_wing, scratch_home};
use wing::cmd::argv::EXIT_CODE_USAGE;

/// clap 的用法错误码（唯一来源是 `cmd::argv`，与 `main` 的解码失败共用）。
const USAGE_EXIT_CODE: i32 = EXIT_CODE_USAGE as i32;

/// 会被闸门拒绝的退出码（`ExitCode::FAILURE`）。
const FAILURE_EXIT_CODE: i32 = 1;

fn home(tag: &str) -> std::path::PathBuf {
    scratch_home("wing-e2e-usage", tag)
}

fn cleanup(home: &Path) {
    let _ = std::fs::remove_dir_all(home);
}

/// `-w/--watch` 放在不支持它的位置上：退出码 2、stderr 点名那个旗标、stdout 干净。
#[tokio::test]
async fn watch_outside_ps_and_usage_is_a_usage_error() {
    let home = home("misplaced-watch");
    for args in [
        &["tail", "sid", "-w"][..],
        &["head", "sid", "--watch"][..],
        &["info", "sid", "--watch"][..],
        &["-w", "ps"][..],
    ] {
        let (code, stdout, stderr) = run_wing(args, &home).await;
        assert_eq!(
            code, USAGE_EXIT_CODE,
            "`wing {args:?}` 必须是用法错误（exit 2），不是静默忽略\nstderr: {stderr}"
        );
        assert!(
            stderr.contains("unexpected argument"),
            "{args:?}: stderr must name the problem: {stderr}"
        );
        assert!(
            stderr.contains("-w") || stderr.contains("--watch"),
            "{args:?}: stderr must quote the offending flag: {stderr}"
        );
        assert!(stdout.is_empty(), "{args:?}: nothing on stdout: {stdout}");
    }
    cleanup(&home);
}

/// `--help` 就是用法面本身：`--watch` 只出现在 ps / usage 的帮助里。
#[tokio::test]
async fn only_ps_and_usage_offer_the_watch_flag() {
    let home = home("help-surface");
    for subcommand in ["ps", "usage"] {
        let (code, stdout, stderr) = run_wing(&[subcommand, "--help"], &home).await;
        assert_eq!(code, 0, "`wing {subcommand} --help`\nstderr: {stderr}");
        assert!(
            stdout.contains("--watch"),
            "`wing {subcommand} --help` 必须列出 `-w, --watch`: {stdout}"
        );
    }
    for args in [
        &["--help"][..],
        &["tail", "--help"][..],
        &["info", "--help"][..],
        &["head", "--help"][..],
    ] {
        let (code, stdout, stderr) = run_wing(args, &home).await;
        assert_eq!(code, 0, "`wing {args:?}`\nstderr: {stderr}");
        assert!(
            !stdout.contains("--watch"),
            "`wing {args:?}` 不该提供 `--watch`（它只属于 ps / usage）: {stdout}"
        );
    }
    cleanup(&home);
}

/// `--resume-session-at` 的三种形态：闸门拒绝（1）与 clap 拒绝（2），文案都点名它。
#[tokio::test]
async fn resume_session_at_is_rejected_in_every_form() {
    let home = home("resume-at");
    // 形态 → 期望退出码。前两条被 clap 收下、由 dispatch 的闸门拒；第三条写在子命令之后，
    // clap 自己就拒了（顶层旗标不 global）。
    let cases: [(&[&str], i32); 3] = [
        (&["--resume-session-at", "3"], FAILURE_EXIT_CODE),
        (&["-p", "hi", "--resume-session-at=3"], FAILURE_EXIT_CODE),
        (&["ps", "--resume-session-at", "3"], USAGE_EXIT_CODE),
    ];
    for (args, expected) in cases {
        let (code, stdout, stderr) = run_wing(args, &home).await;
        assert_eq!(
            code, expected,
            "`wing {args:?}` 必须被拒（期望 exit {expected}）\nstderr: {stderr}"
        );
        assert!(
            stderr.contains("--resume-session-at"),
            "{args:?}: stderr must name the flag: {stderr}"
        );
        assert!(
            stdout.is_empty(),
            "{args:?}: a rejected command line writes nothing to stdout: {stdout}"
        );
    }
    // 闸门的文案必须解释"为什么"（不是"未知参数"，而是"wing 做不到"）。
    let (_, _, stderr) = run_wing(&["-p", "hi", "--resume-session-at=3"], &home).await;
    assert!(
        stderr.contains("not supported"),
        "闸门必须说清楚这是不支持、而不是拼错: {stderr}"
    );
    cleanup(&home);
}
