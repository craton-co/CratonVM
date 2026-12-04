// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{ThreadState, VmDiagnosticState};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// HSDB — HotSpot Serviceability Agent wire protocol (T6.1.8)
// ---------------------------------------------------------------------------
//
// A minimal implementation of the HSDB wire protocol used by `jhsdb hsdb`
// and related tooling. This is a lightweight binary protocol over TCP that
// exposes read-only introspection of VM state.
//
// Protocol format (big-endian):
//   Handshake: client sends 4-byte magic 0x48534442 ("HSDB"), server echoes.
//   Request : u8 command id + u32 payload_len + payload bytes
//   Response: u8 status (0=OK, 1=ERR) + u32 payload_len + payload bytes
//
// Commands:
//   0x01 VERSION        — no payload. Response payload: UTF-8 version string.
//   0x02 PROCESS_INFO   — no payload. Response: pid(u64) + cmdline(u16 len + bytes).
//   0x03 HEAP_SUMMARY   — no payload. Response: 3*u64 (used, committed, max) bytes.
//   0x04 THREAD_LIST    — no payload. Response: u32 count + for each:
//                            u64 tid + u16 name_len + name bytes + u8 state
//
// The protocol number in VERSION is 1. A connect-probe client sends VERSION
// first; we reply with "CratonVM HSDB v1.0".

/// HSDB protocol magic handshake ("HSDB" in ASCII).
pub const HSDB_MAGIC: u32 = 0x4853_4442;

/// HSDB protocol version string returned in response to VERSION command.
pub const HSDB_VERSION_STRING: &str = "CratonVM HSDB v1.0";

/// HSDB command opcodes.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HsdbCommand {
    Version = 0x01,
    ProcessInfo = 0x02,
    HeapSummary = 0x03,
    ThreadList = 0x04,
}

impl HsdbCommand {
    pub fn from_u8(n: u8) -> Option<Self> {
        match n {
            0x01 => Some(HsdbCommand::Version),
            0x02 => Some(HsdbCommand::ProcessInfo),
            0x03 => Some(HsdbCommand::HeapSummary),
            0x04 => Some(HsdbCommand::ThreadList),
            _ => None,
        }
    }
}

/// HSDB response status.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HsdbStatus {
    Ok = 0,
    Error = 1,
}

/// Encode a u16 length-prefixed UTF-8 string.
pub(super) fn encode_string16(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let len = bytes.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&bytes[..len as usize]);
}

/// Handle a single HSDB request and return a (status, payload) response tuple.
/// This is the pure functional core — transport is left to callers.
pub fn hsdb_handle_request(
    cmd: HsdbCommand,
    _payload: &[u8],
    state: Option<&dyn VmDiagnosticState>,
) -> (HsdbStatus, Vec<u8>) {
    match cmd {
        HsdbCommand::Version => {
            let mut out = Vec::new();
            encode_string16(HSDB_VERSION_STRING, &mut out);
            (HsdbStatus::Ok, out)
        }
        HsdbCommand::ProcessInfo => {
            let pid: u64 = std::process::id() as u64;
            let cmdline = match state {
                Some(s) => s.command_line(),
                None => String::new(),
            };
            let mut out = Vec::with_capacity(8 + 2 + cmdline.len());
            out.extend_from_slice(&pid.to_be_bytes());
            encode_string16(&cmdline, &mut out);
            (HsdbStatus::Ok, out)
        }
        HsdbCommand::HeapSummary => match state {
            Some(s) => {
                let summary = s.heap_summary();
                // Wire layout (big-endian): young_used, young_cap, old_used, old_cap,
                // meta_used, meta_cap, total_used, total_cap (all u64) = 64 bytes.
                let mut out = Vec::with_capacity(64);
                out.extend_from_slice(&summary.young_gen_used.to_be_bytes());
                out.extend_from_slice(&summary.young_gen_capacity.to_be_bytes());
                out.extend_from_slice(&summary.old_gen_used.to_be_bytes());
                out.extend_from_slice(&summary.old_gen_capacity.to_be_bytes());
                out.extend_from_slice(&summary.metaspace_used.to_be_bytes());
                out.extend_from_slice(&summary.metaspace_capacity.to_be_bytes());
                out.extend_from_slice(&summary.total_used.to_be_bytes());
                out.extend_from_slice(&summary.total_capacity.to_be_bytes());
                (HsdbStatus::Ok, out)
            }
            None => (HsdbStatus::Error, b"no VM state".to_vec()),
        },
        HsdbCommand::ThreadList => match state {
            Some(s) => {
                let threads = s.thread_snapshots();
                let mut out = Vec::new();
                let count = threads.len() as u32;
                out.extend_from_slice(&count.to_be_bytes());
                for t in &threads {
                    out.extend_from_slice(&t.id.to_be_bytes());
                    encode_string16(&t.name, &mut out);
                    let state_byte: u8 = match t.state {
                        ThreadState::New => 0,
                        ThreadState::Runnable => 1,
                        ThreadState::Blocked => 2,
                        ThreadState::Waiting => 3,
                        ThreadState::TimedWaiting => 4,
                        ThreadState::Terminated => 7,
                    };
                    out.push(state_byte);
                }
                (HsdbStatus::Ok, out)
            }
            None => (HsdbStatus::Error, b"no VM state".to_vec()),
        },
    }
}

/// Encode a full HSDB response: u8 status + u32 payload_len + payload.
pub fn hsdb_encode_response(status: HsdbStatus, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(status as u8);
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// Decode an HSDB request header from the wire: u8 cmd + u32 payload_len.
/// Returns the parsed (cmd, payload_len) or an error string.
pub fn hsdb_decode_request_header(bytes: &[u8]) -> Result<(HsdbCommand, u32), String> {
    if bytes.len() < 5 {
        return Err(format!("short request header: {} < 5", bytes.len()));
    }
    let cmd = HsdbCommand::from_u8(bytes[0])
        .ok_or_else(|| format!("unknown command byte {}", bytes[0]))?;
    let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    Ok((cmd, len))
}

/// Start the HSDB listener on the given TCP port. Runs on a background thread.
/// Returns a handle that can be used to stop the listener.
///
/// Typical port selection is `debug_port + 1` where `debug_port` is the JDWP
/// port; callers are responsible for choosing a free port.
pub fn hsdb_start_listener(
    port: u16,
    state: Arc<dyn VmDiagnosticState>,
) -> std::io::Result<HsdbListener> {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let listener = TcpListener::bind(("127.0.0.1", port))?;
    listener.set_nonblocking(true)?;
    let running = Arc::new(AtomicBool::new(true));
    let running_clone = Arc::clone(&running);
    let state_clone = Arc::clone(&state);
    let local_addr = listener.local_addr()?;

    let thread_handle = thread::spawn(move || {
        use std::io::{Read, Write};
        use std::time::Duration;

        while running_clone.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _peer)) => {
                    // Ensure accepted stream uses blocking I/O even on platforms
                    // where nonblocking is inherited from the listener.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

                    // Handshake
                    let mut magic = [0u8; 4];
                    if stream.read_exact(&mut magic).is_err() {
                        continue;
                    }
                    let got_magic = u32::from_be_bytes(magic);
                    if got_magic != HSDB_MAGIC {
                        continue;
                    }
                    if stream.write_all(&HSDB_MAGIC.to_be_bytes()).is_err() {
                        continue;
                    }

                    // Read requests until client disconnects
                    loop {
                        let mut hdr = [0u8; 5];
                        if stream.read_exact(&mut hdr).is_err() {
                            break;
                        }
                        let (cmd, payload_len) = match hsdb_decode_request_header(&hdr) {
                            Ok(p) => p,
                            Err(_) => break,
                        };
                        let mut payload = vec![0u8; payload_len as usize];
                        if payload_len > 0 && stream.read_exact(&mut payload).is_err() {
                            break;
                        }
                        let (status, resp_payload) =
                            hsdb_handle_request(cmd, &payload, Some(state_clone.as_ref()));
                        let resp = hsdb_encode_response(status, &resp_payload);
                        if stream.write_all(&resp).is_err() {
                            break;
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    });

    Ok(HsdbListener {
        addr: local_addr,
        running,
        thread: Some(thread_handle),
    })
}

/// Handle for a running HSDB listener. Dropping the handle stops the listener.
pub struct HsdbListener {
    pub addr: std::net::SocketAddr,
    running: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HsdbListener {
    /// Signal the listener to stop and wait for its thread to exit.
    pub fn stop(mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for HsdbListener {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}
