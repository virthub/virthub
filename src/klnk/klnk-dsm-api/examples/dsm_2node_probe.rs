// virthub/src/klnk/klnk-dsm-api/examples/dsm_2node_probe.rs
//
// DSM 2-node probe: exercises the KlnkDsmBackend (DsmBackend trait
// implementation) the way a 2-node deployment would use it.
//
//   dsm_2node_probe <node_id> <peer_ip:port>
//
// Steps:
//   1. register a block backed by REAL local memory -> expect Ok
//   2. fetch it back locally                 -> expect the exact bytes back
//   3. fetch an unknown remote block         -> expect FetchFailed
//      (the remote registry is never auto-populated)
//   4. seed the remote registry manually (test-only API), then fetch from
//      the "remote" peer -> Ok, but the payload is whatever was already in
//      the local destination buffer (the software transport moves nothing)
//   5. update metadata of the remote-only block -> expect RegionNotFound
//
// Prints one PASS/FAIL line per step and exits non-zero on any failure.

use std::net::SocketAddr;
use std::sync::Arc;
use klnk_core::control_plane::ControlPlaneManager;
use klnk_core::domain::NodeId;
use klnk_dsm_api::KlnkDsmBackend;
use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use virthub_api::{DsmBackend, DsmError};

const PATTERN: u8 = 0xAB;
const BLOCK_SIZE: usize = 4096;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let node_id: u64 = args.get(1).map(|s| s.parse().unwrap_or(1)).unwrap_or(1);
    let peer_addr: SocketAddr = args
        .get(2)
        .expect("usage: dsm_2node_probe <node_id> <peer_ip:port>")
        .parse()?;

    let mut failures = 0u32;
    macro_rules! step {
        ($ok:expr, $name:expr, $detail:expr) => {{
            let ok: bool = $ok;
            println!(
                "[{}] {}: {}",
                if ok { "PASS" } else { "FAIL" },
                $name,
                $detail
            );
            if !ok {
                failures += 1;
            }
        }};
    }

    // In-process DSM stack (the DSM API does not connect to any daemon).
    let cp = ControlPlaneManager::new(NodeId(node_id));
    let listen: SocketAddr = "127.0.0.1:0".parse()?;
    let rma = RmaTransportEngine::auto_detect(RdmaEndpointConfig::default(), listen)?;
    let backend: Arc<KlnkDsmBackend> = Arc::new(KlnkDsmBackend::new(cp, rma));
    println!(
        "dsm probe: local node = Node({}), peer = {}, transport hardware = false (software provider)",
        node_id, peer_addr
    );

    let local_block: Vec<u8> = vec![PATTERN; BLOCK_SIZE];
    let local_vaddr = local_block.as_ptr() as u64;
    let region_id: u64 = (42u64 << 32) | 7u64; // owner_pid=42, shmid=7
    let metadata: Vec<u8> = vec![1, 2, 3, 4];
    let reg = backend
        .register_block(region_id, local_vaddr, BLOCK_SIZE, metadata.clone())
        .await;
    step!(
        reg.is_ok(),
        "register_block (local, real memory)",
        format!("{:?}", reg.err().map(|e| e.to_string()).unwrap_or_default())
    );

    let mut dest: Vec<u8> = vec![0u8; BLOCK_SIZE];
    let dest_vaddr = dest.as_ptr() as u64;
    let fetched = backend
        .fetch_block(region_id, peer_addr, dest_vaddr, BLOCK_SIZE)
        .await;
    let local_fetch_ok = match fetched {
        Ok(data) => data.payload == local_block,
        Err(_) => false,
    };
    step!(
        local_fetch_ok,
        "fetch_block (local hit) returns real bytes",
        "payload compared byte-for-byte against the registered block"
    );

    let remote_region: u64 = (99u64 << 32) | 8u64; // a block owned by the peer
    let mut dest2: Vec<u8> = vec![0u8; BLOCK_SIZE];
    let dest2_vaddr = dest2.as_ptr() as u64;
    let remote_fetch = backend
        .fetch_block(remote_region, peer_addr, dest2_vaddr, BLOCK_SIZE)
        .await;
    let remote_fail_ok = matches!(
        remote_fetch,
        Err(DsmError::FetchFailed { ref reason, .. }) if reason.contains("not registered")
    );
    step!(
        remote_fail_ok,
        "fetch_block (remote) fails: registry never auto-populated",
        format!("{:?}", remote_fetch.err().map(|e| e.to_string()))
    );

    backend.register_remote_block_info(
        remote_region,
        peer_addr,
        0x7fff_5000_0000, // remote vaddr
        5000,             // remote rkey
        BLOCK_SIZE,
        vec![9, 9, 9],
    );
    let mut dest3: Vec<u8> = vec![0u8; BLOCK_SIZE];
    let dest3_vaddr = dest3.as_ptr() as u64;
    let seeded_fetch = backend
        .fetch_block(remote_region, peer_addr, dest3_vaddr, BLOCK_SIZE)
        .await;
    let seeded_ok = seeded_fetch.is_ok();
    let data_moved = seeded_fetch
        .as_ref()
        .map(|d| d.payload.iter().any(|&b| b != 0))
        .unwrap_or(false);
    step!(
        seeded_ok,
        "fetch_block (seeded remote) returns Ok",
        format!("{:?}", seeded_fetch.as_ref().err().map(|e| e.to_string()))
    );
    step!(
        !data_moved,
        "no bytes actually crossed the wire (software transport no-op)",
        format!(
            "payload head: {:02X?} (expected all zero: destination buffer untouched)",
            seeded_fetch.map(|d| d.payload[..16].to_vec()).unwrap_or_default()
        )
    );

    let upd = backend.update_metadata(remote_region, vec![7, 7]).await;
    let upd_ok = matches!(upd, Err(DsmError::RegionNotFound(_)));
    step!(
        upd_ok,
        "update_metadata on remote-only block rejected",
        format!("{:?}", upd.err().map(|e| e.to_string()))
    );

    println!("dsm_2node_probe done: {} failure(s)", failures);
    std::process::exit(if failures == 0 { 0 } else { 1 });
}
