// virthub/src/klnk/klnk-shim/src/uffd_client.rs

//! In-process userfaultfd client (the arming side of the DSM paging path).
//!
//! `userfaultfd` is per-process: a daemon's UFFD descriptor can only arm the
//! daemon's own address space, so region arming must happen inside the target
//! application. This module provides [`UffdRegionClient`] for the shim (or any
//! in-process embedder): it creates the handler, registers the application's
//! KV-cache regions, and runs the fault-resolution loop in the background.
//! Faults are resolved with UFFDIO_MOVE from the staging pool (with a
//! UFFDIO_COPY fallback on older kernels), or fetched from the remote owner
//! through the RMA engine when the page is remote-owned.

use klnk_core::control_plane::{ControlPlaneError, ControlPlaneManager};
use klnk_core::domain::{GlobalRegionId, MemoryProtectionFlags, MemoryRegionDescriptor, NodeId};
use klnk_uffd::handler::{UffdHandler, UffdHandlerError};
use librmashim::{RdmaEndpointConfig, RmaError, RmaTransportEngine};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use store::staging_pool::{StagingPoolError, StagingMemoryPool, PAGE_SIZE_4K};
use thiserror::Error;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum UffdClientError {
    #[error("UFFD handler error: {0}")]
    Handler(#[from] UffdHandlerError),

    #[error("Staging pool error: {0}")]
    Staging(#[from] StagingPoolError),

    #[error("RMA engine error: {0}")]
    Rma(#[from] RmaError),

    #[error("Control plane error: {0}")]
    ControlPlane(#[from] ControlPlaneError),
}

/// Armed UFFD client running inside the application process.
pub struct UffdRegionClient {
    handler: Arc<UffdHandler>,
    running: Arc<AtomicBool>,
}

impl UffdRegionClient {
    /// Creates the client and starts the background fault-resolution loop.
    ///
    /// Must be called from within a multi-threaded Tokio runtime; the poll
    /// loop is a Tokio task (the handler spawns resolution tasks internally).
    pub fn start(
        node_id: u64,
        staging_pages: usize,
        rma_config: RdmaEndpointConfig,
        listen_addr: SocketAddr,
    ) -> Result<Self, UffdClientError> {
        let control_plane = ControlPlaneManager::new(NodeId(node_id));
        let staging_pool = StagingMemoryPool::new(staging_pages, PAGE_SIZE_4K, 0)?;
        let rma_engine = RmaTransportEngine::auto_detect(rma_config, listen_addr)?;
        let handler = Arc::new(UffdHandler::new(control_plane, staging_pool, rma_engine)?);

        let running = Arc::new(AtomicBool::new(true));
        let poll_handler = handler.clone();
        let poll_running = running.clone();
        tokio::spawn(async move {
            info!("UFFD client poll loop started");
            while poll_running.load(Ordering::Relaxed) {
                match poll_handler.poll_and_handle(200) {
                    Ok(_) => {}
                    Err(e) => warn!("UFFD poll error: {e}"),
                }
                // The poll is a blocking syscall with no internal awaits;
                // yield so the runtime can schedule the fault-resolution
                // tasks spawned by the handler (without this, a busy poll
                // loop starves them on the worker's local queue).
                tokio::task::yield_now().await;
            }
            info!("UFFD client poll loop stopped");
        });

        Ok(Self { handler, running })
    }

    /// Arms a page-aligned region: registers it with the userfaultfd and
    /// tracks its pages in the control plane (locally owned). After this,
    /// accesses to PROT_NONE pages inside the region fault into the
    /// resolution loop and complete with staged (or remotely fetched) data.
    pub async fn arm_region(
        &self,
        region_id: GlobalRegionId,
        vaddr: u64,
        size: usize,
    ) -> Result<(), UffdClientError> {
        if vaddr % 4096 != 0 || size % 4096 != 0 {
            return Err(UffdClientError::Handler(UffdHandlerError::InvalidRegion(
                format!("Region 0x{:x} size {} not page-aligned", vaddr, size),
            )));
        }

        let desc = MemoryRegionDescriptor {
            region_id,
            main_vaddr: vaddr,
            region_size: size,
            staging_vaddr: 0,
            staging_num_pages: 0,
            staging_page_size: PAGE_SIZE_4K,
            prot_flags: MemoryProtectionFlags(0x7),
            mem_flags: 0,
            version: 0,
        };

        let local = self.handler.control_plane().local_node_id();
        self.handler
            .control_plane()
            .register_region_owned(desc.clone(), local, vec![])?;
        self.handler.register_region(&desc).await?;
        info!("Armed UFFD region {:?} (0x{:x}, {})", region_id, vaddr, size);
        Ok(())
    }

    /// Stops the background poll loop.
    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }

    /// Access to the underlying handler (stats, control plane, engine).
    pub fn handler(&self) -> &Arc<UffdHandler> {
        &self.handler
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Maps one lazily-allocated RW page: the first access raises a MISSING
    /// fault (the page is not yet present) that the userfaultfd must resolve
    /// before the access completes. PROT_NONE would instead deliver SIGSEGV
    /// after resolution, since the VMA protection is unchanged by
    /// UFFDIO_MOVE/COPY.
    fn map_faulting_page() -> *mut u8 {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed");
        ptr as *mut u8
    }

    /// Probes for userfaultfd availability; CI runners on kernels without
    /// userfaultfd (or with it seccomp-blocked) must skip, not hang.
    fn userfaultfd_available() -> bool {
        let fd = unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC) };
        if fd >= 0 {
            unsafe { libc::close(fd as i32) };
            true
        } else {
            eprintln!("userfaultfd unavailable (errno {}); skipping UFFD test", -fd);
            false
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_uffd_arm_and_fault_resolution_roundtrip() {
        if !userfaultfd_available() {
            return;
        }
        let page = map_faulting_page();

        let client = UffdRegionClient::start(
            1,
            4,
            RdmaEndpointConfig::default(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .expect("start client");

        let region_id = GlobalRegionId {
            owner_pid: std::process::id(),
            shmid: -1,
            vaddr: page as u64,
        };
        client
            .arm_region(region_id, page as u64, 4096)
            .await
            .expect("arm region");

        // Faulting access from another thread: the write blocks until the
        // background loop resolves the MISSING fault via MOVE/COPY. (Raw
        // pointers are not Send; pass the address as usize.)
        let page_addr = page as usize;
        let fault_thread = std::thread::spawn(move || {
            let page = page_addr as *mut u8;
            unsafe { std::ptr::write_volatile(page, 0xABu8) };
            unsafe { std::ptr::read_volatile(page) }
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut resolved = false;
        while Instant::now() < deadline {
            if fault_thread.is_finished() {
                resolved = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !resolved {
            // The faulting thread can be stuck inside the page fault forever
            // on kernels that cannot resolve it; leak the thread instead of
            // joining so the suite fails fast rather than hanging CI.
            panic!("the missing fault must be resolved within 10 s (thread abandoned)");
        }

        assert_eq!(fault_thread.join().expect("fault thread"), 0xABu8);

        let stats = client.handler().get_stats();
        assert_eq!(stats.total_faults, 1, "exactly one fault processed");
        assert_eq!(stats.failed_faults, 0, "no failed resolutions");
        assert!(
            stats.move_operations + stats.copy_operations >= 1,
            "resolution must use MOVE or COPY"
        );

        client.stop();
        unsafe { libc::munmap(page as *mut _, 4096) };
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_uffd_arm_rejects_unaligned_region() {
        let client = UffdRegionClient::start(
            1,
            2,
            RdmaEndpointConfig::default(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .expect("start client");

        let region_id = GlobalRegionId {
            owner_pid: std::process::id(),
            shmid: -1,
            vaddr: 0x1001,
        };
        let err = client.arm_region(region_id, 0x1001, 4096).await;
        assert!(err.is_err(), "unaligned region must be rejected");
        client.stop();
    }
}
