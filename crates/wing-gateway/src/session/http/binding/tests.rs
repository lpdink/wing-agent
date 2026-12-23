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
fn session_http_ordinary_binding_fences_have_bounded_lifetime() {
    let bindings = Arc::new(Bindings::default());
    let closed = CancellationToken::new();
    let pending: Vec<_> = (0..MAX_PENDING)
        .map(|_| bindings.begin("held", true, &closed).unwrap())
        .collect();
    assert!(bindings.begin("extra", true, &closed).is_err());
    drop(pending);

    let oldest = bindings.begin("held", true, &closed).unwrap();
    for n in 0..=MAX_FENCES {
        let sid = format!("sid-{n}");
        assert!(
            bindings
                .begin(&sid, false, &closed)
                .unwrap()
                .apply(&sid, false, || Ok(()))
                .unwrap()
        );
    }
    assert!(oldest.cancel.is_cancelled());
    assert!(bindings.ordinary.lock().unwrap().applied.is_empty());
    assert!(
        !oldest
            .apply("held", true, || panic!("expired change applied"))
            .unwrap()
    );
}
