use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use axum::body::to_bytes;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::boundary::{config::Paths, storage::SessionStore, tools::ToolHosts};
use crate::storage::Storage;

use super::super::tests::{Fixture, Settings, channel, json_response, request, response, uri};
use super::*;

const FILES: &str = "/api/session/files?session_id=fixture&name=data.bin";
const IMAGES: &str = "/api/session/media?session_id=fixture";
const LARGE_BLOCKS: usize = 4097;
const MAX_LARGE_BYTES: usize = (LARGE_BLOCKS + 1) * UPLOAD_CHUNK;
const GIF: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x21\xfe";

struct LiveFiles {
    file: Arc<dyn SessionStore>,
    memory: Arc<dyn SessionStore>,
    workspace: PathBuf,
}

#[async_trait::async_trait]
impl SessionAccess for LiveFiles {
    async fn resources(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> crate::boundary::Result<SessionResources> {
        let store = if session_id == "memory" {
            &self.memory
        } else {
            &self.file
        };
        let stored = store
            .resolve(session_id, cancel)
            .await?
            .ok_or_else(|| GatewayError::new(ErrorKind::NotFound, "session not found"))?;
        Ok(SessionResources {
            session_id: session_id.to_owned(),
            workspace: Some(self.workspace.clone()),
            files: store.files(&stored, cancel).await?,
        })
    }
}

async fn setup() -> (tempfile::TempDir, Storage, RouteState) {
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let storage = crate::storage::open(
        Paths {
            core: dir.path().join("core"),
            sessions: dir.path().join("sessions"),
        },
        cancel.clone(),
    )
    .await
    .unwrap();
    for (store, id) in [(&storage.file, "fixture"), (&storage.memory, "memory")] {
        let session = store.claim(id, &cancel).await.unwrap();
        store
            .save_metadata(
                &session,
                json!({"name":id}).as_object().unwrap().clone(),
                &cancel,
            )
            .await
            .unwrap();
    }
    let settings = Arc::new(Settings::default());
    settings.set(
        json!({"files":{"max_bytes":MAX_LARGE_BYTES}, "images":{"max_bytes":MAX_LARGE_BYTES}}),
    );
    let sessions = Arc::new(LiveFiles {
        file: storage.file.clone(),
        memory: storage.memory.clone(),
        workspace: dir.path().into(),
    });
    let state = route_state(
        Host::new(settings.clone()),
        Arc::new([]),
        sessions,
        settings,
    );
    (dir, storage, state)
}

#[cfg(unix)]
#[tokio::test]
async fn http_capacity_accepts_file_and_media_above_256_mib_with_real_storage() {
    let (_dir, storage, state) = setup().await;
    let router = router(state.clone());
    let block = Bytes::from(vec![0xff; UPLOAD_CHUNK]);
    let size = LARGE_BLOCKS * block.len();
    let blocks = || {
        futures_util::stream::iter(
            std::iter::repeat_n(block.clone(), LARGE_BLOCKS).map(Ok::<_, io::Error>),
        )
    };
    let mut upload = request("POST", FILES, Body::from_stream(blocks()));
    upload
        .headers_mut()
        .insert(header::CONTENT_LENGTH, size.to_string().parse().unwrap());
    let started = Instant::now();
    let file = json_response(&router, upload, 200).await;
    assert_eq!(file["file"]["bytes"], size);
    let persisted = file["file"]["path"].as_str().unwrap();
    let mut file = File::open(persisted).unwrap();
    let mut check = [0; UPLOAD_CHUNK];
    for _ in 0..LARGE_BLOCKS {
        file.read_exact(&mut check).unwrap();
        assert_eq!(check.as_slice(), block.as_ref());
    }
    assert_eq!(file.read(&mut check).unwrap(), 0);
    eprintln!(
        "http_capacity: file={size} bytes persisted byte-for-byte in {:?}",
        started.elapsed()
    );

    use futures_util::StreamExt;
    let parts = futures_util::stream::once(async { Ok(Bytes::from_static(GIF)) })
        .chain(blocks())
        .chain(futures_util::stream::once(async {
            Ok(Bytes::from_static(b"\0\x3b"))
        }));
    let media_bytes = GIF.len() + size + 2;
    let started = Instant::now();
    let media = json_response(
        &router,
        request("POST", IMAGES, Body::from_stream(parts)),
        200,
    )
    .await;
    assert_eq!(media["media"]["bytes"], media_bytes);
    let id = media["media"]["id"].as_str().unwrap();
    let read = uri(
        "/api/session/media",
        &[("session_id", "fixture"), ("media_id", id)],
    );
    let response = response(&router, request("GET", &read, Body::empty())).await;
    assert_eq!(
        response.headers()[header::CONTENT_LENGTH],
        media_bytes.to_string()
    );
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/gif");
    assert_eq!(response.headers()[header::ETAG], format!("\"{id}\""));
    let mut body = response.into_body();
    let mut digest = Sha256::new();
    let mut total = 0;
    while let Some(frame) = body.frame().await {
        let bytes = frame.unwrap().into_data().unwrap();
        assert!(bytes.len() <= UPLOAD_CHUNK);
        total += bytes.len();
        digest.update(bytes);
    }
    let actual = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(total, media_bytes);
    assert_eq!(actual, id);
    eprintln!(
        "http_capacity: GIF={media_bytes} bytes; write and verified download in {:?}",
        started.elapsed()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_capacity_workspace_pages_keep_exact_total_and_stable_deep_order() {
    let (dir, storage, state) = setup().await;
    let router = router(state);
    let list = dir.path().join("large-dir");
    fs::create_dir(&list).unwrap();
    const ITEMS: usize = 100_019;
    for n in (0..ITEMS).rev() {
        File::create(list.join(format!("item-{n:06}"))).unwrap();
    }
    for name in ["ß", "SS"] {
        fs::create_dir(list.join(name)).unwrap();
    }
    let cases = [
        (0, vec!["SS", "ß", "item-000000"], Some(3)),
        (
            99_999,
            vec!["item-099997", "item-099998", "item-099999"],
            Some(100_002),
        ),
        (
            100_002,
            vec!["item-100000", "item-100001", "item-100002"],
            Some(100_005),
        ),
        (100_020, vec!["item-100018"], None),
        (usize::MAX, vec![], None),
    ];
    let start = Instant::now();
    for (offset, names, next) in cases {
        let offset = offset.to_string();
        let endpoint = uri(
            "/api/workspace/list",
            &[
                ("path", list.to_str().unwrap()),
                ("offset", &offset),
                ("limit", "3"),
            ],
        );
        let value = json_response(&router, request("GET", &endpoint, Body::empty()), 200).await;
        let actual = value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, names);
        assert_eq!(value["total"], ITEMS + 2);
        assert_eq!(value["next_offset"], json!(next));
    }
    eprintln!(
        "http_capacity: exact total={}; five shallow/deep/end scans in {:?}",
        ITEMS + 2,
        start.elapsed()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_upload_and_listing_pass_old_caps_while_independent_work_is_held() {
    let (dir, storage, state) = setup().await;
    let router = router(state.clone());
    let limit = Duration::from_secs(3);
    let mut uploads = Vec::new();
    for _ in 0..5 {
        let (ready, polled) = tokio::sync::oneshot::channel();
        let body = Body::from_stream(futures_util::stream::once(async {
            let _ = ready.send(());
            std::future::pending::<io::Result<Bytes>>().await
        }));
        uploads.push(tokio::spawn(
            router.clone().oneshot(request("POST", FILES, body)),
        ));
        tokio::time::timeout(limit, polled).await.unwrap().unwrap();
    }
    let mut releases = Vec::new();
    let mut listings = Vec::new();
    for _ in 0..5 {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (ready, started) = tokio::sync::oneshot::channel();
        let dir = dir.path().to_owned();
        let work = state.clone();
        listings.push(tokio::spawn(async move {
            work.workspace_io(move || {
                let mut entries = fs::read_dir(dir).unwrap();
                assert!(entries.next().is_some());
                ready.send(()).unwrap();
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        releases.push(release);
        tokio::time::timeout(limit, started).await.unwrap().unwrap();
    }
    let file = tokio::time::timeout(
        limit,
        json_response(&router, request("POST", FILES, "independent upload"), 200),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(file["file"]["path"].as_str().unwrap()).unwrap(),
        b"independent upload"
    );
    let list = uri(
        "/api/workspace/list",
        &[("path", dir.path().to_str().unwrap())],
    );
    let listing = tokio::time::timeout(
        limit,
        json_response(&router, request("GET", &list, Body::empty()), 200),
    )
    .await
    .unwrap();
    assert!(listing["total"].as_u64().unwrap() > 0);
    let (writer, _queue) = channel(1);
    state.host.attach("sdk", writer).unwrap();
    let mut register = request(
        "POST",
        "/api/tools/register",
        r#"{"tools":[{"name":"Echo"}]}"#,
    );
    register
        .headers_mut()
        .insert("x-client-id", "sdk".parse().unwrap());
    let start = Instant::now();
    let value = tokio::time::timeout(limit, json_response(&router, register, 200))
        .await
        .unwrap();
    assert_eq!(value["registered"], json!(["sdk.Echo"]));
    let list = tokio::time::timeout(
        limit,
        json_response(&router, request("GET", "/api/tools", Body::empty()), 200),
    )
    .await
    .unwrap();
    assert_eq!(list["tools"][0]["ref"], "sdk.Echo");
    eprintln!(
        "http_capacity: control register + enumerate {:?}; held uploads=5, held listings=5",
        start.elapsed()
    );
    drop(releases);
    for list in listings {
        list.await.unwrap();
    }
    for upload in uploads {
        upload.abort();
        let _ = upload.await;
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_capacity_media_reads_the_open_inode_and_limits_length_after_growth() {
    let (dir, storage, state) = setup().await;
    let router = router(state.clone());
    let original = Bytes::from_static(b"GIF89a\x01\0\x01\0\0\0\0;");
    for sid in ["fixture", "memory"] {
        let upload = format!("/api/session/media?session_id={sid}");
        let value = json_response(&router, request("POST", &upload, original.clone()), 200).await;
        let id = value["media"]["id"].as_str().unwrap();
        let read = uri(
            "/api/session/media",
            &[("session_id", sid), ("media_id", id)],
        );
        let response = response(&router, request("GET", &read, Body::empty())).await;
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            original.len().to_string()
        );
        if sid == "fixture" {
            let session = state
                .sessions
                .resources(sid, &CancellationToken::new())
                .await
                .unwrap();
            let file = session
                .files
                .path(id, &CancellationToken::new())
                .await
                .unwrap()
                .unwrap();
            use std::io::Write;
            OpenOptions::new()
                .append(true)
                .open(&file)
                .unwrap()
                .write_all(b"new trailing bytes")
                .unwrap();
            fs::rename(&file, dir.path().join("former-object")).unwrap();
            fs::write(file, b"replacement on disk").unwrap();
        }
        assert_eq!(
            to_bytes(response.into_body(), original.len())
                .await
                .unwrap(),
            original
        );
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_cancelling_a_staged_body_leaves_no_committed_file() {
    let (dir, storage, state) = setup().await;
    let router = router(state.clone());
    let (staged, observed) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(async_stream::stream! {
        let block = Bytes::from(vec![1; UPLOAD_CHUNK]);
        for _ in 0..20 { yield Ok::<_, io::Error>(block.clone()); }
        staged.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    let upload = tokio::spawn(router.clone().oneshot(request("POST", FILES, body)));
    observed.await.unwrap();
    upload.abort();
    assert!(upload.await.unwrap_err().is_cancelled());
    assert!(!dir.path().join("sessions/fixture/files").exists());
    let file = json_response(&router, request("POST", FILES, "after-cancel"), 200).await;
    assert_eq!(
        fs::read(file["file"]["path"].as_str().unwrap()).unwrap(),
        b"after-cancel"
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_uploads_and_body_errors_leave_no_persisted_file() {
    let (dir, storage, state) = setup().await;
    let router = router(state);
    let mut declared = request("POST", FILES, Body::empty());
    declared.headers_mut().insert(
        header::CONTENT_LENGTH,
        (MAX_LARGE_BYTES + 1).to_string().parse().unwrap(),
    );
    let response = json_response(&router, declared, 400).await;
    assert!(
        response["detail"]
            .as_str()
            .unwrap()
            .contains("per-file limit")
    );

    let interrupted = Body::from_stream(futures_util::stream::iter([
        Ok(Bytes::from_static(b"partial application body")),
        Err(io::Error::from(io::ErrorKind::ConnectionReset)),
    ]));
    let response = json_response(&router, request("POST", FILES, interrupted), 400).await;
    assert_eq!(response["detail"], "cannot read request body");
    let files = dir.path().join("sessions/fixture/files");
    assert!(!files.join("data.bin").exists());
    let accepted = json_response(
        &router,
        request("POST", FILES, Body::from("complete application body")),
        200,
    )
    .await;
    let path = PathBuf::from(accepted["file"]["path"].as_str().unwrap());
    assert_eq!(fs::read(path).unwrap(), b"complete application body");
    storage.shutdown.shutdown().await.unwrap();
}

#[cfg(unix)]
#[test]
fn disk_media_probe_rejects_missing_directories_and_replaced_symlinks() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing");
    let absent = open_media(&missing).unwrap_err();
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    let directory = open_media(temp.path()).unwrap_err();
    assert_eq!(directory.status, StatusCode::CONFLICT);
    let target = temp.path().join("target");
    fs::write(&target, GIF).unwrap();
    std::os::unix::fs::symlink(target, &missing).unwrap();
    let replaced = open_media(&missing).unwrap_err();
    assert_eq!(replaced.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn shutdown_releases_a_tool_registration_still_receiving_its_body() {
    use crate::boundary::Shutdown;

    let (fixture, tools) = Fixture::integrated();
    let (writer, _queue) = channel(1);
    tools.attach("sdk", writer).unwrap();
    let (ready, polled) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(futures_util::stream::once(async {
        ready.send(()).unwrap();
        std::future::pending::<io::Result<Bytes>>().await
    }));
    let mut registration = request("POST", "/api/tools/register", body);
    registration
        .headers_mut()
        .insert("x-client-id", "sdk".parse().unwrap());
    let task = tokio::spawn(fixture.router.clone().oneshot(registration));
    tokio::time::timeout(Duration::from_secs(2), polled)
        .await
        .unwrap()
        .unwrap();
    assert!(!task.is_finished());
    tokio::time::timeout(Duration::from_secs(2), tools.shutdown())
        .await
        .unwrap()
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(tools.remote_tool_host_count(), 0);
}

#[tokio::test]
async fn workspace_routes_and_stream_steps_borrow_the_same_python_workers() {
    let (dir, storage, state) = setup().await;
    let router = router(state.clone());
    let path = dir.path().join("workspace.txt");
    fs::write(&path, b"workspace data").unwrap();
    let read = uri("/api/workspace/read", &[("path", path.to_str().unwrap())]);
    let mut download = response(&router, request("GET", &read, Body::empty()))
        .await
        .into_body();
    let mut jobs = Vec::new();
    let mut releases = Vec::new();
    for _ in 0..40 {
        let (release, hold) = std::sync::mpsc::channel();
        let (ready, entered) = tokio::sync::oneshot::channel();
        let work = state.clone();
        jobs.push(tokio::spawn(async move {
            work.workspace_io(move || {
                ready.send(()).unwrap();
                let _ = hold.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        releases.push(release);
        tokio::time::timeout(Duration::from_secs(3), entered)
            .await
            .unwrap()
            .unwrap();
    }
    let next = download.frame();
    tokio::pin!(next);
    assert!(futures_util::poll!(&mut next).is_pending());
    let independent = tokio::time::timeout(
        Duration::from_secs(3),
        response(&router, request("GET", "/api/tools", Body::empty())),
    )
    .await
    .unwrap();
    assert_eq!(independent.status(), StatusCode::OK);
    assert!(futures_util::poll!(&mut next).is_pending());
    releases.pop().unwrap().send(()).unwrap();
    let chunk = tokio::time::timeout(Duration::from_secs(3), next)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert_eq!(chunk, b"workspace data".as_slice());
    let head = tokio::time::timeout(
        Duration::from_secs(3),
        response(&router, request("HEAD", &read, Body::empty())),
    )
    .await
    .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    drop(download);
    drop(releases);
    for job in jobs {
        job.await.unwrap();
    }
    storage.shutdown.shutdown().await.unwrap();
}
