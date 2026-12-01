// tests/coherence_roundtrip.rs
//
// Daemon-level coherence round trip, entirely on loopback with two
// in-process klnk-daemons:
//
//   owner registers a page  ->  replica tracks it as remote-owned  ->
//   replica announces its shared copy  ->  exclusive write on the owner  ->
//   a REAL invalidation crosses the data plane  ->  the replica's metadata
//   shows the page Invalid at the writer's new version.

use klnk_daemon::rdma_metadata::MetadataSnapshot;
use klnk_net::control_transport::{
    recv_control_message_tokio, send_control_message_tokio, ControlMessagePayload,
};
use std::net::TcpListener;
use std::time::Duration;
use tokio::net::UnixStream;
use virthub_config::VirthubConfig;

const PAGE: u64 = 0x7fff_3000_0000;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn make_config(node: &str, socket: &str, port: u16, peer: String) -> VirthubConfig {
    let mut c = VirthubConfig::default();
    c.general.node_id = node.to_string();
    c.general.control_socket = socket.to_string();
    c.general.data_bind_addr = format!("127.0.0.1:{port}");
    c.klnk.enable_uffd_move = false;
    c.klnk.staging_num_pages = 4;
    c.transport.default_protocol = "tcp".to_string();
    c.transport.tcp.tcp_port = port;
    c.ebpf.enabled = false;
    c.cluster.peers = vec![peer];
    c
}

async fn send_recv(socket: &str, req: ControlMessagePayload) -> ControlMessagePayload {
    let mut stream = UnixStream::connect(socket).await.expect("connect control socket");
    send_control_message_tokio(&mut stream, &req).await.expect("send");
    recv_control_message_tokio(&mut stream).await.expect("recv")
}

fn expect_ok(resp: ControlMessagePayload, what: &str) {
    assert!(
        matches!(resp, ControlMessagePayload::ResponseAck { success: true, .. }),
        "{what} must succeed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_register_reader_write_invalidates_replica() {
    let p1 = free_port();
    let p2 = free_port();
    let s1 = format!("/tmp/virthub_crt_{}_{}.sock", std::process::id(), p1);
    let s2 = format!("/tmp/virthub_crt_{}_{}.sock", std::process::id(), p2);
    let _ = std::fs::remove_file(&s1);
    let _ = std::fs::remove_file(&s2);

    let cfg1 = make_config("node-1", &s1, p1, format!("127.0.0.1:{p2}"));
    let cfg2 = make_config("node-2", &s2, p2, format!("127.0.0.1:{p1}"));

    tokio::spawn(async move {
        let _ = klnk_daemon::run_daemon_with_config(cfg1).await;
    });
    tokio::spawn(async move {
        let _ = klnk_daemon::run_daemon_with_config(cfg2).await;
    });

    // Wait for both control sockets.
    for _ in 0..100 {
        if std::path::Path::new(&s1).exists() && std::path::Path::new(&s2).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(std::path::Path::new(&s1).exists(), "daemon 1 control socket");
    assert!(std::path::Path::new(&s2).exists(), "daemon 2 control socket");
    // Give the introduction handshake a moment to complete.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Owner registers the page; replica tracks it as remote-owned (owner 1).
    expect_ok(
        send_recv(
            &s1,
            ControlMessagePayload::RegionRegister {
                pid: 42,
                vaddr: PAGE,
                size: 4096,
                flags: 0x3,
                owner: 0,
            },
        )
        .await,
        "owner register",
    );
    expect_ok(
        send_recv(
            &s2,
            ControlMessagePayload::RegionRegister {
                pid: 42,
                vaddr: PAGE,
                size: 4096,
                flags: 0x3,
                owner: 1,
            },
        )
        .await,
        "replica register",
    );

    // Replica announces its shared copy to the owner.
    expect_ok(
        send_recv(
            &s1,
            ControlMessagePayload::SharedReadAcquire { node_id: 2, vaddr: PAGE },
        )
        .await,
        "reader announce",
    );

    // Exclusive write on the owner: must invalidate the replica holder.
    let ack = send_recv(&s1, ControlMessagePayload::PageWrite { vaddr: PAGE, page_size: 4096 }).await;
    match ack {
        ControlMessagePayload::ResponseAck { success: true, message } => {
            assert!(
                message.contains("invalidated 1/1"),
                "unexpected write ack: {message}"
            );
        }
        other => panic!("expected successful PageWrite ack, got {other:?}"),
    }

    // Poll the replica's metadata until the page is Invalid at version 1.
    let mut found = None;
    for _ in 0..40 {
        match send_recv(&s2, ControlMessagePayload::QueryMetadata).await {
            ControlMessagePayload::MetadataResponse { payload, .. } => {
                let snap: MetadataSnapshot =
                    bincode::deserialize(&payload).expect("decode snapshot");
                if let Some(entry) = snap.entries.iter().find(|e| e.page_vaddr == PAGE) {
                    if entry.coherence_state == 0 && entry.version == 1 {
                        found = Some((entry.coherence_state, entry.version, snap));
                        break;
                    }
                }
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (state, version, snap) = found.expect(
        "replica page must become Invalid at version 1 after the cross-node invalidation",
    );
    assert_eq!(state, 0, "page must be Invalid on the replica");
    assert_eq!(version, 1, "replica must record the writer's new version");
    assert!(snap.entries.iter().any(|e| e.page_vaddr == PAGE));

    let _ = std::fs::remove_file(&s1);
    let _ = std::fs::remove_file(&s2);
}
