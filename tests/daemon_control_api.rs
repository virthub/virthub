// tests/daemon_control_api.rs
//
// Automated control-socket API tests for a single in-process klnk-daemon:
// heartbeat, region register/duplicate-reject/deregister, distributed lock
// acquire/reentrant/conflict/release, and the metadata query. This turns the
// manual `control_probe` example into regression tests.

use klnk_net::control_transport::{
    recv_control_message_tokio, send_control_message_tokio, ControlMessagePayload,
};
use std::net::TcpListener;
use std::time::Duration;
use tokio::net::UnixStream;
use virthub_config::VirthubConfig;

const REGION: u64 = 0x7fff_3000_0000;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Starts an in-process daemon and returns its control-socket path.
async fn start_daemon() -> String {
    let port = free_port();
    let socket = format!("/tmp/virthub_dca_{}_{}.sock", std::process::id(), port);
    let _ = std::fs::remove_file(&socket);

    let mut c = VirthubConfig::default();
    c.general.control_socket = socket.clone();
    c.general.data_bind_addr = format!("127.0.0.1:{port}");
    c.general.node_id = "node-1".to_string();
    c.klnk.enable_uffd_move = false;
    c.klnk.staging_num_pages = 2;
    c.transport.default_protocol = "tcp".to_string();
    c.transport.tcp.tcp_port = port;
    c.ebpf.enabled = false;

    tokio::spawn(async move {
        let _ = klnk_daemon::run_daemon_with_config(c).await;
    });

    for _ in 0..100 {
        if std::path::Path::new(&socket).exists() {
            return socket;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("daemon control socket did not appear");
}

async fn send_recv(socket: &str, req: ControlMessagePayload) -> ControlMessagePayload {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    send_control_message_tokio(&mut stream, &req).await.expect("send");
    recv_control_message_tokio(&mut stream).await.expect("recv")
}

fn is_ok(resp: &ControlMessagePayload) -> bool {
    matches!(resp, ControlMessagePayload::ResponseAck { success: true, .. })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_daemon_control_api() {
    let socket = start_daemon().await;

    // Heartbeat.
    let resp = send_recv(
        &socket,
        ControlMessagePayload::Heartbeat { node_id: 1, timestamp: 42 },
    )
    .await;
    assert!(is_ok(&resp), "heartbeat must be acked: {resp:?}");

    // Region register + duplicate rejection.
    let resp = send_recv(
        &socket,
        ControlMessagePayload::RegionRegister {
            pid: 4242,
            vaddr: REGION,
            size: 4096,
            flags: 0x3,
            owner: 0,
        },
    )
    .await;
    assert!(is_ok(&resp), "register must succeed: {resp:?}");
    let resp = send_recv(
        &socket,
        ControlMessagePayload::RegionRegister {
            pid: 4242,
            vaddr: REGION,
            size: 4096,
            flags: 0x3,
            owner: 0,
        },
    )
    .await;
    assert!(!is_ok(&resp), "duplicate register must fail: {resp:?}");

    // Distributed locks: acquire, reentrant acquire, conflict, release.
    let resp = send_recv(
        &socket,
        ControlMessagePayload::LockAcquire {
            region_id: REGION,
            offset: 0,
            len: 0,
            pid: 111,
        },
    )
    .await;
    assert!(is_ok(&resp), "lock acquire must succeed: {resp:?}");
    let resp = send_recv(
        &socket,
        ControlMessagePayload::LockAcquire {
            region_id: REGION,
            offset: 0,
            len: 0,
            pid: 111,
        },
    )
    .await;
    assert!(is_ok(&resp), "reentrant acquire must succeed: {resp:?}");
    let resp = send_recv(
        &socket,
        ControlMessagePayload::LockAcquire {
            region_id: REGION,
            offset: 0,
            len: 0,
            pid: 222,
        },
    )
    .await;
    assert!(!is_ok(&resp), "conflicting acquire must fail: {resp:?}");
    let resp = send_recv(
        &socket,
        ControlMessagePayload::LockRelease {
            region_id: REGION,
            offset: 0,
            len: 0,
            pid: 111,
        },
    )
    .await;
    assert!(is_ok(&resp), "lock release must succeed: {resp:?}");

    // Deregister + duplicate rejection.
    let resp = send_recv(
        &socket,
        ControlMessagePayload::RegionDeregister { pid: 4242, vaddr: REGION },
    )
    .await;
    assert!(is_ok(&resp), "deregister must succeed: {resp:?}");
    let resp = send_recv(
        &socket,
        ControlMessagePayload::RegionDeregister { pid: 4242, vaddr: REGION },
    )
    .await;
    assert!(!is_ok(&resp), "duplicate deregister must fail: {resp:?}");

    // Metadata query returns a decodable snapshot.
    let resp = send_recv(&socket, ControlMessagePayload::QueryMetadata).await;
    match resp {
        ControlMessagePayload::MetadataResponse { version, payload } => {
            assert!(version >= 1);
            let snap: klnk_daemon::rdma_metadata::MetadataSnapshot =
                bincode::deserialize(&payload).expect("snapshot decodes");
            assert_eq!(snap.version, version);
        }
        other => panic!("expected MetadataResponse, got {other:?}"),
    }

    let _ = std::fs::remove_file(&socket);
}
