// virthub/src/klnk/klnk-core/src/control_plane.rs

//! Central control plane coordinator for the KLNK DSM engine.
//!
//! This module manages memory regions, page coherence states, distributed locks,
//! and remote node information. It is transport-agnostic and does not depend on
//! RDMA or serialization libraries.
//!
//! ## Variable‑Sized Coherence Domains
//!
//! Unlike the previous version, this implementation **does not** force a fixed
//! 2 MB alignment when looking up page states.  The caller provides the exact
//! base virtual address that was used when the entry was created.  This allows
//! the system to manage coherence at any granularity (e.g., 4 KB sub‑pages,
//! 128 KB KV‑cache blocks, or 2 MB huge pages).
//!
//! ## Self‑Invalidation Support
//!
//! The `get_page_version` method returns the current version of a coherence
//! entry.  Readers can compare their local version against this value and
//! invalidate their copy when they detect a mismatch – a **lazy, requester‑driven**
//! approach that eliminates writer‑side CPU overhead for invalidation messages.
//!
//! ## Opaque Metadata
//!
//! Each `DistributedPageEntry` now includes an opaque `metadata: Vec<u8>` field.
//! The control plane stores and replicates this field without interpretation,
//! enabling upper layers (e.g., KV‑cache management) to attach serialized
//! policies such as precision levels or sidecar descriptors.

use crate::domain::{
    GlobalRegionId, MemoryRegionDescriptor, NodeId, PageCoherenceState,
    RemoteEndpointInfo, DistributedPageEntry,
};
use dashmap::DashMap;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::RwLock;

#[derive(Debug, Error)]
pub enum ControlPlaneError {
    #[error("Region already registered: {0}")]
    RegionAlreadyExists(GlobalRegionId),

    #[error("Region not found: {0}")]
    RegionNotFound(GlobalRegionId),

    #[error("Virtual address 0x{vaddr:x} not mapped in region {region_id}")]
    AddressNotMapped { region_id: GlobalRegionId, vaddr: u64 },

    #[error("Lock acquisition conflict for resource 0x{resource_id:x} by client PID {client_pid}")]
    LockConflict { resource_id: u64, client_pid: u32 },

    #[error("Lock release error: resource 0x{resource_id:x} not held by client PID {client_pid}")]
    LockNotHeld { resource_id: u64, client_pid: u32 },
}

/// State of an active distributed spinlock / mutex.
#[derive(Debug, Clone)]
pub struct LockState {
    pub resource_id: u64,
    pub current_owner_pid: Option<u32>,
    pub waiting_pids: Vec<u32>,
}

/// Central control plane coordinator managing memory regions, coherence, and lock states.
#[derive(Debug)]
pub struct ControlPlaneManager {
    local_node_id: NodeId,
    regions: DashMap<GlobalRegionId, MemoryRegionDescriptor>,
    page_states: DashMap<u64, Arc<DistributedPageEntry>>,
    remote_nodes: DashMap<NodeId, RemoteEndpointInfo>,
    locks: DashMap<u64, Arc<RwLock<LockState>>>,
}

impl ControlPlaneManager {
    /// Instantiates a new ControlPlaneManager for the local node.
    pub fn new(local_node_id: NodeId) -> Arc<Self> {
        Arc::new(Self {
            local_node_id,
            regions: DashMap::new(),
            page_states: DashMap::new(),
            remote_nodes: DashMap::new(),
            locks: DashMap::new(),
        })
    }

    /// Registers a new virtual memory region with the control plane.
    ///
    /// Page state entries are created for each `staging_page_size` chunk within
    /// the region.  The exact base address of each chunk is stored, enabling
    /// lookups at any granularity.
    ///
    /// This variant initialises all page entries with **empty** opaque metadata.
    /// Use `register_region_with_metadata` or `set_page_metadata` to attach
    /// upper‑layer policies.
    pub fn register_region(
        &self,
        descriptor: MemoryRegionDescriptor,
    ) -> Result<(), ControlPlaneError> {
        self.register_region_with_metadata(descriptor, Vec::new())
    }

    /// Registers a new virtual memory region with the control plane,
    /// assigning the same opaque metadata to every page entry.
    ///
    /// This is a convenience for cases where the entire region shares a single
    /// policy.  For per‑page metadata, use `set_page_metadata` afterwards.
    pub fn register_region_with_metadata(
        &self,
        descriptor: MemoryRegionDescriptor,
        metadata: Vec<u8>,
    ) -> Result<(), ControlPlaneError> {
        self.register_region_owned(descriptor, self.local_node_id, metadata)
    }

    /// Like [`register_region_with_metadata`](Self::register_region_with_metadata),
    /// but every page entry is owned by `owner` instead of the local node.
    /// Replica daemons use this to track remote-owned regions so that
    /// invalidations from the true owner can be applied.
    pub fn register_region_owned(
        &self,
        descriptor: MemoryRegionDescriptor,
        owner: NodeId,
        metadata: Vec<u8>,
    ) -> Result<(), ControlPlaneError> {
        let region_id = descriptor.region_id;

        if self.regions.contains_key(&region_id) {
            return Err(ControlPlaneError::RegionAlreadyExists(region_id));
        }

        let page_size = descriptor.staging_page_size.max(4096);
        let mut curr_addr = descriptor.main_vaddr;
        let end_addr = descriptor.main_vaddr + descriptor.region_size as u64;

        while curr_addr < end_addr {
            let entry = Arc::new(DistributedPageEntry::new_with_metadata(
                curr_addr,
                page_size,
                owner,
                metadata.clone(),
            ));
            self.page_states.insert(curr_addr, entry);
            curr_addr += page_size as u64;
        }

        self.regions.insert(region_id, descriptor);
        Ok(())
    }

    /// Deregisters an active virtual memory region and purges associated page entries.
    pub fn deregister_region(
        &self,
        region_id: GlobalRegionId,
    ) -> Result<(), ControlPlaneError> {
        if let Some((_, descriptor)) = self.regions.remove(&region_id) {
            let page_size = descriptor.staging_page_size.max(4096);
            let mut curr_addr = descriptor.main_vaddr;
            let end_addr = descriptor.main_vaddr + descriptor.region_size as u64;

            while curr_addr < end_addr {
                self.page_states.remove(&curr_addr);
                curr_addr += page_size as u64;
            }

            Ok(())
        } else {
            Err(ControlPlaneError::RegionNotFound(region_id))
        }
    }

    /// Retrieves a copy of a registered region descriptor.
    pub fn get_region(
        &self,
        region_id: GlobalRegionId,
    ) -> Result<MemoryRegionDescriptor, ControlPlaneError> {
        self.regions
            .get(&region_id)
            .map(|r| r.clone())
            .ok_or(ControlPlaneError::RegionNotFound(region_id))
    }

    /// Updates page coherence state upon fault resolution or invalidation.
    ///
    /// If the new state is `ExclusiveWrite`, the version is incremented and the
    /// readers list is cleared.
    pub fn update_page_state(
        &self,
        page_vaddr: u64,
        new_state: PageCoherenceState,
        owner: NodeId,
    ) -> bool {
        if let Some(mut entry) = self.page_states.get_mut(&page_vaddr) {
            let entry = Arc::make_mut(&mut entry);
            entry.coherence_state = new_state;
            entry.primary_owner = owner;
            if new_state == PageCoherenceState::ExclusiveWrite {
                entry.version += 1;
                entry.replica_holders.clear();
            }
            true
        } else {
            false
        }
    }

    /// Batch version of `update_page_state` for multiple pages.
    pub fn update_page_states_batch(
        &self,
        updates: &[(u64, PageCoherenceState, NodeId)],
    ) -> Vec<bool> {
        updates.iter()
            .map(|&(addr, state, owner)| self.update_page_state(addr, state, owner))
            .collect()
    }

    /// Adds a node to the readers list of a page.
    pub fn add_reader(&self, page_vaddr: u64, reader_node: NodeId) -> bool {
        if let Some(mut entry) = self.page_states.get_mut(&page_vaddr) {
            let entry = Arc::make_mut(&mut entry);
            if !entry.replica_holders.contains(&reader_node) {
                entry.replica_holders.push(reader_node);
            }
            true
        } else {
            false
        }
    }

    /// Batch version of `add_reader`.
    pub fn add_readers_batch(&self, additions: &[(u64, NodeId)]) -> Vec<bool> {
        additions.iter()
            .map(|&(addr, node)| self.add_reader(addr, node))
            .collect()
    }

    /// Removes a node from the readers list.
    pub fn remove_reader(&self, page_vaddr: u64, reader_node: NodeId) -> bool {
        if let Some(mut entry) = self.page_states.get_mut(&page_vaddr) {
            let entry = Arc::make_mut(&mut entry);
            entry.replica_holders.retain(|&n| n != reader_node);
            true
        } else {
            false
        }
    }

    /// Batch version of `remove_reader`.
    pub fn remove_readers_batch(&self, removals: &[(u64, NodeId)]) -> Vec<bool> {
        removals.iter()
            .map(|&(addr, node)| self.remove_reader(addr, node))
            .collect()
    }

    /// Gets the readers list for a page.
    pub fn get_readers(&self, page_vaddr: u64) -> Option<Vec<NodeId>> {
        self.page_states
            .get(&page_vaddr)
            .map(|entry| entry.replica_holders.clone())
    }

    /// Applies a remote invalidation: marks the page `Invalid`, removes the
    /// local node from the reader list, and records the writer's new version
    /// so the next fetch targets the current generation.
    pub fn invalidate_page(
        &self,
        page_vaddr: u64,
        new_version: u64,
        local_node: NodeId,
    ) -> bool {
        if let Some(mut entry) = self.page_states.get_mut(&page_vaddr) {
            let entry = Arc::make_mut(&mut entry);
            entry.coherence_state = PageCoherenceState::Invalid;
            entry.version = new_version;
            entry.replica_holders.retain(|&n| n != local_node);
            true
        } else {
            false
        }
    }

    /// Looks up page coherence info for a **specific** base virtual address.
    ///
    /// **Important:** The caller must provide the exact base address that was
    /// used when the entry was created.  No automatic alignment is performed.
    /// This allows coherence entries of any size (variable‑sized domains).
    ///
    /// Returns an `Arc` to avoid cloning the entry.
    pub fn lookup_page_state(&self, vaddr: u64) -> Option<Arc<DistributedPageEntry>> {
        self.page_states.get(&vaddr).map(|entry| entry.clone())
    }

    /// Returns the current version number of a coherence entry.
    pub fn get_page_version(&self, page_vaddr: u64) -> Option<u64> {
        self.page_states.get(&page_vaddr).map(|e| e.version)
    }

    /// Returns a snapshot of all current page states.
    pub fn get_all_page_states(&self) -> Vec<Arc<DistributedPageEntry>> {
        self.page_states.iter().map(|entry| entry.clone()).collect()
    }

    /// Sets the opaque metadata for a specific page.
    ///
    /// This is used by upper layers to attach serialized policies such as
    /// precision levels, sidecar pointers, or head masks.  The DSM core does
    /// not interpret the bytes.
    pub fn set_page_metadata(&self, page_vaddr: u64, metadata: Vec<u8>) -> bool {
        if let Some(mut entry) = self.page_states.get_mut(&page_vaddr) {
            let entry = Arc::make_mut(&mut entry);
            entry.metadata = metadata;
            true
        } else {
            false
        }
    }

    /// Retrieves a clone of the opaque metadata for a page.
    pub fn get_page_metadata(&self, page_vaddr: u64) -> Option<Vec<u8>> {
        self.page_states.get(&page_vaddr).map(|e| e.metadata.clone())
    }

    /// Registers a remote cluster node's endpoint info.
    pub fn register_remote_node(&self, info: RemoteEndpointInfo) {
        self.remote_nodes.insert(info.node_id, info);
    }

    /// Removes a remote node endpoint on disconnect.
    pub fn remove_remote_node(&self, node_id: NodeId) {
        self.remote_nodes.remove(&node_id);
    }

    /// Retrieves endpoint info for a remote node by ID.
    pub fn get_remote_node(&self, node_id: NodeId) -> Option<RemoteEndpointInfo> {
        self.remote_nodes.get(&node_id).map(|entry| entry.clone())
    }

    /// Returns a list of all currently registered remote nodes.
    pub fn get_all_remote_nodes(&self) -> Vec<RemoteEndpointInfo> {
        self.remote_nodes.iter().map(|entry| entry.clone()).collect()
    }

    /// Acquires a distributed lock for a given resource ID.
    pub async fn acquire_lock(
        &self,
        resource_id: u64,
        client_pid: u32,
    ) -> Result<(), ControlPlaneError> {
        let lock_arc = self
            .locks
            .entry(resource_id)
            .or_insert_with(|| {
                Arc::new(RwLock::new(LockState {
                    resource_id,
                    current_owner_pid: None,
                    waiting_pids: Vec::new(),
                }))
            })
            .clone();

        let mut lock_state = lock_arc.write().await;

        match lock_state.current_owner_pid {
            None => {
                lock_state.current_owner_pid = Some(client_pid);
                Ok(())
            }
            Some(owner) if owner == client_pid => Ok(()), // Reentrant acquisition
            Some(_) => {
                if !lock_state.waiting_pids.contains(&client_pid) {
                    lock_state.waiting_pids.push(client_pid);
                }
                Err(ControlPlaneError::LockConflict {
                    resource_id,
                    client_pid,
                })
            }
        }
    }

    /// Releases a distributed lock for a given resource ID.
    pub async fn release_lock(
        &self,
        resource_id: u64,
        client_pid: u32,
    ) -> Result<(), ControlPlaneError> {
        if let Some(lock_arc) = self.locks.get(&resource_id).map(|l| l.clone()) {
            let mut lock_state = lock_arc.write().await;

            if lock_state.current_owner_pid == Some(client_pid) {
                if !lock_state.waiting_pids.is_empty() {
                    let next_owner = lock_state.waiting_pids.remove(0);
                    lock_state.current_owner_pid = Some(next_owner);
                } else {
                    lock_state.current_owner_pid = None;
                }
                Ok(())
            } else {
                Err(ControlPlaneError::LockNotHeld {
                    resource_id,
                    client_pid,
                })
            }
        } else {
            Err(ControlPlaneError::LockNotHeld {
                resource_id,
                client_pid,
            })
        }
    }

    /// Returns the local node ID.
    pub fn local_node_id(&self) -> NodeId {
        self.local_node_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MemoryProtectionFlags;

    fn create_test_descriptor(region_id: GlobalRegionId, vaddr: u64, size: usize, page_size: usize) -> MemoryRegionDescriptor {
        MemoryRegionDescriptor {
            region_id,
            main_vaddr: vaddr,
            region_size: size,
            staging_vaddr: 0,
            staging_num_pages: size / page_size,
            staging_page_size: page_size,
            prot_flags: MemoryProtectionFlags(MemoryProtectionFlags::READ | MemoryProtectionFlags::WRITE),
            mem_flags: 0,
            version: 0,
        }
    }

    #[tokio::test]
    async fn test_region_registration_lifecycle() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let region_id = GlobalRegionId { owner_pid: 100, shmid: 1, vaddr: 0 };
        let descriptor = create_test_descriptor(region_id, 0x7fff_0000_0000, 4 * 1024 * 1024, 2 * 1024 * 1024);

        cp.register_region(descriptor.clone()).expect("Registration should succeed");
        assert_eq!(cp.get_region(region_id).unwrap().main_vaddr, 0x7fff_0000_0000);

        let entry = cp.lookup_page_state(0x7fff_0000_0000).expect("Page state must exist");
        assert_eq!(entry.metadata.len(), 0);
        assert_eq!(entry.coherence_state, PageCoherenceState::Invalid);

        cp.deregister_region(region_id).expect("Deregistration should succeed");
        assert!(cp.get_region(region_id).is_err());
    }

    #[tokio::test]
    async fn test_region_registration_with_metadata() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let region_id = GlobalRegionId { owner_pid: 101, shmid: 2, vaddr: 0 };
        let descriptor = create_test_descriptor(region_id, 0x7fff_1000_0000, 2 * 1024 * 1024, 4096);
        let metadata = vec![1, 2, 3, 4];

        cp.register_region_with_metadata(descriptor, metadata.clone()).unwrap();

        let entry = cp.lookup_page_state(0x7fff_1000_0000).unwrap();
        assert_eq!(entry.metadata, metadata);
        let entry2 = cp.lookup_page_state(0x7fff_1000_1000).unwrap();
        assert_eq!(entry2.metadata, metadata);
    }

    #[tokio::test]
    async fn test_set_and_get_page_metadata() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let region_id = GlobalRegionId { owner_pid: 102, shmid: 3, vaddr: 0 };
        let descriptor = create_test_descriptor(region_id, 0x7fff_2000_0000, 4096, 4096);
        cp.register_region(descriptor).unwrap();

        let vaddr = 0x7fff_2000_0000;
        let new_meta = vec![9, 8, 7];
        assert!(cp.set_page_metadata(vaddr, new_meta.clone()));
        assert_eq!(cp.get_page_metadata(vaddr), Some(new_meta));

        // Non-existent address returns false / None
        assert!(!cp.set_page_metadata(0x1234, vec![0]));
        assert_eq!(cp.get_page_metadata(0x1234), None);
    }

    #[tokio::test]
    async fn test_lock_acquire_and_release() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let resource_id = 0xDEADBEEF;

        cp.acquire_lock(resource_id, 100).await.expect("First acquire should succeed");
        let res = cp.acquire_lock(resource_id, 200).await;
        assert!(matches!(res, Err(ControlPlaneError::LockConflict { .. })));

        cp.release_lock(resource_id, 100).await.expect("Release should succeed");
        cp.release_lock(resource_id, 200).await.expect("Second owner release should succeed");
    }

    #[test]
    fn test_version_increment_on_write() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let region_id = GlobalRegionId { owner_pid: 100, shmid: 1, vaddr: 0 };
        let descriptor = create_test_descriptor(region_id, 0x7fff_0000_0000, 4096, 4096);
        cp.register_region(descriptor).unwrap();
        let vaddr = 0x7fff_0000_0000;

        let entry = cp.lookup_page_state(vaddr).unwrap();
        assert_eq!(entry.version, 0);

        cp.update_page_state(vaddr, PageCoherenceState::ExclusiveWrite, NodeId(1));
        let entry = cp.lookup_page_state(vaddr).unwrap();
        assert_eq!(entry.version, 1);

        cp.update_page_state(vaddr, PageCoherenceState::SharedRead, NodeId(1));
        let entry = cp.lookup_page_state(vaddr).unwrap();
        assert_eq!(entry.version, 1);
    }

    #[test]
    fn test_add_remove_readers() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let region_id = GlobalRegionId { owner_pid: 100, shmid: 1, vaddr: 0 };
        let descriptor = create_test_descriptor(region_id, 0x7fff_0000_0000, 4096, 4096);
        cp.register_region(descriptor).unwrap();
        let vaddr = 0x7fff_0000_0000;
        let node2 = NodeId(2);

        assert!(cp.add_reader(vaddr, node2));
        let readers = cp.get_readers(vaddr).unwrap();
        assert_eq!(readers, vec![node2]);

        assert!(cp.remove_reader(vaddr, node2));
        let readers = cp.get_readers(vaddr).unwrap();
        assert!(readers.is_empty());
    }

    #[test]
    fn test_variable_sized_entries() {
        let cp = ControlPlaneManager::new(NodeId(1));

        // 4 KB page region
        let region_id_4k = GlobalRegionId { owner_pid: 100, shmid: 1, vaddr: 0 };
        let desc_4k = create_test_descriptor(region_id_4k, 0x1000, 12288, 4096);
        cp.register_region(desc_4k).unwrap();

        // 2 MB page region
        let region_id_2m = GlobalRegionId { owner_pid: 101, shmid: 2, vaddr: 0 };
        let desc_2m = create_test_descriptor(region_id_2m, 0x200000, 2 * 1024 * 1024, 2 * 1024 * 1024);
        cp.register_region(desc_2m).unwrap();

        assert!(cp.lookup_page_state(0x1000).is_some());
        assert!(cp.lookup_page_state(0x2000).is_some());
        assert!(cp.lookup_page_state(0x200000).is_some());

        assert_eq!(cp.get_page_version(0x1000), Some(0));
        cp.update_page_state(0x1000, PageCoherenceState::ExclusiveWrite, NodeId(1));
        assert_eq!(cp.get_page_version(0x1000), Some(1));
        assert_eq!(cp.get_page_version(0x2000), Some(0));
        assert_eq!(cp.get_page_version(0x200000), Some(0));
    }

    #[test]
    fn test_get_all_remote_nodes() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let node2 = NodeId(2);
        let info = RemoteEndpointInfo::new(node2, "192.168.1.2:19001".parse().unwrap());
        cp.register_remote_node(info);
        let all = cp.get_all_remote_nodes();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].node_id, node2);
    }

    #[test]
    fn test_register_region_owned_assigns_remote_owner() {
        let cp = ControlPlaneManager::new(NodeId(1));
        let region_id = GlobalRegionId { owner_pid: 100, shmid: 1, vaddr: 0 };
        let descriptor = create_test_descriptor(region_id, 0x7fff_0000_0000, 8192, 4096);

        // Register with a remote primary owner (replica-side tracking).
        cp.register_region_owned(descriptor, NodeId(2), vec![7, 7])
            .unwrap();

        for addr in [0x7fff_0000_0000u64, 0x7fff_0000_1000u64] {
            let entry = cp.lookup_page_state(addr).expect("page entry must exist");
            assert_eq!(entry.primary_owner, NodeId(2), "entries must carry the remote owner");
            assert_eq!(entry.metadata, vec![7, 7]);
        }

        // Duplicate registration must still be rejected.
        let descriptor2 = create_test_descriptor(region_id, 0x7fff_0000_0000, 8192, 4096);
        let err = cp.register_region_owned(descriptor2, NodeId(2), vec![]);
        assert!(matches!(err, Err(ControlPlaneError::RegionAlreadyExists(_))));
    }

    #[test]
    fn test_invalidate_page_applies_version_and_removes_reader() {
        let cp = ControlPlaneManager::new(NodeId(2));
        let region_id = GlobalRegionId { owner_pid: 100, shmid: 1, vaddr: 0 };
        let descriptor = create_test_descriptor(region_id, 0x7fff_0000_0000, 4096, 4096);
        // Remote-owned page (owner Node 1) with the local node (2) as reader.
        cp.register_region_owned(descriptor, NodeId(1), vec![]).unwrap();
        let vaddr = 0x7fff_0000_0000u64;
        cp.update_page_state(vaddr, PageCoherenceState::SharedRead, NodeId(1));
        cp.add_reader(vaddr, NodeId(2));
        cp.add_reader(vaddr, NodeId(3));

        // Remote invalidation with a new version.
        let ok = cp.invalidate_page(vaddr, 42, NodeId(2));
        assert!(ok);

        let entry = cp.lookup_page_state(vaddr).unwrap();
        assert_eq!(entry.coherence_state, PageCoherenceState::Invalid);
        assert_eq!(entry.version, 42, "the writer's new version must be recorded");
        assert_eq!(entry.replica_holders, vec![NodeId(3)], "local reader removed");

        // Unknown page -> false.
        assert!(!cp.invalidate_page(0xdead_beef, 1, NodeId(2)));
    }
}
