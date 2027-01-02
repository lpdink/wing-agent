//! Independent terminal-cell expectations for fenced unified diffs.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::widgets::Widget;
use wing::config::rendering::ThinkingMode;
use wing::config::{LayoutConfig, ThemePalette};
use wing::render::markdown::ImageOpts;
use wing::render::renderable::CellContext;
use wing::ui::chat_view::{ChatCell, ChatView, ChatViewWidget};

fn draw(view: &mut ChatView, palette: &ThemePalette, width: u16) -> Buffer {
    let area = Rect::new(0, 0, width, 24);
    let context = CellContext {
        palette,
        thinking_mode: ThinkingMode::Visible,
        thinking_expanded: None,
        layout: &LayoutConfig::default(),
        images: ImageOpts::off(),
    };
    let mut buffer = Buffer::empty(area);
    ChatViewWidget::new(view, context).render(area, &mut buffer);
    buffer
}

fn assert_diff_frame(
    frame: &Buffer,
    palette: &ThemePalette,
    expected_rows: &[(&str, Option<Color>)],
    label: &str,
) {
    let rows: Vec<String> = (0..frame.area.height)
        .map(|y| {
            (0..frame.area.width)
                .map(|x| frame[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert_eq!(
        rows.iter().filter(|row| row.contains("▸ Edit ")).count(),
        1,
        "{label}\n{rows:#?}"
    );
    let mut previous = None;
    for &(expected, tint) in expected_rows {
        let matches: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.trim() == expected)
            .collect();
        assert_eq!(matches.len(), 1, "{label}: {expected:?}\n{rows:#?}");
        let (y, row) = matches[0];
        assert!(
            previous.is_none_or(|prev| prev < y),
            "{label}: {expected:?} out of order"
        );
        previous = Some(y);
        let start = row.chars().take_while(|&ch| ch == ' ').count() as u16;
        let end = start + expected.chars().count() as u16;
        for x in start..end {
            let bg = frame[(x, y as u16)].bg;
            if let Some(tint) = tint {
                assert_eq!(bg, tint, "{label}: {expected:?} at column {x}");
            } else {
                assert!(
                    bg != palette.diff_add_bg && bg != palette.diff_del_bg,
                    "{label}: {expected:?} at column {x}"
                );
            }
        }
    }
}

fn assert_same_content_cells(actual: &Buffer, expected: &Buffer, label: &str) {
    assert_eq!(actual.area, expected.area, "{label}");
    // The two-cell assistant status prefix animates independently of the Markdown.
    for y in 0..actual.area.height {
        let start = if y == 0 { 2 } else { 0 };
        for x in start..actual.area.width {
            assert_eq!(actual[(x, y)], expected[(x, y)], "{label}: ({x}, {y})");
        }
    }
}

#[test]
fn fenced_patch_rows_keep_their_text_and_side_across_chat_frames() {
    let cases: [(&str, &str, &str, &[&str]); 6] = [
        ("headers", "-- a/OLD_PATH", "++ b/NEW_PATH", &[]),
        ("flags", "--OLD_FLAG", "++NEW_FLAG", &[]),
        ("arguments", "--OLD_ARG", "--NEW_ARG", &[]),
        (
            "list",
            "- OLD_ITEM",
            "- NEW_ITEM",
            &["- KEEP_ONE", "- KEEP_TWO"],
        ),
        (
            "context",
            "OLD_VAL",
            "NEW_VAL",
            &["index = KEEP_INDEX", "diff --git a/fake b/FAKE_FILE"],
        ),
        ("normal", "OLD_TEXT", "NEW_TEXT", &[]),
    ];
    let palette = ThemePalette::default();
    for (name, old, new, context) in cases {
        let range = context.len() + 3;
        let mut body = format!(
            "```diff\ndiff --git a/old/{name}.txt b/new/{name}.txt\nindex 0123456..789abcd 100644\n\
             --- a/old/{name}.txt\n+++ b/new/{name}.txt\n@@ -1,{range} +1,{range} @@\n BEGIN_{name}\n"
        );
        for line in context {
            body.push_str(&format!(" {line}\n"));
        }
        body.push_str(&format!("-{old}\n+{new}\n END_{name}\n"));
        let closing = "```\n\nAFTER_PATCH";
        let message = format!("{body}{closing}");

        let summary = format!("│ ▸ Edit new/{name}.txt (+1 -1)");
        let begin = format!("│   BEGIN_{name}");
        let deleted = format!("│ - {old}");
        let added = format!("│ + {new}");
        let end = format!("│   END_{name}");
        let context: Vec<_> = context.iter().map(|text| format!("│   {text}")).collect();
        let mut expected = vec![(summary.as_str(), None), (&begin, None)];
        expected.extend(context.iter().map(|row| (row.as_str(), None)));
        expected.push((deleted.as_str(), Some(palette.diff_del_bg)));
        let through_delete = expected.len();
        expected.extend([
            (added.as_str(), Some(palette.diff_add_bg)),
            (end.as_str(), None),
            ("AFTER_PATCH", None),
        ]);

        for width in [60, 100] {
            let label = format!("{name} at {width} columns");
            let mut live = ChatView::new();
            // Render intermediate cuts inside markers and before line breaks.
            let delete_start = body.find(&format!("\n-{old}")).unwrap() + 1;
            let add_start = body.find(&format!("\n+{new}")).unwrap() + 1;
            let cuts = [
                0,
                delete_start + 1,
                add_start - 1,
                add_start + 1,
                body.len(),
            ];
            for cut in cuts.windows(2) {
                live.append_to_last_assistant(&body[cut[0]..cut[1]]);
                let frame = draw(&mut live, &palette, width);
                if cut[1] == add_start + 1 {
                    assert_diff_frame(&frame, &palette, &expected[1..through_delete], &label);
                }
            }
            let unclosed = draw(&mut live, &palette, width);
            assert_diff_frame(&unclosed, &palette, &expected[..expected.len() - 1], &label);
            live.append_to_last_assistant(closing);
            let complete = draw(&mut live, &palette, width);
            assert_diff_frame(&complete, &palette, &expected, &label);
            assert_eq!(live.last_assistant_text(), Some(message.as_str()));

            live.finalize_streams();
            assert_eq!(live.last_assistant_text(), Some(message.as_str()));
            let finalized = draw(&mut live, &palette, width);
            assert_same_content_cells(&finalized, &complete, &format!("{label}: finalized frame"));

            let mut history = ChatView::new();
            history.push(ChatCell::AssistantMessage(message.clone()));
            assert_eq!(history.last_assistant_text(), Some(message.as_str()));
            assert_same_content_cells(
                &draw(&mut history, &palette, width),
                &complete,
                &format!("{label}: rebuilt frame"),
            );
        }
    }
}
