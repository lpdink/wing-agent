use ratatui::{buffer::Buffer, layout::Rect, style::Modifier, widgets::Widget};
use serde_json::json;
use wing::config::{LayoutConfig, ThemePalette, rendering::ThinkingMode};
use wing::render::{markdown::ImageOpts, renderable::CellContext};
use wing::ui::cells::tool_call::ToolCallBlock;
use wing::ui::chat_view::{ChatCell, ChatView, ChatViewWidget};
use wing::ui::selection::Selection;

fn draw(view: &mut ChatView, width: u16) -> Buffer {
    let palette = ThemePalette::default();
    let layout = LayoutConfig::default();
    let area = Rect::new(0, 0, width, 4);
    let mut buf = Buffer::empty(area);
    let ctx = CellContext {
        palette: &palette,
        thinking_mode: ThinkingMode::Visible,
        thinking_expanded: None,
        layout: &layout,
        images: ImageOpts::off(),
    };
    ChatViewWidget::new(view, ctx).render(area, &mut buf);
    buf
}

fn row_text(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
}

#[test]
fn failed_preview_wraps_resizes_and_copies_from_the_drawn_rows() {
    let head = format!("start: {}", "log ".repeat(10));
    let tail = format!("{}stderr: missing target ZETA", "tail ".repeat(4));
    assert_eq!((head.len(), tail.len()), (47, 47));
    let original = format!("{head}\r\n{}{tail}", "hidden\n".repeat(32));
    let mut first =
        ToolCallBlock::new("Bash".into(), json!({"command": "fixture"}), "first".into());
    first.set_result(original.clone(), false);
    let logical = first.to_lines(&ThemePalette::default(), 1);
    assert_eq!(logical[1].spans[1].content, format!("{head}...{tail}"));
    assert_eq!(first.result.as_deref(), Some(original.as_str()));

    let mut next = ToolCallBlock::new("Edit".into(), json!({"path": "next.txt"}), "next".into());
    next.set_result("separate short failure".into(), false);
    let mut view = ChatView::new();
    view.push(ChatCell::ToolCall(first));
    view.push(ChatCell::ToolCall(next));
    view.jump_top();

    for width in [40, 80, 120, 40] {
        let mut buf = draw(&mut view, width);
        let first_row = (0..buf.area.height)
            .find(|&y| row_text(&buf, y).contains('└'))
            .expect("result prefix is in view");
        let last_row = (first_row..buf.area.height)
            .find(|&y| row_text(&buf, y).contains("ZETA"))
            .expect("end of the diagnostic is in view");
        assert_eq!(first_row == last_row, width == 120);

        let first_col = (0..width)
            .find(|&x| buf[(x, first_row)].symbol() == "└")
            .unwrap()
            + 2;
        let last_col = (0..width)
            .rfind(|&x| buf[(x, last_row)].symbol() != " ")
            .unwrap();
        view.capture_visible_rows(&buf);
        let start = view.content_point_at(first_col, first_row).unwrap();
        let end = view.snap_focus_right(view.content_point_at(last_col, last_row).unwrap());
        let mut selection = Selection::default();
        selection.begin(start);
        selection.drag_to(end);
        view.paint_selection(&mut buf, &selection);
        assert!(
            buf[(first_col, first_row)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            buf[(last_col, last_row)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        let copied = view
            .selected_text((start, end))
            .expect("visible selection copies");
        let visible = (first_row..=last_row)
            .map(|y| row_text(&buf, y).trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let visible = visible.split_once("└ ").unwrap().1;
        assert_eq!(copied, visible, "selection text at width {width}");
        assert!(copied.contains("missing target ZETA"), "{copied:?}");
    }

    view.scroll_down(4, 4);
    let scrolled = draw(&mut view, 40);
    assert!(view.scroll_position() > 0);
    assert!((0..scrolled.area.height).any(|y| row_text(&scrolled, y).contains("Edit(next.txt)")));
    assert!(
        (0..scrolled.area.height)
            .any(|y| row_text(&scrolled, y).contains("separate short failure"))
    );
}
