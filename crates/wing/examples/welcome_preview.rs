//! `welcome_preview` — 把欢迎屏按指定宽度 / 字标开场进度打印出来。
//!
//! 调字形、排版、开场动效时用它，不用起网关、不用开 TUI：
//!
//! ```text
//! # 默认画廊：几档宽度 × 几个开场时刻
//! cargo run -p wing --example welcome_preview
//!
//! # 单张：120 列、动画走到 40%
//! cargo run -p wing --example welcome_preview -- --width 120 --phase 0.4
//!
//! # 看窄屏降级：40 / 20 列
//! cargo run -p wing --example welcome_preview -- --width 40
//!
//! # 不带颜色（贴 issue / 对比字形）
//! cargo run -p wing --example welcome_preview -- --plain
//!
//! # 身份行的两种样子：`wing · dev · <commit> · 2 skills · 1 rule`（默认）/ 什么都没加载
//! cargo run -p wing --example welcome_preview -- --facts 2,1
//! cargo run -p wing --example welcome_preview -- --facts 0,0
//!
//! # 开屏版面：给定视口高，看整块落在光学中心（空会话）还是顶对齐（有消息）
//! # （真机里输入卡紧贴牌子下面；这里只画牌子与它上方的空气）
//! cargo run -p wing --example welcome_preview -- --width 120 --height 32
//! cargo run -p wing --example welcome_preview -- --width 120 --height 32 --filled
//! ```
//!
//! 画的就是 TUI 里那一份：与 `App::sync_welcome` 同一个 `Welcome::build`，
//! 连样式都原样带出来，不会出现"预览好看、真机不一样"。
//!
//! `cargo test` 会**编译** example（只是不运行），所以它不会因为没人跑而腐掉。

use std::fmt::Write as _;
use std::io::Write as _;
use std::time::Duration;
use std::time::Instant;

use wing::config::ThemePalette;
use wing::ui::welcome::SessionFacts;
use wing::ui::welcome::Viewport;
use wing::ui::welcome::Welcome;
use wing::ui::welcome::splash_pad;
use wing::ui::welcome::wordmark::INTRO_MS;

#[path = "support/preview_lines.rs"]
mod preview_lines;

use preview_lines::{Preview, render_line};

fn sample_ms(phase: Option<f32>, ms: Option<u64>) -> u64 {
    match phase {
        Some(p) => ((p.clamp(0.0, 1.0) * INTRO_MS as f32) as u64).max(ms.unwrap_or(0)),
        None => ms.unwrap_or(INTRO_MS),
    }
}

/// 画一块：宽度 `width`，字标开场进度 `phase`（`None` = 已定格）。
///
/// `working` = agent 在干活（海鸥切飞行扇翅）；`ms` = 开屏后多久（落在哪个
/// 动作帧上，方便把眨眼 / 抖翅 / 跳单独打出来看）；`facts` = 名牌右列会话事实
/// 行（`None` = 这个会话什么都没加载 / 还没同步到）。
#[allow(clippy::too_many_arguments)] // 预览的参数就是真 `build` 的参数 + 打印开关
fn draw(
    width: u16,
    height: u16,
    empty: bool,
    phase: Option<f32>,
    working: bool,
    ms: Option<u64>,
    plain: bool,
    facts: Option<SessionFacts>,
    out: &mut String,
) {
    let palette = ThemePalette::default();
    let started = Instant::now();
    let mut welcome = Welcome::new(2, started);
    let at = sample_ms(phase, ms);
    let now = started + Duration::from_millis(at);
    let view = Viewport { width, empty };
    let lines = welcome.build(&palette, view, now, working, true, facts);

    let label = if at < INTRO_MS {
        format!(
            "width={width} intro={:.0}%",
            at as f32 * 100.0 / INTRO_MS as f32
        )
    } else {
        format!("width={width} @{at}ms")
    };
    let label = if working {
        format!("{label} working")
    } else {
        label
    };
    let label = if height > 0 {
        let band = if empty { "空会话" } else { "有消息" };
        format!("{label} h={height} {band}")
    } else {
        label
    };
    let dashes = "─".repeat((width as usize).saturating_sub(label.len() + 4));
    let _ = writeln!(out, "── {label} {dashes}");
    // 开屏的空气由 App 的版式给（见 `app::frame_layout`）：这里按同一份数学
    // 补上上方的空行，"牌子停在光学中心"就是真机上看到的位置。
    let pad = if empty {
        splash_pad(height, lines.len() as u16, 1 + 2 + 1)
    } else {
        0
    };
    for _ in 0..pad {
        out.push('\n');
    }
    for line in &lines {
        // 左边距占 1 列，所以可见预算是"内容宽 + 1"：否则贴着内容右边缘的那一行
        // 会被截掉最后一列（分节线正好画到那里 —— 它的长度就是块宽）。
        out.push_str(&render_line(line, width + 1, plain, Preview::Welcome));
        out.push('\n');
    }
    out.push('\n');
}

fn argument(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let index = args.iter().position(|a| a == name)?;
    args.get(index + 1).cloned()
}

/// `--facts 2,1` —— 会话事实（skills,rules）。没给、或给了但解析不出来（这是
/// 调试入口，不为参数报错）→ 默认 `2,1`；`0,0` 是"什么都没加载"：身份行只剩
/// 品牌 + 版本（行数不变）。
fn facts_argument() -> Option<SessionFacts> {
    const DEFAULT: Option<SessionFacts> = Some(SessionFacts {
        skills: 2,
        rules: 1,
    });
    let Some(raw) = argument("--facts") else {
        return DEFAULT;
    };
    let parsed = raw.split_once(',').and_then(|(skills, rules)| {
        Some(SessionFacts {
            skills: skills.trim().parse().ok()?,
            rules: rules.trim().parse().ok()?,
        })
    });
    parsed.or(DEFAULT)
}

fn main() {
    let plain = std::env::args().any(|a| a == "--plain");
    let working = std::env::args().any(|a| a == "--working");
    let width = argument("--width").and_then(|v| v.parse::<u16>().ok());
    let height = argument("--height")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(0);
    // 没给 --height 就是"只画块"：不居中，等同于已经有消息的会话。
    let empty = height > 0 && !std::env::args().any(|a| a == "--filled");
    let phase = argument("--phase").and_then(|v| v.parse::<f32>().ok());
    let ms = argument("--ms").and_then(|v| v.parse::<u64>().ok());
    let facts = facts_argument();

    let mut out = String::new();
    match width {
        Some(width) => draw(
            width, height, empty, phase, working, ms, plain, facts, &mut out,
        ),
        None => {
            for width in [120u16, 96, 80, 70, 60, 40, 24] {
                draw(
                    width, height, empty, None, false, None, plain, facts, &mut out,
                );
            }
            for phase in [0.0f32, 0.25, 0.5, 0.75] {
                draw(
                    96,
                    height,
                    empty,
                    Some(phase),
                    false,
                    None,
                    plain,
                    facts,
                    &mut out,
                );
            }
            // 两个姿态各来一张：待机标准姿势 / 干活飞行。
            draw(96, height, empty, None, false, None, plain, facts, &mut out);
            draw(96, height, empty, None, true, None, plain, facts, &mut out);
            // 会话事实缺席的样子（0/0 或无快照）。
            draw(96, height, empty, None, false, None, plain, None, &mut out);
            // 开屏版面：同一块，空会话（居中）vs 有消息（顶对齐）。
            if height == 0 {
                draw(100, 32, true, None, false, None, plain, facts, &mut out);
                draw(100, 32, false, None, false, None, plain, facts, &mut out);
            }
        }
    }
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

#[cfg(test)]
#[test]
fn phase_and_ms_sample_the_later_time() {
    assert_eq!(sample_ms(None, None), INTRO_MS);
    assert_eq!(sample_ms(None, Some(250)), 250);
    assert_eq!(sample_ms(Some(0.5), Some(250)), INTRO_MS / 2);
    assert_eq!(sample_ms(Some(0.5), Some(5_000)), 5_000);
}
