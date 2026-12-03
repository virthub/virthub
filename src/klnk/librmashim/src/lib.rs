// virthub/src/klnk/librmashim/src/lib.rs

#![allow(missing_docs)]
//! High‑performance RMA transport shim with RDMA (Verbs) and TCP (`io_uring`) backends.
//!
//! This crate provides a unified interface for one‑sided RDMA operations, memory region
//! registration, atomic operations, and automatic fallback to TCP when RDMA is unavailable.
//!
//! The current implementation uses a **software fallback** provider (no hardware acceleration)
//! that manages metadata and completion counters but does not move actual data. A real
//! Verbs‑based provider can be added later behind a feature flag.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tracing::{debug, info, warn};

mod mr_registry;
mod rdma_provider;
mod rq_refill;
mod socket_provider;
pub mod socket_server;

pub use mr_registry::{MemoryRegion, MemoryRegionError, MemoryRegionRegistry};
pub use rdma_provider::{CompletionQueue, ProtectionDomain, QpState, QueuePair, RdmaProvider};
pub use rq_refill::{ReceiveBufferSlot, RqConfig, RqRefillManager};
pub use socket_provider::{SocketProviderError, SocketTransportFallback};
pub use socket_server::{PeerIntro, SocketRequest, SocketResponse, STATUS_ERR, STATUS_OK};

#[derive(Debug, Error)]
pub enum RmaError {
    #[error("InfiniBand/RoCE device not found: {0}")]
    DeviceNotFound(String),

    #[error("Failed to create Verbs context or protection domain")]
    ContextCreationFailed,

    #[error("Memory region registration failed at vaddr 0x{vaddr:x}, size {size}")]
    MemoryRegistrationFailed { vaddr: u64, size: usize },

    #[error("Queue pair error on endpoint {0}")]
    QueuePairError(String),

    #[error("Completion queue error: {0}")]
    CompletionError(String),

    #[error("Network I/O error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Operation not yet implemented: {0}")]
    Unimplemented(String),
}

pub use RmaError as RmaEngineError;

/// Advanced RDMA endpoint tuning parameters.
#[derive(Debug, Clone)]
pub struct RdmaEndpointConfig {
    pub device_name: Option<String>,
    pub enable_gdr: bool,
    pub rq_prepost_count: u32,
    pub control_immediate: bool,
    pub bind_addr: Option<SocketAddr>,
    pub max_recv_wr: u32,
    pub max_send_wr: u32,
    pub selective_signaling: bool,
    pub signal_batch_size: u32,
    pub inline_data_max: u32,
    pub enable_srq: bool,
}

impl Default for RdmaEndpointConfig {
    fn default() -> Self {
        Self {
            device_name: None,
            enable_gdr: true,
            rq_prepost_count: 512,
            control_immediate: true,
            bind_addr: None,
            max_recv_wr: 1024,
            max_send_wr: 1024,
            selective_signaling: true,
            signal_batch_size: 8,
            inline_data_max: 64,
            enable_srq: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisteredRegion {
    pub lkey: u32,
    pub rkey: u32,
    pub vaddr: u64,
    pub length: usize,
    pub gpu_id: Option<u32>,
}

pub type MemoryRegionHandle = RegisteredRegion;

#[derive(Debug, Clone)]
pub struct Completion {
    pub opcode: u32,
    pub status: u32,
    pub wr_id: u64,
    pub immediate_data: Option<u32>,
}

pub struct RmaTransportEngine {
    #[allow(dead_code)]
    config: RdmaEndpointConfig,
    #[allow(dead_code)]
    listen_addr: SocketAddr,
    #[allow(dead_code)]
    active_device: Option<String>,
    hardware_accelerated: bool,
    next_rkey: AtomicU32,
    registered_regions: parking_lot::RwLock<HashMap<u32, RegisteredRegion>>,
    completed_ops: AtomicU64,
    rdma_provider: Option<Arc<RdmaProvider>>,
    /// Serializes remote CAS operations (single mutex: adequate for the
    /// socket data plane where CAS is a read-modify-write over TCP).
    cas_lock: parking_lot::Mutex<()>,
    /// Callback invoked when a peer introduces itself over the data plane.
    peer_intro_cb: parking_lot::RwLock<Option<Arc<dyn Fn(PeerIntro) + Send + Sync>>>,
    /// Actual bound data-plane address (set after the listener binds).
    bound_addr: parking_lot::RwLock<Option<SocketAddr>>,
    /// Pool of reusable data-plane TCP connections keyed by peer. The
    /// socket data plane previously opened a fresh connection per operation,
    /// paying TCP setup and slow-start on every block transfer; pooled
    /// streams remove that per-request machinery.
    socket_pool: std::sync::Mutex<HashMap<SocketAddr, Vec<tokio::net::TcpStream>>>,
}

impl RmaTransportEngine {
    pub fn auto_detect(
        config: RdmaEndpointConfig,
        listen_addr: SocketAddr,
    ) -> Result<Arc<Self>, RmaError> {
        info!("Initializing RMA Transport Engine at {}", listen_addr);

        let active_device = if let Some(ref dev_name) = config.device_name {
            info!("User requested explicit RDMA device: {}", dev_name);
            Some(dev_name.clone())
        } else {
            let detected = Self::detect_verbs_hardware();
            if let Some(ref dev) = detected {
                info!("Auto-detected hardware RDMA device: {}", dev);
            } else {
                warn!("No hardware RDMA devices detected. Falling back to TCP/software transport.");
            }
            detected
        };

        let is_hw = active_device.is_some();

        let rdma_provider = RdmaProvider::new(config.clone())
            .map_err(|_e| RmaError::ContextCreationFailed)?;
        if let Err(e) = rdma_provider.enable_optimizations() {
            warn!("Could not enable RDMA optimizations: {}", e);
        }

        let engine = Arc::new(Self {
            config,
            listen_addr,
            active_device,
            hardware_accelerated: is_hw,
            next_rkey: AtomicU32::new(1001),
            registered_regions: parking_lot::RwLock::new(HashMap::new()),
            completed_ops: AtomicU64::new(0),
            rdma_provider: Some(Arc::new(rdma_provider)),
            cas_lock: parking_lot::Mutex::new(()),
            peer_intro_cb: parking_lot::RwLock::new(None),
            bound_addr: parking_lot::RwLock::new(None),
            socket_pool: std::sync::Mutex::new(HashMap::new()),
        });

        // In software mode, start the real TCP data-plane server when a bind
        // address is configured (the daemon sets this; client-only connectors
        // leave it unset and act purely as requestors).
        if !is_hw && engine.config.bind_addr.is_some() {
            let engine_clone = engine.clone();
            tokio::spawn(async move {
                match socket_server::bind_server(engine_clone.clone()).await {
                    Ok(addr) => {
                        engine_clone.set_bound_addr(addr);
                        info!("Socket data plane listening on {}", addr);
                    }
                    Err(e) => warn!("Failed to bind socket data plane: {}", e),
                }
            });
        }

        Ok(engine)
    }

    fn detect_verbs_hardware() -> Option<String> {
        if std::path::Path::new("/sys/class/infiniband").exists() {
            if let Ok(entries) = std::fs::read_dir("/sys/class/infiniband") {
                for entry in entries.flatten() {
                    if let Ok(name) = entry.file_name().into_string() {
                        return Some(name);
                    }
                }
            }
        }
        None
    }

    pub fn is_hardware_accelerated(&self) -> bool {
        self.hardware_accelerated
    }

    /// Returns the configured data-plane bind address, if any.
    pub fn bind_addr(&self) -> Option<SocketAddr> {
        self.config.bind_addr
    }

    /// Returns the listen address the engine was constructed with.
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Records the actual bound data-plane address (after the listener binds).
    pub fn set_bound_addr(&self, addr: SocketAddr) {
        *self.bound_addr.write() = Some(addr);
    }

    /// Returns the actual bound data-plane address, if the listener is up.
    pub fn bound_addr(&self) -> Option<SocketAddr> {
        *self.bound_addr.read()
    }

    /// Installs the callback invoked when a peer introduces itself over the
    /// socket data plane (used by the daemon to register remote nodes).
    pub fn set_peer_intro_callback<F>(&self, cb: F)
    where
        F: Fn(PeerIntro) + Send + Sync + 'static,
    {
        *self.peer_intro_cb.write() = Some(Arc::new(cb));
    }

    /// Introduces this process to a peer: sends our metadata/invalidation
    /// buffer descriptors so the peer can register us as a remote node.
    pub async fn introduce_peer(
        &self,
        peer_addr: SocketAddr,
        intro: PeerIntro,
    ) -> Result<(), RmaError> {
        use socket_server::{recv_typed, send_typed, SocketRequest, SocketResponse};
        let mut stream = tokio::net::TcpStream::connect(peer_addr)
            .await
            .map_err(|e| RmaError::IoError(e))?;
        send_typed(&mut stream, &SocketRequest::Intro { intro })
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
        match recv_typed(&mut stream).await {
            Ok(SocketResponse::Ack { status: 0, .. }) => Ok(()),
            Ok(SocketResponse::Ack { status: _, message }) => Err(RmaError::IoError(
                std::io::Error::other(format!("peer rejected introduction: {message}")),
            )),
            Ok(_) => Err(RmaError::IoError(std::io::Error::other(
                "unexpected introduction response",
            ))),
            Err(e) => Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
        }
    }

    pub fn register_memory_region(
        &self,
        vaddr: u64,
        length: usize,
        gpu_id: Option<u32>,
    ) -> Result<RegisteredRegion, RmaError> {
        if vaddr == 0 || length == 0 {
            return Err(RmaError::MemoryRegistrationFailed { vaddr, size: length });
        }

        // Duplicate detection and insertion are performed under the same write
        // lock, closing the previous check-then-act race.
        let mut map = self.registered_regions.write();
        for region in map.values() {
            if region.vaddr == vaddr && region.length == length && region.gpu_id == gpu_id {
                return Ok(*region);
            }
        }

        let reg = if let Some(ref provider) = self.rdma_provider {
            let flags = if gpu_id.is_some() { 0x3 } else { 0x3 };
            let mr = provider
                .register_region(vaddr, length, flags)
                .map_err(|_e| RmaError::MemoryRegistrationFailed { vaddr, size: length })?;
            RegisteredRegion {
                lkey: mr.lkey,
                rkey: mr.rkey,
                vaddr: mr.vaddr,
                length: mr.size,
                gpu_id,
            }
        } else {
            let key = self.next_rkey.fetch_add(1, Ordering::SeqCst);
            RegisteredRegion {
                lkey: key,
                rkey: key,
                vaddr,
                length,
                gpu_id,
            }
        };
        map.insert(reg.rkey, reg);
        Ok(reg)
    }

    pub fn deregister_memory_region(&self, rkey: u32) -> Result<(), RmaError> {
        if let Some(ref provider) = self.rdma_provider {
            provider
                .deregister_region(rkey)
                .map_err(|_| RmaError::MemoryRegistrationFailed { vaddr: 0, size: 0 })?;
        }
        self.registered_regions.write().remove(&rkey);
        Ok(())
    }

    /// Maximum streams kept per peer in the socket pool.
    const SOCKET_POOL_MAX: usize = 8;

    /// Takes a pooled stream for `peer`, or opens a new connection.
    async fn take_stream(
        &self,
        peer: SocketAddr,
    ) -> Result<tokio::net::TcpStream, RmaError> {
        if let Some(stream) = self
            .socket_pool
            .lock()
            .unwrap()
            .get_mut(&peer)
            .and_then(|v| v.pop())
        {
            return Ok(stream);
        }
        tokio::net::TcpStream::connect(peer)
            .await
            .map_err(RmaError::IoError)
    }

    /// Returns a healthy stream to the pool (dropped when the pool is full).
    fn put_stream(&self, peer: SocketAddr, stream: tokio::net::TcpStream) {
        let mut pool = self.socket_pool.lock().unwrap();
        let entry = pool.entry(peer).or_default();
        if entry.len() < Self::SOCKET_POOL_MAX {
            entry.push(stream);
        }
    }

    /// Runs `op` on a pooled connection, reconnecting and retrying once on
    /// failure (a stale pooled stream is simply replaced).
    async fn with_pooled_stream<T, F>(
        &self,
        peer: SocketAddr,
        mut op: F,
    ) -> Result<T, RmaError>
    where
        F: for<'a> FnMut(
            &'a mut tokio::net::TcpStream,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, RmaError>> + Send + 'a>,
        >,
        T: Send,
    {
        let mut stream = self.take_stream(peer).await?;
        match op(&mut stream).await {
            Ok(v) => {
                self.put_stream(peer, stream);
                Ok(v)
            }
            Err(_) => {
                let mut fresh = tokio::net::TcpStream::connect(peer)
                    .await
                    .map_err(RmaError::IoError)?;
                match op(&mut fresh).await {
                    Ok(v) => {
                        self.put_stream(peer, fresh);
                        Ok(v)
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    pub async fn rdma_read(
        &self,
        peer_addr: SocketAddr,
        remote_vaddr: u64,
        rkey: u32,
        local_vaddr: u64,
        len: usize,
    ) -> Result<(), RmaError> {
        if self.hardware_accelerated {
            if let Some(ref provider) = self.rdma_provider {
                provider
                    .post_read(peer_addr, remote_vaddr, rkey, local_vaddr, len)
                    .map_err(|e| RmaError::QueuePairError(e.to_string()))?;
            }
            self.completed_ops.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            return Ok(());
        }

        // Real TCP data plane over a pooled connection.
        use socket_server::{send_typed, SocketRequest};
        let result = self.with_pooled_stream(peer_addr, move |stream| Box::pin(async move {
            send_typed(
                stream,
                &SocketRequest::Read { rkey, vaddr: remote_vaddr, len: len as u32 },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            // Fast path: the frame is [4-byte total len][bincode header:
            // variant u32 + status u8 + len u64][raw region bytes] — byte-
            // identical to bincode(SocketResponse::Data). Read the payload
            // straight into the destination buffer (no intermediate copy).
            use tokio::io::AsyncReadExt;
            let mut fh = [0u8; 4];
            stream.read_exact(&mut fh).await?;
            let frame_len = u32::from_be_bytes(fh) as usize;
            if frame_len != 13 + len {
                return Err(RmaError::IoError(std::io::Error::other(format!(
                    "unexpected read frame length {frame_len}, expected {}",
                    13 + len
                ))));
            }
            let mut header = [0u8; 13];
            stream.read_exact(&mut header).await?;
            let variant = u32::from_le_bytes(header[0..4].try_into().unwrap());
            let status = header[4];
            let data_len = u64::from_le_bytes(header[5..13].try_into().unwrap());
            if variant != 0 || status != STATUS_OK || data_len != len as u64 {
                return Err(RmaError::QueuePairError(format!(
                    "remote read failed: status {status}"
                )));
            }
            // Safety: local_vaddr is the caller's registered destination.
            let dst = unsafe { std::slice::from_raw_parts_mut(local_vaddr as *mut u8, len) };
            stream.read_exact(dst).await?;
            Ok(())
        }))
        .await;
        if result.is_ok() {
            self.completed_ops.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    /// Fetches a batch of remote ranges over ONE pooled connection, sending
    /// every request before reading any response (pipelined). This removes
    /// the per-request round trip that dominated prefetch-style bursts in the
    /// strictly half-duplex per-op path.
    pub async fn rdma_read_batch(
        &self,
        peer_addr: SocketAddr,
        reqs: &[(u64, u32, u64, usize)], // (remote_vaddr, rkey, local_vaddr, len)
    ) -> Result<(), RmaError> {
        if self.hardware_accelerated {
            for &(vaddr, rkey, local_vaddr, len) in reqs {
                self.rdma_read(peer_addr, vaddr, rkey, local_vaddr, len).await?;
            }
            return Ok(());
        }
        use socket_server::{recv_typed, send_typed, SocketRequest, SocketResponse};
        let n_reqs = reqs.len();
        let reqs = std::sync::Arc::new(reqs.to_vec());
        let result = self.with_pooled_stream(peer_addr, move |stream| {
            let reqs = reqs.clone();
            Box::pin(async move {
            for &(vaddr, rkey, _, len) in reqs.iter() {
                send_typed(stream, &SocketRequest::Read { rkey, vaddr, len: len as u32 })
                    .await
                    .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            }
            for &(_, _, local_vaddr, len) in reqs.iter() {
                match recv_typed(stream).await {
                    Ok(SocketResponse::Data { status: STATUS_OK, data }) => {
                        if data.len() != len {
                            return Err(RmaError::IoError(std::io::Error::other(format!(
                                "short read: expected {len} bytes, got {}",
                                data.len()
                            ))));
                        }
                        // Safety: caller-provided registered destination.
                        unsafe {
                            std::ptr::copy_nonoverlapping(data.as_ptr(), local_vaddr as *mut u8, len);
                        }
                    }
                    Ok(SocketResponse::Data { status, .. }) => {
                        return Err(RmaError::QueuePairError(format!(
                            "remote read failed: status {status}"
                        )));
                    }
                    Ok(SocketResponse::Ack { status, message }) => {
                        return Err(RmaError::QueuePairError(format!(
                            "remote read failed (status {status}): {message}"
                        )));
                    }
                    Ok(_) => {
                        return Err(RmaError::IoError(std::io::Error::other(
                            "unexpected read response",
                        )));
                    }
                    Err(e) => {
                        return Err(RmaError::IoError(std::io::Error::other(e.to_string())));
                    }
                }
            }
            Ok(())
        })
        })
        .await;
        if result.is_ok() {
            self.completed_ops.fetch_add(n_reqs as u64, Ordering::Relaxed);
        }
        result
    }

    pub async fn rdma_write(
        &self,
        peer_addr: SocketAddr,
        remote_vaddr: u64,
        rkey: u32,
        local_vaddr: u64,
        len: usize,
    ) -> Result<(), RmaError> {
        if self.hardware_accelerated {
            if let Some(ref provider) = self.rdma_provider {
                provider
                    .post_write(peer_addr, remote_vaddr, rkey, local_vaddr, len)
                    .map_err(|e| RmaError::QueuePairError(e.to_string()))?;
            }
            self.completed_ops.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            return Ok(());
        }

        use socket_server::{recv_typed, send_typed, SocketRequest, SocketResponse};
        let result = self.with_pooled_stream(peer_addr, move |stream| Box::pin(async move {
            let mut data = vec![0u8; len];
            unsafe {
                std::ptr::copy_nonoverlapping(local_vaddr as *const u8, data.as_mut_ptr(), len);
            }
            send_typed(
                stream,
                &SocketRequest::Write { rkey, vaddr: remote_vaddr, data, immediate: None },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            match recv_typed(stream).await {
                Ok(SocketResponse::Ack { status: STATUS_OK, .. }) => Ok(()),
                Ok(SocketResponse::Ack { status, message }) => Err(RmaError::QueuePairError(
                    format!("remote write failed (status {status}): {message}"),
                )),
                Ok(_) => Err(RmaError::IoError(std::io::Error::other("unexpected write response"))),
                Err(e) => Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
            }
        }))
        .await;
        if result.is_ok() {
            self.completed_ops.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub async fn rdma_write_immediate(
        &self,
        peer_addr: SocketAddr,
        remote_vaddr: u64,
        rkey: u32,
        local_vaddr: u64,
        len: usize,
        immediate_data: u32,
    ) -> Result<(), RmaError> {
        if self.hardware_accelerated {
            // No verbs backend yet; fall through to the plain write so the
            // payload still lands (the immediate is dropped with a warning).
            warn!("Hardware write-immediate not implemented; sending plain write");
            return self.rdma_write(peer_addr, remote_vaddr, rkey, local_vaddr, len).await;
        }

        use socket_server::{recv_typed, send_typed, SocketRequest, SocketResponse};
        let result = self.with_pooled_stream(peer_addr, move |stream| Box::pin(async move {
            let mut data = vec![0u8; len];
            unsafe {
                std::ptr::copy_nonoverlapping(local_vaddr as *const u8, data.as_mut_ptr(), len);
            }
            send_typed(
                stream,
                &SocketRequest::Write { rkey, vaddr: remote_vaddr, data, immediate: Some(immediate_data) },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            match recv_typed(stream).await {
                Ok(SocketResponse::Ack { status: STATUS_OK, .. }) => Ok(()),
                Ok(SocketResponse::Ack { status, message }) => Err(RmaError::QueuePairError(
                    format!("remote write-immediate failed (status {status}): {message}"),
                )),
                Ok(_) => Err(RmaError::IoError(std::io::Error::other("unexpected write response"))),
                Err(e) => Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
            }
        }))
        .await;
        if result.is_ok() {
            self.completed_ops.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub async fn rdma_atomic_cas(
        &self,
        peer_addr: SocketAddr,
        remote_vaddr: u64,
        rkey: u32,
        compare: u64,
        swap: u64,
    ) -> Result<u64, RmaError> {
        if self.hardware_accelerated {
            if let Some(ref provider) = self.rdma_provider {
                let old = provider
                    .post_atomic_cas(peer_addr, remote_vaddr, rkey, compare, swap)
                    .map_err(|e| RmaError::CompletionError(e.to_string()))?;
                self.completed_ops.fetch_add(1, Ordering::Relaxed);
                return Ok(old);
            }
            self.completed_ops.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            return Ok(compare);
        }

        use socket_server::{recv_typed, send_typed, SocketRequest, SocketResponse};
        let result = self.with_pooled_stream(peer_addr, move |stream| Box::pin(async move {
            send_typed(
                stream,
                &SocketRequest::Cas { rkey, vaddr: remote_vaddr, compare, swap },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            match recv_typed(stream).await {
                Ok(SocketResponse::CasResult { status: STATUS_OK, old_value }) => Ok(old_value),
                Ok(SocketResponse::CasResult { status, .. })
                | Ok(SocketResponse::Ack { status, .. }) => {
                    Err(RmaError::CompletionError(format!("remote CAS failed: status {status}")))
                }
                Ok(_) => Err(RmaError::IoError(std::io::Error::other("unexpected CAS response"))),
                Err(e) => Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
            }
        }))
        .await;
        if result.is_ok() {
            self.completed_ops.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub async fn poll_completions(&self, _timeout: Duration) -> Result<Vec<Completion>, RmaError> {
        if let Some(ref provider) = self.rdma_provider {
            let count = provider
                .poll_cq(16)
                .map_err(|e| RmaError::CompletionError(e.to_string()))?;
            if count > 0 {
                return Ok(vec![Completion {
                    opcode: 0,
                    status: 0,
                    wr_id: 0,
                    immediate_data: None,
                }; count]);
            }
            return Ok(Vec::new());
        }
        let count = self.completed_ops.load(Ordering::Relaxed);
        if count > 0 {
            self.completed_ops.store(0, Ordering::Relaxed);
            Ok(vec![Completion {
                opcode: 0,
                status: 0,
                wr_id: 0,
                immediate_data: None,
            }])
        } else {
            Ok(Vec::new())
        }
    }

    pub fn register_staging_pool(
        &self,
        vaddr: u64,
        length: usize,
    ) -> Result<RegisteredRegion, RmaError> {
        self.register_memory_region(vaddr, length, None)
    }

    /// Handles a data-plane request from a remote peer against our registered
    /// memory regions. Mirrors one-sided RDMA semantics: only regions that
    /// were explicitly registered (rkey + vaddr) can be read, written, or
    /// CAS'd.
    /// Validates a READ against the registered regions and returns the raw
    /// region slice pointer and length (no copy). `None` when out of bounds.
    pub(crate) fn resolve_read_region(
        &self,
        rkey: u32,
        vaddr: u64,
        len: u64,
    ) -> Option<(*const u8, usize)> {
        let region = self.registered_regions.read().get(&rkey).copied()?;
        let offset = vaddr.checked_sub(region.vaddr)?;
        if offset + len > region.length as u64 {
            return None;
        }
        Some(((region.vaddr + offset) as *const u8, len as usize))
    }

    pub fn handle_socket_request(&self, req: SocketRequest) -> SocketResponse {
        use socket_server::{SocketRequest, SocketResponse, STATUS_ERR, STATUS_OK};

        fn bounds_err(rkey: u32, vaddr: u64, len: u64) -> SocketResponse {
            SocketResponse::Ack {
                status: STATUS_ERR,
                message: format!("invalid access rkey={rkey} vaddr=0x{vaddr:x} len={len}"),
            }
        }

        match req {
            SocketRequest::Read { rkey, vaddr, len } => {
                // Fast path handled in serve_connection; this arm remains for
                // completeness and unit-level callers.
                let region = match self.registered_regions.read().get(&rkey).copied() {
                    Some(r) => r,
                    None => return bounds_err(rkey, vaddr, len as u64),
                };
                let Some(offset) = vaddr.checked_sub(region.vaddr) else {
                    return bounds_err(rkey, vaddr, len as u64);
                };
                if offset + len as u64 > region.length as u64 {
                    return bounds_err(rkey, vaddr, len as u64);
                }
                let mut data = vec![0u8; len as usize];
                // Safety: the range was validated against a region this
                // process registered with real backing memory.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (region.vaddr + offset) as *const u8,
                        data.as_mut_ptr(),
                        len as usize,
                    );
                }
                SocketResponse::Data { status: STATUS_OK, data }
            }
            SocketRequest::Write { rkey, vaddr, data, immediate: _immediate } => {
                let region = match self.registered_regions.read().get(&rkey).copied() {
                    Some(r) => r,
                    None => return bounds_err(rkey, vaddr, data.len() as u64),
                };
                let Some(offset) = vaddr.checked_sub(region.vaddr) else {
                    return bounds_err(rkey, vaddr, data.len() as u64);
                };
                if offset + data.len() as u64 > region.length as u64 {
                    return bounds_err(rkey, vaddr, data.len() as u64);
                }
                // Safety: validated registered region.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        (region.vaddr + offset) as *mut u8,
                        data.len(),
                    );
                }
                SocketResponse::Ack {
                    status: STATUS_OK,
                    message: format!("wrote {} bytes", data.len()),
                }
            }
            SocketRequest::Cas { rkey, vaddr, compare, swap } => {
                let region = match self.registered_regions.read().get(&rkey).copied() {
                    Some(r) => r,
                    None => return bounds_err(rkey, vaddr, 8),
                };
                let Some(offset) = vaddr.checked_sub(region.vaddr) else {
                    return bounds_err(rkey, vaddr, 8);
                };
                if offset + 8 > region.length as u64 {
                    return bounds_err(rkey, vaddr, 8);
                }
                // Serialize remote CAS against other in-flight CAS requests.
                let _guard = self.cas_lock.lock();
                // Safety: validated registered region.
                let old_value = unsafe {
                    let ptr = (region.vaddr + offset) as *mut u64;
                    let old = ptr.read_unaligned();
                    if old == compare {
                        ptr.write_unaligned(swap);
                    }
                    old
                };
                SocketResponse::CasResult { status: STATUS_OK, old_value }
            }
            SocketRequest::Intro { intro } => {
                let cb = self.peer_intro_cb.read().clone();
                match cb {
                    Some(cb) => {
                        cb(intro);
                        SocketResponse::Ack { status: STATUS_OK, message: "peer registered".into() }
                    }
                    None => SocketResponse::Ack {
                        status: STATUS_ERR,
                        message: "this node does not accept introductions".into(),
                    },
                }
            }
        }
    }

    /// Appends an invalidation entry to a peer's invalidation ring over the
    /// socket data plane. All requests run on a single connection so their
    /// order is preserved:
    ///   1. read the remote tail
    ///   2. write the 32-byte entry with valid=0
    ///   3. write the 8-byte commit flag (valid=1)
    ///   4. CAS the tail from expected to expected+1 (retried on contention)
    pub async fn append_invalidation(
        &self,
        peer_addr: SocketAddr,
        inval_vaddr: u64,
        inval_rkey: u32,
        vaddr: u64,
        new_version: u64,
        page_size: u64,
    ) -> Result<(), RmaError> {
        use socket_server::{recv_typed, send_typed, SocketRequest, SocketResponse, STATUS_OK};
        const NUM_ENTRIES: u64 = 1024;
        const ENTRY_SIZE: u64 = 32;

        let mut stream = self.take_stream(peer_addr).await?;
        let mut result = Err(RmaError::CompletionError(
            "invalidation tail CAS kept losing contention".to_string(),
        ));

        for attempt in 0..3 {
            // 1. Read the remote tail (offset 8 in the ring).
            send_typed(
                &mut stream,
                &SocketRequest::Read { rkey: inval_rkey, vaddr: inval_vaddr + 8, len: 8 },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            let tail = match recv_typed(&mut stream).await {
                Ok(SocketResponse::Data { status: STATUS_OK, data }) => {
                    u64::from_le_bytes(data[..8].try_into().unwrap_or([0u8; 8]))
                }
                Ok(SocketResponse::Ack { status, message }) => {
                    return Err(RmaError::QueuePairError(format!(
                        "tail read failed (status {status}): {message}"
                    )));
                }
                Ok(_) => return Err(RmaError::IoError(std::io::Error::other("unexpected tail response"))),
                Err(e) => return Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
            };

            let entry_addr = inval_vaddr + 16 + (tail % NUM_ENTRIES) * ENTRY_SIZE;

            // 2. Write the payload with valid=0 (not yet committed).
            let mut entry = [0u8; 32];
            entry[8..16].copy_from_slice(&vaddr.to_le_bytes());
            entry[16..24].copy_from_slice(&new_version.to_le_bytes());
            entry[24..32].copy_from_slice(&page_size.to_le_bytes());
            send_typed(
                &mut stream,
                &SocketRequest::Write {
                    rkey: inval_rkey,
                    vaddr: entry_addr,
                    data: entry.to_vec(),
                    immediate: None,
                },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            match recv_typed(&mut stream).await {
                Ok(SocketResponse::Ack { status: STATUS_OK, .. }) => {}
                Ok(SocketResponse::Ack { status, message }) => {
                    return Err(RmaError::QueuePairError(format!(
                        "entry write failed (status {status}): {message}"
                    )));
                }
                Ok(_) => return Err(RmaError::IoError(std::io::Error::other("unexpected entry write response"))),
                Err(e) => return Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
            }

            // 3. Commit: write the valid flag last.
            send_typed(
                &mut stream,
                &SocketRequest::Write {
                    rkey: inval_rkey,
                    vaddr: entry_addr,
                    data: 1u64.to_le_bytes().to_vec(),
                    immediate: None,
                },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            match recv_typed(&mut stream).await {
                Ok(SocketResponse::Ack { status: STATUS_OK, .. }) => {}
                Ok(SocketResponse::Ack { status, message }) => {
                    return Err(RmaError::QueuePairError(format!(
                        "commit write failed (status {status}): {message}"
                    )));
                }
                Ok(_) => return Err(RmaError::IoError(std::io::Error::other("unexpected commit response"))),
                Err(e) => return Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
            }

            // 4. CAS the tail to publish the entry.
            send_typed(
                &mut stream,
                &SocketRequest::Cas {
                    rkey: inval_rkey,
                    vaddr: inval_vaddr + 8,
                    compare: tail,
                    swap: tail + 1,
                },
            )
            .await
            .map_err(|e| RmaError::IoError(std::io::Error::other(e.to_string())))?;
            match recv_typed(&mut stream).await {
                Ok(SocketResponse::CasResult { status: STATUS_OK, old_value }) => {
                    if old_value == tail {
                        result = Ok(());
                        break;
                    }
                    // Concurrent writer advanced the tail; back off and retry.
                    debug!("Invalidation tail CAS contention ({} != {}); retrying", old_value, tail);
                    tokio::time::sleep(std::time::Duration::from_millis(
                        10 * (attempt as u64 + 1),
                    ))
                    .await;
                }
                Ok(SocketResponse::CasResult { status, .. }) | Ok(SocketResponse::Ack { status, .. }) => {
                    return Err(RmaError::CompletionError(format!("tail CAS failed: status {status}")));
                }
                Ok(_) => return Err(RmaError::IoError(std::io::Error::other("unexpected CAS response"))),
                Err(e) => return Err(RmaError::IoError(std::io::Error::other(e.to_string()))),
            }
        }

        if result.is_ok() {
            self.put_stream(peer_addr, stream);
        }
        result
    }

    pub fn config(&self) -> &RdmaEndpointConfig {
        &self.config
    }

    pub fn completed_operations_count(&self) -> u64 {
        self.completed_ops.load(Ordering::Relaxed)
    }

    pub fn enable_srq(&self) -> Result<(), RmaError> {
        // SRQ is not implemented; requesting it must fail, requesting to
        // disable (the default) is a no-op success. (Previously inverted.)
        if self.config.enable_srq {
            return Err(RmaError::Unimplemented("SRQ support not yet implemented".to_string()));
        }
        Ok(())
    }

    pub fn set_inline_threshold(&self, _max_bytes: u32) -> Result<(), RmaError> {
        Ok(())
    }
}

#[cfg(test)]
mod engine_tests {
    use super::*;
    use std::net::SocketAddr;

    fn engine() -> Arc<RmaTransportEngine> {
        let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
        RmaTransportEngine::auto_detect(RdmaEndpointConfig::default(), listen).expect("engine")
    }

    #[tokio::test]
    async fn test_hardware_accelerated_branch_completes_ops() {
        // No RDMA hardware exists in tests; force the provider branch so the
        // hardware-accelerated code path of read/write/cas/immediate is
        // exercised (it previously had zero coverage).
        let mut engine = engine();
        Arc::get_mut(&mut engine)
            .expect("unique owner")
            .hardware_accelerated = true;

        let peer: SocketAddr = "127.0.0.1:19002".parse().unwrap();
        let buf: &'static mut [u8] = Box::leak(vec![0x11u8; 4096].into_boxed_slice());
        let vaddr = buf.as_ptr() as u64;

        engine
            .rdma_read(peer, vaddr, 1, vaddr, 4096)
            .await
            .expect("read");
        engine
            .rdma_write(peer, vaddr, 1, vaddr, 4096)
            .await
            .expect("write");
        let old = engine
            .rdma_atomic_cas(peer, vaddr, 1, 7, 42)
            .await
            .expect("cas");
        assert_eq!(old, 7, "software CAS returns the compare value");
        engine
            .rdma_write_immediate(peer, vaddr, 1, vaddr, 4096, 0xAA)
            .await
            .expect("write-immediate");

        assert_eq!(
            engine.completed_operations_count(),
            4,
            "all four ops must complete"
        );
        assert!(
            buf.iter().all(|&b| b == 0x11),
            "the software provider must not move memory"
        );
    }
}
