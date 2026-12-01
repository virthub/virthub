// virthub/src/klnk/klnk-daemon/src/lib.rs

//! KLNK Daemon library.
//!
//! The daemon manages memory regions, handles userfaultfd events, coordinates
//! distributed coherence, exposes metadata over the data plane, and runs the
//! prefetch engine. `run_daemon` loads the configuration from
//! `VIRTHUB_CONFIG`; `run_daemon_with_config` takes an explicit
//! `VirthubConfig` (used by integration tests and embeddings).

pub mod invalidation;
pub mod limits;
pub mod prefetch;
pub mod rdma_metadata;
pub mod uffd_batch;

use klnk_core::control_plane::ControlPlaneManager;
use klnk_core::domain::{
    GlobalRegionId, MemoryProtectionFlags, MemoryRegionDescriptor, NodeId,
};
use klnk_ebpf::EbpfTraceManager;
use klnk_net::control_transport::{
    recv_control_message_tokio, send_control_message_tokio, ControlMessagePayload,
};
use klnk_uffd::handler::UffdHandler;
use librmashim::{RdmaEndpointConfig, RmaTransportEngine};
use store::staging_pool::{StagingMemoryPool, PAGE_SIZE_2M};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::task;
use tracing::{debug, error, info, warn};
use virthub_config::VirthubConfig;
use prefetch::{create_prefetch_engine, PrefetchConfig};
use rdma_metadata::{init_metadata_publisher, start_periodic_push};
use uffd_batch::UffdBatchProcessor;
use invalidation::start_invalidation_poller;
use limits::{DaemonResourceConfig, ResourceLimiter};

fn pin_thread_to_core(core_id: usize) -> Result<(), String> {
    let mut cpuset: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    unsafe { libc::CPU_SET(core_id, &mut cpuset); }
    let tid = unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t };
    if tid < 0 {
        return Err("Failed to get tid".to_string());
    }
    let ret = unsafe {
        libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &cpuset)
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(format!("Failed: {}", std::io::Error::last_os_error()))
    }
}

fn get_core_id_for_numa_node(numa_node: i32) -> Option<usize> {
    if numa_node < 0 {
        None
    } else {
        Some((numa_node as usize) * 2)
    }
}

pub fn spawn_pinned_task<F>(numa_node: i32, future: F) -> task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let core_id = get_core_id_for_numa_node(numa_node);
    task::spawn(async move {
        if let Some(cid) = core_id {
            if let Err(e) = pin_thread_to_core(cid) {
                warn!("Failed to pin task: {}", e);
            }
        }
        future.await
    })
}

/// Runs the daemon with an explicit configuration.
pub async fn run_daemon_with_config(
    app_config: VirthubConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let _ = tracing_subscriber::fmt::try_init();
    info!("Starting klnk-daemon...");

    // Log precision configuration
    info!(
        "Precision configuration loaded: format_generation={}, sink_window={}, local_window={}, critical_layers={}, thresholds=({:.2}/{:.2}/{:.2}/{:.2})",
        app_config.precision.format_generation,
        app_config.precision.sink_window,
        app_config.precision.local_window,
        app_config.precision.critical_layer_count,
        app_config.precision.elevated_pressure_threshold,
        app_config.precision.nominal_pressure_threshold,
        app_config.precision.critical_pressure_threshold,
        app_config.precision.critical_relax_threshold,
    );

    let numa_node = app_config.tuning.numa_node;

    // 1. RMA engine
    let addr_str = format!("0.0.0.0:{}", app_config.transport.tcp.tcp_port);
    let listen_addr: SocketAddr = addr_str.parse()?;
    let verbs_config = RdmaEndpointConfig {
        // An empty configured device name means "auto-detect"; previously it
        // was passed through verbatim and misreported hardware acceleration.
        device_name: if app_config.transport.rdma.device_name.is_empty() {
            None
        } else {
            Some(app_config.transport.rdma.device_name.clone())
        },
        enable_gdr: app_config.transport.rdma.enable_gdr,
        rq_prepost_count: app_config.transport.rdma.rq_prepost_count as u32,
        control_immediate: app_config.transport.rdma.control_immediate,
        // Bind the real TCP data-plane server here (client-only engines leave
        // this unset).
        bind_addr: Some(listen_addr),
        ..Default::default()
    };
    let rma_engine = RmaTransportEngine::auto_detect(verbs_config, listen_addr)?;
    info!(
        "RMA engine initialized (hardware: {})",
        rma_engine.is_hardware_accelerated()
    );

    // 2. Control plane
    let node_id_val = app_config.parsed_node_id();
    let control_plane = ControlPlaneManager::new(NodeId(node_id_val));
    info!("Control plane local node id: {:?}", control_plane.local_node_id());

    // 3. RDMA metadata publisher
    let metadata_publisher = init_metadata_publisher(control_plane.clone(), rma_engine.clone())?;
    info!(
        "RDMA metadata published: vaddr=0x{:x}, rkey={}, version={}",
        metadata_publisher.get_metadata_region().map(|r| r.vaddr).unwrap_or(0),
        metadata_publisher.get_metadata_region().map(|r| r.rkey).unwrap_or(0),
        metadata_publisher.metadata_version()
    );

    let metadata_publisher = Arc::new(metadata_publisher);
    let _metadata_push_handle = start_periodic_push(metadata_publisher.clone(), 500);

    // 3b. Peer discovery: register peers that introduce themselves (no reply —
    // both sides introduce themselves to their configured peers, so replying
    // here would create an infinite ping-pong), and introduce ourselves to the
    // peers listed in [cluster].
    let meta_region = metadata_publisher
        .get_metadata_region()
        .expect("metadata region registered");
    let inval_buffer = metadata_publisher.get_invalidation_buffer();
    let inval_region_rkey = metadata_publisher
        .get_invalidation_region()
        .map(|r| r.rkey)
        .unwrap_or(0);
    // Advertised (connectable) address: prefer the configured data_bind_addr.
    let advertised_addr: SocketAddr = app_config
        .general
        .data_bind_addr
        .parse()
        .unwrap_or(listen_addr);
    {
        let cp_for_intro = control_plane.clone();
        rma_engine.set_peer_intro_callback(move |intro: librmashim::PeerIntro| {
            let peer_addr: SocketAddr = match intro.socket_addr.parse() {
                Ok(a) => a,
                Err(e) => {
                    warn!("Peer introduction with invalid address '{}': {e}", intro.socket_addr);
                    return;
                }
            };
            let info = klnk_core::domain::RemoteEndpointInfo {
                node_id: NodeId(intro.node_id),
                socket_addr: peer_addr,
                metadata_vaddr: intro.metadata_vaddr,
                metadata_rkey: intro.metadata_rkey,
                metadata_len: intro.metadata_len,
                metadata_version: 0,
                invalidation_vaddr: intro.invalidation_vaddr,
                invalidation_rkey: intro.invalidation_rkey,
                invalidation_len: intro.invalidation_len,
                numa_node: intro.numa_node,
                supports_gdr: intro.supports_gdr,
            };
            info!(
                "Peer introduced itself: node {:?} at {} (metadata 0x{:x}/rkey {})",
                info.node_id, peer_addr, info.metadata_vaddr, info.metadata_rkey
            );
            cp_for_intro.register_remote_node(info);
        });
    }
    // Introduce ourselves to every configured peer (with retries, since peers
    // may still be starting up).
    for peer_str in &app_config.cluster.peers {
        if let Ok(peer_addr) = peer_str.parse::<SocketAddr>() {
            let engine = rma_engine.clone();
            let own = librmashim::PeerIntro {
                node_id: node_id_val,
                socket_addr: advertised_addr.to_string(),
                metadata_vaddr: meta_region.vaddr,
                metadata_rkey: meta_region.rkey,
                metadata_len: meta_region.length,
                invalidation_vaddr: inval_buffer.vaddr(),
                invalidation_rkey: inval_region_rkey,
                invalidation_len: inval_buffer.size(),
                numa_node: 0,
                supports_gdr: false,
            };
            tokio::spawn(async move {
                for attempt in 0..10 {
                    match engine.introduce_peer(peer_addr, own.clone()).await {
                        Ok(()) => {
                            info!("Introduced ourselves to peer {peer_addr}");
                            break;
                        }
                        Err(e) => {
                            debug!("Introduction to {peer_addr} failed (attempt {attempt}): {e}");
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                }
            });
        } else {
            warn!("Invalid cluster peer address '{}'; ignoring", peer_str);
        }
    }

    // 4. Staging pool
    let num_pages = app_config.klnk.staging_num_pages;
    let page_size = PAGE_SIZE_2M;
    let staging_pool_numa = numa_node.max(0) as u32;
    let staging_pool = StagingMemoryPool::new(num_pages, page_size, staging_pool_numa)?;

    if let Ok(region) = rma_engine.register_staging_pool(
        staging_pool.base_address(),
        staging_pool.total_size(),
    ) {
        info!(
            "Staging pool registered for RDMA: vaddr=0x{:x}, rkey={}",
            region.vaddr, region.rkey
        );
    } else {
        warn!("Failed to register staging pool with RDMA.");
    }

    // 5. Prefetch engine
    let prefetch_config = PrefetchConfig {
        max_concurrent_requests: 16,
        max_prefetch_count: app_config.master.scheduler.prefetch_window,
        enabled: true,
    };
    let (mut prefetch_engine, prefetch_tx) = create_prefetch_engine(
        control_plane.clone(),
        rma_engine.clone(),
        staging_pool.clone(),
        prefetch_config,
    );
    let prefetched_pages = prefetch_engine.get_prefetched_pages();
    prefetch_engine.start();

    // 6. eBPF telemetry
    if app_config.ebpf.enabled {
        info!("eBPF telemetry enabled.");
        let (ebpf_manager, mut event_rx) = EbpfTraceManager::new(app_config.clone(), 1024);
        if let Err(e) = ebpf_manager.attach_probes() {
            error!("Failed to attach eBPF probes: {}", e);
        }
        let prefetch_tx_clone = prefetch_tx.clone();
        spawn_pinned_task(numa_node, async move {
            while let Some(event) = event_rx.recv().await {
                if let Some(rec) = ebpf_manager.analyze_event(event) {
                    if let Err(e) = prefetch_tx_clone.send(rec) {
                        warn!("Failed to send prefetch rec: {}", e);
                        break;
                    }
                }
            }
        });
    }

    // 7. UFFD handler
    let mut uffd_handler = UffdHandler::new(
        control_plane.clone(),
        staging_pool.clone(),
        rma_engine.clone(),
    )?;
    uffd_handler.set_prefetched_pages(prefetched_pages);
    let uffd_handler = Arc::new(uffd_handler);

    let uffd_handler_clone = uffd_handler.clone();
    spawn_pinned_task(numa_node, async move {
        let config = uffd_batch::UffdBatchConfig::default();
        let processor = UffdBatchProcessor::new(uffd_handler_clone, config);
        processor.run_loop().await;
    });

    // 8. Invalidation buffer poller
    let inval_buffer = metadata_publisher.get_invalidation_buffer();
    let cp_inval = control_plane.clone();
    let rma_inval = rma_engine.clone();
    spawn_pinned_task(numa_node, async move {
        start_invalidation_poller(cp_inval, rma_inval, inval_buffer).await;
    });

    // 9. Resource limiter (real implementation; accounts the staging pool)
    let default_limiter = DaemonResourceConfig::default();
    let limiter_config = DaemonResourceConfig {
        max_staging_bytes: if app_config.tuning.memlock_limit > 0 {
            app_config.tuning.memlock_limit
        } else {
            default_limiter.max_staging_bytes
        },
        ..default_limiter
    };
    let limiter = match ResourceLimiter::new(limiter_config) {
        Ok(l) => l,
        Err(e) => {
            warn!("Invalid resource limit configuration ({e}); using defaults.");
            ResourceLimiter::new(DaemonResourceConfig::default()).expect("default limiter config is valid")
        }
    };
    if let Err(e) = limiter.reserve_memory(staging_pool.total_size()) {
        warn!("Staging pool exceeds configured memory limit: {e}");
    }
    let limiter_clone = limiter.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Err(e) = limiter_clone.check_backpressure() {
                warn!("Backpressure: {}", e);
            }
        }
    });

    // 10. Control socket
    let socket_path = app_config.general.control_socket.clone();
    if let Some(parent) = std::path::Path::new(&socket_path).parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let _ = tokio::fs::remove_file(&socket_path).await;
    let listener = UnixListener::bind(&socket_path)?;
    info!("Listening on Unix socket: {}", socket_path);

    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let shutdown_flag_clone = shutdown_flag.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.expect("Failed to listen for ctrl_c");
        info!("Received shutdown signal");
        shutdown_flag_clone.store(true, Ordering::SeqCst);
    });

    // Bound concurrent control clients; each gets an idle read timeout so a
    // silent client cannot pin a task forever.
    let client_semaphore = Arc::new(tokio::sync::Semaphore::new(128));
    let idle_timeout = Duration::from_secs(60);

    loop {
        if shutdown_flag.load(Ordering::SeqCst) {
            info!("Shutting down control socket loop");
            break;
        }

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                shutdown_flag.store(true, Ordering::SeqCst);
                break;
            }
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _addr)) => {
                        let permit = match client_semaphore.clone().try_acquire_owned() {
                            Ok(p) => p,
                            Err(_) => {
                                warn!("Control client limit reached; rejecting connection");
                                continue;
                            }
                        };
                        if let Err(e) = limiter.register_descriptor() {
                            warn!("Descriptor limit reached; rejecting connection: {e}");
                            continue;
                        }
                        let cp = control_plane.clone();
                        let rma = rma_engine.clone();
                        let pubr = metadata_publisher.clone();
                        let limiter_clone = limiter.clone();
                        tokio::spawn(async move {
                            let _permit = permit; // released on task exit
                            if let Err(e) = handle_client(stream, cp, rma, pubr, idle_timeout).await {
                                error!("Client error: {}", e);
                            }
                            limiter_clone.unregister_descriptor();
                        });
                    }
                    Err(e) => {
                        if shutdown_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        warn!("Accept error: {}", e);
                    }
                }
            }
        }
    }

    info!("Daemon shutdown complete");
    Ok(())
}

/// Runs the daemon, loading the configuration from `VIRTHUB_CONFIG`
/// (or `conf/virthub.toml`).
pub async fn run_daemon() -> Result<(), Box<dyn std::error::Error>> {
    let app_config = VirthubConfig::load_default()
        .unwrap_or_else(|e| {
            warn!("Failed to load configuration ({e}); using default config.");
            VirthubConfig::default()
        });
    run_daemon_with_config(app_config).await
}

async fn handle_client(
    mut stream: UnixStream,
    control_plane: Arc<ControlPlaneManager>,
    _rma_engine: Arc<RmaTransportEngine>,
    metadata_publisher: Arc<rdma_metadata::RdmaMetadataPublisher>,
    idle_timeout: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let payload = match tokio::time::timeout(idle_timeout, recv_control_message_tokio(&mut stream)).await {
            Ok(recv) => match recv {
                Ok(msg) => msg,
                Err(e) => {
                    if let klnk_net::control_transport::TransportError::IoError(io_err) = &e {
                        if io_err.kind() == std::io::ErrorKind::UnexpectedEof {
                            info!("Client disconnected.");
                            return Ok(());
                        }
                    }
                    error!("Recv error: {}", e);
                    return Err(e.into());
                }
            },
            Err(_elapsed) => {
                info!("Client idle timeout after {}s; closing connection", idle_timeout.as_secs());
                return Ok(());
            }
        };
        let response =
            process_control_payload(payload, &control_plane, &metadata_publisher).await;
        if let Err(e) = send_control_message_tokio(&mut stream, &response).await {
            error!("Send error: {}", e);
            return Err(e.into());
        }
    }
}

async fn process_control_payload(
    payload: ControlMessagePayload,
    control_plane: &ControlPlaneManager,
    metadata_publisher: &Arc<rdma_metadata::RdmaMetadataPublisher>,
) -> ControlMessagePayload {
    match payload {
        ControlMessagePayload::RegionRegister { pid, vaddr, size, flags, owner } => {
            // Regions created from arbitrary vaddrs are POSIX mmap regions;
            // per the domain model, shmid = -1 marks them as such, and the
            // region discriminator is carried by the base vaddr itself (the
            // 64-bit address is never truncated into an i32).
            let region_id = GlobalRegionId {
                owner_pid: pid,
                shmid: -1,
                vaddr,
            };
            let desc = MemoryRegionDescriptor {
                region_id,
                main_vaddr: vaddr,
                region_size: size,
                staging_vaddr: 0,
                staging_num_pages: 0,
                staging_page_size: 4096,
                prot_flags: MemoryProtectionFlags(flags),
                mem_flags: 0,
                version: 0,
            };
            // owner == 0 means the local node owns the region; otherwise the
            // caller specifies the (remote) primary owner.
            let owner = if owner == 0 {
                control_plane.local_node_id()
            } else {
                NodeId(owner)
            };
            match control_plane.register_region_owned(desc, owner, Vec::new()) {
                Ok(_) => ControlMessagePayload::ResponseAck {
                    success: true,
                    message: "OK".to_string(),
                },
                Err(e) => ControlMessagePayload::ResponseAck {
                    success: false,
                    message: e.to_string(),
                },
            }
        }
        ControlMessagePayload::RegionDeregister { pid, vaddr } => {
            let region_id = GlobalRegionId {
                owner_pid: pid,
                shmid: -1,
                vaddr,
            };
            match control_plane.deregister_region(region_id) {
                Ok(_) => ControlMessagePayload::ResponseAck {
                    success: true,
                    message: "OK".to_string(),
                },
                Err(e) => ControlMessagePayload::ResponseAck {
                    success: false,
                    message: e.to_string(),
                },
            }
        }
        ControlMessagePayload::LockAcquire { region_id, offset: _, len: _, pid } => {
            match control_plane.acquire_lock(region_id, pid).await {
                Ok(_) => ControlMessagePayload::ResponseAck {
                    success: true,
                    message: "OK".to_string(),
                },
                Err(e) => ControlMessagePayload::ResponseAck {
                    success: false,
                    message: e.to_string(),
                },
            }
        }
        ControlMessagePayload::LockRelease { region_id, offset: _, len: _, pid } => {
            match control_plane.release_lock(region_id, pid).await {
                Ok(_) => ControlMessagePayload::ResponseAck {
                    success: true,
                    message: "OK".to_string(),
                },
                Err(e) => ControlMessagePayload::ResponseAck {
                    success: false,
                    message: e.to_string(),
                },
            }
        }
        ControlMessagePayload::Heartbeat { .. } => ControlMessagePayload::ResponseAck {
            success: true,
            message: "Heartbeat".to_string(),
        },
        ControlMessagePayload::SharedReadAcquire { node_id, vaddr } => {
            let ok = control_plane.add_reader(vaddr, NodeId(node_id));
            ControlMessagePayload::ResponseAck {
                success: ok,
                message: if ok {
                    format!("node {} recorded as reader", node_id)
                } else {
                    "page not found".to_string()
                },
            }
        }
        ControlMessagePayload::PageWrite { vaddr, page_size } => {
            // Capture replica holders BEFORE the ExclusiveWrite transition,
            // because that transition clears the reader list.
            let holders = control_plane.get_readers(vaddr).unwrap_or_default();
            let local = control_plane.local_node_id();
            let ok = control_plane.update_page_state(
                vaddr,
                klnk_core::domain::PageCoherenceState::ExclusiveWrite,
                local,
            );
            if ok {
                let new_version = control_plane.get_page_version(vaddr).unwrap_or(0);
                let mut invalidated = 0usize;
                for holder in &holders {
                    match metadata_publisher
                        .send_invalidation(*holder, vaddr, new_version, page_size)
                        .await
                    {
                        Ok(()) => invalidated += 1,
                        Err(e) => warn!("Failed to invalidate holder {:?}: {}", holder, e),
                    }
                }
                ControlMessagePayload::ResponseAck {
                    success: true,
                    message: format!(
                        "ExclusiveWrite granted (version {}); invalidated {}/{} holder(s)",
                        new_version,
                        invalidated,
                        holders.len()
                    ),
                }
            } else {
                ControlMessagePayload::ResponseAck {
                    success: false,
                    message: "page not found".to_string(),
                }
            }
        },
        ControlMessagePayload::QueryMetadata => {
            // The snapshot carries the pre-refresh version counter value.
            let snapshot_version = metadata_publisher.metadata_version();
            match metadata_publisher.refresh_metadata() {
                Ok(()) => ControlMessagePayload::MetadataResponse {
                    version: snapshot_version,
                    payload: metadata_publisher.snapshot_payload_bytes(),
                },
                Err(e) => ControlMessagePayload::ResponseAck {
                    success: false,
                    message: e.to_string(),
                },
            }
        }
        _ => ControlMessagePayload::ResponseAck {
            success: false,
            message: "Unsupported".to_string(),
        },
    }
}
