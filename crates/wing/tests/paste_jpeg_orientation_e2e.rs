//! Drive both real TUI paste paths and inspect the JPEG the gateway receives.
#![cfg(target_os = "linux")]

mod common;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::{ImageDecoder, ImageEncoder, Rgb, RgbImage};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use wing::protocol::media::media_id_of;

use common::e2e::{
    header_value, read_request, request_path, request_target, send_connected, send_json,
    start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect, wing_command,
};
use common::pty::{openpty_pair, read_written, write_all};

const COLORS: [Rgb<u8>; 4] = [
    Rgb([225, 30, 30]),
    Rgb([30, 225, 30]),
    Rgb([30, 30, 225]),
    Rgb([225, 225, 30]),
];
const WAIT: Duration = Duration::from_secs(5);
const JPEG: &str = "image/jpeg";
type OrientationCase = (Option<u8>, (u32, u32), &'static str);
const MATRIX: [OrientationCase; 10] = [
    (None, (160, 96), "RGBY"),
    (Some(1), (160, 96), "RGBY"),
    (Some(2), (160, 96), "GRYB"),
    (Some(3), (160, 96), "YBGR"),
    (Some(4), (160, 96), "BYRG"),
    (Some(5), (96, 160), "RBGY"),
    (Some(6), (96, 160), "BRYG"),
    (Some(7), (96, 160), "YGBR"),
    (Some(8), (96, 160), "GYRB"),
    (Some(9), (160, 96), "RGBY"),
];

fn jpeg(orientation: Option<u8>, big_endian: bool) -> Vec<u8> {
    let pixels = RgbImage::from_fn(160, 96, |x, y| COLORS[(y / 48 * 2 + x / 80) as usize]);
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 95);
    if let Some(value) = orientation {
        // TIFF header, IFD0 with one SHORT orientation entry, and no next IFD.
        let exif = if big_endian {
            vec![
                b'M', b'M', 0, 42, 0, 0, 0, 8, 0, 1, 1, 18, 0, 3, 0, 0, 0, 1, 0, value, 0, 0, 0, 0,
                0, 0,
            ]
        } else {
            vec![
                b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 18, 1, 3, 0, 1, 0, 0, 0, value, 0, 0, 0, 0, 0,
                0, 0,
            ]
        };
        encoder.set_exif_metadata(exif).unwrap();
    }
    encoder.encode_image(&pixels).unwrap();
    bytes
}

fn corners(pixels: &RgbImage) -> String {
    let (w, h) = pixels.dimensions();
    [
        (w / 4, h / 4),
        (w * 3 / 4, h / 4),
        (w / 4, h * 3 / 4),
        (w * 3 / 4, h * 3 / 4),
    ]
    .into_iter()
    .map(|(x, y)| {
        let pixel = pixels.get_pixel(x, y);
        let (nearest, error) = COLORS
            .iter()
            .zip(['R', 'G', 'B', 'Y'])
            .map(|(color, name)| {
                let error: u32 = color
                    .0
                    .iter()
                    .zip(pixel.0)
                    .map(|(expected, actual)| u32::from(expected.abs_diff(actual)))
                    .sum();
                (name, error)
            })
            .min_by_key(|&(_, error)| error)
            .unwrap();
        assert!(error < 60, "unexpected color at ({x}, {y}): {pixel:?}");
        nearest
    })
    .collect()
}

#[derive(Default)]
struct Requests {
    uploads: Vec<Upload>,
    sends: Vec<Submission>,
}

struct Submission {
    request: Value,
    uploads_before_send: usize,
}

struct Upload {
    receipt: Value,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Gateway {
    requests: Mutex<Requests>,
    sent: Notify,
}

async fn handle_connection(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "jpeg-paste-test").await.unwrap();
                wait_for_ws_disconnect(ws).await;
                return;
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#.to_owned()
            }
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"problems":[],"fingerprint":"test"}"#.to_owned()
            }
            "/api/commands" => r#"{"commands":[]}"#.to_owned(),
            "/api/agent/resolve" => {
                include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json")
                    .to_owned()
            }
            "/api/session/create" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                json!({"session_id":request["session_id"],"template_name":"default","backend":"memory"}).to_string()
            }
            "/api/session/subscribe" | "/api/session/unsubscribe" | "/api/session/interrupt" => {
                r#"{"ok":true}"#.to_owned()
            }
            "/api/session/info" => json!({
                "model": "test", "api_url": "http://127.0.0.1", "tools": [],
                "total_tokens": 0, "context_window_tokens": 128000, "thinking": false,
                "yolo": false, "status": "idle", "context_stats": {"message_count": 0, "total_tokens": 0},
            }).to_string(),
            "/api/session/media" => {
                assert!(head.starts_with("POST "));
                assert!(request_target(&head).contains("?session_id="));
                assert_eq!(
                    header_value(&head, "content-type"),
                    Some("application/octet-stream")
                );
                let decoder = JpegDecoder::new(std::io::Cursor::new(&body)).unwrap();
                let (width, height) = decoder.dimensions();
                let receipt = json!({"id":media_id_of(&body), "mime": JPEG,
                    "width": width, "height": height, "bytes": body.len(), "name": null});
                let response = json!({"ok": true, "media": receipt}).to_string();
                if send_json(&mut stream, &response).await.is_err() {
                    return;
                }
                gateway.requests.lock().unwrap().uploads.push(Upload {
                    receipt,
                    bytes: body,
                });
                continue;
            }
            "/api/session/send" => {
                assert!(head.starts_with("POST "));
                let request: Value = serde_json::from_slice(&body).unwrap();
                let response = json!({"ok":true,"request_id":request["request_id"]}).to_string();
                {
                    let mut requests = gateway.requests.lock().unwrap();
                    let uploads_before_send = requests.uploads.len();
                    requests.sends.push(Submission { request, uploads_before_send });
                }
                if send_json(&mut stream, &response).await.is_err() {
                    return;
                }
                gateway.sent.notify_one();
                continue;
            }
            _ => panic!("unexpected request {path}"),
        };
        if send_json(&mut stream, &response).await.is_err() {
            return;
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Channel {
    CtrlV,
    Osc5522,
}

fn terminal_until(fd: RawFd, marker: &str) -> Vec<u8> {
    let seen = |bytes: &[u8]| {
        bytes
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
    };
    let output = read_written(fd, WAIT, seen);
    assert!(
        seen(&output),
        "waiting for {marker:?}: {:?}",
        String::from_utf8_lossy(&output)
    );
    output
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// 标准 base64（测试里只用来拼协议报文；实现与协议机无关）。
fn b64(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (a << 16) | (b << 8) | c;
        out.push(B64_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(B64_ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn packet(fd: RawFd, meta: &str, data: Option<&[u8]>) {
    let payload = data
        .map(|bytes| format!(";{}", b64(bytes)))
        .unwrap_or_default();
    write_all(
        fd,
        format!("\x1b]5522;type=read:{meta}{payload}\x1b\\").as_bytes(),
    );
}

fn paste(fd: RawFd, channel: Channel, home: &Path, bytes: &[u8]) {
    match channel {
        Channel::CtrlV => {
            std::fs::write(home.join("clipboard.jpg"), bytes).unwrap();
            write_all(fd, b"\x16");
        }
        Channel::Osc5522 => {
            packet(fd, "status=OK:pw=b3Rw", None);
            packet(fd, "status=DATA:mime=Lg==:pw=b3Rw", Some(b"image/jpeg\n"));
            packet(fd, "status=DONE:pw=b3Rw", None);
            let request = terminal_until(fd, ":pw=b3Rw;");
            let request = String::from_utf8_lossy(&request);
            let id = request
                .split_once(":id=")
                .unwrap()
                .1
                .split_once(':')
                .unwrap()
                .0;
            packet(fd, &format!("status=OK:id={id}"), None);
            for chunk in bytes.chunks(1024) {
                packet(
                    fd,
                    &format!("status=DATA:id={id}:mime={}", b64(JPEG.as_bytes())),
                    Some(chunk),
                );
            }
            packet(fd, &format!("status=DONE:id={id}"), None);
        }
    }
}

fn terminal_pair() -> (OwnedFd, OwnedFd) {
    let (master, slave) = openpty_pair();
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let size = libc::winsize {
        ws_row: 38,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        assert_eq!(
            libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
            0
        );
        assert_eq!(libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
    }
    (master, slave)
}

struct Input {
    bytes: Vec<u8>,
    valid: bool,
}

// A terminal diff can redraw only the size or failure glyph, omitting the chip prefix.
fn wait_for_chip(fd: RawFd, valid: bool) -> String {
    let find = |output: &[u8]| -> Option<String> {
        let text = String::from_utf8_lossy(output);
        if !valid {
            return text.contains("✗").then(|| "✗".to_owned());
        }
        let (left, right) = text.split_once('×')?;
        let width = left.rsplit(|c: char| !c.is_ascii_digit()).next()?;
        let (height, _) = right.split_once(' ')?;
        if width.is_empty()
            || height.is_empty()
            || !height.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        Some(format!("{width}×{height}"))
    };
    let output = read_written(fd, WAIT, |output| find(output).is_some());
    find(&output).unwrap_or_else(|| {
        panic!(
            "no settled image chip: {:?}",
            String::from_utf8_lossy(&output)
        )
    })
}

async fn send_draft(channel: Channel, tag: &str, inputs: Vec<Input>) -> (Vec<String>, Vec<Upload>) {
    let gateway = Arc::new(Gateway::default());
    let (home, _) =
        start_fake_gateway("wing-paste-jpeg", tag, gateway.clone(), handle_connection).await;
    let _scratch = Scratch(&home);
    std::fs::create_dir(home.join("tui")).unwrap();
    std::fs::create_dir(home.join("workspace")).unwrap();
    std::fs::write(home.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
    let helper = home.join("wl-paste");
    std::fs::write(&helper, "#!/bin/sh\ncase \"$*\" in\n  --list-types) printf 'image/jpeg\\n';;\n  '--no-newline --type image/jpeg') exec /bin/cat \"$WING_HOME/clipboard.jpg\";;\n  *) exit 1;;\nesac\n").unwrap();
    std::fs::set_permissions(helper, std::fs::Permissions::from_mode(0o700)).unwrap();

    let (master, slave) = terminal_pair();
    let mut command = wing_command(&["tui"], &home);
    command
        .env_clear()
        .env("HOME", &home)
        .env("WING_HOME", &home)
        .env("PATH", &home)
        .env("TERM", "xterm-256color")
        .env("LC_ALL", "C.UTF-8")
        .current_dir(home.join("workspace"));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .spawn()
        .unwrap();
    let terminal_home = home.clone();
    let (master, labels) = tokio::task::spawn_blocking(move || {
        let fd = master.as_raw_fd();
        let first_frame = match channel {
            Channel::CtrlV => {
                terminal_until(fd, "\x1b[?5522$p");
                write_all(fd, b"\x1b[?5522;0$y");
                Vec::new()
            }
            Channel::Osc5522 => {
                terminal_until(fd, "\x1b[?5522$p");
                write_all(fd, b"\x1b[?5522;2$y");
                terminal_until(fd, "\x1b[?5522h")
            }
        };
        if !first_frame.windows(6).any(|window| window == b"\x1b[?25h") {
            terminal_until(fd, "\x1b[?25h");
        }
        write_all(fd, b"test");
        let labels = inputs
            .iter()
            .map(|input| {
                paste(fd, channel, &terminal_home, &input.bytes);
                wait_for_chip(fd, input.valid)
            })
            .collect();
        write_all(fd, b"\r");
        (master, labels)
    })
    .await
    .unwrap();
    tokio::time::timeout(WAIT, gateway.sent.notified())
        .await
        .expect("first draft was not sent");
    let (_master, exit_frame) = tokio::task::spawn_blocking(move || {
        write_all(master.as_raw_fd(), b"\x03\x03");
        let output = terminal_until(master.as_raw_fd(), "\x1b[?1049l");
        (master, output)
    })
    .await
    .unwrap();
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("TUI did not exit")
        .unwrap();
    assert!(
        status.success(),
        "{tag}: {status}, {:?}",
        String::from_utf8_lossy(&exit_frame)
    );

    let mut requests = gateway.requests.lock().unwrap();
    assert_eq!(requests.sends.len(), 1, "{tag}");
    let send = &requests.sends[0];
    assert_eq!(
        send.uploads_before_send,
        requests.uploads.len(),
        "{tag}: upload must finish before send"
    );
    assert_eq!(send.request["content"], "test", "{tag}");
    let receipts: Vec<&Value> = requests
        .uploads
        .iter()
        .map(|upload| &upload.receipt)
        .collect();
    assert_eq!(send.request["media"], json!(receipts), "{tag}");
    (labels, std::mem::take(&mut requests.uploads))
}

struct Scratch<'a>(&'a Path);
impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0);
    }
}

fn observed(upload: &Upload) -> ((u32, u32), String) {
    assert!(upload.bytes.len() <= 1024 * 1024);
    let mut decoder = JpegDecoder::new(std::io::Cursor::new(&upload.bytes)).unwrap();
    assert!(decoder.exif_metadata().unwrap().is_none());
    let pixels = image::DynamicImage::from_decoder(decoder)
        .unwrap()
        .into_rgb8();
    (pixels.dimensions(), corners(&pixels))
}

#[tokio::test]
async fn both_paste_paths_apply_all_exif_orientations() {
    let mut failures = Vec::new();
    for channel in [Channel::CtrlV, Channel::Osc5522] {
        for (orientation, size, expected) in MATRIX {
            let tag = format!("{channel:?}-{orientation:?}");
            let (labels, uploads) = send_draft(
                channel,
                &tag,
                vec![Input {
                    bytes: jpeg(orientation, matches!(channel, Channel::Osc5522)),
                    valid: true,
                }],
            )
            .await;
            assert_eq!(uploads.len(), 1, "{tag}");
            let (actual_size, actual_corners) = observed(&uploads[0]);
            let label = format!("{}×{}", size.0, size.1);
            if actual_size != size || actual_corners != expected || labels[0] != label {
                failures.push(format!("{tag}: expected {label} {expected}, got chip {:?}, upload {actual_size:?} {actual_corners}", labels[0]));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} orientation errors:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn a_bad_paste_stays_visible_and_later_images_send_in_order() {
    let (labels, uploads) = send_draft(
        Channel::Osc5522,
        "recovery",
        vec![
            Input {
                bytes: vec![0xff, 0xd8, 0xff, 0xd9],
                valid: false,
            },
            Input {
                bytes: jpeg(Some(2), false),
                valid: true,
            },
            Input {
                bytes: jpeg(Some(6), true),
                valid: true,
            },
        ],
    )
    .await;
    assert_eq!(labels[0], "✗");
    assert_eq!(&labels[1..], ["160×96", "96×160"]);
    assert_eq!(uploads.len(), 2);
    assert_eq!(observed(&uploads[0]), ((160, 96), "GRYB".into()));
    assert_eq!(observed(&uploads[1]), ((96, 160), "BRYG".into()));
}
