// tests/data_plane_integration.rs
//
// Integration tests for the real socket data plane (librmashim), entirely
// in-process over loopback: remote READ / WRITE / atomic CAS / peer
// introduction, plus the negative paths (unknown rkey, out-of-range vaddr).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use librmashim::{PeerIntro, RdmaEndpointConfig, RmaTransportEngine};

const BLOCK_SIZE: usize = 4096;

async fn start_server() -> (Arc<RmaTransportEngine>, SocketAddr) {
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let engine = RmaTransportEngine::auto_detect(
        RdmaEndpointConfig {
            bind_addr: Some(listen),
            ..Default::default()
        },
        listen,
    )
    .expect("server engine");
    for _ in 0..100 {
        if let Some(addr) = engine.bound_addr() {
            return (engine, addr);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("data-plane listener did not bind in time");
}

fn client_engine() -> Arc<RmaTransportEngine> {
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    RmaTransportEngine::auto_detect(RdmaEndpointConfig::default(), listen).expect("client engine")
}

#[tokio::test]
async fn test_remote_read_writes_bytes_over_loopback() {
    let (server, server_addr) = start_server().await;

    // Raw allocation: no live Rust reference may alias the memory the
    // transport writes through raw pointers (the engine's contract mirrors
    // RDMA, which operates on registered virtual addresses).
    let ptr: *mut u8 = Box::into_raw(vec![0xABu8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    let vaddr = ptr as u64;
    let region = server
        .register_memory_region(vaddr, BLOCK_SIZE, None)
        .expect("register server region");

    let client = client_engine();
    let dst: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    client
        .rdma_read(server_addr, region.vaddr, region.rkey, dst as u64, BLOCK_SIZE)
        .await
        .expect("remote read");

    let local: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, BLOCK_SIZE)) };
    assert!(
        local.iter().all(|&b| b == 0xAB),
        "read must return the real remote bytes"
    );
    let _ = ptr;
}

#[tokio::test]
async fn test_remote_write_mutates_server_memory() {
    let (server, server_addr) = start_server().await;

    let ptr: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    let vaddr = ptr as u64;
    let region = server
        .register_memory_region(vaddr, BLOCK_SIZE, None)
        .expect("register server region");

    let client = client_engine();
    let src: *mut u8 = Box::into_raw(vec![0xCDu8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    client
        .rdma_write(server_addr, region.vaddr, region.rkey, src as u64, BLOCK_SIZE)
        .await
        .expect("remote write");

    let buf: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(ptr, BLOCK_SIZE)) };
    assert!(
        buf.iter().all(|&b| b == 0xCD),
        "server-side memory must be mutated by the remote write"
    );
    let _ = src;
}

#[tokio::test]
async fn test_remote_atomic_cas() {
    let (server, server_addr) = start_server().await;

    let ptr: *mut u64 = Box::into_raw(vec![7u64; 512].into_boxed_slice()) as *mut u64;
    let vaddr = ptr as u64;
    let region = server
        .register_memory_region(vaddr, 512 * 8, None)
        .expect("register server region");

    let client = client_engine();

    // Successful CAS: compare 7, swap 42 -> returns old value 7.
    let old = client
        .rdma_atomic_cas(server_addr, region.vaddr, region.rkey, 7, 42)
        .await
        .expect("cas");
    assert_eq!(old, 7);

    // Failed CAS: compare 7 (now 42) -> returns current value, no write.
    let old2 = client
        .rdma_atomic_cas(server_addr, region.vaddr, region.rkey, 7, 99)
        .await
        .expect("cas");
    assert_eq!(old2, 42);

    let buf: Box<[u64]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(ptr, 512)) };
    assert_eq!(buf[0], 42, "server memory must reflect the swap");
    assert!(buf[1..].iter().all(|&v| v == 7), "other words must be untouched");
}

#[tokio::test]
async fn test_unknown_rkey_and_out_of_range_are_rejected() {
    let (server, server_addr) = start_server().await;

    let ptr: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    let vaddr = ptr as u64;
    let region = server
        .register_memory_region(vaddr, BLOCK_SIZE, None)
        .expect("register server region");

    let client = client_engine();
    let dst: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;

    // Unknown rkey.
    let err = client
        .rdma_read(server_addr, region.vaddr, 9999, dst as u64, BLOCK_SIZE)
        .await;
    assert!(err.is_err(), "unknown rkey must be rejected");

    // vaddr beyond the registered region.
    let err = client
        .rdma_read(
            server_addr,
            region.vaddr + BLOCK_SIZE as u64,
            region.rkey,
            dst as u64,
            BLOCK_SIZE,
        )
        .await;
    assert!(err.is_err(), "out-of-range vaddr must be rejected");

    let _: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, BLOCK_SIZE)) };
    let _ = ptr;
}

#[tokio::test]
async fn test_peer_introduction_invokes_callback() {
    let (server, server_addr) = start_server().await;
    let seen = Arc::new(AtomicBool::new(false));
    let seen_cb = seen.clone();
    server.set_peer_intro_callback(move |intro: PeerIntro| {
        assert_eq!(intro.node_id, 42);
        assert_eq!(intro.metadata_rkey, 777);
        seen_cb.store(true, Ordering::SeqCst);
    });

    let client = client_engine();
    client
        .introduce_peer(
            server_addr,
            PeerIntro {
                node_id: 42,
                socket_addr: "127.0.0.1:1".to_string(),
                metadata_vaddr: 0x1000,
                metadata_rkey: 777,
                metadata_len: 4096,
                invalidation_vaddr: 0x2000,
                invalidation_rkey: 778,
                invalidation_len: 32784,
                numa_node: 0,
                supports_gdr: false,
            },
        )
        .await
        .expect("introduction must be accepted");

    assert!(seen.load(Ordering::SeqCst), "intro callback must fire on the server");
}
#[tokio::test]
async fn test_remote_write_immediate_lands_payload() {
    let (server, server_addr) = start_server().await;

    let ptr: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    let vaddr = ptr as u64;
    let region = server
        .register_memory_region(vaddr, BLOCK_SIZE, None)
        .expect("register server region");

    let client = client_engine();
    let src: *mut u8 = Box::into_raw(vec![0x77u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    client
        .rdma_write_immediate(server_addr, region.vaddr, region.rkey, src as u64, BLOCK_SIZE, 0xDEAD)
        .await
        .expect("write-immediate");

    let buf: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(ptr, BLOCK_SIZE)) };
    assert!(
        buf.iter().all(|&b| b == 0x77),
        "write-immediate must land the payload"
    );
    let _ = src;
}

#[tokio::test]
async fn test_append_invalidation_over_data_plane() {
    use klnk_daemon::invalidation::InvalidationBuffer;

    let (server, server_addr) = start_server().await;
    let ring = InvalidationBuffer::new();
    let region = server
        .register_memory_region(ring.vaddr(), ring.size(), None)
        .expect("register ring");

    let client = client_engine();
    client
        .append_invalidation(server_addr, region.vaddr, region.rkey, 0x1000, 5, 4096)
        .await
        .expect("append 1");
    client
        .append_invalidation(server_addr, region.vaddr, region.rkey, 0x2000, 6, 4096)
        .await
        .expect("append 2");

    assert_eq!(ring.tail(), 2, "tail advanced once per append");
    let mut seen = Vec::new();
    let consumed = ring.process_pending(|v, ver, sz| {
        seen.push((v, ver, sz));
        true
    });
    assert_eq!(consumed, 2);
    assert_eq!(
        seen,
        vec![(0x1000, 5, 4096), (0x2000, 6, 4096)],
        "entries must be complete and ordered"
    );
    assert_eq!(ring.tail(), 2, "head advance does not move the tail");
    assert_eq!(ring.process_pending(|_, _, _| panic!("must be empty")), 0);
}
