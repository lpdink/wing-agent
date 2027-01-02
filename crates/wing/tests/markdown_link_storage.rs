use std::path::PathBuf;
use std::sync::Arc;

use ratatui::style::{Modifier, Style};
use wing::config::ThemePalette;
use wing::render::markdown::stream::{StreamingRender, full_render};
use wing::render::markdown::{
    CellPixels, ImageEntry, ImageOpts, ImageShape, LinkSpan, MarkdownLine, Profile, RenderOpts,
    SegmentKind, line_link_spans, render_markdown_lines_with,
};

fn assert_shared<'a>(targets: impl IntoIterator<Item = &'a Arc<str>>, expected: &str) {
    let mut targets = targets.into_iter();
    let first = targets.next().expect("render should contain linked spans");
    assert_eq!(first.as_ref(), expected);
    assert!(targets.all(|target| Arc::ptr_eq(first, target)));
}

fn linked_rows(links: &[Vec<LinkSpan>]) -> usize {
    links.iter().filter(|row| !row.is_empty()).count()
}

#[test]
fn wrapped_segments_and_cloned_spans_share_one_destination() {
    let url = format!("https://example.invalid/{}", "a".repeat(32 * 1024));
    let markdown = format!("[宽 *em* `code`]({url})");
    let palette = ThemePalette::default();

    for width in [100, 60] {
        let lines = render_markdown_lines_with(
            &markdown,
            Some(width),
            &palette,
            RenderOpts::new(Profile::Content, true),
        );
        let targets: Vec<_> = lines
            .iter()
            .flat_map(|line| &line.segments)
            .map(|segment| {
                segment
                    .link_target
                    .as_ref()
                    .expect("every fragment of the link should carry its destination")
            })
            .collect();
        let links: Vec<_> = lines.iter().map(line_link_spans).collect();
        let cloned_links = links.clone();
        assert!(linked_rows(&links) > 300);
        assert_shared(
            targets.into_iter().chain(
                links
                    .iter()
                    .chain(&cloned_links)
                    .flatten()
                    .map(|span| &span.target),
            ),
            &url,
        );

        let label = &lines[0].segments;
        assert!(label.iter().any(|segment| segment.text.contains('宽')));
        assert!(label.iter().any(|segment| {
            segment.text == "em" && segment.style.add_modifier.contains(Modifier::ITALIC)
        }));
        assert!(
            label.iter().any(|segment| {
                segment.text == "code" && segment.kind == SegmentKind::InlineCode
            })
        );
        assert_eq!(links[0][0].start, 0);
        assert!(links[0][0].end >= 2);
    }
}

#[test]
fn incremental_and_finalized_output_each_share_the_full_destination() {
    let url = format!("https://example.invalid/{}", "a".repeat(4096));
    let (first, second) = url.split_at(url.len() / 2);
    let markdown = format!("[go]({url})\n\nafter");
    let palette = ThemePalette::default();

    for profile in [Profile::Content, Profile::Thinking] {
        for width in [100, 60] {
            let mut stream = StreamingRender::new(profile);
            stream.push(&format!("[go]({first}"));
            assert_eq!(linked_rows(stream.composed(width, &palette).links), 0);
            stream.push(&format!("{second})\n\nafter"));
            let incremental = stream.composed(width, &palette);
            assert!(linked_rows(incremental.links) > 40);
            assert_shared(incremental.links.iter().flatten().map(|s| &s.target), &url);

            stream.finalize(width, &palette);
            let finalized = stream.composed(width, &palette);
            let expected = full_render(&markdown, width, profile, &palette, ImageOpts::off());
            assert_eq!(finalized.lines, expected.lines());
            assert_eq!(finalized.links, expected.links());
            assert!(linked_rows(finalized.links) > 40);
            assert_shared(finalized.links.iter().flatten().map(|s| &s.target), &url);
        }
    }
}

#[test]
fn merging_uses_target_contents_and_keeps_distinct_destinations() {
    let left: Arc<str> = Arc::from("./one");
    let equal: Arc<str> = Arc::from("./one");
    let other: Arc<str> = Arc::from("./two");
    assert!(!Arc::ptr_eq(&left, &equal));

    let mut line = MarkdownLine::default();
    for target in [&left, &equal, &other] {
        line.push_segment_with_link(
            SegmentKind::Link,
            Style::default(),
            "名",
            Some(Arc::clone(target)),
        );
    }
    let spans = line_link_spans(&line);
    assert_eq!(line.segments.len(), 2);
    assert_eq!(line.segments[0].text, "名名");
    assert_eq!(line.segments[1].text, "名");
    assert_eq!((spans[0].start, spans[0].end), (0, 4));
    assert_eq!((spans[1].start, spans[1].end), (4, 6));
    assert!(Arc::ptr_eq(&spans[0].target, &left));
    assert!(Arc::ptr_eq(&spans[1].target, &other));
}

#[test]
fn hidden_path_remains_clickable_but_its_added_line_number_does_not() {
    let lines = render_markdown_lines_with(
        "[文件](./src/main.rs#L42)",
        Some(60),
        &ThemePalette::default(),
        RenderOpts::new(Profile::Content, true),
    );
    let spans = line_link_spans(&lines[0]);
    assert_eq!(lines[0].segments[0].text, "文件");
    assert_eq!(lines[0].segments[1].text, "#L42");
    assert_eq!(spans.len(), 1);
    assert_eq!((spans[0].start, spans[0].end), (0, 4));
    assert_eq!(spans[0].target.as_ref(), "./src/main.rs#L42");
}

#[test]
fn image_fallback_keeps_its_target_while_an_anchor_has_no_link() {
    let palette = ThemePalette::default();
    let render = |images: &ImageOpts| {
        render_markdown_lines_with(
            "![绘图](./plot.png)",
            Some(60),
            &palette,
            RenderOpts::new(Profile::Content, true).with_images(images),
        )
    };
    let off = render(ImageOpts::off());
    assert!(off[0].image.is_none());
    let links = line_link_spans(&off[0]);
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target.as_ref(), "./plot.png");

    let path = PathBuf::from("/workspace");
    let anchored = render(&ImageOpts::anchor(
        Some(path.clone()),
        vec![ImageEntry::new(
            path.join("plot.png"),
            ImageShape::new(800, 600),
        )],
        CellPixels {
            width: 8,
            height: 16,
        },
    ));
    assert_eq!(anchored[0].image.as_deref().unwrap().alt, "绘图");
    assert!(line_link_spans(&anchored[0]).is_empty());
}
