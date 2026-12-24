use super::*;

fn body(request: &str, field: &str) -> String {
    format!(r#"{{"session_id":"wire-review","request_id":"{request}","content":"é界🌱",{field}}}"#)
}

async fn send_bytes(http: &reqwest::Client, live: &LiveServer, bytes: Vec<u8>) -> (u16, Value) {
    let response = http
        .post(format!("http://{}/api/session/send", live.address))
        .header("content-type", "application/json")
        .body(bytes)
        .send()
        .await
        .unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

#[tokio::test]
async fn session_http_json_conversion_and_syntax_precede_owner_admission() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(LIMIT)
        .build()
        .unwrap();
    let ok_integer = "7".repeat(4_300);
    let large_integer = format!("{ok_integer}7");
    let at_depth = format!("{}null{}", "[".repeat(9_991), "]".repeat(9_991));
    let too_deep = format!("[{at_depth}]");
    for (key, raw, status) in [
        ("negative-edge", format!("-{ok_integer}"), 200),
        ("depth-edge", at_depth, 200),
        (
            "integers-within-decimal",
            format!("{large_integer}.1e-{large_integer}"),
            200,
        ),
        (
            "nonfinite-and-string",
            format!(r#"[NaN,Infinity,-Infinity,"{large_integer}"]"#),
            200,
        ),
        ("integer-limit", large_integer.clone(), 400),
        ("negative-integer-limit", format!("-{large_integer}"), 400),
        ("depth-limit", too_deep.clone(), 400),
        ("conversion-first", format!("[{large_integer},?]"), 400),
        ("syntax-first", format!("[?,{large_integer}]"), 422),
        ("bad-decimal", format!("{large_integer}.e0"), 400),
        ("leading-zero", format!("0{large_integer}"), 422),
        ("extra-data", format!("0}}{large_integer}"), 422),
        ("depth-before-syntax", format!("{too_deep}junk"), 400),
    ] {
        let (actual, reply) = send_bytes(
            &http,
            &live,
            body(key, &format!(r#""unknown":{raw}"#)).into_bytes(),
        )
        .await;
        assert_eq!(actual, status, "{key}: {reply}");
        match status {
            200 => assert_eq!(reply, json!({"ok":true,"request_id":key})),
            400 => assert_eq!(
                reply,
                json!({"error":"bad_request","detail":"There was an error parsing the body"})
            ),
            422 => assert_eq!(
                reply,
                json!({"error":"validation_error","detail":"JSON decode error"})
            ),
            _ => unreachable!(),
        }
    }
    {
        let posts = harness.owner.posts.lock().unwrap();
        let accepted: Vec<_> = posts
            .iter()
            .map(|msg| msg.context.request_id.as_str())
            .collect();
        assert_eq!(
            accepted,
            [
                "negative-edge",
                "depth-edge",
                "integers-within-decimal",
                "nonfinite-and-string"
            ]
        );
        assert!(posts.iter().all(|msg| msg.content == "é界🌱"));
    }
    live.close().await;
}

#[tokio::test]
async fn session_http_json_byte_encodings_preserve_content_and_reject_invalid_scalars() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(LIMIT)
        .build()
        .unwrap();
    let text = body("unicode", r#""\ud800":true"#);
    let mut encodings = vec![
        text.as_bytes().to_vec(),
        [b"\xef\xbb\xbf", text.as_bytes()].concat(),
    ];
    for (little, bom) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut utf16 = Vec::new();
        let mut utf32 = Vec::new();
        if bom {
            utf16.extend(if little { [0xff, 0xfe] } else { [0xfe, 0xff] });
            utf32.extend(if little {
                [0xff, 0xfe, 0, 0]
            } else {
                [0, 0, 0xfe, 0xff]
            });
        }
        for unit in text.encode_utf16() {
            utf16.extend(if little {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        for scalar in text.chars().map(u32::from) {
            utf32.extend(if little {
                scalar.to_le_bytes()
            } else {
                scalar.to_be_bytes()
            });
        }
        encodings.extend([utf16, utf32]);
    }
    for bytes in encodings {
        assert_eq!(
            send_bytes(&http, &live, bytes).await,
            (200, json!({"ok":true,"request_id":"unicode"}))
        );
    }
    let unpaired = body("surrogate-pass", r#""unknown":"SURROGATE""#);
    let raw = unpaired.replace("SURROGATE", "");
    let offset = raw.find(r#""unknown":""#).unwrap() + r#""unknown":""#.len();
    let bytes = [
        &raw.as_bytes()[..offset],
        b"\xed\xa0\x80",
        &raw.as_bytes()[offset..],
    ]
    .concat();
    assert_eq!(send_bytes(&http, &live, bytes).await.0, 200);
    for bytes in [
        b"{\"unknown\":\"\xff\"}".to_vec(),
        b"\xff\xfe{".to_vec(),
        b"\xff\xfe\0\0\0\0\x11\0".to_vec(),
    ] {
        assert_eq!(
            send_bytes(&http, &live, bytes).await,
            (
                400,
                json!({"error":"bad_request","detail":"There was an error parsing the body"})
            )
        );
    }
    {
        let posts = harness.owner.posts.lock().unwrap();
        assert_eq!(posts.len(), 11);
        assert!(posts.iter().all(|msg| msg.content == "é界🌱"));
    }
    live.close().await;
}
