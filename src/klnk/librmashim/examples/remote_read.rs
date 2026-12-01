// virthub/src/klnk/librmashim/examples/remote_read.rs
//
// Real cross-node data-plane read:
//
//   remote_read <peer_ip:port> <remote_vaddr_hex> <rkey> <len>
//
// Connects to the peer's socket data plane and reads `len` bytes from the
// registered region (rkey) starting at remote_vaddr into a local buffer,
// printing the received bytes. Verifies that bytes really cross the wire.

use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let peer: SocketAddr = args.get(1).expect("usage: remote_read <peer_ip:port> <vaddr_hex> <rkey> <len>").parse()?;
    let remote_vaddr = u64::from_str_radix(args.get(2).expect("vaddr").trim_start_matches("0x"), 16)?;
    let rkey: u32 = args.get(3).expect("rkey").parse()?;
    let len: usize = args.get(4).expect("len").parse()?;

    let listen: SocketAddr = "127.0.0.1:0".parse()?;
    let engine = RmaTransportEngine::auto_detect(RdmaEndpointConfig::default(), listen)?;

    let mut local = vec![0u8; len];
    let local_vaddr = local.as_ptr() as u64;
    engine
        .rdma_read(peer, remote_vaddr, rkey, local_vaddr, len)
        .await?;
    println!(
        "read {} bytes from {} vaddr=0x{:x} rkey={}:",
        len, peer, remote_vaddr, rkey
    );
    println!("{:02X?}", local);
    println!("ascii-ish head: {}", String::from_utf8_lossy(&local[..local.len().min(64)]));
    Ok(())
}
