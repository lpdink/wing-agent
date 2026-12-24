use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    net::TcpListener,
    time::sleep,
};

use super::*;

#[tokio::test]
async fn upstream_rejects_invalid_upgrade_accept_and_subprotocol() {
    for fields in [
        "Sec-WebSocket-Accept: another\r\n",
        "Sec-WebSocket-Protocol: wrong\r\n",
        "Upgrade: other\r\n",
        "Connection: invalid token\r\n",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            port: listener.local_addr().unwrap().port(),
            timeout: Duration::from_secs(2),
            authorization: None,
            stop: CancellationToken::new(),
            http: transport::ProxyClient::new(),
        };
        let fixed_key = "dGhlIHNhbXBsZSBub25jZQ==";
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {}\r\n{fields}\r\n",
                derive_accept_key(fixed_key.as_bytes())
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let request = Request::builder()
            .uri("/ws")
            .header(header::HOST, "example.test")
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_KEY, fixed_key)
            .header(header::SEC_WEBSOCKET_PROTOCOL, "right")
            .body(Body::empty())
            .unwrap();
        let err = timeout(Duration::from_secs(3), open(request, &target))
            .await
            .unwrap()
            .err()
            .unwrap();
        assert!(err.to_string().contains(if fields.contains("Protocol") {
            "unoffered"
        } else {
            "Invalid WebSocket"
        }));
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn empty_close_normalizes_and_bridge_waits_for_delayed_peer_ack() {
    let (local, gateway_local) = duplex(4096);
    let (gateway_remote, remote) = duplex(4096);
    let mut local = WebSocketStream::from_raw_socket(local, Role::Client, None).await;
    let mut remote = WebSocketStream::from_raw_socket(remote, Role::Server, None).await;
    let job = tokio::spawn(async move {
        let tokens = CancellationToken::new();
        bridge(gateway_local, gateway_remote, &tokens, &tokens).await;
    });
    local.send(Message::Close(None)).await.unwrap();
    let message = timeout(Duration::from_secs(2), remote.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message, close(CloseCode::Normal, ""));
    sleep(Duration::from_millis(80)).await;
    assert!(
        !job.is_finished(),
        "bridge dropped the peer prior to its close acknowledgement"
    );
    let _ = remote.flush().await;
    timeout(Duration::from_millis(400), job)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn websocket_resume_delivers_backpressured_payload_in_both_directions() {
    for local_stalled in [true, false] {
        let (local, gateway_local) = duplex(if local_stalled { 128 } else { 8192 });
        let (gateway_remote, remote) = duplex(if local_stalled { 8192 } else { 128 });
        let local = WebSocketStream::from_raw_socket(local, Role::Client, None).await;
        let remote = WebSocketStream::from_raw_socket(remote, Role::Server, None).await;
        let stop = CancellationToken::new();
        let mut bridge = Box::pin(bridge(gateway_local, gateway_remote, &stop, &stop));
        let (mut sender, mut receiver) = if local_stalled {
            (remote, local)
        } else {
            (local, remote)
        };
        let messages = [
            Message::Binary(vec![42; 4096].into()),
            Message::Text("after backpressure".into()),
        ];
        for message in &messages {
            sender.send(message.clone()).await.unwrap();
        }
        assert!(futures_util::poll!(&mut bridge).is_pending());
        assert!(timeout(Duration::from_secs(16), &mut bridge).await.is_err());
        for message in messages {
            tokio::select! {
                biased;
                () = &mut bridge => panic!("bridge closed a stalled connection"),
                received = receiver.next() => assert_eq!(received.unwrap().unwrap(), message),
            }
        }
        stop.cancel();
        let ((), local, remote) = tokio::join!(bridge, sender.next(), receiver.next());
        assert!(local.unwrap().unwrap().is_close());
        assert!(remote.unwrap().unwrap().is_close());
    }
}

#[tokio::test]
async fn fragmented_client_message_over_16_mib_closes_with_1009() {
    use tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };
    let (local, gateway_local) = duplex(16 * 1024);
    let (gateway_remote, remote) = duplex(4096);
    let mut local = WebSocketStream::from_raw_socket(local, Role::Client, None).await;
    let mut remote = WebSocketStream::from_raw_socket(remote, Role::Server, None).await;
    let stop = CancellationToken::new();
    let clients = async {
        for (opcode, size, last) in [
            (Data::Binary, MAX_MESSAGE / 2, false),
            (Data::Continue, MAX_MESSAGE / 2, false),
            (Data::Continue, 1, true),
        ] {
            local
                .send(Message::Frame(Frame::message(
                    vec![b'x'; size],
                    OpCode::Data(opcode),
                    last,
                )))
                .await
                .unwrap();
        }
        let (local_msg, remote_msg) = tokio::join!(local.next(), remote.next());
        assert_eq!(
            local_msg.unwrap().unwrap(),
            close(CloseCode::Size, "Message exceeds 16 MiB")
        );
        assert_eq!(remote_msg.unwrap().unwrap(), close(CloseCode::Normal, ""));
    };
    timeout(Duration::from_secs(10), async {
        tokio::join!(bridge(gateway_local, gateway_remote, &stop, &stop), clients);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn same_read_pong_is_observed_before_backpressured_data_and_close() {
    let (mut upstream, source) = duplex(8192);
    let (target, downstream) = duplex(128);
    let source = Peer::new(
        WebSocketStream::from_raw_socket(
            ReceiveBatch::new(source),
            Role::Client,
            Some(configuration(None)),
        )
        .await,
    );
    let target = Peer::new(
        WebSocketStream::from_raw_socket(
            ReceiveBatch::new(target),
            Role::Server,
            Some(configuration(Some(MAX_MESSAGE))),
        )
        .await,
    );
    let mut downstream = WebSocketStream::from_raw_socket(downstream, Role::Client, None).await;
    source.probe.send_replace(Some(Probe {
        payload: bytes::Bytes::from_static(b"ping"),
        answered: false,
    }));
    let mut wire = vec![0x82, 126, 0x10, 0x00];
    wire.extend_from_slice(&[42; 4096]);
    wire.extend_from_slice(b"\x8a\x04ping\x88\x02\x03\xe8");
    upstream.write_all(&wire).await.unwrap();

    let mut relay = std::pin::pin!(relay(&source, &target));
    assert!(futures_util::poll!(&mut relay).is_pending());
    assert!(source.probe.borrow().as_ref().unwrap().answered);
    let (end, data) = tokio::join!(&mut relay, downstream.next());
    assert!(matches!(end, End::Close(Some(frame)) if frame.code == CloseCode::Normal));
    assert_eq!(data.unwrap().unwrap().into_data().as_ref(), &[42; 4096]);
}
