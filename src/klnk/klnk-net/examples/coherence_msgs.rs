// virthub/src/klnk/klnk-net/examples/coherence_msgs.rs
//
// Sends coherence protocol messages to a running klnk-daemon:
//
//   coherence_msgs <socket> register <pid> <vaddr> <size>
//   coherence_msgs <socket> reader <node_id> <vaddr>
//   coherence_msgs <socket> write  <vaddr> <page_size>
//
// `register` creates page-state entries for a region (owner = the daemon's
// local node). `reader` announces a SharedRead copy held by <node_id> (the
// owner records the node as a replica holder). `write` announces an
// exclusive write; the owner transitions to ExclusiveWrite (version++) and
// delivers real invalidation entries to every recorded holder over the data
// plane.

use klnk_net::control_transport::{
    recv_control_message_tokio, send_control_message_tokio, ControlMessagePayload,
};
use tokio::net::UnixStream;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let socket = args
        .get(1)
        .expect("usage: coherence_msgs <socket> register <pid> <vaddr> <size> | reader <node_id> <vaddr> | write <vaddr> <page_size>");
    let mut stream = UnixStream::connect(socket).await?;

    let request = match args.get(2).map(String::as_str) {
        Some("register") => ControlMessagePayload::RegionRegister {
            pid: args.get(3).expect("pid").parse().expect("pid: u32"),
            vaddr: parse_hex(args.get(4).expect("vaddr")),
            size: args.get(5).expect("size").parse().expect("size: usize"),
            flags: 0x3,
            owner: args.get(6).map(|s| s.parse().unwrap_or(0)).unwrap_or(0),
        },
        Some("reader") => ControlMessagePayload::SharedReadAcquire {
            node_id: args
                .get(3)
                .expect("node_id")
                .parse()
                .expect("node_id: u64"),
            vaddr: parse_hex(args.get(4).expect("vaddr")),
        },
        Some("write") => ControlMessagePayload::PageWrite {
            vaddr: parse_hex(args.get(3).expect("vaddr")),
            page_size: args
                .get(4)
                .expect("page_size")
                .parse()
                .expect("page_size: u64"),
        },
        _ => {
            eprintln!("unknown subcommand; use 'register', 'reader', or 'write'");
            std::process::exit(2);
        }
    };

    send_control_message_tokio(&mut stream, &request).await?;
    let resp = recv_control_message_tokio(&mut stream).await?;
    println!("{:?}", resp);
    Ok(())
}

fn parse_hex(s: &str) -> u64 {
    let s = s.trim_start_matches("0x");
    u64::from_str_radix(s, 16).expect("invalid hex vaddr")
}
