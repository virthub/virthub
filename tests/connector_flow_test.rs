// tests/connector_flow_test.rs
//
// Integration test: drives all three connectors against a REAL socket
// data-plane server (in-process loopback) and verifies that actual bytes
// cross the transport — register/swap-in for vLLM, prefix fetch for SGLang,
// chunk fetch + local recording for LMCache — plus negative rkey rejection.
//
// Runs from the repository root (reads conf/virthub.toml).

use std::net::SocketAddr;
use std::time::Duration;

use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use store::kv_block::KvBlockKey;
use virthub_config::VirthubConfig;
use virthub_connector_lmcache::VirthubLmCacheConnector;
use virthub_connector_sglang::VirthubSglangConnector;
use virthub_connector_vllm::VirthubVllmConnector;

const CONFIG_FILE_PATH: &str = "conf/virthub.toml";
const PATTERN: u8 = 0xAB;
const BLOCK_SIZE: usize = 2 * 1024 * 1024; // 2 MiB

fn load_config() -> VirthubConfig {
    assert!(
        std::path::Path::new(CONFIG_FILE_PATH).exists(),
        "Configuration file {} does not exist!",
        CONFIG_FILE_PATH
    );
    VirthubConfig::load_from_file(CONFIG_FILE_PATH)
        .expect("conf/virthub.toml should be successfully loaded and parsed")
}

/// Starts a real data-plane server on loopback with a 2 MiB pattern buffer.
async fn start_server() -> (std::sync::Arc<RmaTransportEngine>, SocketAddr, u64, u32) {
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let engine = RmaTransportEngine::auto_detect(
        RdmaEndpointConfig {
            bind_addr: Some(listen),
            ..Default::default()
        },
        listen,
    )
    .expect("server engine");

    let buf: &'static mut [u8] = Box::leak(vec![PATTERN; BLOCK_SIZE].into_boxed_slice());
    let vaddr = buf.as_ptr() as u64;
    let region = engine
        .register_memory_region(vaddr, buf.len(), None)
        .expect("register pattern buffer");

    // The listener binds on a spawned task; wait for the real address.
    for _ in 0..100 {
        if let Some(addr) = engine.bound_addr() {
            return (engine, addr, region.vaddr, region.rkey);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("data-plane listener did not bind in time");
}

#[tokio::test]
async fn test_vllm_multi_node_kv_swap_flow() {
    let config = load_config();
    let (_server, server_addr, remote_vaddr, remote_rkey) = start_server().await;

    let connector =
        VirthubVllmConnector::new(config).expect("vLLM connector initialization failed");

    // Swap the remote block into a raw local destination (no live Rust
    // reference may alias memory the transport writes through raw pointers).
    let dst: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    connector
        .swap_in_remote_block(server_addr, remote_vaddr, remote_rkey, dst as u64, BLOCK_SIZE)
        .await
        .expect("swap-in should succeed over the socket data plane");

    let local: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, BLOCK_SIZE)) };
    assert!(
        local.iter().all(|&b| b == PATTERN),
        "remote block bytes must actually be moved into the local buffer"
    );
    connector.close().expect("close");
}

#[tokio::test]
async fn test_sglang_prefix_fetch_flow() {
    let config = load_config();
    let (_server, server_addr, remote_vaddr, remote_rkey) = start_server().await;

    let connector =
        VirthubSglangConnector::new(config).expect("SGLang connector initialization failed");

    let dst: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    connector
        .fetch_remote_prefix(server_addr, remote_vaddr, remote_rkey, dst as u64, BLOCK_SIZE)
        .await
        .expect("prefix fetch should succeed over the socket data plane");

    let local: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, BLOCK_SIZE)) };
    assert!(
        local.iter().all(|&b| b == PATTERN),
        "remote prefix bytes must actually be moved into the local buffer"
    );
    connector.close().expect("close");
}

#[tokio::test]
async fn test_lmcache_chunk_fetch_and_local_recording() {
    let config = load_config();
    let (_server, server_addr, remote_vaddr, remote_rkey) = start_server().await;

    let connector =
        VirthubLmCacheConnector::new(config).expect("LMCache connector initialization failed");

    let key = KvBlockKey::new(1, 500);
    let dst: *mut u8 = Box::into_raw(vec![0u8; BLOCK_SIZE].into_boxed_slice()) as *mut u8;
    connector
        .fetch_remote_chunk(key, server_addr, remote_vaddr, remote_rkey, dst as u64, BLOCK_SIZE)
        .await
        .expect("chunk fetch should succeed over the socket data plane");
    let _local: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, BLOCK_SIZE)) };

    // The fetched payload must be recorded locally under the chunk key.
    let got = connector
        .get_chunk(&key)
        .await
        .expect("fetched chunk should be recorded under its key");
    assert_eq!(got.len(), BLOCK_SIZE);
    assert!(got.iter().all(|&b| b == PATTERN));

    // Deregistration and close must be real and clean.
    connector
        .deregister_memory_region(remote_rkey)
        .expect("deregister by rkey");
    connector.close().expect("close");
}

#[tokio::test]
async fn test_remote_access_with_unknown_rkey_is_rejected() {
    let config = load_config();
    let (_server, server_addr, remote_vaddr, _remote_rkey) = start_server().await;

    let connector =
        VirthubVllmConnector::new(config).expect("vLLM connector initialization failed");

    let dst: *mut u8 = Box::into_raw(vec![0u8; 4096].into_boxed_slice()) as *mut u8;
    let result = connector
        .swap_in_remote_block(server_addr, remote_vaddr, 9999, dst as u64, 4096)
        .await;
    let _local: Box<[u8]> = unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, BLOCK_SIZE)) };

    assert!(
        result.is_err(),
        "accesses with an unknown rkey must be rejected by the data plane"
    );
    connector.close().expect("close");
}
