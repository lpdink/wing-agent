use super::*;

#[tokio::test]
async fn session_http_connection_binding_state_removes_only_closed_instance() {
    let table: Arc<Table> = Arc::default();
    let key = |instance| ConnectionKey {
        client_id: "client".to_owned(),
        instance,
    };
    let old = key(uuid::Uuid::new_v4());
    let current = key(uuid::Uuid::new_v4());
    for key in [&old, &current] {
        table.lock().unwrap().insert(key.clone(), Arc::default());
    }
    let closed = CancellationToken::new();
    closed.cancel();
    reap(
        Arc::downgrade(&table),
        old.clone(),
        closed,
        CancellationToken::new(),
    )
    .await;
    assert!(!table.lock().unwrap().contains_key(&old));
    assert!(table.lock().unwrap().contains_key(&current));
}

#[test]
fn session_http_ordinary_binding_fences_follow_unresolved_changes() {
    let bindings = Arc::new(Bindings::default());
    let closed = CancellationToken::new();
    let pending: Vec<_> = (0..65)
        .map(|_| bindings.begin("held", true, &closed))
        .collect();
    assert_eq!(bindings.ordinary.lock().unwrap().pending.len(), 65);
    drop(pending);
    assert!(bindings.ordinary.lock().unwrap().pending.is_empty());

    let independent = bindings.begin("held", true, &closed);
    let stale_alias = bindings.begin("alias", true, &closed);
    for n in 0..257 {
        let sid = format!("sid-{n}");
        assert!(
            bindings
                .begin(&sid, false, &closed)
                .apply(&sid, false, || Ok(()))
                .unwrap()
        );
    }
    assert!(!independent.cancel.is_cancelled());
    assert!(!stale_alias.cancel.is_cancelled());
    assert_eq!(bindings.ordinary.lock().unwrap().applied.len(), 257);
    assert!(independent.apply("held", true, || Ok(())).unwrap());
    assert!(
        !stale_alias
            .apply("sid-0", true, || panic!("obsolete change applied"))
            .unwrap()
    );
    assert!(bindings.ordinary.lock().unwrap().applied.is_empty());
}
