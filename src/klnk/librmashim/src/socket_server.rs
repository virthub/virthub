// virthub/src/klnk/librmashim/src/socket_server.rs
//
// Real TCP data plane for the software (no-RDMA) transport.
//
// This replaces the previous "no-op" fallback with an actual wire protocol:
// a process that registers memory regions (the daemon, or a connector with
// `bind_addr` set) runs a TcpListener; peers connect per operation and issue
// READ / WRITE / CAS / INTRO requests against registered regions, addressed
// by rkey + virtual address. Bytes really move across the network.
//
// Framing: 4-byte BE length prefix + bincode payload.
//
// Safety: READ/WRITE/CAS dereference virtual addresses that were explicitly
// registered by this process (`register_memory_region`), mirroring RDMA
// semantics; the rkey is validated against the registry before any access.

use std::net::SocketAddr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, warn};

use crate::{RmaError, RmaTransportEngine};

/// Descriptor a peer sends to introduce itself (mirrors RemoteEndpointInfo).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerIntro {
    pub node_id: u64,
    /// The peer's own data-plane address (ip:port), used for replies.
    pub socket_addr: String,
    pub metadata_vaddr: u64,
    pub metadata_rkey: u32,
    pub metadata_len: usize,
    pub invalidation_vaddr: u64,
    pub invalidation_rkey: u32,
    pub invalidation_len: usize,
    pub numa_node: u32,
    pub supports_gdr: bool,
}

/// Request messages of the socket data plane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SocketRequest {
    /// One-sided read: copy `len` bytes from the registered region identified
    /// by `rkey`, starting at `vaddr`.
    Read { rkey: u32, vaddr: u64, len: u32 },
    /// One-sided write: copy `data` into the registered region at `vaddr`.
    Write { rkey: u32, vaddr: u64, data: Vec<u8>, immediate: Option<u32> },
    /// Atomic compare-and-swap of the u64 at `vaddr` (remote memory).
    Cas { rkey: u32, vaddr: u64, compare: u64, swap: u64 },
    /// Peer introduction: the sender advertises its metadata/invalidation
    /// buffers so the receiver can register it as a remote node.
    Intro { intro: PeerIntro },
}

/// Response messages of the socket data plane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SocketResponse {
    /// Successful read payload.
    Data { status: u8, data: Vec<u8> },
    /// Acknowledgment (write / intro / CAS outcome).
    Ack { status: u8, message: String },
    /// CAS result: the previous value.
    CasResult { status: u8, old_value: u64 },
}

#[derive(Debug, Error)]
pub enum SocketServerError {
    #[error("Socket data plane failure: {0}")]
    Transport(String),
    #[error("Socket data plane I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub const STATUS_OK: u8 = 0;
pub const STATUS_ERR: u8 = 1;

async fn send_frame(stream: &mut TcpStream, payload: &[u8]) -> Result<(), SocketServerError> {
    let len = payload.len() as u32;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await?;
    Ok(())
}

async fn recv_frame(stream: &mut TcpStream) -> Result<Vec<u8>, SocketServerError> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    // Frame cap: large enough for the biggest KV block transfer (1 GiB);
    // previously 64 MiB, which rejected large blocks outright.
    if len > 1024 * 1024 * 1024 {
        return Err(SocketServerError::Transport("frame too large".into()));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;
    Ok(payload)
}

pub(crate) async fn send_typed<T: Serialize>(stream: &mut TcpStream, item: &T) -> Result<(), SocketServerError> {
    let bytes = bincode::serialize(item)
        .map_err(|e| SocketServerError::Transport(format!("serialize: {e}")))?;
    send_frame(stream, &bytes).await
}

pub(crate) async fn recv_typed<T: serde::de::DeserializeOwned>(stream: &mut TcpStream) -> Result<T, SocketServerError> {
    let bytes = recv_frame(stream).await?;
    bincode::deserialize(&bytes)
        .map_err(|e| SocketServerError::Transport(format!("deserialize: {e}")))
}

/// Binds the data-plane listener on the engine's configured bind address.
pub async fn bind_server(engine: Arc<RmaTransportEngine>) -> Result<SocketAddr, RmaError> {
    let addr = engine
        .bind_addr()
        .ok_or_else(|| RmaError::Unimplemented("no bind_addr configured".to_string()))?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| RmaError::IoError(e))?;
    let bound = listener.local_addr().map_err(|e| RmaError::IoError(e))?;
    tokio::spawn(accept_loop(engine, listener));
    Ok(bound)
}

async fn accept_loop(engine: Arc<RmaTransportEngine>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                debug!("Socket data plane: accepted connection from {}", peer);
                let engine = engine.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_connection(engine, stream).await {
                        debug!("Socket data plane: connection from {} ended: {}", peer, e);
                    }
                });
            }
            Err(e) => {
                warn!("Socket data plane accept error: {}", e);
            }
        }
    }
}

async fn serve_connection(engine: Arc<RmaTransportEngine>, mut stream: TcpStream) -> Result<(), SocketServerError> {
    loop {
        let req: SocketRequest = match recv_typed(&mut stream).await {
            Ok(r) => r,
            Err(e) => {
                // Expected EOF on client disconnect.
                let _ = send_typed(&mut stream, &SocketResponse::Ack {
                    status: STATUS_ERR,
                    message: format!("request error: {e}"),
                })
                .await;
                return Err(e);
            }
        };
        let resp: SocketResponse = match &req {
            SocketRequest::Read { rkey, vaddr, len } => {
                match engine.resolve_read_region(*rkey, *vaddr, *len as u64) {
                    Some((ptr, plen)) => {
                        // Emit bincode(SocketResponse::Data) layout with the
                        // payload written straight from the region: no copy.
                        // Keep the address as usize so the future stays Send;
                        // the slice is rebuilt immediately before its write.
                        let ptr_addr = ptr as usize;
                        let mut header = Vec::with_capacity(13);
                        header.extend_from_slice(&0u32.to_le_bytes()); // variant Data = 0
                        header.push(STATUS_OK);
                        header.extend_from_slice(&(plen as u64).to_le_bytes());
                        let total = (header.len() + plen) as u32;
                        use tokio::io::AsyncWriteExt;
                        if stream.write_all(&total.to_be_bytes()).await.is_err()
                            || stream.write_all(&header).await.is_err()
                        {
                            return Ok(());
                        }
                        let slice = unsafe {
                            std::slice::from_raw_parts(ptr_addr as *const u8, plen)
                        };
                        if stream.write_all(slice).await.is_err()
                            || stream.flush().await.is_err()
                        {
                            return Ok(());
                        }
                        continue;
                    }
                    None => SocketResponse::Ack {
                        status: STATUS_ERR,
                        message: format!(
                            "invalid access: rkey={rkey} vaddr=0x{vaddr:x} len={len}"
                        ),
                    },
                }
            }
            _ => engine.handle_socket_request(req),
        };
        if send_typed(&mut stream, &resp).await.is_err() {
            return Ok(());
        }
    }
}
