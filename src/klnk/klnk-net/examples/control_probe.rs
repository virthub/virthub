// virthub/src/klnk/klnk-net/examples/control_probe.rs
//
// Control-plane probe for a running klnk-daemon.
//
// Exercises the daemon's Unix control socket end-to-end using the real
// klnk-net framed protocol (6-byte header + bincode payload):
//
//   control_probe <socket_path>
//
// Sequence: heartbeat, region register, duplicate register (must fail),
// lock acquire/release, region deregister, duplicate deregister (must fail).
// Exits 0 only if every expectation is met.

use klnk_net::control_transport::{
    recv_control_message_tokio, send_control_message_tokio, ControlMessagePayload,
};
use tokio::net::UnixStream;

const REGION_VADDR: u64 = 0x7fff_3000_0000;
const REGION_SIZE: usize = 2 * 1024 * 1024; // 2 MiB

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .expect("usage: control_probe <socket_path>");
    let mut stream = UnixStream::connect(&path).await?;
    println!("connected to {}", path);

    let mut failures: u32 = 0;

    macro_rules! roundtrip {
        ($req:expr, $what:expr, $expect_success:expr) => {{
            send_control_message_tokio(&mut stream, &$req).await?;
            let resp = recv_control_message_tokio(&mut stream).await?;
            let ok = matches!(
                &resp,
                ControlMessagePayload::ResponseAck { success, .. } if *success == $expect_success
            );
            println!(
                "[{}] {} => {:?}",
                if ok { "PASS" } else { "FAIL" },
                $what,
                resp
            );
            if !ok {
                failures += 1;
            }
        }};
    }

    roundtrip!(
        ControlMessagePayload::Heartbeat { node_id: 2, timestamp: 1234567890 },
        "heartbeat",
        true
    );

    roundtrip!(
        ControlMessagePayload::RegionRegister {
            pid: 4242,
            vaddr: REGION_VADDR,
            size: REGION_SIZE,
            flags: 0x3,
            owner: 0,
        },
        "region register (2 MiB)",
        true
    );

    roundtrip!(
        ControlMessagePayload::RegionRegister {
            pid: 4242,
            vaddr: REGION_VADDR,
            size: REGION_SIZE,
            flags: 0x3,
            owner: 0,
        },
        "duplicate register (expect failure)",
        false
    );

    roundtrip!(
        ControlMessagePayload::LockAcquire { region_id: REGION_VADDR, offset: 111, len: 0, pid: 4242 },
        "lock acquire",
        true
    );

    roundtrip!(
        ControlMessagePayload::LockRelease { region_id: REGION_VADDR, offset: 111, len: 0, pid: 4242 },
        "lock release",
        true
    );

    roundtrip!(
        ControlMessagePayload::RegionDeregister { pid: 4242, vaddr: REGION_VADDR },
        "region deregister",
        true
    );

    roundtrip!(
        ControlMessagePayload::RegionDeregister { pid: 4242, vaddr: REGION_VADDR },
        "deregister again (expect failure)",
        false
    );

    println!("control_probe done: {} failure(s)", failures);
    std::process::exit(if failures == 0 { 0 } else { 1 });
}
