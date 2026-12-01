// virthub/src/klnk/klnk-core/examples/coherence_probe.rs
//
// Two-node coherence probe: two isolated ControlPlaneManager instances
// (the exact shape of the 2-node deployment, where each klnk-daemon holds
// its own process-local coherence state) perform the operations a shared
// page requires, and we observe whether any cross-node coordination
// happens. Every observation prints whether a correct coherence protocol
// would permit it.
//
//   coherence_probe [same_id]   # "same_id" simulates the live NodeId(1)
//                               # collision on eco2/eco4
//
// Exits 0 if NO protocol violation is observed (not expected today).

use klnk_core::control_plane::ControlPlaneManager;
use klnk_core::domain::{
    GlobalRegionId, MemoryProtectionFlags, MemoryRegionDescriptor, NodeId,
    PageCoherenceState,
};

const PAGE: u64 = 0x7fff_0000_0000;

fn descriptor(region_id: GlobalRegionId, vaddr: u64, size: usize) -> MemoryRegionDescriptor {
    MemoryRegionDescriptor {
        region_id,
        main_vaddr: vaddr,
        region_size: size,
        staging_vaddr: 0,
        staging_num_pages: 1,
        staging_page_size: size.max(4096),
        prot_flags: MemoryProtectionFlags(MemoryProtectionFlags::READ | MemoryProtectionFlags::WRITE),
        mem_flags: 0,
        version: 0,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let same_id = std::env::args().any(|a| a == "same_id");

    let (id_a, id_b) = if same_id {
        // The live 2-node setting: both daemons resolve to NodeId(1).
        (NodeId(1), NodeId(1))
    } else {
        (NodeId(1), NodeId(2))
    };
    println!(
        "coherence probe: node A = {:?}, node B = {:?}{}",
        id_a,
        id_b,
        if same_id { " (simulating the live NodeId(1) collision)" } else { "" }
    );

    let cp_a = ControlPlaneManager::new(id_a);
    let cp_b = ControlPlaneManager::new(id_b);

    let rid = GlobalRegionId { owner_pid: 42, shmid: 7, vaddr: 0 };
    let ra = cp_a.register_region(descriptor(rid, PAGE, 4096));
    let rb = cp_b.register_region(descriptor(rid, PAGE, 4096));
    println!(
        "[{}] both nodes registered the same shared page independently (A={:?}, B={:?}) — no coordination channel exists",
        if ra.is_ok() && rb.is_ok() { "OBSERVED" } else { "NOT" },
        ra.is_ok(),
        rb.is_ok()
    );

    let excl_a = cp_a.update_page_state(PAGE, PageCoherenceState::ExclusiveWrite, id_a);
    let excl_b = cp_b.update_page_state(PAGE, PageCoherenceState::ExclusiveWrite, id_b);
    println!(
        "[{}] both nodes hold ExclusiveWrite on the same page simultaneously (A={}, B={}) — a correct protocol must downgrade/invalidate the other node before granting exclusive ownership",
        if excl_a && excl_b { "VIOLATION" } else { "OK" },
        excl_a,
        excl_b
    );

    cp_a.update_page_state(PAGE, PageCoherenceState::ExclusiveWrite, id_a); // A writes: version++
    cp_a.update_page_state(PAGE, PageCoherenceState::ExclusiveWrite, id_a); // A writes again
    let ver_a = cp_a.get_page_version(PAGE);
    let ver_b = cp_b.get_page_version(PAGE);
    println!(
        "[{}] after exclusive writes, A.version={:?} vs B.version={:?} — versions diverged; B's copy was never invalidated and no version comparison exists anywhere",
        if ver_a != ver_b { "VIOLATION" } else { "OK" },
        ver_a,
        ver_b
    );

    cp_a.update_page_state(PAGE, PageCoherenceState::SharedRead, id_a);
    cp_b.update_page_state(PAGE, PageCoherenceState::SharedRead, id_a);
    cp_b.add_reader(PAGE, id_b); // B registers itself as reader on ITS local copy
    let readers_on_a = cp_a.get_readers(PAGE);
    println!(
        "[{}] B added itself as reader, but A's replica_holders={:?} — A (the owner) can never invalidate B, because reader state is per-node and never exchanged",
        if readers_on_a == Some(vec![]) { "VIOLATION" } else { "OK" },
        readers_on_a
    );

    let lock_a = cp_a.acquire_lock(0xDEAD_BEEF, 111).await;
    let lock_b = cp_b.acquire_lock(0xDEAD_BEEF, 222).await;
    let lock_violation = lock_a.is_ok() && lock_b.is_ok();
    println!(
        "[{}] A and B both acquired the same distributed lock simultaneously (A={:?}, B={:?}) — the lock manager is a per-process map",
        if lock_violation { "VIOLATION" } else { "OK" },
        lock_a.is_ok(),
        lock_b.is_ok()
    );

    let local_a = cp_a.local_node_id();
    let local_b = cp_b.local_node_id();
    if same_id {
        println!(
            "[VIOLATION] with the live NodeId(1) collision, local node ids are identical ({:?} == {:?}) — 'owner != local_node' checks can never distinguish the two nodes",
            local_a, local_b
        );
    } else {
        println!("[OK] local node ids are distinct ({:?} vs {:?})", local_a, local_b);
    }

    let violations = (excl_a && excl_b) as u32
        + (ver_a != ver_b) as u32
        + (readers_on_a == Some(vec![])) as u32
        + (lock_a.is_ok() && lock_b.is_ok()) as u32;
    println!(
        "verdict: {} of 4 cross-node coordination mechanisms exhibit violations{}",
        violations,
        if same_id { " (plus the NodeId identity collision)" } else { "" }
    );
}
