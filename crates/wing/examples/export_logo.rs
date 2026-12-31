//! 导出 Wing TUI 欢迎屏的像素预览，复用 [`wing::ui::welcome::art`] 的幼燕 Ember
//! 和 [`wing::ui::welcome::wordmark::Size::settled_pixels`] 的定格字标。
//!
//! ```text
//! cargo run -p wing --example export_logo            # 写到当前目录的 target/export_logo/
//! cargo run -p wing --example export_logo -- /tmp/x  # 指定输出目录
//! ```
//!
//! `tui-dark.svg` 和 `tui-light.svg` 展示飞行姿态与 `❯ wing_`，`ember.svg` 展示待机姿态。
//! 预览文件与 `assets/` 下的正式横幅分开命名，避免覆盖发布素材。

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use wing::ui::welcome::art;
use wing::ui::welcome::sprite;
use wing::ui::welcome::sprite::Rgb;
use wing::ui::welcome::wordmark;

/// 预览统一用青色绘制翼斑。
const ACCENT: Rgb = (34, 211, 238);

/// 幼燕与字标之间的间隔像素。
const GAP: usize = 5;
/// 组合图四周留白。
const PAD: usize = 4;
/// 每个幼燕像素的显示尺寸。
const SCALE: usize = 6;

/// 一条矩形：`(x, y, w, h, color)`。
type Rect = (usize, usize, usize, usize, String);

fn hex(rgb: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

/// 字母网格 → rect：行内合并同名同色的连续段。`appearance` 决定幼燕的描边与羽色。
fn sprite_rects(
    grid: &[&str],
    x0: usize,
    y0: usize,
    appearance: wing::config::Appearance,
) -> Vec<Rect> {
    let mut out = Vec::new();
    for (y, row) in grid.iter().enumerate() {
        let chars: Vec<char> = row.chars().collect();
        let mut x = 0;
        while x < chars.len() {
            let Some(rgb) = sprite::brand(chars[x], ACCENT, appearance) else {
                x += 1;
                continue;
            };
            let color = hex(rgb);
            let start = x;
            while x < chars.len()
                && sprite::brand(chars[x], ACCENT, appearance)
                    .map(hex)
                    .as_deref()
                    == Some(color.as_str())
            {
                x += 1;
            }
            out.push((x0 + start, y0 + y, x - start, 1, color));
        }
    }
    out
}

/// rect 集合 → SVG 文本（按颜色分组，省得每个 rect 带一次 fill）。
fn svg(rects: &[Rect], width: usize, height: usize, scale: usize, title: &str) -> String {
    let mut colors: Vec<(String, Vec<&Rect>)> = Vec::new();
    for r in rects {
        match colors.iter_mut().find(|(c, _)| *c == r.4) {
            Some((_, list)) => list.push(r),
            None => colors.push((r.4.clone(), vec![r])),
        }
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {width} {height}\" \
         width=\"{}\" height=\"{}\" shape-rendering=\"crispEdges\" role=\"img\" \
         aria-label=\"{title}\">",
        width * scale,
        height * scale
    );
    let _ = writeln!(out, "<title>{title}</title>");
    for (color, list) in colors {
        let _ = writeln!(out, "<g fill=\"{color}\">");
        for (x, y, w, h, _) in list {
            let _ = writeln!(
                out,
                "<rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\"/>"
            );
        }
        let _ = writeln!(out, "</g>");
    }
    out.push_str("</svg>\n");
    out
}

/// 飞行中的幼燕与定格字标垂直居中。viewBox 的单位是半个幼燕像素。
fn banner(appearance: wing::config::Appearance) -> String {
    let swallow = art::FLY_3;
    let swallow_w = art::FLY_3_COLS;
    let swallow_h = swallow.len();
    let wordmark = wordmark::Size::Wide;
    let wordmark_h = wordmark.rows() * 2;
    let height = swallow_h.max(wordmark_h) + PAD * 2;
    let mut rects = sprite_rects(swallow, PAD, (height - swallow_h) / 2, appearance);
    for (x, y, w, h, _) in &mut rects {
        (*x, *y, *w, *h) = (*x * 2, *y * 2, *w * 2, *h * 2);
    }

    let wordmark_x = PAD + swallow_w + GAP;
    let wordmark_y = height - wordmark_h;
    let mut wordmark_rects: Vec<Rect> = Vec::new();
    for (x, y, rgb) in wordmark.settled_pixels(appearance) {
        let (x, y) = (wordmark_x * 2 + x, wordmark_y + y * 2);
        let color = hex(rgb);
        if let Some((left, top, width, _, fill)) = wordmark_rects.last_mut()
            && *left + *width == x
            && *top == y
            && *fill == color
        {
            *width += 1;
        } else {
            wordmark_rects.push((x, y, 1, 2, color));
        }
    }
    rects.extend(wordmark_rects);
    let width = wordmark_x + wordmark.columns() + PAD;
    svg(
        &rects,
        width * 2,
        height * 2,
        SCALE / 2,
        "Wing TUI — Ember in flight",
    )
}

fn main() {
    let dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/export_logo"));
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("export_logo: {e}");
        std::process::exit(1);
    }
    let write = |name: &str, content: String| match fs::write(dir.join(name), content) {
        Ok(()) => println!("wrote {}", dir.join(name).display()),
        Err(e) => {
            eprintln!("export_logo: {e}");
            std::process::exit(1);
        }
    };

    write("tui-dark.svg", banner(wing::config::Appearance::Dark));
    write("tui-light.svg", banner(wing::config::Appearance::Light));

    let perched = art::PERCHED_IDLE;
    let w = perched.iter().map(|r| r.chars().count()).max().unwrap_or(0);
    write(
        "ember.svg",
        svg(
            &sprite_rects(perched, 0, 0, wing::config::Appearance::Dark),
            w,
            perched.len(),
            SCALE,
            "Wing TUI — Ember at rest",
        ),
    );
}
