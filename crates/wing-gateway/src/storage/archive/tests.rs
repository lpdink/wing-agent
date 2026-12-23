use super::*;
use crate::boundary::storage::SessionStore;
use crate::storage::{executor::Jobs, session::Store};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn prepared_archive_cannot_install_into_a_restored_session() {
    let root = tempfile::tempdir().unwrap();
    let token = CancellationToken::new();
    let jobs = Arc::new(Jobs::new(token.clone()));
    let store = Store::new(Some(root.path().to_owned()), jobs.clone());
    let session = store.claim("race", &token).await.unwrap();
    let log = store.open_log(&session, &token).await.unwrap();
    let row = json!({"role":"user", "content":"λ".repeat(10_000)});
    log.append(vec![row.as_object().unwrap().clone()], &token)
        .await
        .unwrap();
    let raw = fs::read(root.path().join("race/history.jsonl")).unwrap();
    store.archive("race", &token).await.unwrap();
    let archive = root.path().join(".archive/race");
    let candidate = Candidate::open(archive.clone()).unwrap().unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        prepare(candidate, token.clone(), cancelled)
            .err()
            .unwrap()
            .kind,
        crate::boundary::ErrorKind::Cancelled
    );
    let candidate = Candidate::open(archive).unwrap().unwrap();
    let staged = prepare(candidate, token.clone(), token.clone())
        .unwrap()
        .unwrap();
    store.restore("race", &token).await.unwrap();
    assert_eq!(install(staged).unwrap(), (0, 0));
    assert_eq!(
        fs::read(root.path().join("race/history.jsonl")).unwrap(),
        raw
    );
    assert_eq!(
        fs::read_dir(root.path().join(".archive/.compress"))
            .unwrap()
            .count(),
        0
    );
    crate::boundary::Shutdown::shutdown(&*jobs).await.unwrap();
}
