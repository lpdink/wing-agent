//! Check the actual chat buffer and selection against the assistant's source text.

use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
use wing::config::{LayoutConfig, ThemePalette, rendering::ThinkingMode};
use wing::render::{markdown::ImageOpts, renderable::CellContext};
use wing::ui::chat_view::{ChatView, ChatViewWidget};

const CHAT_WIDTH: u16 = 38;
const WIDE_CHAT_WIDTH: u16 = 58;
const JS_GUTTER: &str = "    1  │ ";
// The 9-cell JavaScript gutter precedes the ASCII text before the emoji.
const EMOJI_COL: u16 = 9 + "const changed = \"critical".len() as u16;
const SOURCE: &str = "```js\nconst changed = \"critical⚠️\" !== current;\n```\n";

fn frame(view: &mut ChatView, width: u16) -> Buffer {
    let band = Rect::new(0, 0, width, 12);
    let mut buffer = Buffer::empty(band);
    let palette = ThemePalette::default();
    let layout = LayoutConfig::default();
    let context = CellContext {
        palette: &palette,
        thinking_mode: ThinkingMode::Visible,
        thinking_expanded: None,
        layout: &layout,
        images: ImageOpts::off(),
    };
    ChatViewWidget::new(view, context).render(band, &mut buffer);
    buffer
}

fn row_text(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

fn js_body_row(buffer: &Buffer) -> u16 {
    (0..buffer.area.height)
        .find(|&y| row_text(buffer, y).starts_with(JS_GUTTER))
        .expect("the numbered JavaScript body should be visible")
}

fn rows(buffer: &Buffer) -> Vec<String> {
    (0..buffer.area.height)
        .map(|y| row_text(buffer, y))
        .collect()
}

fn assert_boundary_frame(view: &mut ChatView, stage: &str) {
    // A 40-column terminal reserves two columns outside the chat band.
    let buffer = frame(view, CHAT_WIDTH);
    let body_row = js_body_row(&buffer);
    assert_eq!(buffer[(EMOJI_COL, body_row)].symbol(), "⚠️");
    assert_eq!(buffer[(EMOJI_COL + 1, body_row)].symbol(), " ");
    assert_eq!(buffer[(EMOJI_COL + 2, body_row)].symbol(), "\"");
    assert_eq!(buffer[(EMOJI_COL + 3, body_row)].symbol(), " ");

    view.capture_visible_rows(&buffer);
    let start = view.content_point_at(EMOJI_COL, body_row).unwrap();
    let end = view.content_point_at(3, body_row + 1).unwrap();
    let selected = view.selected_text((start, end)).unwrap();
    let operator = (0..3)
        .map(|x| buffer[(x, body_row + 1)].symbol())
        .collect::<String>();
    let source_operator = SOURCE
        .split_whitespace()
        .find(|word| *word == "!==")
        .unwrap();
    assert_eq!(
        (operator.as_str(), selected.as_str()),
        (source_operator, "⚠️\"\n!=="),
        "{stage}",
    );
    assert_eq!(view.last_assistant_text(), Some(SOURCE), "{stage}");
}

#[test]
fn chat_cells_and_selection_show_the_full_operator() {
    let mut view = ChatView::new();
    let cut = SOURCE.find('\u{fe0f}').unwrap();
    view.append_to_last_assistant(&SOURCE[..cut]);
    let first = frame(&mut view, CHAT_WIDTH);
    let body_row = js_body_row(&first);
    let first_prefix: String = (0..=EMOJI_COL)
        .map(|x| first[(x, body_row)].symbol())
        .collect();
    assert_eq!(
        first_prefix,
        format!("{JS_GUTTER}const changed = \"critical⚠")
    );
    view.append_to_last_assistant(&SOURCE[cut..]);
    assert_boundary_frame(&mut view, "last delta");

    let wide_live = frame(&mut view, WIDE_CHAT_WIDTH);
    let code = SOURCE.lines().nth(1).unwrap().replace("⚠️", "⚠️ ");
    assert_eq!(
        row_text(&wide_live, js_body_row(&wide_live)).trim_end(),
        format!("{JS_GUTTER}{code}")
    );
    assert_boundary_frame(&mut view, "streaming resize back");

    view.finalize_streams();
    assert_boundary_frame(&mut view, "same-width finalize");
    let wide_done = frame(&mut view, WIDE_CHAT_WIDTH);
    assert_eq!(
        rows(&wide_live),
        rows(&wide_done),
        "resizing keeps the whole chat frame"
    );
    assert_boundary_frame(&mut view, "finalized resize back");
}

#[test]
fn halfwidth_sound_mark_does_not_hide_the_line_end() {
    let text = format!("```js\n// {}ｶﾞ!\n```\n", "x".repeat(24));
    let mut view = ChatView::new();
    view.append_to_last_assistant(&text);
    for finalized in [false, true] {
        if finalized {
            view.finalize_streams();
        }
        let buffer = frame(&mut view, CHAT_WIDTH);
        let row = js_body_row(&buffer);
        assert_eq!(buffer[(CHAT_WIDTH - 2, row)].symbol(), "ｶﾞ");
        assert_eq!(buffer[(0, row + 1)].symbol(), "!", "finalized={finalized}");
        assert_eq!(view.last_assistant_text(), Some(text.as_str()));
    }
}
