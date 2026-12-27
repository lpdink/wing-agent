//! Check the actual chat buffer and selection against the assistant's source text.

use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
use wing::config::{LayoutConfig, ThemePalette, rendering::ThinkingMode};
use wing::render::{markdown::ImageOpts, renderable::CellContext};
use wing::ui::chat_view::{ChatView, ChatViewWidget};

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

fn assert_boundary_frame(view: &mut ChatView, stage: &str) {
    // A 40-column terminal reserves two columns outside the chat band.
    let buffer = frame(view, 38);
    let body_row = (0..buffer.area.height)
        .find(|&y| buffer[(34, y)].symbol() == "⚠️")
        .expect("the emoji occupies columns 35 and 36 of the chat band");
    assert_eq!(buffer[(35, body_row)].symbol(), " ");
    assert_eq!(buffer[(36, body_row)].symbol(), "\"");
    assert_eq!(buffer[(37, body_row)].symbol(), " ");

    view.capture_visible_rows(&buffer);
    let start = view.content_point_at(34, body_row).unwrap();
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
    let first = frame(&mut view, 38);
    assert!(first.content.iter().any(|cell| cell.symbol() == "⚠"));
    view.append_to_last_assistant(&SOURCE[cut..]);
    assert_boundary_frame(&mut view, "last delta");

    view.finalize_streams();
    assert_boundary_frame(&mut view, "same-width finalize");
    let wide = frame(&mut view, 58);
    assert!((0..wide.area.height).any(|y| {
        let row: String = (0..wide.area.width)
            .map(|x| wide[(x, y)].symbol())
            .collect();
        row.contains("\" !== current;")
    }));
    assert_boundary_frame(&mut view, "resize back to 38 columns");
}
