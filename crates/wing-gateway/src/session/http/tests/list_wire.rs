use super::*;

const SOFT_BYTES: usize = 8 * 1024 * 1024;
const NAME_HEAD: &str = "\u{7f}é🌱";

fn set_row(owner: &Owner, id: &str, size: usize, seq: u64) {
    let skeleton = json!({
        "type":"session_list_changed", "generation":1, "seq":seq,
        "upsert":[{"id":id,"name":NAME_HEAD,"status":"idle","tags":[],
                    "parent_session_id":null,"sort_time":7.5}],
        "remove":[],
    });
    let utf8_len = serde_json::to_vec(&skeleton).unwrap().len();
    let escape_extra = "\u{7f}\\u00e9\\ud83c\\udf31".len() - NAME_HEAD.len();
    let name = NAME_HEAD.to_owned() + &"x".repeat(size - utf8_len - escape_extra);
    owner.rows.lock().unwrap().insert(id.to_owned(), 7.5);
    owner.row_names.lock().unwrap().insert(id.to_owned(), name);
}

#[tokio::test]
async fn session_http_list_actual_frame_bytes_include_literal_del() {
    let owner = Arc::new(Owner::default());
    let (ws, registry) = crate::platform::ws::new(crate::platform::ws::Dependencies {
        authenticate: Arc::new(|_, _| Ok(false)),
        sessions: Some(owner.clone()),
        tool_hosts: None,
    });
    let live = LiveServer::start_app(routes(owner.clone(), registry).merge(ws)).await;
    let (mut peer, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/ws?client_id=list", live.address))
            .await
            .unwrap();
    let hello = peer.next().await.unwrap().unwrap();
    let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
    let token = hello["session_list_token"].as_str().unwrap();
    let bind = |generation| {
        let live = &live;
        async move {
            live.call(
                Method::POST,
                "list/subscribe",
                Some(&json!({"generation":generation,"token":token}).to_string()),
                Some("list"),
            )
            .await
        }
    };
    assert_eq!(bind(1).await.0, 200);

    set_row(&owner, "exact", SOFT_BYTES, 1);
    owner
        .list_changes
        .send(Notice::Sid("exact".into()))
        .unwrap();
    let exact = timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap();
    let text = exact.to_text().unwrap();
    assert_eq!(text.len(), SOFT_BYTES, "received {:?}", text.get(..100));
    assert!(text.contains("\u{7f}\\u00e9\\ud83c\\udf31"));
    let exact: Value = serde_json::from_str(text).unwrap();
    assert_eq!(exact["seq"], 1);
    assert_eq!(exact["upsert"][0]["id"], "exact");
    assert!(
        exact["upsert"][0]["name"]
            .as_str()
            .unwrap()
            .starts_with(NAME_HEAD)
    );

    set_row(&owner, "overflow", SOFT_BYTES + 1, 3);
    owner.rows.lock().unwrap().insert("prefix".into(), 7.5);
    for sid in ["prefix", "overflow"] {
        owner.list_changes.send(Notice::Sid(sid.into())).unwrap();
    }
    let prefix = timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap();
    let prefix: Value = serde_json::from_str(prefix.to_text().unwrap()).unwrap();
    assert_eq!(prefix["seq"], 2);
    assert_eq!(prefix["upsert"].as_array().unwrap().len(), 1);
    assert_eq!(prefix["upsert"][0]["id"], "prefix");
    let reset = timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(reset.to_text().unwrap()).unwrap(),
        json!({"type":"session_list_reset","generation":1,"seq":3})
    );
    assert_eq!(bind(2).await.0, 200);
    owner
        .list_changes
        .send(Notice::Sid("prefix".into()))
        .unwrap();
    let later = timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap();
    let later: Value = serde_json::from_str(later.to_text().unwrap()).unwrap();
    assert_eq!(later["type"], "session_list_changed");
    assert_eq!(later["generation"], 2);
    assert_eq!(later["seq"], 1);
    peer.close(None).await.unwrap();
    live.close().await;
}
