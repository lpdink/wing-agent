use std::{path::Path, process::Command};

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::{config, storage};

use super::{database::observation, *};

const CHILD: &str = "WING_TEST_PROVIDER_CONFIG_STORAGE_CHILD";

fn provider_entry(name: &str, address: String, key: &str) -> Value {
    json!({"name":name,"base_url":address,"api_key":key,"max_connections":1,"max_retries":0,
        "models":[{"id":format!("{name}-alias"),"name":format!("{name}-model"),"capabilities":{"vision":true}}]})
}

async fn save_config(path: &Path, providers: Vec<Value>) {
    let value = json!({"providers":providers,"agents":[{"name":"default","model":"main-alias","tools":[]}],"commands":{"paths":[]}});
    tokio::fs::write(path, serde_json::to_vec_pretty(&value).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn provider_real_config_storage_seam() {
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        for folder in ["home", "wing/core", "sessions", "tmp"] {
            std::fs::create_dir_all(root.path().join(folder)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .current_dir(root.path())
            .env(CHILD, root.path())
            .env("HOME", root.path().join("home"))
            .env("WING_HOME", root.path().join("wing"))
            .env("WING_SESSIONS_PATH", root.path().join("sessions"))
            .env("TMPDIR", root.path().join("tmp"))
            .args([
                "--exact",
                "provider::tests::seam::provider_real_config_storage_seam",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os(CHILD).unwrap());
    assert_eq!(std::env::current_dir().unwrap(), root);
    let config_path = root.join("wing/core/config.yaml");
    let gate = Arc::new(Notify::new());
    let mut stalled = final_text("old active");
    stalled.before_headers = Some(gate.clone());
    let mut old = Server::start([
        stalled,
        final_text("old queued"),
        final_text("leased before reload"),
    ])
    .await;
    let mut removed = Server::start([final_text("resident"), final_text("still resident")]).await;
    let mut fresh = Server::start([Reply::sse([
        delta(json!({"content":"with media"})), stop("stop"), event(json!({"usage":{"prompt_tokens":20,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":10}}})),
        "data: [DONE]\n\n".into(),
    ])]).await;
    let extra = provider_entry("extra", fresh.url("/extra/v1"), "extra-test-key");
    save_config(
        &config_path,
        vec![
            provider_entry("main", old.url("/original/v1?route=old-only#local"), SECRET),
            provider_entry(
                "removed",
                removed.url("/resident/v1?route=resident-only#local"),
                SECRET,
            ),
        ],
    )
    .await;
    let boot = config::boot().await.unwrap();
    assert_eq!(boot.mode, config::BootMode::Normal);
    assert_eq!(boot.paths.sessions, root.join("sessions"));
    let first = boot.service.current().unwrap();
    let model = first.model("main-alias").unwrap();
    let removed_model = first.model("removed-alias").unwrap();
    assert!(Arc::ptr_eq(
        &boot.source.snapshot().unwrap(),
        &(first.clone() as Arc<dyn ConfigSnapshot>)
    ));
    let provider = new_with_admin(first.clone(), first.generation(), None);
    let port = provider.managed();
    let cancel = CancellationToken::new();
    let store = storage::open(boot.paths.clone(), cancel.child_token())
        .await
        .unwrap();
    let session = store.file.claim("provider-seam", &cancel).await.unwrap();
    store
        .file
        .save_metadata(&session, Document::new(), &cancel)
        .await
        .unwrap();
    let files = store.file.files(&session, &cancel).await.unwrap();
    let image = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/lFcAAAAASUVORK5CYII=").unwrap();
    let media_id: String = Sha256::digest(&image)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    files
        .write_media(&media_id, Bytes::copy_from_slice(&image), &cancel)
        .await
        .unwrap();
    assert!(
        files
            .path(&media_id, &cancel)
            .await
            .unwrap()
            .unwrap()
            .starts_with(&boot.paths.sessions)
    );

    let mut req = request(&removed_model.model_name, vec![]);
    req.model = removed_model.clone();
    completed(&mut start(&port, req, cancel.clone()).await).await;
    assert_eq!(
        removed.seen().await.path,
        "/resident/v1/chat/completions?route=resident-only"
    );
    let lease = provider.lease_model(&model, &cancel).await.unwrap();
    assert_eq!(lease.view().generation, Some(first.generation()));
    assert!(lease.view().base_url.ends_with("/original/v1"));
    assert_eq!(lease.view().retry_policy.max_retries.as_u64().unwrap(), 0);
    let make = || {
        let mut req = request(&model.model_name, vec![]);
        req.model = model.clone();
        req
    };
    let mut active = start(&port, make(), cancel.clone()).await;
    assert_eq!(
        old.seen().await.path,
        "/original/v1/chat/completions?route=old-only"
    );
    let mut queued = start(&port, make(), cancel.clone()).await;
    assert_eq!(provider.inflight()["main"], 2);
    assert!(old.seen.try_recv().is_err());

    let rejected = provider_entry("bad", fresh.url("/bad/v1"), "invalid\nheader");
    save_config(
        &config_path,
        vec![provider_entry("main", fresh.url("/v1"), SECRET), rejected],
    )
    .await;
    let reload = boot.service.reload().await.unwrap();
    assert!(reload.results[0].ok);
    assert!(reload.results[1].ok);
    assert_eq!(reload.results[2].name, "provider");
    assert!(!reload.results[2].ok);
    assert_eq!(
        reload.results[2].detail.as_deref(),
        Some("configuration step has no runtime owner")
    );
    let invalid = boot.service.current().unwrap();
    assert!(invalid.generation() > first.generation());
    let failure = provider
        .prepare_reload(first.generation(), invalid.generation(), invalid, &cancel)
        .await
        .err()
        .unwrap();
    assert_eq!(failure.kind, ErrorKind::InvalidInput);
    assert!(!failure.detail.contains("invalid\nheader"));
    assert_eq!(
        provider
            .inflight()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["main", "removed"]
    );
    assert!(Arc::ptr_eq(
        provider.registry.lock().unwrap().current.as_ref().unwrap(),
        &(first.clone() as Arc<dyn ConfigSnapshot>)
    ));

    let mut replacement = provider_entry(
        "main",
        fresh.url("/replacement/v1?route=new-only#local"),
        "new-synthetic-key",
    );
    replacement["models"][0]["name"] = json!("main-renamed");
    replacement["max_retries"] = json!(1);
    save_config(&config_path, vec![replacement, extra]).await;
    let reload = boot.service.reload().await.unwrap();
    assert!(reload.results[0].ok);
    assert!(reload.results[1].ok);
    assert_eq!(reload.results[2].name, "provider");
    assert!(!reload.results[2].ok);
    assert_eq!(
        reload.results[2].detail.as_deref(),
        Some("configuration step has no runtime owner")
    );
    let candidate = boot.service.current().unwrap();
    let ticket = provider
        .prepare_reload(
            first.generation(),
            candidate.generation(),
            candidate.clone(),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(provider.inflight()["main"], 2);
    assert_eq!(ticket.commit().unwrap(), 2);
    assert_eq!(provider.inflight()["main"], 2);
    assert_eq!(provider.inflight()["extra"], 0);
    assert!(candidate.provider("removed").is_err());
    assert_eq!(
        provider
            .retry_policy("removed")
            .unwrap()
            .max_retries
            .as_u64()
            .unwrap(),
        0
    );
    assert_eq!(
        provider
            .retry_policy("extra")
            .unwrap()
            .delay_after(1)
            .unwrap(),
        3.0
    );
    let mut req = request(
        "main-model",
        vec![user(
            "image",
            "please view",
            vec![MediaRef {
                id: media_id,
                mime: "image/png".into(),
                bytes: image.len() as i64,
                width: 1,
                height: 1,
                name: None,
            }],
        )],
    );
    req.model = candidate.model("main-alias").unwrap();
    req.session_id = Some(session.id.clone());
    req.media = Some(files.clone());
    let (blocks, usage, _, parts) = completed(&mut start(&port, req, cancel.clone()).await).await;
    assert!(matches!(&blocks[0], ContentBlock::Text(text) if text == "with media"));
    assert_eq!((usage.prompt_tokens, usage.cached_tokens), (20, 10));
    let fresh_req = fresh.seen().await;
    assert_eq!(
        fresh_req.path,
        "/replacement/v1/chat/completions?route=new-only"
    );
    assert_eq!(
        fresh_req.headers["authorization"],
        "Bearer new-synthetic-key"
    );
    assert_eq!(fresh_req.body["prompt_cache_key"], session.id);
    assert_eq!(fresh_req.body["model"], "main-renamed");
    let image_url = fresh_req.body["messages"][0]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(image_url.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap(),
        image
    );

    let mut req = request(&removed_model.model_name, vec![]);
    req.model = removed_model;
    assert!(
        matches!(&completed(&mut start(&port, req, cancel.clone()).await).await.0[0], ContentBlock::Text(text) if text == "still resident")
    );
    assert_eq!(
        removed.seen().await.path,
        "/resident/v1/chat/completions?route=resident-only"
    );
    gate.notify_one();
    assert!(
        matches!(&completed(&mut active).await.0[0], ContentBlock::Text(text) if text == "old active")
    );
    assert!(
        matches!(&completed(&mut queued).await.0[0], ContentBlock::Text(text) if text == "old queued")
    );
    assert_eq!(
        old.seen().await.headers["authorization"],
        format!("Bearer {SECRET}")
    );
    let resident = provider.provider_view("removed").unwrap();
    assert_eq!(resident.generation, Some(first.generation()));
    assert!(resident.base_url.ends_with("/resident/v1"));
    assert_eq!(
        provider.provider_view("main").unwrap().generation,
        Some(candidate.generation())
    );
    assert_eq!(
        provider
            .provider_view("main")
            .unwrap()
            .retry_policy
            .max_retries
            .as_u64()
            .unwrap(),
        1
    );
    let mut leased = lease
        .generate_observed(make(), Some("seam-lease".into()), cancel.clone())
        .await
        .unwrap();
    let mut completions = 0;
    while let Some(frame) = timeout(WAIT, leased.frames.next()).await.unwrap() {
        if let ProviderFrame::Model(ModelFrame::Completed { blocks, .. }) = frame.unwrap() {
            assert!(
                matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == "leased before reload")
            );
            completions += 1;
        }
    }
    assert_eq!(completions, 1);
    let seen = old.seen().await;
    assert_eq!(seen.path, "/original/v1/chat/completions?route=old-only");
    assert_eq!(seen.headers["authorization"], format!("Bearer {SECRET}"));
    assert_eq!(seen.body["model"], "main-model");
    assert!(provider.inflight().values().all(|&count| count == 0));

    let ledger = cache_ledger(store.db.clone());
    let write = || {
        observation(
            &session.id,
            "main",
            parts.clone(),
            usage.prompt_tokens,
            usage.cached_tokens,
        )
    };
    assert_eq!(
        ledger.record(write(), &cancel).await.unwrap().unwrap()["verdict"],
        "cold"
    );
    store.db.execute(Box::new(|conn| {
        conn.execute_batch("CREATE TRIGGER provider_seam_failure BEFORE INSERT ON cache_call BEGIN SELECT RAISE(ABORT,'provider test'); END;")
            .map_err(|error| GatewayError::new(ErrorKind::Internal, error.to_string()))
    }), &cancel).await.unwrap();
    assert!(ledger.record(write(), &cancel).await.is_err());
    assert_eq!(
        ledger.report(&session.id, 2, &cancel).await.unwrap()["summary"]["calls"],
        1
    );
    store.db.execute(Box::new(|conn| {
        conn.execute_batch("DROP TRIGGER provider_seam_failure; PRAGMA foreign_keys=ON;
            CREATE TABLE seam_parent(id INTEGER PRIMARY KEY);
            CREATE TABLE seam_child(parent INTEGER REFERENCES seam_parent(id) DEFERRABLE INITIALLY DEFERRED);
            CREATE TRIGGER seam_commit_failure AFTER INSERT ON cache_call BEGIN INSERT INTO seam_child VALUES(1); END;")
            .map_err(|error| GatewayError::new(ErrorKind::Internal,error.to_string()))
    }), &cancel).await.unwrap();
    assert!(ledger.record(write(), &cancel).await.is_err());
    assert_eq!(
        ledger.report(&session.id, 2, &cancel).await.unwrap()["summary"]["calls"],
        1
    );
    store
        .db
        .execute(
            Box::new(|conn| {
                conn.execute_batch("DROP TRIGGER seam_commit_failure")
                    .unwrap();
                conn.commit_hook(Some(|| true)).unwrap();
                Ok(())
            }),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        ledger.record(write(), &cancel).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    store
        .db
        .execute(
            Box::new(|conn| {
                conn.commit_hook(None::<fn() -> bool>).unwrap();
                Ok(())
            }),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        ledger.report(&session.id, 2, &cancel).await.unwrap()["summary"]["calls"],
        1
    );
    provider.shutdown().await.unwrap();
    store.shutdown.shutdown().await.unwrap();
    assert!(ledger.report(&session.id, 2, &cancel).await.is_err());
    let reopened = rusqlite::Connection::open(boot.paths.core.join("wing.db")).unwrap();
    let rows: u64 = reopened
        .query_row("SELECT count(*) FROM cache_call", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap() as u64;
    assert_eq!(rows, 1);
    println!(
        "ConfigService generations, two retained pools, real S2 media/SQLite WAL, confirmed rollback and shutdown verified"
    );
}
