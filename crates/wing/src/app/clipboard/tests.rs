use super::*;
use crate::app::draft::SessionView;
use crate::app::intent::{FetchPayload, FetchResult};
use crate::config::AppConfig;
use crate::util::image_compress::{CompressOptions, compress_image};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const SESSION: &str = "test-session";

fn app_with_draft() -> App {
    let mut app = App::new(SESSION.into(), AppConfig::default(), None);
    app.input.set_text("look");
    app
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn png(number: u8) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(8 + u32::from(number), 8, image::Rgb([number, 2, 3]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

fn paste_local(app: &mut App, bytes: Vec<u8>) {
    app.handle_fetch_result(FetchResult {
        session_id: SESSION.into(),
        payload: FetchPayload::ClipboardPaste(Ok(PasteOutcome::Image {
            bytes,
            mime: "image/png".into(),
        })),
    });
}

fn paste_osc(app: &mut App, bytes: Vec<u8>) {
    app.handle_clipboard(ClipboardEvent::ImageReadStarted {
        mime: "image/png".into(),
    });
    app.handle_clipboard(ClipboardEvent::Delivered(ClipboardPayload::Image {
        bytes,
        mime: "image/png".into(),
        name: None,
    }));
}

fn take_compression(app: &mut App) -> (ImageChipTarget, Vec<u8>, CompressOptions) {
    assert!(app.clipboard_compress_in_flight);
    let intents = app.drain_intents();
    let [
        AppIntent::CompressClipboardImage {
            target,
            bytes,
            options,
        },
    ] = <[_; 1]>::try_from(intents).expect("exactly one compression intent")
    else {
        panic!("expected a compression intent");
    };
    (target, bytes, options)
}

fn complete(app: &mut App, target: ImageChipTarget, result: Result<CompressedImage, String>) {
    app.handle_fetch_result(FetchResult {
        session_id: SESSION.into(),
        payload: FetchPayload::ClipboardImage { target, result },
    });
}

fn assert_submission(app: &mut App, expected: Vec<Vec<u8>>) {
    press(app, KeyCode::Enter);
    let sends: Vec<_> = app
        .drain_intents()
        .into_iter()
        .filter_map(|intent| match intent {
            AppIntent::SendMessage {
                content, images, ..
            } => Some((content, images)),
            _ => None,
        })
        .collect();
    let [(content, images)] = <[_; 1]>::try_from(sends).expect("exactly one send intent");
    assert_eq!(content, "look");
    let bytes: Vec<_> = images.into_iter().map(|image| image.bytes).collect();
    assert_eq!(bytes, expected);
}

fn queued_numbers(app: &App) -> Vec<usize> {
    app.pending_clipboard_images()
        .iter()
        .map(|image| image.target.number)
        .collect()
}

fn assert_queue_idle(app: &mut App) {
    assert!(!app.clipboard_compress_in_flight);
    assert!(app.pending_clipboard_images().is_empty());
    assert!(app.drain_intents().is_empty());
}

fn assert_removed_image_does_not_displace_attachments(paste: fn(&mut App, Vec<u8>)) {
    let mut app = app_with_draft();
    paste(&mut app, png(1));
    let mut job = take_compression(&mut app);
    for number in 2..=9 {
        paste(&mut app, png(number));
    }
    press(&mut app, KeyCode::Backspace);
    assert!(!app.input.text().contains("Image #9 "));
    paste(&mut app, png(10));
    assert_eq!(queued_numbers(&app), [2, 3, 4, 5, 6, 7, 8, 10]);
    assert!(app.toast.is_none());
    assert!(app.drain_intents().is_empty());

    let draft = app.input.text().to_string();
    press(&mut app, KeyCode::Enter);
    assert!(app.drain_intents().is_empty());
    assert_eq!(app.input.text(), draft);
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("delete the chip")
    );

    let mut expected = Vec::new();
    for number in (1..=8).chain([10]) {
        if number != 1 {
            job = take_compression(&mut app);
        }
        let (target, bytes, options) = &job;
        assert_eq!(target.number, usize::from(number));
        assert_eq!(bytes, &png(number));
        let image = compress_image(bytes, options).unwrap();
        expected.push(image.bytes.clone());
        complete(&mut app, *target, Ok(image));
    }
    assert_queue_idle(&mut app);
    assert!(!app.input.has_unsettled_images());
    assert!(!app.input.text().contains('✗'));
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("delete the chip")
    );
    assert_submission(&mut app, expected);
}

#[test]
fn local_paste_keeps_retained_attachments_in_send_order() {
    assert_removed_image_does_not_displace_attachments(paste_local);
}

#[test]
fn osc_paste_keeps_retained_attachments_in_send_order() {
    assert_removed_image_does_not_displace_attachments(paste_osc);
}

#[test]
fn removed_images_do_not_count_toward_the_byte_budget() {
    const CHUNK: usize = 24 * 1024 * 1024;
    let mut app = app_with_draft();
    paste_local(&mut app, png(1));
    take_compression(&mut app);
    paste_local(&mut app, vec![2; CHUNK]);
    paste_local(&mut app, vec![3; CHUNK]);
    press(&mut app, KeyCode::Backspace);
    paste_local(&mut app, vec![4; CHUNK]);

    assert_eq!(queued_numbers(&app), [2, 4]);
    let total: usize = app
        .pending_clipboard_images()
        .iter()
        .map(|i| i.bytes.len())
        .sum();
    assert_eq!(total, 2 * CHUNK);
    assert!(app.toast.is_none());
    assert!(!app.input.text().contains('✗'));
}

#[test]
fn queued_removal_is_seen_when_pumping_without_another_paste() {
    let mut app = app_with_draft();
    paste_local(&mut app, png(1));
    let (first, bytes, options) = take_compression(&mut app);
    paste_local(&mut app, png(2));
    paste_local(&mut app, png(3));
    press(&mut app, KeyCode::Left);
    press(&mut app, KeyCode::Backspace);
    assert!(!app.input.text().contains("Image #2 "));

    app.view = SessionView::session("another-session".into());
    let image = compress_image(&bytes, &options).unwrap();
    let mut expected = vec![image.bytes.clone()];
    complete(&mut app, first, Ok(image));
    let (next, bytes, options) = take_compression(&mut app);
    assert_eq!(next.number, 3);
    let image = compress_image(&bytes, &options).unwrap();
    expected.push(image.bytes.clone());
    complete(&mut app, next, Ok(image));

    assert_queue_idle(&mut app);
    assert!(app.toast.is_none());
    assert_submission(&mut app, expected);
}

#[test]
fn deleted_in_flight_failure_leaves_an_empty_queue_ready_for_a_new_paste() {
    let mut app = app_with_draft();
    paste_local(&mut app, png(1));
    let (first, _, _) = take_compression(&mut app);
    paste_local(&mut app, png(2));
    press(&mut app, KeyCode::Backspace);
    press(&mut app, KeyCode::Backspace);
    assert_eq!(app.input.text(), "look");

    complete(&mut app, first, Err("synthetic compression failure".into()));
    assert_queue_idle(&mut app);
    assert!(app.toast.is_none());
    assert_eq!(app.input.text(), "look");

    paste_local(&mut app, png(3));
    let (next, bytes, options) = take_compression(&mut app);
    assert_eq!(next.number, 3);
    let image = compress_image(&bytes, &options).unwrap();
    let expected = vec![image.bytes.clone()];
    complete(&mut app, next, Ok(image));
    assert_queue_idle(&mut app);
    assert_submission(&mut app, expected);
}

#[test]
fn cleared_draft_cannot_reuse_old_compression_even_when_image_number_matches() {
    for old_succeeds in [true, false] {
        let mut app = app_with_draft();
        paste_local(&mut app, png(1));
        let (old, bytes, options) = take_compression(&mut app);
        for number in 2..=9 {
            paste_local(&mut app, png(number));
        }
        press(&mut app, KeyCode::Esc);
        assert!(app.input.text().is_empty());
        paste_local(&mut app, png(10));
        assert_eq!(queued_numbers(&app), [1]);
        let abandoned = app.pending_clipboard_images()[0].target;

        press(&mut app, KeyCode::Esc);
        assert!(app.input.text().is_empty());
        app.input.insert_str("look");
        let new_png = png(11);
        paste_local(&mut app, new_png.clone());
        assert_eq!(queued_numbers(&app), [1]);
        assert!(app.drain_intents().is_empty());
        assert!(app.toast.is_none());

        press(&mut app, KeyCode::Enter);
        assert!(app.drain_intents().is_empty());
        let waiting = app.toast.as_ref().unwrap().message.clone();
        assert!(waiting.contains("delete the chip"));

        let result = if old_succeeds {
            Ok(compress_image(&bytes, &options).unwrap())
        } else {
            Err("synthetic compression failure".into())
        };
        let draft = app.input.text().to_string();
        complete(&mut app, old, result);
        assert_eq!(app.input.text(), draft);
        assert_eq!(app.toast.as_ref().unwrap().message, waiting);
        let (new, bytes, options) = take_compression(&mut app);
        assert_eq!(new.number, old.number);
        assert_eq!(new.number, abandoned.number);
        assert_ne!(new.epoch, old.epoch);
        assert_ne!(new.epoch, abandoned.epoch);
        assert_eq!(bytes, new_png);
        let image = compress_image(&bytes, &options).unwrap();
        let expected = vec![image.bytes.clone()];
        complete(&mut app, new, Ok(image));
        assert_queue_idle(&mut app);
        assert_submission(&mut app, expected);
    }
}
