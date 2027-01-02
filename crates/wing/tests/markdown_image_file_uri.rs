//! Local file URI preview identity through the public chat projection.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fmt::Write as _;
use std::path::PathBuf;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Widget;
use wing::config::rendering::ThinkingMode;
use wing::config::{LayoutConfig, ThemePalette};
use wing::render::markdown::{CellPixels, ImageEntry, ImageOpts, ImageShape};
use wing::render::picture::PictureSource;
use wing::render::renderable::CellContext;
use wing::ui::chat_view::{ChatCell, ChatView, ChatViewWidget};

const WIDTHS: [u16; 2] = [48, 90];
const HEIGHT: u16 = 48;
const WORKSPACE: &str = "/fixture";

fn draw(view: &mut ChatView, images: &ImageOpts, width: u16) -> Buffer {
    let palette = ThemePalette::default();
    let layout = LayoutConfig::default();
    let ctx = CellContext {
        palette: &palette,
        thinking_mode: ThinkingMode::Visible,
        thinking_expanded: None,
        layout: &layout,
        images,
    };
    let area = Rect::new(0, 0, width, HEIGHT);
    let mut buffer = Buffer::empty(area);
    ChatViewWidget::new(view, ctx).render(area, &mut buffer);
    buffer
}

fn opts(names: impl IntoIterator<Item = &'static str>) -> ImageOpts {
    let workspace = PathBuf::from(WORKSPACE);
    let shapes = names
        .into_iter()
        .map(|name| ImageEntry::new(workspace.join(name), ImageShape::new(16, 16)))
        .collect();
    ImageOpts::anchor(Some(workspace), shapes, CellPixels::new(10, 20))
}

fn assert_candidates(view: &mut ChatView, names: &[&str]) {
    let names: Vec<_> = names
        .iter()
        .map(|name| PathBuf::from(WORKSPACE).join(name))
        .collect();
    assert_eq!(view.image_candidates(), names);
}

fn assert_sources(view: &ChatView, names: &[&str]) {
    let sources: Vec<_> = names
        .iter()
        .map(|name| PictureSource::File(PathBuf::from(WORKSPACE).join(name)))
        .collect();
    assert!(
        view.frame_images()
            .iter()
            .map(|image| &image.source)
            .eq(&sources),
        "{:#?}",
        view.frame_images()
    );
}

fn link_targets(view: &ChatView) -> Vec<&str> {
    view.frame_links()
        .iter()
        .flat_map(|(_, links)| links.iter().map(|link| link.target.as_str()))
        .collect()
}

#[test]
fn uri_candidates_and_anchors_agree_with_or_without_encoded_lookalikes() {
    let encoded = [
        "a%20b.png",
        "%E5%9B%BE%E8%A1%A8.png",
        "c%2520d.png",
        "d%2Be.png",
        "e%231.png",
    ];
    let originals = ["a b.png", "图表.png", "c%20d.png", "d+e.png", "e#1.png"];
    let expected_candidates = [originals.as_slice(), &["control.png"]].concat();
    let pending = opts([]);

    for host in ["", "localhost"] {
        let urls: Vec<_> = encoded
            .into_iter()
            .chain(["control.png"])
            .map(|name| format!("file://{host}{WORKSPACE}/{name}"))
            .collect();
        let mut document = String::new();
        for (index, url) in urls.iter().enumerate() {
            writeln!(document, "![item{index}]({url})\n").unwrap();
        }
        for (originals_exist, lookalikes_exist) in [(true, false), (true, true), (false, true)] {
            let mut view = ChatView::new();
            view.push(ChatCell::AssistantMessage(document.clone()));
            draw(&mut view, &pending, 90);
            assert_candidates(&mut view, &expected_candidates);
            assert!(view.frame_images().is_empty());
            assert_eq!(link_targets(&view), urls);

            let mut present = vec!["control.png"];
            if originals_exist {
                present.extend(originals);
            }
            if lookalikes_exist {
                present.extend(encoded);
            }
            draw(&mut view, &opts(present), 90);
            if originals_exist {
                assert_sources(&view, &expected_candidates);
                assert!(link_targets(&view).is_empty());
            } else {
                assert_sources(&view, &["control.png"]);
                assert_eq!(link_targets(&view), urls[..5]);
            }
        }
    }
}

#[test]
fn mixed_paths_keep_their_positions_in_replay_streaming_and_scrolling() {
    let markdown = concat!(
        "![relative](a%20b.png)\n\n",
        "![absolute](/fixture/a%20b.png)\n\n",
        "![uri](file:///fixture/a%20b.png)\n\n",
        "![once](file://localhost/fixture/c%2520d.png)\n\n",
        "![plus](file:///fixture/d+e.png)\n\n",
        "![control](file:///fixture/control.png)\n",
    );
    let candidates = [
        "a%20b.png",
        "a b.png",
        "c%20d.png",
        "d+e.png",
        "control.png",
    ];
    let sources = [
        "a%20b.png",
        "a%20b.png",
        "a b.png",
        "c%20d.png",
        "d+e.png",
        "control.png",
    ];
    let pending = opts([]);
    let ready = opts(candidates.into_iter().chain(["c%2520d.png", "d e.png"]));

    for width in WIDTHS {
        let mut replay = ChatView::new();
        replay.set_header(vec![Line::from("Earlier transcript"); usize::from(HEIGHT)]);
        replay.push(ChatCell::AssistantMessage(markdown.into()));
        draw(&mut replay, &pending, width);
        assert_candidates(&mut replay, &candidates);
        draw(&mut replay, &ready, width);
        assert_sources(&replay, &sources);
        assert_candidates(&mut replay, &candidates);
        let expected = replay.frame_images().to_vec();
        replay.jump_top();
        draw(&mut replay, &ready, width);
        assert!(replay.frame_images().is_empty());
        replay.jump_bottom();
        draw(&mut replay, &ready, width);
        assert_eq!(replay.frame_images(), expected);

        let mut stream = ChatView::new();
        stream.set_header(vec![Line::from("Earlier transcript"); usize::from(HEIGHT)]);
        // Render after every character so each escape passes through both incomplete forms.
        for chunk in markdown.as_bytes().chunks(1) {
            stream.append_to_last_assistant(std::str::from_utf8(chunk).unwrap());
            draw(&mut stream, &pending, width);
        }
        assert_candidates(&mut stream, &candidates);
        draw(&mut stream, &ready, width);
        assert_eq!(stream.frame_images(), expected);
        stream.finalize_streams();
        draw(&mut stream, &ready, width);
        assert_eq!(stream.frame_images(), expected);
        assert_candidates(&mut stream, &candidates);
    }
}

#[test]
fn rejected_images_and_non_anchor_links_keep_their_original_targets() {
    let document = concat!(
        "![malformed](file:///fixture/a%GG.png)\n\n",
        "![separator](file:///fixture/a%2Fb.png)\n\n",
        "![remote](file://other/fixture/c%20d.png)\n\n",
        "[ordinary](file:///fixture/a%20b.png)\n\n",
        "Text ![inline](file:///fixture/c%20d.png) here.\n",
    );
    let targets = [
        "file:///fixture/a%GG.png",
        "file:///fixture/a%2Fb.png",
        "file://other/fixture/c%20d.png",
        "file:///fixture/a%20b.png",
        "file:///fixture/c%20d.png",
    ];
    let ready = opts(["a%GG.png", "a%2Fb.png", "a b.png", "c d.png"]);
    let mut view = ChatView::new();
    view.push(ChatCell::AssistantMessage(document.into()));
    let enabled = draw(&mut view, &ready, 90);
    assert_candidates(&mut view, &["a b.png", "c d.png"]);
    assert!(view.frame_images().is_empty());
    assert_eq!(link_targets(&view), targets);

    let disabled = draw(&mut view, ImageOpts::off(), 90);
    assert!(view.image_candidates().is_empty());
    assert!(view.frame_images().is_empty());
    assert_eq!(link_targets(&view), targets);
    assert_eq!(disabled, enabled);
}
