//! Display-cell regressions for the code rows issued by the `/btw` card.

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::text::Line;
use wing::config::ThemePalette;
use wing::render::markdown::{SegmentKind, render_markdown_lines, render_markdown_with_width};
use wing::ui::aside_card::{AsideCard, Phase};

fn paint_line(line: &Line<'_>, width: u16) -> Vec<Cell> {
    let mut buffer = Buffer::empty(Rect::new(0, 0, width + 2, 2));
    buffer[(0, 0)].set_symbol("│");
    buffer[(width + 1, 0)].set_symbol("│");
    buffer[(1, 1)].set_symbol("X");
    let (end, _) = buffer.set_line(1, 0, line, width);
    assert_eq!(buffer[(0, 0)].symbol(), "│");
    assert_eq!(buffer[(width + 1, 0)].symbol(), "│");
    assert_eq!(buffer[(1, 1)].symbol(), "X");
    (1..end).map(|x| buffer[(x, 0)].clone()).collect()
}

#[test]
fn wrapped_fences_preserve_rendered_text_and_cells() {
    let palette = ThemePalette::default();
    let code = format!("  echo '中文 e\u{301} ⚠️ 👩‍💻' {}  end", "  xy ".repeat(28));
    for markdown in [
        format!("```\n{code}\n```"),
        format!("```sh\n{code}\n```"),
        format!("```diff\n-{code}\n+{code}\n```"),
    ] {
        for width in [8, 34, 74, 114] {
            let mut card = AsideCard::new("fixture", "q");
            card.push_delta(&markdown);
            let lines = card.lines(width, &palette);
            assert!(lines[2].to_string().starts_with('┌'));
            assert!(lines.last().unwrap().to_string().starts_with('└'));
            let body = &lines[3..lines.len() - 1];
            let source: Vec<_> = render_markdown_lines(&markdown, Some(width), &palette)
                .into_iter()
                .filter(|line| {
                    line.segments
                        .iter()
                        .any(|s| s.kind == SegmentKind::CodeBlock)
                })
                .map(Line::from)
                .collect();
            assert!(body.len() > source.len(), "{markdown:?}, width={width}");
            assert!(body.iter().all(|line| line.width() <= usize::from(width)));
            assert_eq!(
                body.iter().map(Line::to_string).collect::<String>(),
                source.iter().map(Line::to_string).collect::<String>(),
                "{markdown:?}, width={width}",
            );
            assert_eq!(
                body.iter()
                    .flat_map(|line| paint_line(line, width))
                    .collect::<Vec<_>>(),
                source
                    .iter()
                    .flat_map(|line| paint_line(line, 256))
                    .collect::<Vec<_>>(),
                "{markdown:?}, width={width}",
            );
        }
    }
}

#[test]
fn a_fence_wraps_only_after_the_last_cell_fills() {
    let palette = ThemePalette::default();
    let mut card = AsideCard::new("fixture", "q");
    card.push_delta("```\nabc    d\n```");
    let at_width = card.lines(10, &palette);
    assert_eq!(at_width[3].to_string(), "│ abc    d");
    let over_width = card.lines(9, &palette);
    assert_eq!(over_width[3].to_string(), "│ abc    ");
    assert_eq!(over_width[4].to_string(), "d");
    assert_eq!(paint_line(&over_width[3], 9).len(), 9);
    assert_eq!(paint_line(&over_width[4], 9)[0].symbol(), "d");
}

#[test]
fn short_and_non_code_answers_use_the_existing_card_layout() {
    let palette = ThemePalette::default();
    let mut card = AsideCard::new("fixture", "q");
    let paragraph = "paragraph ".repeat(15);
    for answer in ["```sh\necho short\n```", paragraph.as_str()] {
        card.answer = answer.to_owned();
        assert_eq!(
            card.lines(34, &palette)[2..],
            render_markdown_with_width(answer, Some(34), &palette)
        );
    }
    card.fail("fixture failure");
    assert_eq!(card.lines(34, &palette)[2].to_string(), "fixture failure");
    card.phase = Phase::Done;
    card.answer.clear();
    assert_eq!(card.lines(34, &palette)[1].to_string(), "(no answer)");
}

#[test]
fn a_fitting_highlighted_row_keeps_its_complete_emoji_and_option() {
    use wing::config::{ColorPreset, ColorsConfig};

    let answer = format!(
        r"```sh
echo ｶﾞ {}\👩‍💻 --no-run
```",
        "A".repeat(46)
    );
    for preset in [ColorPreset::Dark, ColorPreset::Light] {
        let palette = ThemePalette::from_config(&ColorsConfig {
            preset,
            ..ColorsConfig::default()
        });
        let mut card = AsideCard::new("fixture", "q");
        card.push_delta(&answer);
        for (width, row_count) in [(74, 1), (73, 1), (72, 2)] {
            let lines = card.lines(width, &palette);
            let body = &lines[3..lines.len() - 1];
            assert_eq!(body.len(), row_count, "width={width}");
            let cells: Vec<_> = body
                .iter()
                .flat_map(|line| paint_line(line, width))
                .collect();
            assert!(
                cells.iter().any(|cell| cell.symbol() == "👩‍💻"),
                "width={width}"
            );
            let option: String = cells[cells.len() - 8..].iter().map(Cell::symbol).collect();
            assert_eq!(option, "--no-run", "width={width}");
        }
    }
}
