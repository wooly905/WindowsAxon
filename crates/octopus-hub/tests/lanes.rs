use octopus_mesh::{
    central::{Frame, HubConnection},
    protocol::{Envelope, Register, decode_binary_chunk, encode_binary_chunk},
};
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

async fn frame(connection: &mut HubConnection) -> Frame {
    tokio::time::timeout(Duration::from_secs(5), connection.receive())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn message(connection: &mut HubConnection, kind: &str) -> Envelope {
    loop {
        if let Frame::Envelope(envelope) = frame(connection).await
            && envelope.kind == kind
        {
            return envelope;
        }
    }
}

#[tokio::test]
async fn persisted_hub_keeps_known_nodes_across_restarts() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("known-nodes.json");
    for name in ["before-restart", "after-restart"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/ws", listener.local_addr().unwrap());
        let router = octopus_hub::persistent_router(None, file.clone()).unwrap();
        let hub = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let (mut node, registered) = HubConnection::connect(
            &endpoint,
            None,
            &Register {
                node_name: name.into(),
                node_id: None,
                capabilities: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(registered.presence.peers, [name]);
        assert!(
            registered
                .presence
                .known_nodes
                .unwrap()
                .iter()
                .any(|node| node == "before-restart")
        );
        node.send(
            Envelope::new(
                "rpc_request",
                &json!({
                    "correlationId":"check","targetNode":"absent","topic":"test","hopCount":1
                }),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            message(&mut node, "rpc_response").await.payload["isTransient"],
            true
        );
        node.close().await.unwrap();
        hub.abort();
        let _ = hub.await;
    }
}

#[tokio::test]
async fn routes_chunks_and_successful_close_on_the_matching_lane_and_fails_lost_lanes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/ws", listener.local_addr().unwrap());
    let hub = tokio::spawn(async {
        axum::serve(listener, octopus_hub::router(None))
            .await
            .unwrap()
    });
    let (mut a, registered) = HubConnection::connect(
        &endpoint,
        None,
        &Register {
            node_name: "a".into(),
            node_id: Some("id-a".into()),
            capabilities: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(registered.features.unwrap(), ["stream-lanes"]);
    let (mut b, _) = HubConnection::connect(
        &endpoint,
        None,
        &Register {
            node_name: "b".into(),
            node_id: Some("id-b".into()),
            capabilities: None,
        },
    )
    .await
    .unwrap();
    assert!(
        HubConnection::attach_lane(&endpoint, None, "a", "wrong-id", 1)
            .await
            .is_err()
    );
    let mut source = HubConnection::attach_lane(&endpoint, None, "a", "id-a", 1)
        .await
        .unwrap();
    let mut target = HubConnection::attach_lane(&endpoint, None, "b", "id-b", 1)
        .await
        .unwrap();

    for disconnect in [false, true] {
        let id = Uuid::new_v4();
        let stream = id.simple().to_string();
        a.send(Envelope::new("stream_open", &json!({
            "streamId":stream,"callerNode":"a","targetNode":"b","topic":"file.transfer","metadata":{},"hopCount":1
        })).unwrap()).await.unwrap();
        message(&mut b, "stream_open").await;
        b.send(
            Envelope::new(
                "stream_accept",
                &json!({"streamId":stream,"accepted":true,"metadata":{}}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        message(&mut a, "stream_accept").await;
        source
            .send_binary(encode_binary_chunk(id, 0, b"sample").into())
            .await
            .unwrap();
        let Frame::Binary(bytes) = frame(&mut target).await else {
            panic!("Expected binary chunk on lane 1.")
        };
        assert_eq!(
            decode_binary_chunk(&bytes),
            Some((stream.clone(), 0, b"sample".as_slice()))
        );
        if disconnect {
            drop(target);
            assert_eq!(
                message(&mut a, "stream_close").await.payload["success"],
                false
            );
            assert_eq!(
                message(&mut b, "stream_close").await.payload["success"],
                false
            );
            break;
        }
        let close = || {
            Envelope::new(
                "stream_close",
                &json!({"streamId":stream,"success":true,"metadata":{}}),
            )
            .unwrap()
        };
        source.send(close()).await.unwrap();
        assert_eq!(
            message(&mut target, "stream_close").await.payload["success"],
            true
        );
        b.send(close()).await.unwrap();
        assert_eq!(
            message(&mut a, "stream_close").await.payload["success"],
            true
        );
    }
    hub.abort();
}
