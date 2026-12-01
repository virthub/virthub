// virthub/src/klnk/klnk-shim/src/ipc_client.rs
//
// Low‑latency IPC client connecting the interposition shim to the local node
// daemon.
//
// Speaks the SAME framed protocol as the daemon's control socket
// (klnk-net): header [version=1][u32 BE len][flags=0] + bincode
// `ControlMessagePayload`. Previously the shim used a different 4-byte
// length prefix + private `IpcRequest` enum, which the daemon could not
// parse — the two could never interoperate.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use thiserror::Error;

use klnk_core::domain::{GlobalRegionId, MemoryRegionDescriptor, MemoryProtectionFlags};
use klnk_net::control_transport::{ControlMessagePayload, PROTOCOL_VERSION};

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("Socket connection failed for path '{path}': {reason}")]
    ConnectError { path: String, reason: String },

    #[error("IPC I/O error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    SerializationError(#[from] bincode::Error),

    #[error("Client is not connected to daemon socket")]
    NotConnected,

    #[error("Operation timed out after {0:?}")]
    Timeout(Duration),

    #[error("Daemon returned an error: {0}")]
    DaemonError(String),
}

/// Low‑latency IPC client connecting the interposition shim to the local node daemon.
pub struct DaemonIpcClient {
    socket_path: String,
    stream: Option<UnixStream>,
    timeout: Duration,
}

impl DaemonIpcClient {
    /// Create a new daemon IPC client pointing to a Unix socket path.
    pub fn new(socket_path: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.into(),
            stream: None,
            timeout: Duration::from_secs(5),
        }
    }

    /// Set the timeout for request/response operations.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Establish connection to the local klnk daemon Unix socket.
    pub fn connect(&mut self) -> Result<(), IpcError> {
        let stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            IpcError::ConnectError {
                path: self.socket_path.clone(),
                reason: e.to_string(),
            }
        })?;
        // Set read/write timeouts to avoid indefinite blocking.
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        self.stream = Some(stream);
        Ok(())
    }

    /// Establish connection with retry.
    pub fn connect_with_retry(
        &mut self,
        max_retries: usize,
        retry_delay: Duration,
    ) -> Result<(), IpcError> {
        for attempt in 0..=max_retries {
            match self.connect() {
                Ok(()) => return Ok(()),
                Err(e) if attempt < max_retries => {
                    std::thread::sleep(retry_delay);
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    /// Check if client is currently connected.
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// Close the connection.
    pub fn disconnect(&mut self) {
        self.stream = None;
    }

    /// Send a request and wait for a response using the daemon's framing:
    /// header [version][u32 BE len][flags] + bincode payload.
    fn send_request(&mut self, request: &ControlMessagePayload) -> Result<ControlMessagePayload, IpcError> {
        let stream = self.stream.as_mut().ok_or(IpcError::NotConnected)?;

        let payload = bincode::serialize(request)?;
        let len = payload.len() as u32;

        let mut header = [0u8; 6];
        header[0] = PROTOCOL_VERSION;
        header[1..5].copy_from_slice(&len.to_be_bytes());
        header[5] = 0; // flags
        stream.write_all(&header)?;
        stream.write_all(&payload)?;
        stream.flush()?;

        // Read response header.
        let mut resp_header = [0u8; 6];
        stream.read_exact(&mut resp_header)?;
        if resp_header[0] != PROTOCOL_VERSION {
            return Err(IpcError::DaemonError(format!(
                "daemon speaks protocol version {}",
                resp_header[0]
            )));
        }
        let resp_len = u32::from_be_bytes(resp_header[1..5].try_into().unwrap()) as usize;
        let mut resp_payload = vec![0u8; resp_len];
        stream.read_exact(&mut resp_payload)?;

        let response: ControlMessagePayload = bincode::deserialize(&resp_payload)?;
        Ok(response)
    }

    /// Interprets a daemon response as success/failure.
    fn expect_ack(response: ControlMessagePayload) -> Result<String, IpcError> {
        match response {
            ControlMessagePayload::ResponseAck { success: true, message } => Ok(message),
            ControlMessagePayload::ResponseAck { success: false, message } => {
                Err(IpcError::DaemonError(message))
            }
            _ => Err(IpcError::DaemonError("Unexpected response".to_string())),
        }
    }

    /// Request region registration over the Unix domain socket connection.
    pub fn register_region(
        &mut self,
        region_id: GlobalRegionId,
        vaddr: u64,
        size: usize,
        flags: u32,
    ) -> Result<MemoryRegionDescriptor, IpcError> {
        if !self.is_connected() {
            return Err(IpcError::NotConnected);
        }

        let request = ControlMessagePayload::RegionRegister {
            pid: region_id.owner_pid,
            vaddr,
            size,
            flags,
            owner: 0, // locally owned
        };
        let _ = Self::expect_ack(self.send_request(&request)?)?;

        Ok(MemoryRegionDescriptor {
            region_id,
            main_vaddr: vaddr,
            region_size: size,
            staging_vaddr: 0,
            staging_num_pages: 0,
            staging_page_size: 4096,
            prot_flags: MemoryProtectionFlags(flags),
            mem_flags: 0,
            version: 0,
        })
    }

    /// Request region deregistration.
    pub fn deregister_region(&mut self, region_id: GlobalRegionId) -> Result<(), IpcError> {
        if !self.is_connected() {
            return Err(IpcError::NotConnected);
        }

        let request = ControlMessagePayload::RegionDeregister {
            pid: region_id.owner_pid,
            vaddr: region_id.vaddr,
        };
        Self::expect_ack(self.send_request(&request)?)?;
        Ok(())
    }

    /// Send a heartbeat and check daemon liveness.
    pub fn heartbeat(&mut self) -> Result<(), IpcError> {
        if !self.is_connected() {
            return Err(IpcError::NotConnected);
        }

        let request = ControlMessagePayload::Heartbeat { node_id: 0, timestamp: 0 };
        Self::expect_ack(self.send_request(&request)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use tempfile::tempdir;

    #[test]
    fn test_daemon_ipc_client_initialization() {
        let client = DaemonIpcClient::new("/var/run/klnk.sock");
        assert!(!client.is_connected());
    }

    #[test]
    fn test_register_region_not_connected() {
        let mut client = DaemonIpcClient::new("/var/run/klnk.sock");
        let region_id = GlobalRegionId {
            owner_pid: 1,
            shmid: 1,
            vaddr: 0x1000,
        };
        let err = client.register_region(region_id, 0x1000, 4096, 0x3);
        assert!(matches!(err, Err(IpcError::NotConnected)));
    }

    #[test]
    fn test_full_roundtrip() {
        let dir = tempdir().unwrap();
        let socket_path = dir.path().join("test.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();

        // Spawn a simple server thread speaking the daemon's framing.
        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).unwrap();
            assert_eq!(header[0], PROTOCOL_VERSION);
            let len = u32::from_be_bytes(header[1..5].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload).unwrap();
            let request: ControlMessagePayload = bincode::deserialize(&payload).unwrap();

            let response = match request {
                ControlMessagePayload::RegionRegister { .. } => ControlMessagePayload::ResponseAck {
                    success: true,
                    message: "OK".to_string(),
                },
                _ => ControlMessagePayload::ResponseAck {
                    success: false,
                    message: "unexpected".to_string(),
                },
            };

            let resp_payload = bincode::serialize(&response).unwrap();
            let resp_len = resp_payload.len() as u32;
            let mut resp_header = [0u8; 6];
            resp_header[0] = PROTOCOL_VERSION;
            resp_header[1..5].copy_from_slice(&resp_len.to_be_bytes());
            resp_header[5] = 0;
            stream.write_all(&resp_header).unwrap();
            stream.write_all(&resp_payload).unwrap();
        });

        let mut client = DaemonIpcClient::new(socket_path.to_str().unwrap());
        client.connect().unwrap();

        let region_id = GlobalRegionId {
            owner_pid: 123,
            shmid: 456,
            vaddr: 0x7fff_0000_0000,
        };
        let desc = client
            .register_region(region_id, 0x7fff_0000_0000, 4096, 0x3)
            .unwrap();

        assert_eq!(desc.region_id, region_id);
        assert_eq!(desc.main_vaddr, 0x7fff_0000_0000);
        assert_eq!(desc.region_size, 4096);

        server_thread.join().unwrap();
    }
}
