// tests/data_plane_stress.rs
//
// Stress + chaos coverage for the TCP data plane:
//   - concurrent transfers from 8 clients against one server,
//   - malformed frames (absurd length, truncation, garbage payload) must
//     not kill the server,
//   - abandoned mid-frame connections ("chaos") must not wedge it.

use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const REGION_SIZE: usize = 1024 * 1024;
const TASKS: usize = 8;
const OPS_PER_TASK: usize = 40;
const SLICE: usize = REGION_SIZE / TASKS;
/// Data area per task; the last 8 bytes of each slice are the CAS counter
/// and must never be overwritten by writes.
const DATA_LEN: usize = SLICE - 8;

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
    loop {
        if let Some(addr) = engine.bound_addr() {
            return (engine, addr);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn client_engine() -> Arc<RmaTransportEngine> {
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    RmaTransportEngine::auto_detect(RdmaEndpointConfig::default(), listen).expect("client engine")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn test_concurrent_transfers_stress() {
    let (server, server_addr) = start_server().await;
    let buf: *mut u8 = Box::into_raw(vec![0u8; REGION_SIZE].into_boxed_slice()) as *mut u8;
    let region = server
        .register_memory_region(buf as u64, REGION_SIZE, None)
        .expect("register");

    let mut handles = Vec::new();
    for t in 0..TASKS {
        let client = client_engine();
        handles.push(tokio::spawn(async move {
            let slice_vaddr = region.vaddr + (t * SLICE) as u64;
            let last_fill = ((t + 1) * 0x11 + OPS_PER_TASK - 1) as u8;
            for i in 0..OPS_PER_TASK {
                let fill = ((t + 1) * 0x11 + i) as u8;
                // Raw pointers are not Send; hold only u64 addresses across
                // the awaits and reclaim the allocations afterwards.
                let src_addr =
                    Box::into_raw(vec![fill; DATA_LEN].into_boxed_slice()) as *mut u8 as u64;
                client
                    .rdma_write(server_addr, slice_vaddr, region.rkey, src_addr, DATA_LEN)
                    .await
                    .expect("write");
                let _: Box<[u8]> = unsafe {
                    Box::from_raw(std::slice::from_raw_parts_mut(src_addr as *mut u8, DATA_LEN))
                };

                let dst_addr =
                    Box::into_raw(vec![0u8; DATA_LEN].into_boxed_slice()) as *mut u8 as u64;
                client
                    .rdma_read(server_addr, slice_vaddr, region.rkey, dst_addr, DATA_LEN)
                    .await
                    .expect("read");
                let got: Box<[u8]> = unsafe {
                    Box::from_raw(std::slice::from_raw_parts_mut(dst_addr as *mut u8, DATA_LEN))
                };
                assert!(
                    got.iter().all(|&b| b == fill),
                    "task {t} op {i}: pattern mismatch"
                );

                // CAS on the 8-byte counter at the tail of this task's slice.
                let counter = slice_vaddr + SLICE as u64 - 8;
                let old = client
                    .rdma_atomic_cas(server_addr, counter, region.rkey, i as u64, i as u64 + 1)
                    .await
                    .expect("cas");
                assert_eq!(old, i as u64, "counter must advance sequentially");
            }
            // Verify the final state of the slice end-to-end.
            let dst_addr =
                Box::into_raw(vec![0u8; DATA_LEN].into_boxed_slice()) as *mut u8 as u64;
            client
                .rdma_read(server_addr, slice_vaddr, region.rkey, dst_addr, DATA_LEN)
                .await
                .expect("final read");
            let got: Box<[u8]> = unsafe {
                Box::from_raw(std::slice::from_raw_parts_mut(dst_addr as *mut u8, DATA_LEN))
            };
            assert!(got.iter().all(|&b| b == last_fill), "final pattern");
        }));
    }
    for h in handles {
        h.await.expect("task join");
    }
}

#[tokio::test]
async fn test_malformed_frames_and_abandoned_connections_do_not_kill_server() {
    let (server, server_addr) = start_server().await;
    let buf: *mut u8 = Box::into_raw(vec![0x5Au8; 4096].into_boxed_slice()) as *mut u8;
    let region = server
        .register_memory_region(buf as u64, 4096, None)
        .expect("register");

    // (a) Absurd length prefix (would claim a 1 GiB frame).
    {
        let mut s = TcpStream::connect(server_addr).await.expect("connect");
        s.write_all(&(0x4000_0000u32).to_le_bytes())
            .await
            .expect("write header");
        // The server must either reply with an error frame or close; either
        // is fine, the point is that it must not hang forever or crash.
        let mut resp = [0u8; 256];
        let _ = tokio::time::timeout(Duration::from_secs(3), s.read(&mut resp)).await;
    }

    // (b) Truncated frame: declare 64 bytes, send 10, then abandon.
    {
        let mut s = TcpStream::connect(server_addr).await.expect("connect");
        s.write_all(&64u32.to_le_bytes()).await.expect("write header");
        s.write_all(&[0xAB; 10]).await.expect("write partial payload");
        drop(s); // chaos: client vanishes mid-frame
    }

    // (c) Well-formed length but undecodable payload.
    {
        let mut s = TcpStream::connect(server_addr).await.expect("connect");
        s.write_all(&8u32.to_le_bytes()).await.expect("write header");
        s.write_all(&[0xFF; 8]).await.expect("write garbage payload");
        let mut resp = [0u8; 256];
        let _ = tokio::time::timeout(Duration::from_secs(3), s.read(&mut resp)).await;
    }

    // Give the server a moment to process the abuse.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The server must still serve valid traffic.
    let client = client_engine();
    let dst: *mut u8 = Box::into_raw(vec![0u8; 4096].into_boxed_slice()) as *mut u8;
    client
        .rdma_read(server_addr, region.vaddr, region.rkey, dst as u64, 4096)
        .await
        .expect("server must survive the abuse");
    let got: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, 4096)) };
    assert!(
        got.iter().all(|&b| b == 0x5A),
        "payload must still round-trip after malformed traffic"
    );
}
