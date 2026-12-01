// virthub/src/connectors/vllm/examples/kv_offload_bench.rs
//
// Cross-node KV-block offload benchmark over the real socket data plane,
// using the exact connector call the fork's consumer will make:
//
//   kv_offload_bench <config> serve <ip:port>
//   kv_offload_bench <config> client <peer_ip:port> <vaddr_hex> <rkey> <blocks> <block_mib>
//
// `serve` (producer node) registers a large buffer split into KV blocks and
// prints its vaddr/rkey. `client` (consumer node) fetches every block through
// VirthubVllmConnector::swap_in_remote_block and reports link throughput,
// blocks/s and per-block latency — the primitive that bounds cold-cache
// cross-node decode.

use std::net::SocketAddr;
use std::time::{Duration, Instant};
use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use virthub_config::VirthubConfig;
use virthub_connector_vllm::VirthubVllmConnector;

fn parse_hex(s: &str) -> u64 {
    let s = s.trim_start_matches("0x");
    u64::from_str_radix(s, 16).expect("invalid hex value")
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let config_path = args.get(1).map(String::as_str).unwrap_or("conf/virthub.toml");
    let config = VirthubConfig::load_from_file(config_path)?;

    match args.get(2).map(String::as_str) {
        Some("serve") => {
            let listen: SocketAddr = args
                .get(3)
                .expect("usage: kv_offload_bench <config> serve <ip:port>")
                .parse()?;
            let engine = RmaTransportEngine::auto_detect(
                RdmaEndpointConfig { bind_addr: Some(listen), ..Default::default() },
                listen,
            )?;
            // 64 blocks x 8 MiB = 512 MiB of "KV" on the producer.
            const NBLOCKS: usize = 64;
            const BLOCK: usize = 8 * 1024 * 1024;
            let buf: &'static mut [u8] =
                Box::leak(vec![0x5Au8; NBLOCKS * BLOCK].into_boxed_slice());
            let vaddr = buf.as_ptr() as u64;
            let region = engine.register_memory_region(vaddr, NBLOCKS * BLOCK, None)?;
            println!(
                "SERVING vaddr=0x{:x} rkey={} size={} blocks={}",
                region.vaddr, region.rkey, region.length, NBLOCKS
            );
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
        Some("client") => {
            let peer: SocketAddr = args.get(3).expect("peer").parse()?;
            let vaddr = parse_hex(args.get(4).expect("vaddr"));
            let rkey: u32 = args.get(5).expect("rkey").parse()?;
            let blocks: usize = args.get(6).expect("blocks").parse()?;
            let block_mib: usize = args.get(7).expect("block_mib").parse()?;
            let block = block_mib * 1024 * 1024;

            let connector = VirthubVllmConnector::new(config)?;

            let dst: *mut u8 =
                Box::into_raw(vec![0u8; block].into_boxed_slice()) as *mut u8;
            let mut latencies = Vec::with_capacity(blocks);
            let t0 = Instant::now();
            for i in 0..blocks {
                let t = Instant::now();
                connector
                    .swap_in_remote_block(
                        peer,
                        vaddr + (i * block) as u64,
                        rkey,
                        dst as u64,
                        block,
                    )
                    .await?;
                latencies.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            let total = t0.elapsed().as_secs_f64();
            let mib = (blocks * block) as f64 / (1024.0 * 1024.0);
            latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "FETCHED {} x {} MiB in {:.2}s: {:.1} MiB/s, {:.1} blocks/s, latency min/med/max {:.1}/{:.1}/{:.1} ms",
                blocks, block_mib, total,
                mib / total,
                blocks as f64 / total,
                latencies[0],
                latencies[blocks / 2],
                latencies[blocks - 1]
            );
            // Verify one block's pattern.
            let got: Box<[u8]> =
                unsafe { Box::from_raw(std::slice::from_raw_parts_mut(dst, block)) };
            assert!(got.iter().all(|&b| b == 0x5A), "pattern mismatch");
            println!("pattern verified: ok");
            connector.close()?;
        }
        _ => {
            eprintln!("usage: kv_offload_bench <config> serve <ip:port> | client <peer> <vaddr> <rkey> <blocks> <block_mib>");
        }
    }
    Ok(())
}
