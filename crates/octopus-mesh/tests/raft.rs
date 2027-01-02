use octopus_mesh::{
    peer::{PairKey, PeerNode},
    raft::{Membership, Node, Role, Voter},
};
use serde_json::json;
use std::{
    io::Write,
    net::{Ipv4Addr, UdpSocket},
    time::Duration,
};

#[test]
fn durable_vote_commit_and_torn_wal_tail_recover() {
    let folder = tempfile::tempdir().unwrap();
    let voters = vec!["a".into()];
    let config = Membership::new("fixture", "a", &voters).unwrap();
    let mut voter = Voter::open(config.clone(), folder.path(), 500, 100).unwrap();
    voter.tick(500).unwrap();
    assert!(voter.ready());
    let committed = voter.propose("publish".into(), "fixture".into()).unwrap();
    assert_eq!(committed.committed[0].index, 2);
    let state = voter.state().clone();
    assert!(Voter::open(config.clone(), folder.path(), 500, 100).is_err());
    drop(voter);
    let path = folder.path().join("raft.wal");
    let good_length = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[1, 0])
        .unwrap();
    let recovered = Voter::open(config.clone(), folder.path(), 500, 100).unwrap();
    assert_eq!(recovered.state(), &state);
    assert_eq!(recovered.role(), Role::Follower);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), good_length);
    drop(recovered);
    let other = Membership::new("other", "a", &voters).unwrap();
    assert!(Voter::open(other, folder.path(), 500, 100).is_err());
    std::fs::rename(&path, folder.path().join("raft.wal.bak")).unwrap();
    assert!(Voter::open(config, folder.path(), 500, 100).is_err());
    assert!(
        !path.exists(),
        "Raft must preserve the backup instead of opening a new WAL"
    );
}

#[tokio::test]
async fn p2p_raft_commits_with_quorum_and_elects_a_replacement_after_leader_shutdown() {
    tokio::time::timeout(Duration::from_secs(25), exchange())
        .await
        .unwrap();
}

async fn exchange() {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let voters = vec![
        "raft-a".to_string(),
        "raft-b".to_string(),
        "raft-c".to_string(),
    ];
    let folder = tempfile::tempdir().unwrap();
    let mut nodes = Vec::new();
    for (index, name) in voters.iter().enumerate() {
        let voter = Voter::open(
            Membership::new("fixture", name, &voters).unwrap(),
            &folder.path().join(name),
            1400 + index as u64 * 650,
            150,
        )
        .unwrap();
        let peer = PeerNode::start_as(
            name,
            name.clone(),
            PairKey::new("raft test fixture").unwrap(),
            port,
            Ipv4Addr::LOCALHOST,
            vec![],
        )
        .await
        .unwrap();
        nodes.push(Node::start(peer, voter).unwrap());
    }
    let index = wait_leader(&nodes).await;
    let follower = (index + 1) % voters.len();
    let target = &voters[follower];
    nodes[follower]
        .views()
        .wait_for(|view| view.leader.as_deref() == Some(voters[index].as_str()))
        .await
        .unwrap();
    let client = PeerNode::start(
        "rpc-test-client",
        PairKey::new("raft test fixture").unwrap(),
        port,
        Ipv4Addr::LOCALHOST,
        vec![],
    )
    .await
    .unwrap();
    client
        .peers()
        .wait_for(|peers| peers.iter().any(|peer| &peer.instance_id == target))
        .await
        .unwrap();
    let register = || {
        client.invoke_rpc(
            target,
            "result.register_client",
            json!({"startupId":"rpc-fixture"}),
            |_, _| {},
        )
    };
    let registered = register().await.unwrap();
    assert!(registered.success, "{:?}", registered.error);
    let client_id = registered.payload["clientId"].as_u64().unwrap();
    assert_eq!(register().await.unwrap().payload["clientId"], client_id);
    let publish = |sequence, value| {
        client.invoke_rpc(
            target,
            "result.publish_latest",
            json!({"clientId":client_id,"sequence":sequence,"result":value}),
            |_, _| {},
        )
    };
    let published = publish(1, 42).await.unwrap();
    assert!(published.success, "{:?}", published.error);
    assert_eq!(
        publish(1, 42).await.unwrap().payload["index"],
        published.payload["index"]
    );
    assert_eq!(
        publish(3, 17).await.unwrap().error.as_deref(),
        Some("RESULT_UNKNOWN")
    );
    let latest = client
        .invoke_rpc(target, "result.get_latest", json!({}), |_, _| {})
        .await
        .unwrap();
    assert_eq!(latest.payload["result"], 42);
    let local = nodes[index]
        .result_rpc()
        .invoke("result.get_latest", json!({}))
        .await
        .unwrap();
    assert!(local.success);
    assert_eq!(local.payload, latest.payload);
    let first = nodes[index]
        .propose("register".into(), "client".into())
        .await
        .unwrap();
    assert!(nodes[index].read_index().await.unwrap() >= first.index);
    for node in &nodes {
        node.views()
            .wait_for(|view| view.state.commit_index >= first.index)
            .await
            .unwrap();
    }
    let old_id = voters[index].clone();
    nodes.remove(index).shutdown().await.unwrap();
    let index = wait_leader(&nodes).await;
    let replacement = nodes[index].views().borrow().leader.clone().unwrap();
    let retried = client
        .invoke_rpc(
            &replacement,
            "result.publish_latest",
            json!({"clientId":client_id,"sequence":1,"result":42}),
            |_, _| {},
        )
        .await
        .unwrap();
    assert!(retried.success, "{:?}", retried.error);
    assert_eq!(retried.payload["index"], published.payload["index"]);
    client.shutdown().await.unwrap();
    let second = nodes[index]
        .propose("noop".into(), String::new())
        .await
        .unwrap();
    assert!(second.term > first.term);
    assert!(second.index > first.index);
    let application = json!({"ResultJson":"{}","ResultIndex":second.index,"Sessions":[]});
    nodes[index]
        .compact(second.index, application.clone())
        .await
        .unwrap();
    let old_store = folder.path().join(&old_id);
    let config = Membership::new("fixture", &old_id, &voters).unwrap();
    let peer = PeerNode::start_as(
        &old_id,
        old_id.clone(),
        PairKey::new("raft test fixture").unwrap(),
        port,
        Ipv4Addr::LOCALHOST,
        vec![],
    )
    .await
    .unwrap();
    let restored = Node::start(
        peer,
        Voter::open(config.clone(), &old_store, 6500, 150).unwrap(),
    )
    .unwrap();
    {
        let mut views = restored.views();
        let view = views
            .wait_for(|view| view.state.snapshot_index == second.index)
            .await
            .unwrap();
        assert_eq!(view.snapshot.as_ref().unwrap().result, application);
    }
    restored.shutdown().await.unwrap();
    let recovered = Voter::open(config, &old_store, 6500, 150).unwrap();
    assert_eq!(recovered.snapshot().unwrap().result, application);
    for node in nodes {
        node.views()
            .wait_for(|view| view.state.commit_index >= second.index)
            .await
            .unwrap();
        node.shutdown().await.unwrap();
    }
}

async fn wait_leader(nodes: &[Node]) -> usize {
    loop {
        if let Some(index) = nodes.iter().position(|node| node.views().borrow().ready) {
            return index;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
