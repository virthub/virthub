// tests/config_integration.rs
//
// Integration test: loads the shipped conf/virthub.toml and verifies every
// configuration section parses into the expected values, then initializes the
// master components (scheduler, Raft engine) and all three connectors from it.
//
// Runs from the repository root (the test reads conf/virthub.toml).

use klnk_core::domain::NodeId;
use master::raft_state::RaftEngine;
use master::scheduler::ClusterScheduler;
use store::tier_manager::StorageTierManager;
use virthub_config::VirthubConfig;
use virthub_connector_lmcache::VirthubLmCacheConnector;
use virthub_connector_sglang::VirthubSglangConnector;
use virthub_connector_vllm::VirthubVllmConnector;

const CONFIG_FILE_PATH: &str = "conf/virthub.toml";

fn load_config() -> VirthubConfig {
    assert!(
        std::path::Path::new(CONFIG_FILE_PATH).exists(),
        "Configuration file {} does not exist!",
        CONFIG_FILE_PATH
    );
    VirthubConfig::load_from_file(CONFIG_FILE_PATH)
        .expect("conf/virthub.toml should be successfully loaded and parsed")
}

#[test]
fn test_configuration_file_loading_and_parsing() {
    let config = load_config();

    // 1. General Config Assertions
    assert_eq!(config.general.log_level, "info");
    assert_eq!(config.general.control_socket, "/tmp/virthub_control.sock");
    assert_eq!(config.general.data_bind_addr, "0.0.0.0:19001");
    assert_eq!(config.parsed_node_id(), 1);

    // 2. KLNK Config Assertions
    assert!(config.klnk.enable_uffd_move);
    assert!(config.klnk.fallback_copy);
    assert_eq!(config.klnk.staging_num_pages, 16);
    assert_eq!(config.klnk.huge_page_size, 2_097_152);

    // 3. Storage Tier Config Assertions (incl. previously-ignored capacity keys)
    assert_eq!(config.store.block_size, 2_097_152);
    assert!(!config.store.tier.l0_enabled);
    assert_eq!(config.store.tier.l0_device_ids, vec![0, 1]);
    assert!(config.store.tier.l1_enabled);
    assert!(!config.store.tier.l2_enabled);
    assert_eq!(config.store.tier.l2_path, "/mnt/nvme/virthub_cache");
    assert_eq!(config.store.tier.l1_max_blocks, 8192);
    assert!((config.store.tier.l1_high_watermark - 0.85).abs() < 1e-9);
    assert!((config.store.tier.l1_low_watermark - 0.70).abs() < 1e-9);
    assert_eq!(config.store.tier.l2_max_size_gb, 100);
    assert_eq!(config.store.tier.l2_max_iops, 10000);

    // 4. Master (Raft / Scheduler / Sharding) Assertions
    assert!(config.master.raft.embedded);
    assert_eq!(
        config.master.raft.initial_peers,
        vec!["node-1".to_string(), "node-2".to_string(), "node-3".to_string()]
    );
    assert_eq!(config.master.scheduler.prefetch_window, 8);
    assert_eq!(config.master.scheduler.l0_promote_threshold, 100);
    assert_eq!(config.master.scheduler.l1_demote_idle_secs, 60);
    assert!((config.master.scheduler.lru_decay - 0.8).abs() < 1e-9);
    assert_eq!(config.master.sharding.shard_count, 64);

    // 5. Transport Assertions
    assert_eq!(config.transport.default_protocol, "rdma");
    assert_eq!(config.transport.rdma.device_name, "");
    assert!(!config.transport.rdma.enable_gdr);
    assert_eq!(config.transport.rdma.rq_prepost_count, 1024);
    assert!(config.transport.rdma.control_immediate);
    assert!(config.transport.tcp.io_uring_enabled);
    assert_eq!(config.transport.tcp.tcp_port, 19002);

    // 6. eBPF / Tuning
    assert!(config.ebpf.enabled);
    assert_eq!(config.tuning.numa_node, -1);
    assert_eq!(config.tuning.memlock_limit, 17_179_869_184);

    // 7. Precision
    assert_eq!(config.precision.format_generation, 1);
    assert_eq!(config.precision.sink_window, 16);
    assert_eq!(config.precision.local_window, 64);
    assert_eq!(config.precision.critical_layer_count, 2);

    // 8. Newly parsed sections (previously silently ignored)
    assert_eq!(config.vllm.connector_version, "auto");
    assert!(!config.security.enable_auth);
    assert_eq!(config.observability.metrics_bind_addr, "0.0.0.0:9090");
    assert!(!config.observability.detailed_latency);
    assert!(!config.validation.strict_mode);
    assert!(config.validation.validate_hardware);
    assert_eq!(
        config.validation.required_kernel_features,
        "userfaultfd, huge_pages, rdma_cm"
    );
    assert_eq!(config.validation.min_kernel_version, "6.8.0");
    // [cluster] is absent from the shipped single-node config -> defaults.
    assert!(config.cluster.peers.is_empty());
}

#[test]
fn test_master_components_initialize_from_config() {
    let config = load_config();

    // Cluster scheduler initializes from the config.
    let scheduler = ClusterScheduler::from_config(&config);
    assert_eq!(
        scheduler.current_pressure_state(),
        precision::hysteresis::MemoryPressureState::Nominal
    );

    // Raft state engine initializes from the config (embedded peers).
    let _raft = RaftEngine::from_config(NodeId(1), &config)
        .expect("Raft engine should initialize from config");

    // Tier manager starts empty.
    let tiers = StorageTierManager::new();
    assert_eq!(tiers.get_usage(store::tier_manager::StorageTier::Dram), 0);
}

#[test]
fn test_connectors_initialize_from_config() {
    let mut config = load_config();
    // Point the connectors' transport at loopback ports; the connectors do
    // not bind listeners, so no port conflict is possible.
    config.transport.tcp.tcp_port = 59001;

    let vllm = VirthubVllmConnector::new(config.clone())
        .expect("vLLM connector should initialize");
    assert_eq!(vllm.local_node_id(), 1);

    let sglang = VirthubSglangConnector::new(config.clone())
        .expect("SGLang connector should initialize");
    assert_eq!(sglang.local_node_id(), 1);

    let lmcache = VirthubLmCacheConnector::new(config)
        .expect("LMCache connector should initialize");
    assert_eq!(lmcache.local_node_id(), 1);

    vllm.close().expect("vLLM close");
    sglang.close().expect("SGLang close");
    lmcache.close().expect("LMCache close");
}
