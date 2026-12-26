//! Release benchmark for the production draw path, including ANSI encoding.
//!
//! `cargo test --release -p wing --lib render_performance -- --ignored --nocapture`

use std::cell::RefCell;
use std::io::{self, Write as _};
use std::time::{Duration, Instant};

use crossterm::event::KeyCode;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::config::rendering::ImagesMode;
use crate::protocol::{EventMeta, WingEvent};
use crate::tui::CursorGate;
use crate::ui::cells::thinking::ThinkingBlock;
use crate::ui::cells::tool_call::{ToolCallBlock, ToolStatus};
use crate::ui::chat_view::ChatCell;

use super::images::{app_with_images, kitty};
use super::settings::open_with_cache;
use super::support::{key, test_app, test_terminal, wheel_down, wheel_up};

const ASSISTANT: &str = "### Render sample\n\nMixed 中文 text with ⚠️ and [the docs](https://example.com/docs).\n\n```rust\nlet value = sample.render_frame();\n```\n\nThe final paragraph exercises emphasis, wrapping and line styles. *Expected* output stays visible when you scroll through the transcript.\n\n";

struct Wire<'a>(&'a RefCell<Vec<u8>>);

impl io::Write for Wire<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn transcript(cells: usize, images: bool) -> App {
    let mut app = if images {
        app_with_images(ImagesMode::Auto, kitty(), None)
    } else {
        test_app()
    };
    app.clear_welcome();
    // A fresh fixed viewport already has blank front and back buffers.
    app.needs_full_redraw = false;
    while app.chat.len() < cells {
        let index = app.chat.len();
        let cell = match index % 5 {
            0 => ChatCell::UserMessage(format!("Please inspect section {index} 中文 👋.").into()),
            1 => {
                let mut thinking = ThinkingBlock::new();
                thinking.append("Look at the rendered rows, then verify the cursor position.");
                ChatCell::Thinking(thinking)
            }
            2 => ChatCell::AssistantMessage(format!("**Turn {index}**\n\n{ASSISTANT}")),
            3 => {
                let mut tool = ToolCallBlock::new(
                    "Bash".into(),
                    serde_json::json!({"command": format!("printf 'section {index}'")}),
                    format!("tool-{index}"),
                );
                tool.status = ToolStatus::Success;
                tool.result = Some(format!("section {index}"));
                ChatCell::ToolCall(tool)
            }
            _ => ChatCell::UserMessage(format!("Follow-up for section {index}.").into()),
        };
        app.chat.push(cell);
    }
    app
}

fn percentiles(samples: &mut [Duration]) -> [f64; 3] {
    assert!(
        !samples.is_empty(),
        "benchmark must record at least one frame"
    );
    samples.sort_unstable();
    [50, 95, 99].map(|p| samples[(samples.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e6)
}

#[test]
#[ignore = "release benchmark, run explicitly"]
fn render_performance() {
    let cells =
        std::env::var("WING_RENDER_CELLS").map_or(2000, |value| value.parse().expect("cell count"));
    let area = if std::env::var_os("WING_RENDER_NARROW").is_some() {
        Rect::new(0, 0, 80, 24)
    } else {
        Rect::new(0, 0, 120, 40)
    };
    let stream_piece = format!("{ASSISTANT}{}\n\n", "repeated words ".repeat(9));
    let stream_frames = (512 * 1024 / stream_piece.len()).next_multiple_of(2);
    let meta = EventMeta {
        created_at: "2026-01-01T00:00:00Z".into(),
        session_id: Some("test-session".into()),
        request_id: "render-benchmark".into(),
        cursor: None,
        baseline_cursor: None,
        bootstrap_id: None,
        fallback_reason: None,
    };
    let selection = std::env::var("WING_RENDER_SCENARIO").ok();
    let images = std::env::var_os("WING_RENDER_IMAGES").is_some();
    for (scenario, frames, warmup) in [
        ("scroll", 720, 120),
        ("stream", stream_frames, stream_frames / 2),
    ] {
        if selection
            .as_ref()
            .is_some_and(|selected| selected != scenario)
        {
            continue;
        }
        let mut app = transcript(cells, images);
        let actual_cells = app.chat.len();
        assert!(actual_cells >= cells);
        let wire = RefCell::new(Vec::with_capacity(64 * 1024));
        let backend = CursorGate::new(CrosstermBackend::new(Wire(&wire)));
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )
        .unwrap();
        let now = Instant::now();
        let cold = Instant::now();
        app.draw_at(&mut terminal, now).unwrap();
        let cold = cold.elapsed();
        if scenario == "scroll" {
            app.chat.scroll_up(app.chat.content_height() / 2);
        }
        let mut draw_times = Vec::with_capacity(frames - warmup);
        let mut event_times = Vec::with_capacity(frames - warmup);
        let mut bytes = 0;
        let mut output = Sha256::new();
        for frame in 0..frames {
            wire.borrow_mut().clear();
            let start = Instant::now();
            match scenario {
                "stream" => app.handle_event(WingEvent::Text {
                    content: stream_piece.clone(),
                    meta: meta.clone(),
                }),
                _ => {
                    app.handle_mouse(if frame % 120 < 60 {
                        wheel_up()
                    } else {
                        wheel_down()
                    });
                }
            }
            let draw_start = Instant::now();
            app.draw_at(&mut terminal, now).unwrap();
            let done = Instant::now();
            if frame >= warmup {
                event_times.push(done - start);
                draw_times.push(done - draw_start);
            }
            let ansi = wire.borrow();
            bytes += ansi.len();
            output.update((ansi.len() as u64).to_le_bytes());
            output.update(ansi.as_slice());
        }
        assert!(bytes > 0, "the draw path must produce ANSI output");
        let digest: String = output
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut out = io::stderr().lock();
        writeln!(
            out,
            "{scenario} cells={actual_cells} size={}x{} images={images} frames={} bytes={bytes} \
             sha256={digest} cold={cold:?} draw_us(p50,p95,p99)={:?} event_us(p50,p95,p99)={:?}",
            area.width,
            area.height,
            draw_times.len(),
            percentiles(&mut draw_times),
            percentiles(&mut event_times),
        )
        .unwrap();
    }
}

/// Interactive redraws with application and widget work isolated from ANSI encoding.
#[test]
#[ignore = "release benchmark, run explicitly"]
fn render_performance_interaction() {
    for scenario in ["resize", "draft", "settings"] {
        let mut app = transcript(2000, false);
        if scenario == "draft" {
            app.input
                .set_text(&"a draft with 中文 text and emoji 👋\n".repeat(120));
        }
        if scenario == "settings" {
            open_with_cache(&mut app);
            assert!(app.settings_panel.is_some());
        }
        let mut term = test_terminal(120, 40);
        let now = Instant::now();
        app.draw_at(&mut term, now).unwrap();
        let mut samples = Vec::with_capacity(100);
        for i in 0..110 {
            let start = Instant::now();
            match (scenario, i % 2 == 0) {
                ("resize", narrow) => {
                    let (width, height) = if narrow { (80, 24) } else { (120, 40) };
                    term.backend_mut().resize(width, height);
                    app.needs_full_redraw = true;
                }
                ("draft", insert) => app.handle_key(key(if insert {
                    KeyCode::Char('x')
                } else {
                    KeyCode::Backspace
                })),
                ("settings", down) => {
                    app.handle_key(key(if down { KeyCode::Down } else { KeyCode::Up }))
                }
                _ => unreachable!(),
            }
            app.draw_at(&mut term, now).unwrap();
            if i >= 10 {
                samples.push(start.elapsed());
            }
        }
        assert_eq!(app.geometry.area(), Rect::new(0, 0, 120, 40));
        writeln!(
            io::stderr().lock(),
            "interaction {scenario} event_us(p50,p95,p99)={:?}",
            percentiles(&mut samples),
        )
        .unwrap();
    }
}
