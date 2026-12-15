//! 预算闸测试（闸门在排版前）。
//!
//! 引擎对畸形/超大输入必须有界：源码长度、花括号嵌套深度、行/列分隔符数量、结果高度、
//! 结果面积，任一超限都返回 `None`（上层降级为字面量），绝不 OOM / 栈溢出。
//!
//! S2 之后有两层防线：
//! 1. **输入侧**（扫描阶段，不解析不排版）：源码长度、花括号深度、`\\` / `&` 数量；
//! 2. **输出侧**（排版之后兜底）：结果高度、面积、空白。
//!
//! 注：**面积闸**（宽 × 高 > 262144）在真实源码长度上限下很难触达，由
//! `guard.rs` 的单元测试 `rejects_empty_and_oversized_blocks` 直接钉住。

use std::time::Duration;
use wing_math::{render_block, render_display};

// 这个套件量的是**线程 CPU 时间**（`clock_gettime(CLOCK_THREAD_CPUTIME_ID)`，见 `cpu_ms`）。
// 其它平台没有接上：**宁可编译不过，也不要悄悄回落墙钟**——回落会把并行负载下的假红
// 原样放回来，而且零信号。当前覆盖 linux（CI：ubuntu-latest）与 macOS（本地）；
// 其它 unix 在 `cpu_ms` 里另有一道 `compile_error!`。
#[cfg(not(unix))]
compile_error!(
    "budgets.rs 的计时口径是线程 CPU 时间（CLOCK_THREAD_CPUTIME_ID）：为这个平台补上 cpu_ms \
     的时钟（见 <time.h>），别回落墙钟"
);

/// 源码长度上限。
const MAX_SOURCE_CHARS: usize = 8192;
/// 花括号嵌套上限（`guard::MAX_BRACE_DEPTH`，与解析器递归闸对齐到 47）。
const MAX_BRACE_DEPTH: usize = 47;
/// 解析器递归深度上限（`api::MAX_PARSE_DEPTH`；一层结构 ≈ 2 个深度单位）。
const MAX_PARSE_DEPTH: usize = 96;
/// 行分隔符数量上限（每个 `\\` 至少一行）。
const MAX_ROW_SEPARATORS: usize = 256;

#[test]
fn source_length_budget() {
    let ok = "x".repeat(MAX_SOURCE_CHARS);
    assert!(
        render_block(&ok).is_some(),
        "source at the limit must render"
    );

    let too_long = "x".repeat(MAX_SOURCE_CHARS + 1);
    assert!(render_block(&too_long).is_none());

    // 巨大输入必须快速拒绝（不是先排版再判断）
    let huge = format!(r"\frac{{{}}}{{{}}}", "a".repeat(50_000), "b".repeat(50_000));
    assert!(render_block(&huge).is_none());
}

#[test]
fn brace_depth_budget() {
    // 配平且在上限之内：可渲染
    let ok = format!(
        "{}x{}",
        "{".repeat(MAX_BRACE_DEPTH - 4),
        "}".repeat(MAX_BRACE_DEPTH - 4)
    );
    assert!(
        render_block(&ok).is_some(),
        "depth under the limit must render"
    );

    // 只有左括号：不配平（会丢内容）→ 拒绝
    assert!(render_block(&"{".repeat(MAX_BRACE_DEPTH + 1)).is_none());

    // 配平但超深：撞深度闸（花括号闸与解析器递归闸两道）
    let too_deep = format!(
        "{}x{}",
        "{".repeat(MAX_BRACE_DEPTH + 4),
        "}".repeat(MAX_BRACE_DEPTH + 4)
    );
    assert!(render_block(&too_deep).is_none());

    // 嵌套分式：受解析器递归深度闸约束（标定见 `api.rs::MAX_PARSE_DEPTH`）
    let nested = |levels: usize| {
        let mut src = "x".to_string();
        for _ in 0..levels {
            src = format!(r"\frac{{{}}}{{1}}", src);
        }
        src
    };
    assert!(render_block(&nested(20)).is_some());
    assert!(render_block(&nested(50)).is_none());

    // 花括号闸与解析器闸的边界必须对得上：47 层过、48 层拒（实测深度 96 / 98）
    assert!(render_block(&format!("{}x{}", "{".repeat(47), "}".repeat(47))).is_some());
    assert!(render_block(&format!("{}x{}", "{".repeat(48), "}".repeat(48))).is_none());
    // 只有左括号（不配平）同样是拒绝
    assert!(render_block(&"{".repeat(MAX_PARSE_DEPTH)).is_none());

    // 极限附近不得栈溢出
    for depth in [8, 32, 63, 64, 200] {
        let src = format!("{}x{}", "{".repeat(depth), "}".repeat(depth));
        let _ = render_block(&src);
    }
}

#[test]
fn brace_free_chains_hit_the_depth_gate_before_layout() {
    // `\left(` / `\frac ` / `\sqrt ` / `\hat ` 这类**不带花括号**的
    // 链式嵌套没有花括号信号，必须由解析器的递归深度闸拦下来，而且要在排版之前。
    let chains: &[(&str, String, String)] = &[
        ("\\left(", "\\left(".repeat(250), String::new()),
        ("\\frac ", "\\frac ".repeat(250), String::new()),
        ("\\sqrt ", "\\sqrt ".repeat(300), "x".to_string()),
        ("\\hat ", "\\hat ".repeat(400), String::new()),
        ("\\mathbb ", "\\mathbb ".repeat(400), String::new()),
        ("\\overline ", "\\overline ".repeat(400), String::new()),
        // 接近 8192 字符上限的最坏形态
        ("\\frac ", "\\frac ".repeat(1364), String::new()),
    ];
    for (label, head, tail) in chains {
        let src = format!("{head}{tail}");
        assert!(src.chars().count() <= MAX_SOURCE_CHARS, "{label}");
        let elapsed = best_of(3, || {
            assert!(render_block(&src).is_none(), "{label} should be rejected");
        });
        assert!(
            elapsed < Duration::from_millis(100),
            "{label}: rejecting took {elapsed:?}（应当远在排版之前）"
        );
    }

    // 预算之内的链照常可用
    assert!(render_block(&("\\sqrt ".repeat(30) + "x")).is_some());
    assert!(render_block(&("\\frac ".repeat(30) + "x y")).is_some());
}

#[test]
fn result_height_budget() {
    // 300 行数组：行分隔符数量先于排版触发 TooTall
    let tall = format!(
        r"\begin{{array}}{{c}} {} \end{{array}}",
        vec!["1"; 301].join(r" \\ ")
    );
    assert!(render_block(&tall).is_none());

    // 上限之内可以正常渲染
    let ok = format!(
        r"\begin{{array}}{{c}} {} \end{{array}}",
        vec!["1"; 200].join(r" \\ ")
    );
    let block = render_block(&ok).expect("200 rows must render");
    assert_eq!(block.height(), 200);
}

#[test]
fn row_and_column_separator_budgets_reject_before_laying_out() {
    // 1000 行的 align：必须在排版之前就被拒（预算闸在排版前）
    let many_rows = format!(
        r"\begin{{align}} {} \end{{align}}",
        vec!["a &= b"; MAX_ROW_SEPARATORS + 100].join(r" \\ ")
    );
    let elapsed = best_of(3, || assert!(render_block(&many_rows).is_none()));
    assert!(
        elapsed < Duration::from_millis(50),
        "rejecting {MAX_ROW_SEPARATORS}+ rows took {elapsed:?} (should be pre-layout)"
    );

    // 1000 列的 array：同上
    let many_cols = format!(
        r"\begin{{array}}{{c}} {} \end{{array}}",
        vec!["1"; 1000].join(" & ")
    );
    let elapsed = best_of(3, || assert!(render_block(&many_cols).is_none()));
    assert!(
        elapsed < Duration::from_millis(50),
        "rejecting 1000 columns took {elapsed:?} (should be pre-layout)"
    );

    // 但正常的单行公式即使 `&` 很多也不会被误伤（`&` 在花括号里不计入）
    let many_text_amp = format!(r"\text{{{}}}", "a & b ".repeat(300));
    assert!(render_block(&many_text_amp).is_some());
}

#[test]
fn display_width_budget_is_the_callers() {
    let src = "x + ".repeat(40) + "y";
    let m = render_display(&src, 1000).unwrap();
    assert!(m.width() > 100);
    assert!(render_display(&src, m.width()).is_some());
    assert!(render_display(&src, m.width() - 1).is_none());
}

#[test]
fn budget_boundaries_are_fast() {
    // 越界输入应当在毫秒级被拒绝（先查预算、不做无谓排版）
    let huge = "x".repeat(MAX_SOURCE_CHARS + 1000);
    let elapsed = best_of(3, || {
        for _ in 0..50 {
            assert!(render_block(&huge).is_none());
        }
    });
    assert!(
        elapsed < Duration::from_secs(2),
        "rejecting oversized input took {elapsed:?} for 50 iterations"
    );
}

/// 计时口径：**当前线程的 CPU 时间**（见 [`cpu_ms`]）。
///
/// 为什么不是墙钟 `std::time::Instant`：`make test` 会同时拉起 python / probe / rust
/// 三组，而「一台机器上并行开几个 worktree 是常态」，每个 worktree 里都有 agent 在跑
/// `make test`。墙钟窗口一被抢占就整体抬高，而这里的两个窗口长度不同（小的一侧 ~7 ms
/// 还能挤进一个调度片，大的一侧 ~14 ms 几乎必然被切开）——实测（64 忙线程，load ≈45–100）
/// 墙钟 **30 次里假红 13 次、最大 40×**（7.04 ms → 282.89 ms）；反向也坏：小的一侧被抢占
/// 时比值会掉到 1 以下，真的二次方回归反而会被漏掉。线程 CPU 时间只记本线程真正在跑的
/// 时间：同一档负载下 30 次最大 **2.79×**、0 次触线，阈值 4× 不动。
///
/// 必须是**线程**级而非进程级：`cargo test` 在同一个进程里并行跑多个测试，
/// `CLOCK_PROCESS_CPUTIME_ID` 会把别的测试的 CPU 也算进来。
type Stamp = f64;

/// 取一个计时起点。
fn stamp() -> Stamp {
    cpu_ms()
}

/// `from` → `to` 的跨度。线程 CPU 时间单调（只增不减），`to >= from` 恒成立。
fn span(from: Stamp, to: Stamp) -> Duration {
    // 毫秒 f64 → Duration：走 `from_secs_f64` 只做一次换算，不用先截断成整数。
    Duration::from_secs_f64((to - from) / 1000.0)
}

/// 当前**线程**的 CPU 时间（毫秒），`clock_gettime(CLOCK_THREAD_CPUTIME_ID)`。
///
/// 线程级而非进程级：[`Stamp`] 上写了为什么。
///
/// 余量（阈值 4×，都没触线）：7 样本/次最大 3.23×（提案 78 次采样：安静 10 + 48 忙线程
/// 24 + 20 + 24）/ 2.79×（本 PR 复测 30 次）；把样本提到 15 则最大 2.77×（同档负载，
/// 代价约 +150 ms/次）。若将来还是遇到假红，旋钮就是 `long_flat_formulas_are_not_quadratic`
/// 里的 `best_pair_of(7, …)` → 15。
///
/// **别把阈值往上放**：同尺度的合成二次方实测 3.66×（小的一侧 ~7 ms；`n=1000→2000` 3.60×、
/// `n=2500→5000` 4.18×）——有线性项时 `T(2n)/T(n) = 4 - 2b/(an+b)` 本来就略小于 4，
/// 放到 4.5× 等于把真的二次方回归静默放过去。
fn cpu_ms() -> f64 {
    // 与 C 的 `struct timespec` 布局一致：两个 `c_long`（64 位平台上就是 i64，
    // 32 位也对；本仓只构建 aarch64 / x86_64）。
    #[repr(C)]
    struct Timespec {
        tv_sec: std::ffi::c_long,
        tv_nsec: std::ffi::c_long,
    }
    #[cfg(target_vendor = "apple")]
    const CLOCK_THREAD_CPUTIME_ID: i32 = 16; // macOS / iOS
    #[cfg(target_os = "linux")]
    const CLOCK_THREAD_CPUTIME_ID: i32 = 3; // Linux
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    compile_error!("补上这个 unix 平台的 CLOCK_THREAD_CPUTIME_ID（见 <time.h>）");

    // SAFETY: `clock_gettime` 是 libc 的稳定 ABI，签名与 C 的
    // `int clock_gettime(clockid_t, struct timespec *)` 一致；`tp` 只指向下面本栈帧里
    // 的 `Timespec`（活的、对齐的、可写的），`#[repr(C)]` 保证布局与 C 相同。
    unsafe extern "C" {
        fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
    }

    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: 同上。
    let rc = unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    // 失败（−1）时不写 `Timespec` → 所有读数恒为 0 → 断言变成 `0 < 0 * 4` 而红，但文案是
    // 极具误导性的 `0ns -> 0ns (quadratic?)`。必须在读数之前先炸。
    //
    // 不去读 errno：`rc == -1` 只有两种可能（clock id 不认 → EINVAL、指针无效 → EFAULT），
    // 两者都是上面的常量/栈帧写错了，没有运行期分支可诊断；`assert_eq!` 已经把 rc 打出来。
    assert_eq!(rc, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
    ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
}

/// 采样 `samples` 次并返回**最小**耗时：本套件与别的测试二进制并行跑时，单次读数仍会被
/// CPU 时间算得进去的争用抬高（缓存 / 内存带宽 / 频率）——最小值是"最干净"的那次，
/// 毫秒级上界与耗时比值都该用它。
fn best_of(samples: usize, mut run: impl FnMut()) -> Duration {
    (0..samples)
        .map(|_| {
            let start = stamp();
            run();
            span(start, stamp())
        })
        .min()
        .expect("at least one sample")
}

/// 采样 `samples` 次、每次里**背靠背**跑两个输入，返回两者之和最小的那一对。
///
/// 比分别 [`best_of`] 更稳：两次独立采样可能落在不同的机器状态里（缓存压力 / 内存带宽 /
/// 频率），于是"大输入比小输入慢几倍"只反映谁赶上了什么。成对之后两个值共享同一段状态，
/// 最小那一对是**两侧都最干净**的那次；各取最小也可能是不同状态的两条。
fn best_pair_of(samples: usize, small: &str, large: &str) -> (Duration, Duration) {
    (0..samples)
        .map(|_| {
            let start = stamp();
            let _ = render_block(small);
            let middle = stamp();
            let _ = render_block(large);
            let end = stamp();
            (span(start, middle), span(middle, end))
        })
        .min_by_key(|(fast, slow)| *fast + *slow)
        .expect("at least one sample")
}

#[test]
fn long_flat_formulas_are_not_quadratic() {
    // `layout_seq` 原来是 O(n²)（2000 项 release 282 ms）。
    // 这里给一个宽松的上界（真实值远低于它），防止二次方路径回归。
    let src = "x + ".repeat(1000) + "y"; // 1001 项，4001 字符
    assert!(render_block(&src).unwrap().width() > 4000);
    let doubled_src = "x + ".repeat(2000) + "y"; // 2001 项，8001 字符（贴着 8192 上限）
    let (elapsed, doubled) = best_pair_of(7, &src, &doubled_src);
    assert!(
        elapsed < Duration::from_millis(300),
        "1001-term formula took {elapsed:?} (quadratic regression?)"
    );
    // 项数翻倍，耗时不应翻两倍以上（二次方会 ~4×）
    assert!(
        doubled < elapsed * 4,
        "doubling terms scaled {elapsed:?} -> {doubled:?} (quadratic?)"
    );
}

#[test]
fn max_depth_inputs_survive_a_small_stack() {
    // debug 构建 + 小线程栈下，深嵌套会把
    // 解析器与排版递归到 stack overflow（不可捕获的 abort）。深度闸必须在**解析过程中**
    // 就置位（不用等排版），让"上限附近 + 远超上限"的输入在小栈里也能跑完。
    //
    // 栈尺寸怎么定的（debug、子进程二分实测最小可用栈，见 `api::MAX_PARSE_DEPTH`）：
    //
    // | 输入 | 最小可用线程栈 |
    // |---|---|
    // | `\frac ` / `\sqrt ` 链 ×1364（最坏闸门路径） | 689 KiB |
    // | `\hat ` / `\mathbb ` 链 ×1364 | 625 KiB |
    // | 嵌套分式 ×40（真的渲染） | 353 KiB |
    //
    // 取 1.5 MiB ≈ 2.2x 余量：既是有效的回归哨兵（栈需求翻倍就会红），又不会因为
    // rustc 版本的帧大小微调就抖动。1 MiB 实测也过（1.49x），512 KiB 不行。
    let handle = std::thread::Builder::new()
        .stack_size(1536 * 1024)
        .spawn(|| {
            for depth in [
                MAX_BRACE_DEPTH - 1,
                MAX_BRACE_DEPTH,
                MAX_BRACE_DEPTH + 1,
                MAX_BRACE_DEPTH * 4,
                200,
            ] {
                let braces = format!("{}x{}", "{".repeat(depth), "}".repeat(depth));
                let _ = render_block(&braces);

                let mut frac = "x".to_string();
                for _ in 0..depth {
                    frac = format!(r"\frac{{{}}}{{1}}", frac);
                }
                let _ = render_block(&frac);

                let mut sqrt = "x".to_string();
                for _ in 0..depth {
                    sqrt = format!(r"\sqrt{{{}}}", sqrt);
                }
                let _ = render_block(&sqrt);
            }

            // brace-free 链（r2 的 S1 主角）
            for depth in [32usize, 64, 129, 250, 1000] {
                let _ = render_block(&"\\left(".repeat(depth));
                let _ = render_block(&("\\frac ".repeat(depth) + "x y"));
                let _ = render_block(&("\\sqrt ".repeat(depth) + "x"));
                let _ = render_block(&("\\hat ".repeat(depth) + "x"));
                let _ = render_block(&("\\mathbb ".repeat(depth) + "x"));
                let _ = render_block(&("\\overline ".repeat(depth) + "x"));
                let _ = render_block(&("\\text ".repeat(depth) + "x"));
            }
        })
        .expect("spawn");
    handle.join().expect("small-stack rendering must not abort");
}
