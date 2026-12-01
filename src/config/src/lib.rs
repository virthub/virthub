// virthub/src/config/src/lib.rs

//! Configuration loading, TOML schema parsing, and defaults for Virthub DSM.
//!
//! This crate defines the `VirthubConfig` struct and all sub‑configs that map
//! to the `virthub.toml` / `cluster.toml` files. It also includes the
//! [`PrecisionConfig`] section used by the allocation‑time precision predictor.

use serde::{Deserialize, Serialize};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read configuration file at '{path}': {source}")]
    IoError {
        path: String,
        source: std::io::Error,
    },

    #[error("Failed to parse TOML configuration from '{path}': {source}")]
    ParseError {
        path: String,
        source: toml::de::Error,
    },
}

/// Root configuration for Virthub.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VirthubConfig {
    pub general: GeneralConfig,
    pub klnk: KlnkConfig,
    pub store: StoreConfig,
    pub master: MasterConfig,
    pub transport: TransportConfig,
    pub ebpf: EbpfConfig,
    pub tuning: TuningConfig,
    /// Precision prediction and PSP‑KV format configuration.
    #[serde(default)]
    pub precision: PrecisionConfig,
    /// vLLM connector version selection (previously ignored by the parser).
    #[serde(default)]
    pub vllm: VllmConfig,
    /// Security settings (previously ignored by the parser).
    #[serde(default)]
    pub security: SecurityConfig,
    /// Observability settings (previously ignored by the parser).
    #[serde(default)]
    pub observability: ObservabilityConfig,
    /// Startup validation settings (previously ignored by the parser).
    #[serde(default)]
    pub validation: ValidationConfig,
    /// Cluster membership: data-plane addresses of peer nodes.
    #[serde(default)]
    pub cluster: ClusterConfig,
}

/// Cluster membership configuration (`[cluster]` TOML section).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClusterConfig {
    /// Peer data-plane addresses ("ip:port") to introduce ourselves to.
    #[serde(default)]
    pub peers: Vec<String>,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self { peers: Vec::new() }
    }
}

/// General settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeneralConfig {
    pub log_level: String,
    pub control_socket: String,
    pub data_bind_addr: String,
    pub node_id: String,
}

/// KLNK engine configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KlnkConfig {
    pub enable_uffd_move: bool,
    pub fallback_copy: bool,
    pub staging_num_pages: usize,
    pub huge_page_size: usize,
}

/// Storage tier configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoreConfig {
    pub tier: TierConfig,
    pub block_size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TierConfig {
    pub l0_enabled: bool,
    #[serde(default)]
    pub l0_device_ids: Vec<u32>,
    pub l1_enabled: bool,
    pub l2_enabled: bool,
    pub l2_path: String,
    /// Maximum L1 capacity in blocks (0 = unlimited). Previously ignored by the parser.
    #[serde(default)]
    pub l1_max_blocks: usize,
    /// High/low watermarks for proactive L1 eviction. Previously ignored by the parser.
    #[serde(default)]
    pub l1_high_watermark: f64,
    #[serde(default)]
    pub l1_low_watermark: f64,
    /// L2 capacity/IOPs limits. Previously ignored by the parser.
    #[serde(default)]
    pub l2_max_size_gb: u64,
    #[serde(default)]
    pub l2_max_iops: u64,
}

/// Master & indexer configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MasterConfig {
    pub raft: RaftConfig,
    pub scheduler: SchedulerConfig,
    pub sharding: ShardingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RaftConfig {
    pub embedded: bool,
    pub initial_peers: Vec<String>,
    pub etcd_endpoints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SchedulerConfig {
    pub prefetch_window: usize,
    pub l0_promote_threshold: u64,
    pub l1_demote_idle_secs: u64,
    pub lru_decay: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShardingConfig {
    pub shard_count: usize,
}

/// Transport layer configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TransportConfig {
    pub default_protocol: String,
    pub rdma: RdmaConfig,
    pub tcp: TcpConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RdmaConfig {
    pub device_name: String,
    pub enable_gdr: bool,
    pub rq_prepost_count: usize,
    pub control_immediate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TcpConfig {
    pub io_uring_enabled: bool,
    pub tcp_port: u16,
}

/// eBPF telemetry configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EbpfConfig {
    pub enabled: bool,
    pub program_path: String,
    pub report_interval_ms: u64,
}

/// Performance tuning configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TuningConfig {
    pub numa_node: i32,
    pub operation_timeout_ms: u64,
    pub memlock_limit: usize,
}

/// Precision prediction and PSP‑KV format configuration.
///
/// These settings control the allocation‑time predictor and the static
/// physical format generation. The format is fixed for the entire serving
/// run; it is **not** selected dynamically per block.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PrecisionConfig {
    /// Physical storage format generation:
    /// 0 = Basic, 1 = Enhanced GPU‑Native, 2 = BT‑KV.
    pub format_generation: u8,
    /// Number of initial tokens that are always lossless (attention sink).
    pub sink_window: usize,
    /// Number of trailing tokens that are always lossless (local context).
    pub local_window: usize,
    /// Number of first/last layers considered critical.
    pub critical_layer_count: usize,
    /// Elevated memory pressure threshold (0.0‑1.0).
    pub elevated_pressure_threshold: f64,
    /// Nominal memory pressure threshold (0.0‑1.0).
    pub nominal_pressure_threshold: f64,
    /// Critical memory pressure threshold (0.0‑1.0).
    pub critical_pressure_threshold: f64,
    /// Critical pressure relaxation threshold (0.0‑1.0).
    pub critical_relax_threshold: f64,
}

impl Default for PrecisionConfig {
    fn default() -> Self {
        Self {
            format_generation: 1, // Enhanced GPU‑Native by default
            sink_window: 16,
            local_window: 64,
            critical_layer_count: 2,
            elevated_pressure_threshold: 0.78,
            nominal_pressure_threshold: 0.70,
            critical_pressure_threshold: 0.88,
            critical_relax_threshold: 0.82,
        }
    }
}

/// vLLM connector version selection (`[vllm]` TOML section).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VllmConfig {
    /// "auto", "v1", or "v2".
    #[serde(default = "default_connector_version")]
    pub connector_version: String,
}

fn default_connector_version() -> String {
    "auto".to_string()
}

impl Default for VllmConfig {
    fn default() -> Self {
        Self {
            connector_version: default_connector_version(),
        }
    }
}

/// Security settings (`[security]` TOML section).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SecurityConfig {
    /// Enable authentication for the control plane (Unix socket).
    #[serde(default)]
    pub enable_auth: bool,
    /// Path to TLS certificates for the data plane (RDMA/TCP).
    #[serde(default)]
    pub tls_cert_path: Option<String>,
    #[serde(default)]
    pub tls_key_path: Option<String>,
    /// Allowed peer certificate fingerprints (empty = allow all).
    #[serde(default)]
    pub allowed_peers: Vec<String>,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            enable_auth: false,
            tls_cert_path: None,
            tls_key_path: None,
            allowed_peers: Vec::new(),
        }
    }
}

/// Observability settings (`[observability]` TOML section).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObservabilityConfig {
    /// Prometheus metrics endpoint.
    #[serde(default = "default_metrics_bind_addr")]
    pub metrics_bind_addr: String,
    /// Enable detailed latency histograms.
    #[serde(default)]
    pub detailed_latency: bool,
    /// Jaeger tracing endpoint (optional).
    #[serde(default)]
    pub tracing_endpoint: Option<String>,
}

fn default_metrics_bind_addr() -> String {
    "0.0.0.0:9090".to_string()
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            metrics_bind_addr: default_metrics_bind_addr(),
            detailed_latency: false,
            tracing_endpoint: None,
        }
    }
}

/// Startup validation settings (`[validation]` TOML section).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ValidationConfig {
    /// Strict mode: fail on unknown configuration keys.
    #[serde(default)]
    pub strict_mode: bool,
    /// Validate hardware capabilities at startup.
    #[serde(default = "default_true")]
    pub validate_hardware: bool,
    /// Required kernel features (comma‑separated).
    #[serde(default)]
    pub required_kernel_features: String,
    /// Minimum Linux kernel version.
    #[serde(default)]
    pub min_kernel_version: String,
}

fn default_true() -> bool {
    true
}

impl Default for ValidationConfig {
    fn default() -> Self {
        Self {
            strict_mode: false,
            validate_hardware: default_true(),
            required_kernel_features: String::new(),
            min_kernel_version: String::new(),
        }
    }
}

impl VirthubConfig {
    /// Loads and parses the configuration file from disk.
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let path_ref = path.as_ref();
        let path_str = path_ref.to_string_lossy().to_string();

        let content = std::fs::read_to_string(path_ref).map_err(|source| ConfigError::IoError {
            path: path_str.clone(),
            source,
        })?;

        let config: VirthubConfig =
            toml::from_str(&content).map_err(|source| ConfigError::ParseError {
                path: path_str,
                source,
            })?;

        Ok(config)
    }

    /// Loads configuration using the path in `VIRTHUB_CONFIG`, or a default path.
    pub fn load_default() -> Result<Self, ConfigError> {
        let path = std::env::var("VIRTHUB_CONFIG")
            .unwrap_or_else(|_| "conf/virthub.toml".to_string());
        Self::load_from_file(path)
    }

    /// Parses the numeric node ID from the `node_id` string.
    pub fn parsed_node_id(&self) -> u64 {
        self.general
            .node_id
            .trim_start_matches("node-")
            .parse::<u64>()
            .unwrap_or(1)
    }
}

impl Default for VirthubConfig {
    fn default() -> Self {
        Self {
            general: GeneralConfig {
                log_level: "info".to_string(),
                control_socket: "/tmp/virthub_control.sock".to_string(),
                data_bind_addr: "0.0.0.0:19001".to_string(),
                node_id: "node-1".to_string(),
            },
            klnk: KlnkConfig {
                enable_uffd_move: true,
                fallback_copy: true,
                staging_num_pages: 16,
                huge_page_size: 2_097_152,
            },
            store: StoreConfig {
                tier: TierConfig {
                    l0_enabled: false,
                    l0_device_ids: vec![0, 1],
                    l1_enabled: true,
                    l2_enabled: false,
                    l2_path: "/mnt/nvme/virthub_cache".to_string(),
                    l1_max_blocks: 0,
                    l1_high_watermark: 0.85,
                    l1_low_watermark: 0.70,
                    l2_max_size_gb: 100,
                    l2_max_iops: 10000,
                },
                block_size: 2_097_152,
            },
            master: MasterConfig {
                raft: RaftConfig {
                    embedded: true,
                    initial_peers: vec![
                        "node-1".to_string(),
                        "node-2".to_string(),
                        "node-3".to_string(),
                    ],
                    etcd_endpoints: vec!["http://127.0.0.1:2379".to_string()],
                },
                scheduler: SchedulerConfig {
                    prefetch_window: 8,
                    l0_promote_threshold: 100,
                    l1_demote_idle_secs: 60,
                    lru_decay: 0.8,
                },
                sharding: ShardingConfig { shard_count: 64 },
            },
            transport: TransportConfig {
                default_protocol: "rdma".to_string(),
                rdma: RdmaConfig {
                    device_name: "".to_string(),
                    enable_gdr: false,
                    rq_prepost_count: 1024,
                    control_immediate: true,
                },
                tcp: TcpConfig {
                    io_uring_enabled: true,
                    tcp_port: 19002,
                },
            },
            ebpf: EbpfConfig {
                enabled: true,
                program_path: "/usr/lib/virthub/stride_tracer.bpf.o".to_string(),
                report_interval_ms: 100,
            },
            tuning: TuningConfig {
                numa_node: -1,
                operation_timeout_ms: 500,
                memlock_limit: 0,
            },
            precision: PrecisionConfig::default(),
            vllm: VllmConfig::default(),
            security: SecurityConfig::default(),
            observability: ObservabilityConfig::default(),
            validation: ValidationConfig::default(),
            cluster: ClusterConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_node_id_parsing() {
        let mut config = VirthubConfig::default();

        config.general.node_id = "node-5".to_string();
        assert_eq!(config.parsed_node_id(), 5);

        config.general.node_id = "42".to_string();
        assert_eq!(config.parsed_node_id(), 42);

        config.general.node_id = "invalid".to_string();
        assert_eq!(config.parsed_node_id(), 1);
    }

    #[test]
    fn test_precision_defaults() {
        let config = VirthubConfig::default();
        assert_eq!(config.precision.format_generation, 1);
        assert_eq!(config.precision.sink_window, 16);
        assert_eq!(config.precision.local_window, 64);
        assert_eq!(config.precision.critical_layer_count, 2);
    }

    #[test]
    fn test_precision_deserialization() {
        let toml_str = r#"
            format_generation = 2
            sink_window = 16
            local_window = 64
            critical_layer_count = 2
            elevated_pressure_threshold = 0.78
            nominal_pressure_threshold = 0.70
            critical_pressure_threshold = 0.88
            critical_relax_threshold = 0.82
        "#;
        let precision: PrecisionConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(precision.format_generation, 2);
        assert_eq!(precision.sink_window, 16);
        assert_eq!(precision.local_window, 64);
        assert_eq!(precision.critical_layer_count, 2);
        assert_eq!(precision.elevated_pressure_threshold, 0.78);
        assert_eq!(precision.nominal_pressure_threshold, 0.70);
        assert_eq!(precision.critical_pressure_threshold, 0.88);
        assert_eq!(precision.critical_relax_threshold, 0.82);
    }

    #[test]
    fn test_full_section_parsing() {
        let toml_str = r#"
[general]
log_level = "debug"
control_socket = "/tmp/vh.sock"
data_bind_addr = "127.0.0.1:19001"
node_id = "node-2"

[klnk]
enable_uffd_move = false
fallback_copy = true
staging_num_pages = 8
huge_page_size = 2097152

[store]
block_size = 4096

[store.tier]
l0_enabled = true
l0_device_ids = [0]
l1_enabled = true
l2_enabled = true
l2_path = "/tmp/cache"
l1_max_blocks = 100
l1_high_watermark = 0.9
l1_low_watermark = 0.6
l2_max_size_gb = 50
l2_max_iops = 5000

[master.raft]
embedded = false
initial_peers = ["node-1", "node-2"]
etcd_endpoints = ["http://127.0.0.1:2379"]

[master.scheduler]
prefetch_window = 4
l0_promote_threshold = 50
l1_demote_idle_secs = 30
lru_decay = 0.5

[master.sharding]
shard_count = 32

[transport]
default_protocol = "tcp"

[transport.rdma]
device_name = ""
enable_gdr = true
rq_prepost_count = 512
control_immediate = false

[transport.tcp]
io_uring_enabled = false
tcp_port = 19003

[ebpf]
enabled = false
program_path = "/dev/null"
report_interval_ms = 50

[tuning]
numa_node = 1
operation_timeout_ms = 100
memlock_limit = 1024

[precision]
format_generation = 2
sink_window = 8
local_window = 32
critical_layer_count = 1
elevated_pressure_threshold = 0.8
nominal_pressure_threshold = 0.7
critical_pressure_threshold = 0.9
critical_relax_threshold = 0.85

[vllm]
connector_version = "v2"

[security]
enable_auth = true
tls_cert_path = "/tmp/cert.crt"
tls_key_path = "/tmp/key.pem"
allowed_peers = ["aa:bb"]

[observability]
metrics_bind_addr = "127.0.0.1:9091"
detailed_latency = true
tracing_endpoint = "http://127.0.0.1:14268/api/traces"

[validation]
strict_mode = true
validate_hardware = false
required_kernel_features = "userfaultfd"
min_kernel_version = "6.8.0"

[cluster]
peers = ["192.168.2.206:19002", "192.168.2.237:19002"]
"#;
        let config: VirthubConfig = toml::from_str(toml_str).expect("full config must parse");

        assert_eq!(config.general.node_id, "node-2");
        assert_eq!(config.parsed_node_id(), 2);
        assert!(!config.klnk.enable_uffd_move);
        assert_eq!(config.store.block_size, 4096);
        assert_eq!(config.store.tier.l1_max_blocks, 100);
        assert_eq!(config.store.tier.l2_max_size_gb, 50);
        assert!(!config.master.raft.embedded);
        assert_eq!(config.master.sharding.shard_count, 32);
        assert_eq!(config.transport.default_protocol, "tcp");
        assert_eq!(config.transport.tcp.tcp_port, 19003);
        assert_eq!(config.precision.format_generation, 2);
        assert_eq!(config.vllm.connector_version, "v2");
        assert!(config.security.enable_auth);
        assert_eq!(config.security.allowed_peers, vec!["aa:bb".to_string()]);
        assert_eq!(config.observability.metrics_bind_addr, "127.0.0.1:9091");
        assert!(config.observability.detailed_latency);
        assert!(config.validation.strict_mode);
        assert!(!config.validation.validate_hardware);
        assert_eq!(config.cluster.peers.len(), 2);
    }

    #[test]
    fn test_optional_sections_default_when_omitted() {
        let toml_str = r#"
[general]
log_level = "info"
control_socket = "/tmp/vh.sock"
data_bind_addr = "0.0.0.0:19001"
node_id = "node-1"

[klnk]
enable_uffd_move = true
fallback_copy = true
staging_num_pages = 16
huge_page_size = 2097152

[store]
block_size = 2097152

[store.tier]
l0_enabled = false
l1_enabled = true
l2_enabled = false
l2_path = "/tmp/cache"

[master.raft]
embedded = true
initial_peers = ["node-1"]
etcd_endpoints = []

[master.scheduler]
prefetch_window = 8
l0_promote_threshold = 100
l1_demote_idle_secs = 60
lru_decay = 0.8

[master.sharding]
shard_count = 64

[transport]
default_protocol = "tcp"

[transport.rdma]
device_name = ""
enable_gdr = false
rq_prepost_count = 1024
control_immediate = true

[transport.tcp]
io_uring_enabled = true
tcp_port = 19002

[ebpf]
enabled = true
program_path = "/usr/lib/virthub/stride_tracer.bpf.o"
report_interval_ms = 100

[tuning]
numa_node = -1
operation_timeout_ms = 500
memlock_limit = 0
"#;
        let config: VirthubConfig = toml::from_str(toml_str).expect("minimal config must parse");
        // Omitted sections and keys fall back to their defaults.
        assert_eq!(config.precision, PrecisionConfig::default());
        assert_eq!(config.vllm, VllmConfig::default());
        assert_eq!(config.security, SecurityConfig::default());
        assert_eq!(config.observability, ObservabilityConfig::default());
        assert_eq!(config.validation, ValidationConfig::default());
        assert_eq!(config.cluster, ClusterConfig::default());
        assert_eq!(config.store.tier.l0_device_ids, Vec::<u32>::new());
        assert_eq!(config.store.tier.l1_max_blocks, 0);
    }

    #[test]
    fn test_load_missing_file_yields_io_error() {
        let missing = std::env::temp_dir().join(format!(
            "virthub_missing_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        let err = VirthubConfig::load_from_file(&missing).unwrap_err();
        assert!(matches!(err, ConfigError::IoError { .. }));
    }

    #[test]
    fn test_load_malformed_toml_yields_parse_error() {
        let path = std::env::temp_dir().join(format!("virthub_bad_{}.toml", std::process::id()));
        std::fs::write(&path, "[general\nlog_level = \"info\"").unwrap();
        let err = VirthubConfig::load_from_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(matches!(err, ConfigError::ParseError { .. }));
    }

    #[test]
    fn test_unknown_keys_are_ignored() {
        let toml_str = r#"
[general]
log_level = "info"
control_socket = "/tmp/x.sock"
data_bind_addr = "0.0.0.0:19001"
node_id = "node-1"
surprise_key = 42

[klnk]
enable_uffd_move = true
fallback_copy = true
staging_num_pages = 4
huge_page_size = 2097152

[store]
block_size = 4096

[store.tier]
l0_enabled = false
l1_enabled = true
l2_enabled = false
l2_path = "/tmp/c"

[master.raft]
embedded = true
initial_peers = ["node-1"]
etcd_endpoints = []

[master.scheduler]
prefetch_window = 4
l0_promote_threshold = 10
l1_demote_idle_secs = 30
lru_decay = 0.5

[master.sharding]
shard_count = 64

[transport]
default_protocol = "tcp"

[transport.rdma]
device_name = ""
enable_gdr = false
rq_prepost_count = 512
control_immediate = true

[transport.tcp]
io_uring_enabled = true
tcp_port = 19002

[ebpf]
enabled = true
program_path = "/dev/null"
report_interval_ms = 100

[tuning]
numa_node = -1
operation_timeout_ms = 500
memlock_limit = 0
"#;
        let config: VirthubConfig =
            toml::from_str(toml_str).expect("unknown keys must be ignored");
        assert_eq!(config.general.log_level, "info");
    }
}
