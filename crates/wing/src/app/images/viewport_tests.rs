use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::*;
use crate::app::App;
use crate::app::intent::AppIntent;
use crate::config::AppConfig;
use crate::protocol::predicted_ref;
use crate::ui::chat_view::ChatCell;
use crate::ui::chat_view::media::UserMessageBody;
use crate::ui::image::{CellPixels, ImageProtocol};

#[test]
fn dense_file_media_and_mixed_viewports_stay_painted() {
    for (files, media) in [(9, 0), (0, 9), (5, 5)] {
        let dir = PictureWorkspace::new(files, media);
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = {
            let wake_count = Arc::clone(&wake_count);
            Arc::new(move || {
                wake_count.fetch_add(1, Ordering::SeqCst);
            })
        };
        let support =
            ImageSupport::from_parts(ImageProtocol::Kitty, CellPixels::new(10, 20), false);
        let mut app = App::with_images(
            Some("test-session".into()),
            AppConfig::default(),
            Some(dir.0.as_path().to_string_lossy().into_owned()),
            Images::new(ImagesMode::Auto, support, Some(wake)),
        );
        app.clear_welcome();
        let mut sources = Vec::new();
        let mut body = String::from("BeforePictures");
        for i in 0..files {
            let name = format!("figure-{i}.png");
            let path = dir.0.as_path().join(&name);
            fs::write(&path, tiny_png(i)).expect("write picture");
            body.push_str(&format!("\n\n![Figure {i}]({name})"));
            sources.push(PictureSource::File(path));
        }
        if files > 0 {
            body.push_str("\n\n![Repeated first](figure-0.png)");
            sources.push(sources[0].clone());
        }
        app.chat.push(ChatCell::AssistantMessage(body));
        let mut media_bytes = BTreeMap::new();
        if media > 0 {
            let mut refs = Vec::new();
            for i in 0..media {
                let bytes = tiny_png(i);
                let picture = predicted_ref(&bytes, "image/png", 16, 16);
                media_bytes.insert(picture.id.clone(), Arc::new(bytes));
                sources.push(PictureSource::Media(picture.id.clone()));
                refs.push(picture);
            }
            app.chat.push(ChatCell::UserMessage(UserMessageBody::new(
                "Media text",
                refs,
            )));
        }
        app.chat
            .push(ChatCell::AssistantMessage("AfterPictures".into()));
        let mut terminal = Terminal::new(TestBackend::new(90, 60)).expect("terminal");
        let expected_wakes = files * 2 + media;
        let deadline = Instant::now() + Duration::from_secs(5);
        let placements = loop {
            app.draw(&mut terminal).expect("draw");
            for intent in app.drain_intents() {
                if let AppIntent::LoadMedia { media_ids, .. } = intent {
                    for id in media_ids {
                        let bytes = media_bytes.remove(&id).expect("fetch each fixture once");
                        app.images.supply_media(&id, bytes);
                    }
                }
            }
            let frames = app.chat.frame_images();
            let buf = terminal.backend().buffer();
            let stats = app.images.stats().expect("store");
            if frames.len() == sources.len()
                && frames.iter().all(|frame| painted(buf, frame))
                && stats.in_flight == 0
                && wake_count.load(Ordering::SeqCst) >= expected_wakes.into()
            {
                assert_eq!(
                    frames.iter().map(|f| &f.source).collect::<Vec<_>>(),
                    sources.iter().collect::<Vec<_>>()
                );
                break frames.to_vec();
            }
            assert!(
                Instant::now() < deadline,
                "{files} files, {media} media did not settle: {stats:?}"
            );
            thread::sleep(Duration::from_millis(2));
        };
        assert!(media_bytes.is_empty());
        assert_eq!(
            wake_count.load(Ordering::SeqCst),
            usize::from(expected_wakes)
        );
        let stable_buffer = {
            app.draw(&mut terminal).expect("draw after transmission");
            terminal.backend().buffer().clone()
        };
        for _ in 0..32 {
            app.draw(&mut terminal).expect("steady draw");
            let buf = terminal.backend().buffer();
            assert_eq!(app.chat.frame_images(), placements);
            for frame in &placements {
                assert!(painted(buf, frame), "picture dropped at {:?}", frame.area);
                assert!(
                    !(frame.area.x..frame.area.right())
                        .any(|x| buf[(x, frame.area.y)].symbol() == CAPTION_MARKER)
                );
            }
            assert_eq!(buf, &stable_buffer);
            for text in ["BeforePictures", "AfterPictures"] {
                assert!(
                    buf.content.chunks(usize::from(buf.area.width)).any(|row| {
                        row.iter()
                            .map(|cell| cell.symbol())
                            .collect::<String>()
                            .contains(text)
                    }),
                    "missing text {text}"
                );
            }
            assert_eq!(app.images.stats().expect("store").in_flight, 0);
            assert!(
                !app.drain_intents()
                    .iter()
                    .any(|intent| matches!(intent, AppIntent::LoadMedia { .. }))
            );
            assert_eq!(
                wake_count.load(Ordering::SeqCst),
                usize::from(expected_wakes)
            );
        }
    }
}

#[test]
fn a_budget_caption_stays_visible_until_scrolling_frees_space() {
    use crate::ui::image::store::Limits;

    let dir = PictureWorkspace::new(2, 0);
    for (i, name) in ["first.png", "second.png"].into_iter().enumerate() {
        fs::write(dir.0.join(name), tiny_png(i as u8)).expect("write picture");
    }
    let support = ImageSupport::from_parts(ImageProtocol::Kitty, CellPixels::new(10, 20), false);
    let mut images = Images::new(ImagesMode::Auto, support.clone(), None);
    images.store = Some(ImageStore::with_config(
        support,
        ImageStoreConfig {
            limits: Limits {
                cache_bytes: 2000,
                ..Limits::default()
            },
            waker: None,
        },
    ));
    let mut app = App::with_images(
        Some("test-session".into()),
        AppConfig::default(),
        Some(dir.0.to_string_lossy().into_owned()),
        images,
    );
    app.clear_welcome();
    app.chat.push(ChatCell::AssistantMessage(format!(
        "{}![First](first.png)\n\n{}![Second](second.png)\n\n{}",
        "Before\n\n".repeat(7),
        "Between\n\n".repeat(6),
        "After\n\n".repeat(15),
    )));
    let mut terminal = Terminal::new(TestBackend::new(90, 30)).expect("terminal");
    app.draw(&mut terminal).expect("initial layout");
    let height = usize::from(app.chat.geometry().area.height);
    app.chat.scroll_to(8, height);
    let deadline = Instant::now() + Duration::from_secs(5);
    let (caption, retained) = loop {
        app.draw(&mut terminal).expect("draw both anchors");
        let frames = app.chat.frame_images();
        let buf = terminal.backend().buffer();
        if let [first, second] = frames
            && app.images.stats().expect("store").in_flight == 0
            && painted(buf, second)
            && buf[(first.area.x, first.area.y)].symbol() == CAPTION_MARKER
        {
            break (first.clone(), second.clone());
        }
        assert!(
            Instant::now() < deadline,
            "the two fixtures did not reach the budget fallback"
        );
        thread::sleep(Duration::from_millis(2));
    };
    for _ in 0..32 {
        app.draw(&mut terminal).expect("stable budget draw");
        let buf = terminal.backend().buffer();
        assert_eq!(
            buf[(caption.area.x, caption.area.y)].symbol(),
            CAPTION_MARKER
        );
        assert!(painted(buf, &retained));
        assert_eq!(app.images.stats().expect("store").in_flight, 0);
    }
    app.chat.scroll_to(0, height);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.draw(&mut terminal).expect("draw after scrolling");
        if let [first] = app.chat.frame_images()
            && painted(terminal.backend().buffer(), first)
        {
            assert_eq!(first.source, caption.source);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the caption did not recover its picture after scrolling"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn tiny_png(color: u8) -> Vec<u8> {
    let pixels = image::RgbImage::from_pixel(16, 16, image::Rgb([color, 41, 140]));
    let mut output = Cursor::new(Vec::new());
    pixels
        .write_to(&mut output, image::ImageFormat::Png)
        .expect("encode fixture");
    output.into_inner()
}

fn painted(buf: &Buffer, frame: &FrameImage) -> bool {
    buf[(frame.area.x, frame.area.y)]
        .symbol()
        .contains('\u{10eeee}')
}

struct PictureWorkspace(PathBuf);

impl PictureWorkspace {
    fn new(files: u8, media: u8) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "wing-viewport-{}-{files}-{media}",
            std::process::id()
        ));
        fs::create_dir(&dir).expect("picture workspace");
        Self(dir)
    }
}

impl Drop for PictureWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
