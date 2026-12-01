// virthub/src/connectors/vllm/examples/cross_node.rs
//
// Real cross-node data transfer over the socket data plane:
//
//   cross_node <config.toml> serve <ip:port>
//   cross_node <config.toml> client <peer_ip:port> <vaddr_hex> <rkey> <size>
//
// `serve` binds the data-plane listener, registers a 2 MiB buffer filled with
// a known pattern (0xAB) and prints its vaddr/rkey. `client` performs a real
// one-sided read from the peer and verifies the pattern byte-for-byte.
// (Previously this example used fake vaddrs against a no-op transport.)

use std::net::SocketAddr;
use std::time::Duration;
use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use virthub_config::VirthubConfig;

const PATTERN: u8 = 0xAB;
const BLOCK_SIZE: usize = 2 * 1024 * 1024; // 2 MiB

fn parse_hex(s: &str) -> u64 {
    let s = s.trim_start_matches("0x");
    u64::from_str_radix(s, 16).expect("invalid hex value")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let config_path = args
        .get(1)
        .map(String::as_str)
        .unwrap_or("conf/virthub.toml");
    let _config = VirthubConfig::load_from_file(config_path)?;

    match args.get(2).map(String::as_str) {
        Some("serve") => {
            let listen: SocketAddr = args
                .get(3)
                .expect("usage: cross_node <config> serve <ip:port>")
                .parse()?;
            let engine = RmaTransportEngine::auto_detect(
                RdmaEndpointConfig {
                    bind_addr: Some(listen),
                    ..Default::default()
                },
                listen,
            )?;
            // Real, pattern-filled buffer registered for remote reads.
            let buf: &'static mut [u8] =
                Box::leak(vec![PATTERN; BLOCK_SIZE].into_boxed_slice());
            let vaddr = buf.as_ptr() as u64;
            let region = engine.register_memory_region(vaddr, buf.len(), None)?;
            println!(
                "SERVING vaddr=0x{:x} rkey={} size={}",
                region.vaddr, region.rkey, region.length
            );
            // Serve until killed.
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
        Some("client") => {
            let peer: SocketAddr = args
                .get(3)
                .expect("usage: cross_node <config> client <peer_ip:port> <vaddr> <rkey> <size>")
                .parse()?;
            let remote_vaddr = parse_hex(args.get(4).expect("vaddr"));
            let rkey: u32 = args.get(5).expect("rkey").parse()?;
            let size: usize = args.get(6).expect("size").parse()?;

            let listen: SocketAddr = "127.0.0.1:0".parse()?;
            let engine =
                RmaTransportEngine::auto_detect(RdmaEndpointConfig::default(), listen)?;
            let mut local = vec![0u8; size];
            let local_vaddr = local.as_ptr() as u64;
            engine
                .rdma_read(peer, remote_vaddr, rkey, local_vaddr, size)
                .await?;

            let all_match = local.iter().all(|&b| b == PATTERN);
            println!(
                "read {} bytes from {} vaddr=0x{:x}: pattern_match={}",
                size, peer, remote_vaddr, all_match
            );
            if !all_match {
                eprintln!("cross-node transfer FAILED: pattern mismatch");
                std::process::exit(1);
            }
            println!("cross_node transfer verified");
        }
        _ => {
            eprintln!("usage: cross_node <config> serve <ip:port> | client <peer_ip:port> <vaddr_hex> <rkey> <size>");
            std::process::exit(2);
        }
    }
    Ok(())
}
