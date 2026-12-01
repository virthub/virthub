// tests/data_plane_benchmark.rs
//
// Data-plane transfer benchmark (loopback). Ignored by default; run with:
//   cargo test --release --test data_plane_benchmark -- --ignored --nocapture

use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const CHUNK: usize = 2 * 1024 * 1024;
const ITERS: usize = 32;

#[tokio::test]
#[ignore = "run explicitly with --ignored --nocapture"]
async fn test_transfer_throughput() {
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let server = RmaTransportEngine::auto_detect(
        RdmaEndpointConfig {
            bind_addr: Some(listen),
            ..Default::default()
        },
        listen,
    )
    .expect("server engine");
    let server_addr = loop {
        if let Some(addr) = server.bound_addr() {
            break addr;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    let buf: *mut u8 = Box::into_raw(vec![0x5Au8; CHUNK].into_boxed_slice()) as *mut u8;
    let region = server
        .register_memory_region(buf as u64, CHUNK, None)
        .expect("register");

    let client = {
        let l: SocketAddr = "127.0.0.1:0".parse().unwrap();
        RmaTransportEngine::auto_detect(RdmaEndpointConfig::default(), l).expect("client")
    };
    let src: *mut u8 = Box::into_raw(vec![0x33u8; CHUNK].into_boxed_slice()) as *mut u8;
    let dst: *mut u8 = Box::into_raw(vec![0u8; CHUNK].into_boxed_slice()) as *mut u8;

    let t = Instant::now();
    for _ in 0..ITERS {
        client
            .rdma_write(server_addr, region.vaddr, region.rkey, src as u64, CHUNK)
            .await
            .expect("write");
    }
    let write_secs = t.elapsed().as_secs_f64();

    let t = Instant::now();
    for _ in 0..ITERS {
        client
            .rdma_read(server_addr, region.vaddr, region.rkey, dst as u64, CHUNK)
            .await
            .expect("read");
    }
    let read_secs = t.elapsed().as_secs_f64();

    let got: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, CHUNK)) };
    assert!(got.iter().all(|&b| b == 0x33), "final read pattern");

    let w = ITERS as f64 * (CHUNK as f64 / (1024.0 * 1024.0)) / write_secs.max(1e-9);
    let r = ITERS as f64 * (CHUNK as f64 / (1024.0 * 1024.0)) / read_secs.max(1e-9);
    println!(
        "TCP data plane (loopback, {ITERS} x {CHUNK} bytes): write {w:.1} MiB/s, read {r:.1} MiB/s"
    );
}
