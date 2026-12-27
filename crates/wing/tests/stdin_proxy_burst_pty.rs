//! Uses a private PTY and a current-thread runtime to stall clipboard consumption deterministically.
#![cfg(unix)]

#[path = "common/pty.rs"]
mod pty;

use crossterm::event::{KeyCode, KeyEvent};
use pty::{make_raw, openpty_pair, read_written, write_all};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::Receiver;
use wing::tui::{self, ClipboardEvent, ClipboardFailure, ClipboardPayload, TermEvent, stdin_proxy};

const LIMIT: Duration = Duration::from_secs(3);

fn packet(fields: &str, encoded: Option<&str>) -> Vec<u8> {
    let payload = encoded.map_or_else(String::new, |data| format!(";{data}"));
    format!("\x1b]5522;type=read:{fields}{payload}\x1b\\").into_bytes()
}

fn contains(bytes: &[u8], marker: &[u8]) -> bool {
    bytes.windows(marker.len()).any(|window| window == marker)
}

fn tty_identity(fd: RawFd) -> libc::dev_t {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    assert_eq!(unsafe { libc::fstat(fd, stat.as_mut_ptr()) }, 0);
    unsafe { stat.assume_init().st_rdev }
}

struct Redirect {
    saved: OwnedFd,
    target: RawFd,
}

impl Drop for Redirect {
    fn drop(&mut self) {
        unsafe { libc::dup2(self.saved.as_raw_fd(), self.target) };
    }
}

fn attach(source: RawFd, target: RawFd) -> Redirect {
    let saved = unsafe { libc::dup(target) };
    assert!(saved >= 0);
    assert_eq!(unsafe { libc::dup2(source, target) }, target);
    Redirect {
        saved: unsafe { OwnedFd::from_raw_fd(saved) },
        target,
    }
}

fn begin_read(rt: &Runtime, fd: RawFd, number: usize, listing: &str) -> String {
    let mut request = packet("status=OK:pw=b3Rw", None);
    request.extend(packet("status=DATA:mime=Lg==:pw=b3Rw", Some(listing)));
    request.extend(packet("status=DONE:pw=b3Rw", None));
    write_all(fd, &request);
    let id = format!("wing-paste-{number}");
    let marker = format!("id={id}:");
    let output = rt
        .block_on(rt.spawn_blocking(move || {
            read_written(fd, LIMIT, |bytes| contains(bytes, marker.as_bytes()))
        }))
        .unwrap();
    assert!(
        contains(&output, id.as_bytes()),
        "missing read request {id}"
    );
    id
}

fn await_key_paused(events: &mut Receiver<TermEvent>, code: KeyCode) {
    let deadline = Instant::now() + LIMIT;
    loop {
        assert!(Instant::now() < deadline, "missing terminal key {code:?}");
        match events.try_recv() {
            Ok(TermEvent::Key(KeyEvent { code: actual, .. })) => {
                assert_eq!(actual, code);
                return;
            }
            Ok(TermEvent::Tick | TermEvent::Clipboard(ClipboardEvent::ImageReadStarted { .. })) => {
            }
            Ok(other) => panic!("unexpected event before key: {other:?}"),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) => panic!("event stream closed while awaiting key: {err}"),
        }
    }
}

async fn next_clipboard(events: &mut Receiver<TermEvent>) -> ClipboardEvent {
    loop {
        match events.recv().await.expect("event stream") {
            TermEvent::Clipboard(
                event @ (ClipboardEvent::Delivered(_) | ClipboardEvent::ReadFailed { .. }),
            ) => return event,
            TermEvent::Clipboard(
                ClipboardEvent::ReadProgress { .. } | ClipboardEvent::ImageReadStarted { .. },
            )
            | TermEvent::Tick => {}
            other => panic!("unexpected event while awaiting clipboard: {other:?}"),
        }
    }
}

#[test]
fn stalled_clipboard_delivers_complete_text_and_image_and_restores_stdin() {
    let (master, slave) = openpty_pair();
    make_raw(slave);
    let saved_input = attach(slave, 0);
    let saved_output = attach(slave, 1);
    let original_tty = tty_identity(slave);

    stdin_proxy::install().unwrap();
    let query = b"\x1b[?5522$p";
    assert!(contains(
        &read_written(master, LIMIT, |bytes| contains(bytes, query)),
        query
    ));
    assert_ne!(tty_identity(0), original_tty);
    write_all(master, b"\x1b[?5522;2$y");
    assert_eq!(
        stdin_proxy::settle_paste_channel(),
        stdin_proxy::PasteChannel::Supported
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut events = {
        let _entered = rt.enter();
        tui::spawn_event_stream()
    };

    for (index, count) in [15, 16, 17, 32, 128].into_iter().enumerate() {
        let id = begin_read(&rt, master, index + 1, "dGV4dC9wbGFpbg==");
        let fields = format!("status=DATA:id={id}:mime=dGV4dC9wbGFpbg==");
        let ascii = [
            ("YQ==", b'a'),
            ("Yg==", b'b'),
            ("Yw==", b'c'),
            ("ZA==", b'd'),
        ];
        let euro = [("4g==", 0xe2), ("gg==", 0x82), ("rA==", 0xac)];
        let mut expected = Vec::new();
        let mut payloads = Vec::new();
        for fragment in 0..count {
            let (encoded, byte) = if count >= 18 && (15..18).contains(&fragment) {
                euro[fragment - 15]
            } else {
                ascii[fragment % ascii.len()]
            };
            payloads.push(packet(&fields, Some(encoded)));
            expected.push(byte);
        }
        let tail = "TAIL";
        expected.extend_from_slice(tail.as_bytes());

        let first = count.min(17);
        let mut burst = payloads[..first].concat();
        burst.push(b'k');
        write_all(master, &burst);
        // This key follows the DATA bytes through the pump while the Tokio receiver is unpolled.
        await_key_paused(&mut events, KeyCode::Char('k'));
        let result = rt.block_on(async {
            tokio::time::timeout(LIMIT, async {
                for batch in payloads[first..].chunks(16) {
                    let mut wire = batch.concat();
                    wire.extend_from_slice(b"\x1b[D");
                    write_all(master, &wire);
                    loop {
                        match events.recv().await.unwrap() {
                            TermEvent::Key(KeyEvent {
                                code: KeyCode::Left,
                                ..
                            }) => break,
                            TermEvent::Tick => {}
                            other => panic!("unexpected event in burst: {other:?}"),
                        }
                    }
                }
                let mut final_packets = packet(&fields, Some("VEFJTA=="));
                final_packets.extend(packet(&format!("status=DONE:id={id}"), None));
                write_all(master, &final_packets);
                next_clipboard(&mut events).await
            })
            .await
            .expect("clipboard should deliver")
        });
        assert_eq!(
            result,
            ClipboardEvent::Delivered(ClipboardPayload::Text(String::from_utf8(expected).unwrap())),
            "fragment count {count}"
        );
    }

    let id = begin_read(&rt, master, 6, "aW1hZ2UvcG5n");
    let fields = format!("status=DATA:id={id}:mime=aW1hZ2UvcG5n");
    let mut image = packet(&fields, Some("AAEC/w==")).repeat(32);
    image.push(b'k');
    write_all(master, &image);
    await_key_paused(&mut events, KeyCode::Char('k'));
    write_all(master, &packet(&format!("status=DONE:id={id}"), None));
    let result = rt.block_on(async {
        tokio::time::timeout(LIMIT, next_clipboard(&mut events))
            .await
            .unwrap()
    });
    assert_eq!(
        result,
        ClipboardEvent::Delivered(ClipboardPayload::Image {
            bytes: [0, 1, 2, 255].repeat(32),
            mime: "image/png".into(),
            name: None
        })
    );

    let id = begin_read(&rt, master, 7, "dGV4dC9wbGFpbg==");
    write_all(
        master,
        &packet(
            &format!("status=DATA:id={id}:mime=dGV4dC9wbGFpbg=="),
            Some("b2xk"),
        ),
    );
    let result = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), next_clipboard(&mut events))
            .await
            .unwrap()
    });
    assert_eq!(
        result,
        ClipboardEvent::ReadFailed {
            mime: "text/plain".into(),
            failure: ClipboardFailure::Timeout
        }
    );

    // Keep the runtime paused through teardown, with the sequence queue full behind this key.
    let mut backlog = packet("status=DONE:id=stale", None).repeat(17);
    backlog.push(b'q');
    write_all(master, &backlog);
    await_key_paused(&mut events, KeyCode::Char('q'));
    let (done, restored) = std::sync::mpsc::channel();
    let teardown = std::thread::spawn(move || done.send(tui::end_tui_session()).unwrap());
    restored
        .recv_timeout(LIMIT)
        .expect("restore must finish without consuming clipboard packets")
        .unwrap();
    teardown.join().unwrap();
    assert_eq!(tty_identity(0), original_tty);

    drop((saved_input, saved_output));
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
}
