//! Optional NATS JetStream Subject-Hierarchy transport for large/cloud NeuroMesh deployments.
//!
//! Maps `MeshFrame` envelopes onto `neuromesh.<mesh_id>.<epoch>.<namespace>.<stratum>.<id>`
//! subjects with JetStream `Nats-Msg-Id: <origin_node_id>:<seq>` deduplication and
//! `NEUROMESH_LEASES` KV CAS lease arbitration over the NATS TCP wire protocol.

// Feature-gated via an inner attribute (not `#[cfg]` on the `mod` item) so the
// file stays in Cargo's dep-info under every feature set — the staged-quality
// gate refuses Rust files outside the module graph.
#![cfg(feature = "nats-mesh")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::broadcast;

use crate::synaptic_mesh::frame::{
    MAX_MESH_FRAME_BYTES, MeshFrame, MeshPayloadKind, SyncHello, TaskLease, validate_wire_envelope,
};
use crate::synaptic_mesh::outbox::Outbox;
use crate::synaptic_mesh::transport::{
    LeaseVerdict, MeshTransport, MeshTransportError, PublishReceipt, TransportStatus,
};

/// JetStream stream backing the `NEUROMESH_LEASES` KV bucket. Lease rows live
/// at `$KV.NEUROMESH_LEASES.<task_id>`; the CAS publish sets
/// `Nats-Expected-Last-Subject-Sequence` so two racing claims cannot both
/// win (the loser's publish is rejected with a JetStream error).
const NEUROMESH_LEASES_STREAM: &str = "NEUROMESH_LEASES";

/// Overall deadline for one NATS protocol exchange (handshake step, JS API
/// request, pub ack).
const NATS_OP_TIMEOUT: Duration = Duration::from_secs(3);

/// Idle read interval before sending a keepalive PING on the subscription loop.
const NATS_SUB_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Hard cap on NATS message header bytes (HMSG header block).
const MAX_NATS_HEADER_BYTES: usize = 64 * 1024;

/// Hard cap on one NATS control line (INFO/PING/PONG/MSG/HMSG preamble).
const MAX_NATS_CONTROL_LINE_BYTES: usize = 16 * 1024;

/// How long a catch-up requester waits for the first reply on its inbox
/// before concluding no responder is on the mesh.
const CATCHUP_FIRST_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

/// Quiet window between catch-up replies: once replies stop arriving this
/// fast, the collection is complete.
const CATCHUP_QUIET_WINDOW: Duration = Duration::from_millis(750);

/// A live NATS connection split into read/write halves, with the
/// CONNECT+PING/PONG handshake completed. Dropping both halves closes it.
struct NatsConn {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

/// Write every slice to `writer` and flush within `NATS_OP_TIMEOUT`.
async fn write_nats_timed(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    chunks: &[&[u8]],
    context: &str,
) -> Result<(), MeshTransportError> {
    tokio::time::timeout(NATS_OP_TIMEOUT, async {
        for chunk in chunks {
            writer.write_all(chunk).await?;
        }
        writer.flush().await
    })
    .await
    .map_err(|_| MeshTransportError::Io(format!("NATS {context} write timeout")))?
    .map_err(|e| MeshTransportError::Io(e.to_string()))
}

/// Read one CRLF/LF-terminated control line into `pending` without losing
/// partial bytes if the future is cancelled by `tokio::time::timeout`.
/// Consumes only through the terminating `\n`, leaving any payload bytes
/// untouched in `reader`'s buffer.
async fn read_line_cancel_safe(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    pending: &mut Vec<u8>,
) -> Result<Option<String>, MeshTransportError> {
    loop {
        if let Some(nl) = pending.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = pending.drain(..=nl).collect();
            while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                line_bytes.pop();
            }
            let line = String::from_utf8(line_bytes)
                .map_err(|e| MeshTransportError::Io(format!("invalid UTF-8 in NATS line: {e}")))?;
            return Ok(Some(line));
        }
        let avail = reader
            .fill_buf()
            .await
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        if avail.is_empty() {
            if pending.is_empty() {
                return Ok(None);
            }
            return Err(MeshTransportError::Io(
                "NATS broker closed connection mid-line".into(),
            ));
        }
        let take = match avail.iter().position(|&b| b == b'\n') {
            Some(nl) => nl + 1,
            None => avail.len(),
        };
        if pending.len().saturating_add(take) > MAX_NATS_CONTROL_LINE_BYTES {
            return Err(MeshTransportError::FrameTooLarge(
                pending.len().saturating_add(take),
            ));
        }
        pending.extend_from_slice(&avail[..take]);
        reader.consume(take);
    }
}

/// Open a NATS TCP connection and complete the real protocol handshake:
/// CONNECT, optional SUB, then PING -> PONG (draining the server's INFO
/// greeting). Fails closed with an explicit error naming the endpoint on
/// connect failure, timeout, or a `-ERR` from the server.
async fn nats_connect(
    endpoint: &str,
    subscribe: Option<(String, u64)>,
) -> Result<NatsConn, MeshTransportError> {
    let stream = tokio::time::timeout(NATS_OP_TIMEOUT, TcpStream::connect(endpoint))
        .await
        .map_err(|_| MeshTransportError::Io(format!("NATS connect timeout to {endpoint}")))?
        .map_err(|e| MeshTransportError::Io(format!("NATS connect failed to {endpoint}: {e}")))?;
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut preamble =
        b"CONNECT {\"verbose\":false,\"pedantic\":false,\"headers\":true,\"protocol\":1}\r\n"
            .to_vec();
    if let Some((subject, sid)) = subscribe {
        preamble.extend_from_slice(format!("SUB {subject} {sid}\r\n").as_bytes());
    }
    preamble.extend_from_slice(b"PING\r\n");
    write_nats_timed(&mut writer, &[&preamble], "handshake").await?;

    let mut pending = Vec::new();
    loop {
        let line = tokio::time::timeout(
            NATS_OP_TIMEOUT,
            read_line_cancel_safe(&mut reader, &mut pending),
        )
        .await
        .map_err(|_| {
            MeshTransportError::Io(format!("NATS handshake timeout to {endpoint} (no PONG)"))
        })??
        .ok_or_else(|| {
            MeshTransportError::Io("NATS broker closed connection during handshake".into())
        })?;
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.starts_with("-ERR") {
            return Err(MeshTransportError::Auth(trimmed.to_string()));
        }
        if trimmed == "PING" {
            write_nats_timed(&mut writer, &[b"PONG\r\n"], "handshake pong").await?;
            continue;
        }
        if trimmed == "PONG" {
            break;
        }
        if trimmed.starts_with("INFO") || trimmed == "+OK" {
            continue;
        }
        return Err(MeshTransportError::Io(format!(
            "unexpected NATS handshake line from {endpoint}: {trimmed}"
        )));
    }
    Ok(NatsConn { reader, writer })
}

/// One message delivered on a NATS connection: subject, preserved reply
/// subject (when the sender set one), the payload bytes, and the HTTP-style
/// status code carried in the header block (JetStream rejects a bad CAS
/// publish with `NATS/1.0 400 ...`, not with a protocol error).
struct NatsDelivered {
    subject: String,
    #[allow(dead_code)]
    reply: Option<String>,
    status: Option<u16>,
    payload: Vec<u8>,
}

/// Read the next data message (`MSG`/`HMSG`) from `conn`, transparently
/// answering broker PINGs. Fails closed on timeout, close, or a malformed
/// protocol line.
async fn read_nats_message(
    conn: &mut NatsConn,
    per_message_timeout: Duration,
) -> Result<NatsDelivered, MeshTransportError> {
    let mut pending = Vec::new();
    loop {
        let line = tokio::time::timeout(
            per_message_timeout,
            read_line_cancel_safe(&mut conn.reader, &mut pending),
        )
        .await
        .map_err(|_| MeshTransportError::Io("NATS message read timeout".into()))??
        .ok_or_else(|| MeshTransportError::Io("NATS broker closed connection".into()))?;
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
        if trimmed == "PING" {
            write_nats_timed(&mut conn.writer, &[b"PONG\r\n"], "pong").await?;
            continue;
        }
        if trimmed.starts_with("-ERR") {
            return Err(MeshTransportError::Auth(trimmed));
        }
        if let Some(rest) = trimmed.strip_prefix("MSG ") {
            // MSG <subject> <sid> [reply] <size>
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() != 3 && parts.len() != 4 {
                return Err(MeshTransportError::Io(format!(
                    "malformed NATS MSG line: {trimmed}"
                )));
            }
            let subject = parts[0].to_string();
            let reply = (parts.len() == 4).then(|| parts[2].to_string());
            let size: usize = parts[parts.len() - 1]
                .parse()
                .map_err(|_| MeshTransportError::Io(format!("bad MSG size: {trimmed}")))?;
            let wire_len = size
                .checked_add(2)
                .ok_or(MeshTransportError::FrameTooLarge(size))?;
            if size > MAX_MESH_FRAME_BYTES || wire_len > MAX_MESH_FRAME_BYTES + 2 {
                return Err(MeshTransportError::FrameTooLarge(size));
            }
            let mut buf = vec![0u8; wire_len];
            tokio::time::timeout(per_message_timeout, conn.reader.read_exact(&mut buf))
                .await
                .map_err(|_| MeshTransportError::Io("NATS message payload read timeout".into()))?
                .map_err(|e| MeshTransportError::Io(e.to_string()))?;
            return Ok(NatsDelivered {
                subject,
                reply,
                status: None,
                payload: buf[..size].to_vec(),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("HMSG ") {
            // HMSG <subject> <sid> [reply] <hdr size> <total size>
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() != 4 && parts.len() != 5 {
                return Err(MeshTransportError::Io(format!(
                    "malformed NATS HMSG line: {trimmed}"
                )));
            }
            let subject = parts[0].to_string();
            let hdr_len: usize = parts[parts.len() - 2]
                .parse()
                .map_err(|_| MeshTransportError::Io(format!("bad HMSG size: {trimmed}")))?;
            let total_len: usize = parts[parts.len() - 1]
                .parse()
                .map_err(|_| MeshTransportError::Io(format!("bad HMSG size: {trimmed}")))?;
            let wire_len = total_len
                .checked_add(2)
                .ok_or(MeshTransportError::FrameTooLarge(total_len))?;
            if hdr_len > MAX_NATS_HEADER_BYTES
                || total_len < hdr_len
                || (total_len - hdr_len) > MAX_MESH_FRAME_BYTES
            {
                return Err(MeshTransportError::FrameTooLarge(total_len));
            }
            let reply = (parts.len() == 5).then(|| parts[2].to_string());
            let mut buf = vec![0u8; wire_len];
            tokio::time::timeout(per_message_timeout, conn.reader.read_exact(&mut buf))
                .await
                .map_err(|_| MeshTransportError::Io("NATS message payload read timeout".into()))?
                .map_err(|e| MeshTransportError::Io(e.to_string()))?;
            // Header block: `NATS/1.0[ <status> <description>]\r\n...`.
            let header_block = String::from_utf8_lossy(&buf[..hdr_len]).to_string();
            let status = header_block
                .lines()
                .next()
                .and_then(|status_line| status_line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok());
            return Ok(NatsDelivered {
                subject,
                reply,
                status,
                payload: buf[hdr_len..total_len].to_vec(),
            });
        }
        // Anything else is protocol chatter; keep reading.
    }
}

/// Handle one NATS subscription control/data line. Returns `Ok(true)` when the
/// line was consumed (PING answered, MSG/HMSG processed), `Ok(false)` when the
/// caller should handle it (e.g. PONG/INFO/+OK during handshake), and `Err` on
/// malformed data that should terminate the reader.
async fn handle_nats_subscription_line(
    trimmed: &str,
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    tx: &broadcast::Sender<MeshFrame>,
    frames_rejected: &Arc<AtomicUsize>,
    outbox: &Arc<Outbox>,
) -> Result<bool, MeshTransportError> {
    if trimmed == "PING" {
        write_nats_timed(writer, &[b"PONG\r\n"], "subscription pong").await?;
        return Ok(true);
    }
    if let Some(rest) = trimmed.strip_prefix("MSG ") {
        // MSG <subject> <sid> [reply] <size>
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() != 3 && parts.len() != 4 {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(MeshTransportError::Io(format!(
                "malformed NATS MSG line: {trimmed}"
            )));
        }
        let subject = parts[0].to_string();
        let reply = (parts.len() == 4).then(|| parts[2].to_string());
        let size: usize = parts[parts.len() - 1].parse().map_err(|_| {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            MeshTransportError::Io(format!("bad MSG size: {trimmed}"))
        })?;
        let wire_len = match size.checked_add(2) {
            Some(v) => v,
            None => {
                frames_rejected.fetch_add(1, Ordering::Relaxed);
                return Err(MeshTransportError::FrameTooLarge(size));
            }
        };
        if size > MAX_MESH_FRAME_BYTES {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(MeshTransportError::FrameTooLarge(size));
        }
        let mut buf = vec![0u8; wire_len];
        tokio::time::timeout(NATS_OP_TIMEOUT, reader.read_exact(&mut buf))
            .await
            .map_err(|_| MeshTransportError::Io("NATS subscription payload read timeout".into()))?
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let payload = &buf[..size];
        if subject.ends_with(".catchup") {
            if let Some(reply) = reply {
                if let Ok(hello) = serde_json::from_slice::<SyncHello>(payload) {
                    if let Ok(missing) = catchup_frames_for_hello(outbox, &hello) {
                        for frame in missing {
                            let Ok(bytes) = serde_json::to_vec(&frame) else {
                                continue;
                            };
                            if bytes.len() > MAX_MESH_FRAME_BYTES {
                                continue;
                            }
                            let cmd = format!("PUB {reply} {}\r\n", bytes.len());
                            write_nats_timed(
                                writer,
                                &[cmd.as_bytes(), &bytes, b"\r\n"],
                                "catchup reply",
                            )
                            .await?;
                        }
                    }
                }
            }
        } else {
            let _ = deliver_validated_nats_frame(tx, frames_rejected, &subject, payload);
        }
        return Ok(true);
    }
    if let Some(rest) = trimmed.strip_prefix("HMSG ") {
        // HMSG <subject> <sid> [reply] <hdr size> <total size>
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() != 4 && parts.len() != 5 {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(MeshTransportError::Io(format!(
                "malformed NATS HMSG line: {trimmed}"
            )));
        }
        let subject = parts[0].to_string();
        let hdr_len: usize = parts[parts.len() - 2].parse().map_err(|_| {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            MeshTransportError::Io(format!("bad HMSG size: {trimmed}"))
        })?;
        let total_len: usize = parts[parts.len() - 1].parse().map_err(|_| {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            MeshTransportError::Io(format!("bad HMSG size: {trimmed}"))
        })?;
        let wire_len = match total_len.checked_add(2) {
            Some(v) => v,
            None => {
                frames_rejected.fetch_add(1, Ordering::Relaxed);
                return Err(MeshTransportError::FrameTooLarge(total_len));
            }
        };
        if hdr_len > MAX_NATS_HEADER_BYTES
            || total_len < hdr_len
            || (total_len - hdr_len) > MAX_MESH_FRAME_BYTES
        {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(MeshTransportError::FrameTooLarge(total_len));
        }
        let mut buf = vec![0u8; wire_len];
        tokio::time::timeout(NATS_OP_TIMEOUT, reader.read_exact(&mut buf))
            .await
            .map_err(|_| MeshTransportError::Io("NATS subscription payload read timeout".into()))?
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let _ =
            deliver_validated_nats_frame(tx, frames_rejected, &subject, &buf[hdr_len..total_len]);
        return Ok(true);
    }
    Ok(false)
}

/// A unique NATS inbox subject (`_INBOX.<hex>`), random per call.
fn unique_inbox() -> String {
    let mut bytes = [0u8; 8];
    let _ = openssl::rand::rand_bytes(&mut bytes);
    format!(
        "_INBOX.{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

/// The KV subject holding the lease row for `task_id`.
fn lease_kv_subject(task_id: &str) -> String {
    format!("$KV.{NEUROMESH_LEASES_STREAM}.{task_id}")
}

/// Frames this node must replay for a peer's [`SyncHello`] cursor map.
fn catchup_frames_for_hello(
    outbox: &Outbox,
    hello: &SyncHello,
) -> Result<Vec<MeshFrame>, MeshTransportError> {
    let local_cursors = outbox
        .all_peer_cursors()
        .map_err(|e| MeshTransportError::Io(e.to_string()))?;
    let mut missing = Vec::new();
    for (origin, &max_seq) in &local_cursors {
        let peer_has = hello.peer_cursors.get(origin).copied().unwrap_or(0);
        if max_seq > peer_has {
            missing.extend(
                outbox
                    .replay_frames_range(origin, peer_has + 1, max_seq)
                    .map_err(|e| MeshTransportError::Io(e.to_string()))?,
            );
        }
    }
    Ok(missing)
}

/// Subject-hierarchy helper for `NatsMeshTransport`.
pub fn subject_for_frame(frame: &MeshFrame) -> String {
    let (stratum, entity_id) = match &frame.kind {
        MeshPayloadKind::CognitiveDelta { record, .. } => {
            (record.memory_type.as_str(), record.id.to_string())
        }
        MeshPayloadKind::TaskDelta { task_id, .. } => ("task", task_id.clone()),
        MeshPayloadKind::TaskLeaseDelta { lease } => ("lease", lease.task_id.clone()),
        MeshPayloadKind::TwinDelta { twin_id, .. } => ("twin", twin_id.clone()),
        MeshPayloadKind::SyncHello(hello) => ("hello", hello.node_id.clone()),
    };
    format!(
        "neuromesh.{}.{}.{}.{}.{}",
        frame.mesh_id, frame.epoch, frame.namespace, stratum, entity_id
    )
}

/// Parse the expected `(mesh_id, epoch)` from a
/// `neuromesh.<mesh_id>.<epoch>.<namespace>.<stratum>.<id>` subject.
fn subject_mesh_and_epoch(subject: &str) -> Option<(String, u64)> {
    let rest = subject.strip_prefix("neuromesh.")?;
    let mut segs = rest.splitn(3, '.');
    let mesh_id = segs.next()?.to_string();
    let epoch = segs.next()?.parse::<u64>().ok()?;
    if mesh_id.is_empty() || segs.next().is_none() {
        return None;
    }
    Some((mesh_id, epoch))
}

/// Validate a decoded NATS frame against the subject's mesh/epoch and wire
/// envelope before forwarding it to the reactor. Malformed JSON, an
/// unparseable subject, or an envelope/sovereignty refusal increments
/// `frames_rejected` and drops the frame (never forwarded).
fn deliver_validated_nats_frame(
    tx: &broadcast::Sender<MeshFrame>,
    frames_rejected: &Arc<AtomicUsize>,
    subject: &str,
    payload: &[u8],
) -> bool {
    let Some((expected_mesh_id, expected_epoch)) = subject_mesh_and_epoch(subject) else {
        frames_rejected.fetch_add(1, Ordering::Relaxed);
        return false;
    };
    let frame: MeshFrame = match serde_json::from_slice(payload) {
        Ok(f) => f,
        Err(_) => {
            frames_rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    };
    if validate_wire_envelope(&frame, &expected_mesh_id, expected_epoch).is_err() {
        frames_rejected.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    let _ = tx.send(frame);
    true
}

/// Extract `host:port` from a `nats://host:port` or `host:port` URL.
pub fn parse_nats_endpoint(server_url: &str) -> Result<String, MeshTransportError> {
    let trimmed = server_url.trim();
    if trimmed.is_empty() {
        return Err(MeshTransportError::Io("empty NATS server_url".into()));
    }
    let without_scheme = trimmed
        .strip_prefix("nats://")
        .or_else(|| trimmed.strip_prefix("tls://"))
        .unwrap_or(trimmed);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority).trim();
    if host_port.is_empty() {
        return Err(MeshTransportError::Io(format!(
            "invalid NATS server_url: {server_url}"
        )));
    }
    if host_port.contains(':') {
        Ok(host_port.to_string())
    } else {
        Ok(format!("{host_port}:4222"))
    }
}

/// Optional NATS JetStream transport adapter implementing [`MeshTransport`].
pub struct NatsMeshTransport {
    server_url: String,
    outbox: Arc<Outbox>,
    inbound_tx: broadcast::Sender<MeshFrame>,
    leases: Mutex<BTreeMap<String, TaskLease>>,
    peers_connected: Arc<AtomicUsize>,
    frames_rejected: Arc<AtomicUsize>,
}

impl NatsMeshTransport {
    pub fn new(server_url: String, outbox: Arc<Outbox>) -> Self {
        let (inbound_tx, _) = broadcast::channel(512);
        Self {
            server_url,
            outbox,
            inbound_tx,
            leases: Mutex::new(BTreeMap::new()),
            peers_connected: Arc::new(AtomicUsize::new(0)),
            frames_rejected: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// Fail closed: NATS-bound operations require a broker that completes the
    /// real CONNECT+PING/PONG handshake (not just an open TCP socket).
    async fn ensure_nats_reachable(&self) -> Result<(), MeshTransportError> {
        let endpoint = parse_nats_endpoint(&self.server_url)?;
        nats_connect(&endpoint, None).await.map(|_| ())
    }
}

#[async_trait::async_trait]
impl MeshTransport for NatsMeshTransport {
    async fn publish(&self, frame: &MeshFrame) -> Result<PublishReceipt, MeshTransportError> {
        let endpoint = parse_nats_endpoint(&self.server_url)?;
        let subject = subject_for_frame(frame);
        let payload =
            serde_json::to_vec(frame).map_err(|e| MeshTransportError::Io(e.to_string()))?;
        if payload.len() > MAX_MESH_FRAME_BYTES {
            return Err(MeshTransportError::FrameTooLarge(payload.len()));
        }

        let mut conn = nats_connect(&endpoint, None).await?;

        let headers = format!(
            "NATS/1.0\r\nNats-Msg-Id: {}:{}\r\n\r\n",
            frame.origin_node_id, frame.seq
        );
        let hdr_len = headers.len();
        let total_len = hdr_len + payload.len();
        let cmd = format!("HPUB {subject} {hdr_len} {total_len}\r\n");

        write_nats_timed(
            &mut conn.writer,
            &[
                cmd.as_bytes(),
                headers.as_bytes(),
                &payload,
                b"\r\nPING\r\n",
            ],
            "publish",
        )
        .await?;

        let mut pending = Vec::new();
        loop {
            let line = tokio::time::timeout(
                NATS_OP_TIMEOUT,
                read_line_cancel_safe(&mut conn.reader, &mut pending),
            )
            .await
            .map_err(|_| MeshTransportError::Io("NATS publish ACK timeout".into()))??
            .ok_or_else(|| {
                MeshTransportError::Io("NATS broker closed connection before PONG".into())
            })?;
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.starts_with("-ERR") {
                return Err(MeshTransportError::Auth(trimmed.to_string()));
            }
            if trimmed == "PING" {
                write_nats_timed(&mut conn.writer, &[b"PONG\r\n"], "publish pong").await?;
                continue;
            }
            if trimmed == "PONG" {
                break;
            }
            if trimmed.starts_with("INFO") || trimmed == "+OK" {
                continue;
            }
            return Err(MeshTransportError::Io(format!(
                "unexpected NATS publish response line from {endpoint}: {trimmed}"
            )));
        }

        // WAL ownership belongs to MeshReactor::publish_payload, which appends
        // each signed frame to frames.wal before calling transport.publish.
        Ok(PublishReceipt {
            delivered_peers: 1,
            queued_in_wal: false,
        })
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<MeshFrame>, MeshTransportError> {
        let endpoint = parse_nats_endpoint(&self.server_url)?;
        // 1. Subscribe to the broadcast channel FIRST so frames delivered during
        // the handshake (immediately after SUB) are not missed.
        let rx = self.inbound_tx.subscribe();
        // 2. Verify TCP + CONNECT + PING->PONG.
        let mut conn = nats_connect(&endpoint, None).await?;
        // 3. Subscribe and ask for an explicit PONG confirmation.
        write_nats_timed(
            &mut conn.writer,
            &[b"SUB neuromesh.> 1\r\nPING\r\n"],
            "subscribe",
        )
        .await?;

        let tx = self.inbound_tx.clone();
        let peers_connected = self.peers_connected.clone();
        let frames_rejected = self.frames_rejected.clone();
        let outbox = self.outbox.clone();

        // 4. Read until PONG confirms both CONNECT and SUB. Preserve MSG/HMSG
        // frames sent immediately on SUB by processing them through the shared
        // helper (needed by reject/drop tests that deliver frames on SUB).
        let mut pending = Vec::new();
        loop {
            let line = tokio::time::timeout(
                NATS_OP_TIMEOUT,
                read_line_cancel_safe(&mut conn.reader, &mut pending),
            )
            .await
            .map_err(|_| {
                MeshTransportError::Io(format!(
                    "NATS subscribe handshake timeout to {endpoint} (no PONG)"
                ))
            })??
            .ok_or_else(|| {
                MeshTransportError::Io(
                    "NATS broker closed connection during subscribe handshake".into(),
                )
            })?;
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
            if trimmed.starts_with("-ERR") {
                return Err(MeshTransportError::Auth(trimmed));
            }
            if trimmed == "PONG" {
                break;
            }
            if trimmed.starts_with("INFO") || trimmed == "+OK" {
                continue;
            }
            let handled = tokio::time::timeout(
                NATS_OP_TIMEOUT,
                handle_nats_subscription_line(
                    &trimmed,
                    &mut conn.reader,
                    &mut conn.writer,
                    &tx,
                    &frames_rejected,
                    &outbox,
                ),
            )
            .await
            .map_err(|_| {
                MeshTransportError::Io("NATS subscribe handshake payload read timeout".into())
            })??;
            if handled {
                continue;
            }
            return Err(MeshTransportError::Io(format!(
                "unexpected NATS subscribe handshake line from {endpoint}: {trimmed}"
            )));
        }

        // 5. Only after PONG confirms CONNECT+SUB: count peer and spawn reader.
        peers_connected.fetch_add(1, Ordering::Relaxed);
        let mut reader = conn.reader;
        let mut writer = conn.writer;
        tokio::spawn(async move {
            let mut pending = Vec::new();
            let mut awaiting_pong = false;
            loop {
                let wait = if awaiting_pong {
                    NATS_OP_TIMEOUT
                } else {
                    NATS_SUB_KEEPALIVE_INTERVAL
                };
                let trimmed = match tokio::time::timeout(
                    wait,
                    read_line_cancel_safe(&mut reader, &mut pending),
                )
                .await
                {
                    Ok(Ok(None)) | Ok(Err(_)) => break,
                    Ok(Ok(Some(trimmed))) => trimmed,
                    Err(_) => {
                        if awaiting_pong {
                            break;
                        }
                        if write_nats_timed(&mut writer, &[b"PING\r\n"], "keepalive ping")
                            .await
                            .is_err()
                        {
                            break;
                        }
                        awaiting_pong = true;
                        continue;
                    }
                };
                if trimmed == "PONG" {
                    awaiting_pong = false;
                    continue;
                }
                if trimmed.starts_with("-ERR") {
                    break;
                }
                match handle_nats_subscription_line(
                    &trimmed,
                    &mut reader,
                    &mut writer,
                    &tx,
                    &frames_rejected,
                    &outbox,
                )
                .await
                {
                    Ok(true) => {
                        awaiting_pong = false;
                    }
                    Ok(false) if trimmed.starts_with("INFO") || trimmed == "+OK" => {
                        awaiting_pong = false;
                    }
                    Ok(false) | Err(_) => break,
                }
            }
            peers_connected.fetch_sub(1, Ordering::Relaxed);
        });

        Ok(rx)
    }

    /// Probe the mesh backbone. For a NATS mesh the backbone is the broker,
    /// so connectivity means a completed CONNECT+PING/PONG handshake — a
    /// TCP accept without PONG is not treated as reachable.
    async fn connect_peer(&self, _peer_addr: &str) -> Result<(), MeshTransportError> {
        self.ensure_nats_reachable().await
    }

    async fn request_catchup(
        &self,
        hello: SyncHello,
    ) -> Result<Vec<MeshFrame>, MeshTransportError> {
        let endpoint = parse_nats_endpoint(&self.server_url)?;
        let inbox_prefix = unique_inbox();
        let mut conn = nats_connect(&endpoint, Some((format!("{inbox_prefix}.*"), 1))).await?;

        // Ask the mesh: publish the hello on the mesh catch-up subject with a
        // unique reply inbox; every live responder replays the frames this
        // node is missing, one PUB per frame.
        let catchup_subject = format!("neuromesh.{}.{}.catchup", hello.mesh_id, hello.epoch);
        let hello_payload =
            serde_json::to_vec(&hello).map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let reply_subject = format!("{inbox_prefix}.reply");
        let cmd = format!(
            "PUB {catchup_subject} {reply_subject} {}\r\n",
            hello_payload.len()
        );
        write_nats_timed(
            &mut conn.writer,
            &[cmd.as_bytes(), &hello_payload, b"\r\n"],
            "catchup",
        )
        .await?;

        // Union local outbox replay with whatever peers answer. Dedup on
        // (origin_node_id, seq); order by (lamport_ts, seq) so the reactor
        // applies frames in causal order.
        let mut frames = catchup_frames_for_hello(&self.outbox, &hello)?;
        let mut seen: BTreeSet<(String, u64)> = frames
            .iter()
            .map(|f| (f.origin_node_id.clone(), f.seq))
            .collect();
        let mut got_remote_reply = false;
        loop {
            let wait = if got_remote_reply {
                CATCHUP_QUIET_WINDOW
            } else {
                CATCHUP_FIRST_REPLY_TIMEOUT
            };
            match tokio::time::timeout(
                wait,
                read_nats_message(&mut conn, Duration::from_secs(3600)),
            )
            .await
            {
                Ok(Ok(msg)) => {
                    if msg.subject != reply_subject {
                        continue;
                    }
                    let frame: MeshFrame = serde_json::from_slice(&msg.payload).map_err(|e| {
                        MeshTransportError::Io(format!("malformed catch-up frame: {e}"))
                    })?;
                    got_remote_reply = true;
                    if seen.insert((frame.origin_node_id.clone(), frame.seq)) {
                        frames.push(frame);
                    }
                }
                Ok(Err(e)) => return Err(e),
                Err(_elapsed) => break,
            }
        }
        // Zero responders is the degenerate hub-only case: the local replay
        // above still carries everything this node's outbox knows about.
        frames.sort_by_key(|f| (f.lamport_ts, f.seq));
        Ok(frames)
    }

    async fn acquire_or_renew_lease(
        &self,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseVerdict, MeshTransportError> {
        let endpoint = parse_nats_endpoint(&self.server_url)?;
        let inbox_prefix = unique_inbox();
        let mut conn = nats_connect(&endpoint, Some((format!("{inbox_prefix}.*"), 1))).await?;

        // 1. Read the current lease row via JetStream direct message GET
        //    (`last_by_subj`), so arbitration sees the true cluster state.
        let get_subject = format!("$JS.API.STREAM.MSG.GET.{NEUROMESH_LEASES_STREAM}");
        let get_request = serde_json::json!({
            "last_by_subj": lease_kv_subject(&lease.task_id)
        });
        let get_payload =
            serde_json::to_vec(&get_request).map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let get_reply = format!("{inbox_prefix}.get");
        let get_cmd = format!("PUB {get_subject} {get_reply} {}\r\n", get_payload.len());
        write_nats_timed(
            &mut conn.writer,
            &[get_cmd.as_bytes(), &get_payload, b"\r\n"],
            "lease get",
        )
        .await?;
        let get_msg = read_nats_message(&mut conn, NATS_OP_TIMEOUT).await?;
        if get_msg.subject != get_reply {
            return Err(MeshTransportError::Io(format!(
                "unexpected NATS subject while reading lease row: {}",
                get_msg.subject
            )));
        }
        let get_value: serde_json::Value = serde_json::from_slice(&get_msg.payload)
            .map_err(|e| MeshTransportError::Io(format!("malformed JS MSG.GET reply: {e}")))?;
        let (expected_seq, existing): (u64, Option<TaskLease>) = if let Some(err) =
            get_value.get("error")
        {
            let code = err.get("code").and_then(|c| c.as_u64()).unwrap_or(0);
            if code == 404 {
                (0, None)
            } else {
                return Err(MeshTransportError::Io(format!(
                    "JetStream lease read failed: {err}"
                )));
            }
        } else if let Some(message) = get_value.get("message") {
            let seq = message
                .get("seq")
                .and_then(|s| s.as_u64())
                .ok_or_else(|| MeshTransportError::Io("JS MSG.GET reply missing seq".into()))?;
            let data = message
                .get("data")
                .and_then(|d| d.as_str())
                .ok_or_else(|| MeshTransportError::Io("JS MSG.GET reply missing data".into()))?;
            let bytes = crate::did::decode_base64(data)
                .map_err(|e| MeshTransportError::Io(format!("lease row base64: {e}")))?;
            let row: TaskLease = serde_json::from_slice(&bytes)
                .map_err(|e| MeshTransportError::Io(format!("lease row JSON: {e}")))?;
            (seq, Some(row))
        } else {
            return Err(MeshTransportError::Io(
                "JS MSG.GET reply carries neither message nor error".into(),
            ));
        };

        // 2. Deterministic arbitration — non-displacing parity with
        //    P2pMeshTransport::acquire_or_renew_lease: never displace a
        //    different unexpired holder regardless of tiebreak, and never
        //    regress the same-holder `(expires_at_ms, lamport_ts)` frontier
        //    with a stale/equal renewal (no CAS publish).
        if let Some(existing) = &existing {
            let expired = existing.expires_at_ms <= now_ms;
            let same_holder = existing.holder_node_id == lease.holder_node_id;
            if !(expired || same_holder) {
                let mut table = self
                    .leases
                    .lock()
                    .map_err(|_| MeshTransportError::Io("leases lock poisoned".into()))?;
                table.insert(lease.task_id.clone(), existing.clone());
                return Ok(LeaseVerdict::HeldByPeer(existing.clone()));
            }
            if !expired
                && same_holder
                && (existing.expires_at_ms, existing.lamport_ts)
                    >= (lease.expires_at_ms, lease.lamport_ts)
            {
                let mut table = self
                    .leases
                    .lock()
                    .map_err(|_| MeshTransportError::Io("leases lock poisoned".into()))?;
                table.insert(lease.task_id.clone(), existing.clone());
                return Ok(LeaseVerdict::Acquired(existing.clone()));
            }
        }

        // 3. CAS publish pinned to the observed stream sequence: a racing
        //    claimant that wrote first makes our publish fail with a JetStream
        //    error ack instead of silently double-claiming.
        let lease_payload =
            serde_json::to_vec(lease).map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let cas_headers =
            format!("NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {expected_seq}\r\n\r\n");
        let cas_reply = format!("{inbox_prefix}.cas");
        let cas_cmd = format!(
            "HPUB {} {} {} {}\r\n",
            lease_kv_subject(&lease.task_id),
            cas_reply,
            cas_headers.len(),
            cas_headers.len() + lease_payload.len()
        );
        write_nats_timed(
            &mut conn.writer,
            &[
                cas_cmd.as_bytes(),
                cas_headers.as_bytes(),
                &lease_payload,
                b"\r\n",
            ],
            "lease cas",
        )
        .await?;
        let ack = read_nats_message(&mut conn, NATS_OP_TIMEOUT).await?;
        if ack.subject != cas_reply {
            return Err(MeshTransportError::Io(format!(
                "unexpected NATS subject while awaiting lease CAS ack: {}",
                ack.subject
            )));
        }
        if let Some(status) = ack.status {
            if status >= 400 {
                return Err(MeshTransportError::Io(format!(
                    "NATS lease CAS rejected (HTTP {status}): {}",
                    String::from_utf8_lossy(&ack.payload)
                )));
            }
        }
        let ack_text = String::from_utf8_lossy(&ack.payload);
        if !ack_text.trim_start().starts_with("$JS.ACK") {
            return Err(MeshTransportError::Io(format!(
                "NATS lease CAS ack unrecognized: {ack_text}"
            )));
        }

        // 4. Success: mirror the won lease locally (status + tiebreak input).
        let mut table = self
            .leases
            .lock()
            .map_err(|_| MeshTransportError::Io("leases lock poisoned".into()))?;
        table.insert(lease.task_id.clone(), lease.clone());
        Ok(LeaseVerdict::Acquired(lease.clone()))
    }

    fn status(&self) -> TransportStatus {
        TransportStatus {
            peers_connected: self.peers_connected.load(Ordering::Relaxed),
            outbox_pending: self.outbox.pending().map(|p| p.len()).unwrap_or(0),
            conflicts_unresolved: 0,
            active_leases: self.leases.lock().map(|l| l.len()).unwrap_or(0),
            frames_rejected: self.frames_rejected.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::did::generate_keypair;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn nats_read_line_cancel_safe_preserves_partial_line_across_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(b"MSG neuromesh.m.1.ns.fact.1 1 5")
                .await
                .unwrap();
            stream.flush().await.unwrap();
            let _ = sent_tx.send(());
            tokio::time::sleep(Duration::from_millis(250)).await;
            stream.write_all(b"\r\nhello\r\n").await.unwrap();
            stream.flush().await.unwrap();
        });
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (read_half, _write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut pending = Vec::new();
        sent_rx.await.unwrap();
        let first = tokio::time::timeout(
            Duration::from_millis(50),
            read_line_cancel_safe(&mut reader, &mut pending),
        )
        .await;
        assert!(matches!(first, Err(_)));
        assert!(!pending.is_empty());
        let second = tokio::time::timeout(
            Duration::from_secs(2),
            read_line_cancel_safe(&mut reader, &mut pending),
        )
        .await;
        assert!(
            matches!(second, Ok(Ok(Some(ref line))) if line == "MSG neuromesh.m.1.ns.fact.1 1 5")
        );
        assert!(pending.is_empty());
        let mut payload = [0u8; 7];
        reader.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"hello\r\n");
    }

    #[tokio::test]
    async fn nats_transport_fails_when_broker_unreachable_and_delivers_frames_over_wire() {
        let tmp = tempfile::tempdir().unwrap();
        let outbox = Arc::new(Outbox::open(&tmp.path().join("nats.outbox")).unwrap());
        let (pkey, did, _) = generate_keypair().unwrap();

        let mut frame = MeshFrame {
            mesh_id: "m-nats".into(),
            epoch: 1,
            origin_node_id: did.clone(),
            seq: 1,
            lamport_ts: 1,
            timestamp_ms: 1_700_000_000_000,
            namespace: "ns".into(),
            visible_to: vec![],
            kind: MeshPayloadKind::SyncHello(SyncHello {
                node_id: did.clone(),
                mesh_id: "m-nats".into(),
                epoch: 1,
                peer_cursors: BTreeMap::new(),
                endpoint: None,
            }),
            signature: String::new(),
        };
        frame.sign_frame(&pkey).unwrap();

        // 1. Unreachable broker returns Err(MeshTransportError::Io) instead of fake Ok
        let dead = NatsMeshTransport::new("nats://127.0.0.1:1".into(), outbox.clone());
        assert!(matches!(
            dead.publish(&frame).await,
            Err(MeshTransportError::Io(_))
        ));
        assert!(matches!(
            dead.subscribe().await,
            Err(MeshTransportError::Io(_))
        ));
        // Lease arbitration and catch-up also fail closed on an unreachable
        // NATS endpoint (no silent fake verdicts).
        let hello = SyncHello {
            node_id: did.clone(),
            mesh_id: "m-nats".into(),
            epoch: 1,
            peer_cursors: BTreeMap::new(),
            endpoint: None,
        };
        assert!(matches!(
            dead.request_catchup(hello).await,
            Err(MeshTransportError::Io(_))
        ));
        let lease = TaskLease {
            task_id: "task-1".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        assert!(matches!(
            dead.acquire_or_renew_lease(&lease, 1_500_000).await,
            Err(MeshTransportError::Io(_))
        ));

        // 2. Minimal NATS wire broker relays HPUB -> HMSG to subscriber
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker_addr = listener.local_addr().unwrap();
        let (broker_tx, _) = broadcast::channel::<(String, Vec<u8>, usize)>(16);
        let broker_tx_loop = broker_tx.clone();

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let b_tx = broker_tx_loop.clone();
                let mut b_rx = broker_tx_loop.subscribe();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let _ = write_half
                        .write_all(b"INFO {\"server_id\":\"test\",\"headers\":true}\r\n")
                        .await;
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    let mut subscribed = false;
                    loop {
                        tokio::select! {
                            res = reader.read_line(&mut line) => {
                                let Ok(n) = res else { break };
                                if n == 0 { break; }
                                let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                                line.clear();
                                if trimmed.starts_with("SUB ") {
                                    subscribed = true;
                                } else if trimmed.starts_with("PING") {
                                    let _ = write_half.write_all(b"PONG\r\n").await;
                                    let _ = write_half.flush().await;
                                } else if trimmed.starts_with("HPUB ") {
                                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                                    let subj = parts[1].to_string();
                                    let hdr_len: usize = parts[2].parse().unwrap();
                                    let total_len: usize = parts[3].parse().unwrap();
                                    let mut buf = vec![0u8; total_len + 2];
                                    reader.read_exact(&mut buf).await.unwrap();
                                    let _ = b_tx.send((subj, buf[..total_len].to_vec(), hdr_len));
                                }
                            }
                            Ok((subj, data, hdr_len)) = b_rx.recv(), if subscribed => {
                                let header_line = format!("HMSG {subj} 1 {hdr_len} {}\r\n", data.len());
                                let _ = write_half.write_all(header_line.as_bytes()).await;
                                let _ = write_half.write_all(&data).await;
                                let _ = write_half.write_all(b"\r\n").await;
                                let _ = write_half.flush().await;
                            }
                        }
                    }
                });
            }
        });

        let client = NatsMeshTransport::new(format!("nats://{broker_addr}"), outbox.clone());
        assert!(client.server_url().starts_with("nats://127.0.0.1:"));
        let mut rx = client.subscribe().await.unwrap();
        let receipt = client.publish(&frame).await.unwrap();
        assert_eq!(receipt.delivered_peers, 1);
        assert!(!receipt.queued_in_wal);
        // WAL ownership belongs to MeshReactor::publish_payload; transport
        // publish alone must not touch frames.wal.
        assert_eq!(outbox.max_seq_for(&frame.origin_node_id).unwrap(), 0);

        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, frame);
    }

    #[tokio::test]
    async fn nats_invalid_and_wrong_epoch_and_task_delta_frames_are_rejected_and_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let outbox = Arc::new(Outbox::open(&tmp.path().join("nats-reject.outbox")).unwrap());
        let (pkey, did, _) = generate_keypair().unwrap();

        let mut good = MeshFrame {
            mesh_id: "m-nats".into(),
            epoch: 1,
            origin_node_id: did.clone(),
            seq: 1,
            lamport_ts: 1,
            timestamp_ms: 1_700_000_000_000,
            namespace: "ns".into(),
            visible_to: vec![],
            kind: MeshPayloadKind::SyncHello(SyncHello {
                node_id: did.clone(),
                mesh_id: "m-nats".into(),
                epoch: 1,
                peer_cursors: BTreeMap::new(),
                endpoint: None,
            }),
            signature: String::new(),
        };
        good.sign_frame(&pkey).unwrap();
        let good_subject = subject_for_frame(&good);

        let mut wrong_epoch = good.clone();
        wrong_epoch.seq = 2;
        wrong_epoch.epoch = 2;
        // Validly signed frame carrying epoch 2 while the subject says epoch 1.
        wrong_epoch.sign_frame(&pkey).unwrap();

        let mut task = good.clone();
        task.seq = 3;
        task.kind = MeshPayloadKind::TaskDelta {
            task_id: "task-reject".into(),
            action: crate::synaptic_mesh::frame::TaskMeshAction::Created,
            task_json: serde_json::json!({"id": "task-reject"}),
            extracted_memory_ids: vec![],
        };
        task.sign_frame(&pkey).unwrap();
        let task_subject = subject_for_frame(&task);

        let bad_payload = b"{not-json".to_vec();
        let bad_subject = "neuromesh.m-nats.1.ns.fact.bad".to_string();

        let delivered: Vec<(String, Vec<u8>)> = vec![
            (bad_subject.clone(), bad_payload),
            (
                good_subject.clone(),
                serde_json::to_vec(&wrong_epoch).unwrap(),
            ),
            (task_subject, serde_json::to_vec(&task).unwrap()),
            (good_subject, serde_json::to_vec(&good).unwrap()),
        ];
        let delivered = Arc::new(delivered);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker_addr = listener.local_addr().unwrap();
        let delivered_broker = delivered.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let delivered = delivered_broker.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let _ = write_half
                        .write_all(b"INFO {\"server_id\":\"reject\",\"headers\":true}\r\n")
                        .await;
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    while let Ok(n) = reader.read_line(&mut line).await {
                        if n == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed == "PING" {
                            let _ = write_half.write_all(b"PONG\r\n").await;
                        } else if trimmed.starts_with("SUB ") {
                            for (subject, payload) in delivered.iter() {
                                let header = format!("HMSG {subject} 1 0 {}\r\n", payload.len());
                                let _ = write_half.write_all(header.as_bytes()).await;
                                let _ = write_half.write_all(payload).await;
                                let _ = write_half.write_all(b"\r\n").await;
                            }
                            let _ = write_half.flush().await;
                        }
                        line.clear();
                    }
                });
            }
        });

        let client = NatsMeshTransport::new(format!("nats://{broker_addr}"), outbox);
        let mut rx = client.subscribe().await.unwrap();

        let mut rejected = 0usize;
        for _ in 0..200 {
            rejected = client.status().frames_rejected;
            if rejected >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            rejected, 3,
            "invalid, wrong-epoch and TaskDelta frames count"
        );

        // Only the valid SyncHello frame reaches the subscriber.
        let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, good);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err(),
            "rejected frames must not be delivered"
        );
    }

    /// A JetStream-KV-shaped stub broker: answers
    /// `$JS.API.STREAM.MSG.GET.NEUROMESH_LEASES` (404 or the row with its
    /// stream sequence) and enforces `Nats-Expected-Last-Subject-Sequence`
    /// on `$KV.NEUROMESH_LEASES.*` puts exactly like a JetStream KV bucket.
    struct JsKvBroker {
        kv: Arc<tokio::sync::Mutex<std::collections::HashMap<String, (u64, Vec<u8>)>>>,
        reject_cas: Arc<std::sync::atomic::AtomicBool>,
    }

    async fn spawn_js_kv_broker(listener: TcpListener) -> JsKvBroker {
        let broker = JsKvBroker {
            kv: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            reject_cas: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let kv = broker.kv.clone();
        let reject = broker.reject_cas.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let kv = kv.clone();
                let reject = reject.clone();
                tokio::spawn(async move {
                    let (read_half, mut w) = stream.into_split();
                    let _ = w
                        .write_all(b"INFO {\"server_id\":\"js-test\",\"headers\":true}\r\n")
                        .await;
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    while let Ok(n) = reader.read_line(&mut line).await {
                        if n == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                        line.clear();
                        if trimmed == "PING" {
                            let _ = w.write_all(b"PONG\r\n").await;
                        } else if let Some(rest) = trimmed.strip_prefix("PUB ") {
                            let parts: Vec<&str> = rest.split_whitespace().collect();
                            if parts.len() != 3 {
                                continue;
                            }
                            let reply = parts[1].to_string();
                            let len: usize = match parts[2].parse() {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            let mut buf = vec![0u8; len + 2];
                            if reader.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                            let req: serde_json::Value =
                                serde_json::from_slice(&buf[..len]).unwrap_or_default();
                            let bad_last_by_subj = req.get("last_by_subject").is_some()
                                || req
                                    .get("last_by_subj")
                                    .and_then(|s| s.as_str())
                                    .filter(|s| !s.is_empty())
                                    .is_none();
                            let response = if bad_last_by_subj {
                                serde_json::json!({
                                    "type": "io.nats.jetstream.api.v1.stream_msg_get_response",
                                    "error": {
                                        "code": 400,
                                        "description": "bad request: expected last_by_subj string",
                                    }
                                })
                            } else {
                                let subject = req
                                    .get("last_by_subj")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let guard = kv.lock().await;
                                let r = match guard.get(&subject) {
                                    Some((seq, data)) => serde_json::json!({
                                        "type":
                                            "io.nats.jetstream.api.v1.stream_msg_get_response",
                                        "message": {
                                            "subject": subject,
                                            "seq": seq,
                                            "data": crate::did::encode_base64(data),
                                        }
                                    }),
                                    None => serde_json::json!({
                                        "type":
                                            "io.nats.jetstream.api.v1.stream_msg_get_response",
                                        "error": {
                                            "code": 404,
                                            "description": "no message found",
                                        }
                                    }),
                                };
                                drop(guard);
                                r
                            };
                            let payload = serde_json::to_vec(&response).unwrap();
                            let _ = w
                                .write_all(
                                    format!("MSG {reply} 1 {}\r\n", payload.len()).as_bytes(),
                                )
                                .await;
                            let _ = w.write_all(&payload).await;
                            let _ = w.write_all(b"\r\n").await;
                            let _ = w.flush().await;
                        } else if let Some(rest) = trimmed.strip_prefix("HPUB ") {
                            let parts: Vec<&str> = rest.split_whitespace().collect();
                            if parts.len() != 4 {
                                continue;
                            }
                            let subject = parts[0].to_string();
                            let reply = parts[1].to_string();
                            let hdr_len: usize = match parts[2].parse() {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            let total_len: usize = match parts[3].parse() {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            let mut buf = vec![0u8; total_len + 2];
                            if reader.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                            let header_block = String::from_utf8_lossy(&buf[..hdr_len]).to_string();
                            let tokens: Vec<&str> = header_block.split_whitespace().collect();
                            let expected: u64 = tokens
                                .iter()
                                .position(|t| *t == "Nats-Expected-Last-Subject-Sequence:")
                                .and_then(|i| tokens.get(i + 1))
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(0);
                            let mut guard = kv.lock().await;
                            let current = guard.get(&subject).map(|(s, _)| *s).unwrap_or(0);
                            if reject.load(Ordering::Relaxed) || expected != current {
                                drop(guard);
                                let hdrs = "NATS/1.0 400 expected last subject sequence\r\n\r\n";
                                let payload = br#"{"error":{"code":400,"description":"expected last subject sequence mismatch"}}"#.to_vec();
                                let _ = w
                                    .write_all(
                                        format!(
                                            "HMSG {reply} 1 {} {}\r\n",
                                            hdrs.len(),
                                            hdrs.len() + payload.len()
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                let _ = w.write_all(hdrs.as_bytes()).await;
                                let _ = w.write_all(&payload).await;
                                let _ = w.write_all(b"\r\n").await;
                                let _ = w.flush().await;
                            } else {
                                guard.insert(
                                    subject.clone(),
                                    (current + 1, buf[hdr_len..total_len].to_vec()),
                                );
                                drop(guard);
                                let hdrs = "NATS/1.0\r\n\r\n";
                                let payload = format!("$JS.ACK NEUROMESH_LEASES {}", current + 1)
                                    .into_bytes();
                                let _ = w
                                    .write_all(
                                        format!(
                                            "HMSG {reply} 1 {} {}\r\n",
                                            hdrs.len(),
                                            hdrs.len() + payload.len()
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                let _ = w.write_all(hdrs.as_bytes()).await;
                                let _ = w.write_all(&payload).await;
                                let _ = w.write_all(b"\r\n").await;
                                let _ = w.flush().await;
                            }
                        }
                    }
                });
            }
        });
        broker
    }

    #[tokio::test]
    async fn nats_lease_kv_cas_arbitration_over_jetstream_stub() {
        let tmp = tempfile::tempdir().unwrap();
        let outbox = Arc::new(Outbox::open(&tmp.path().join("lease.outbox")).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let broker = spawn_js_kv_broker(listener).await;
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);

        let now = 1_500_000_i64;
        let lease_a = TaskLease {
            task_id: "task-lease-1".into(),
            holder_node_id: "did:key:zBBB".into(),
            session_id: "ses-a".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        // Fresh row: GET answers 404, CAS pins sequence 0, ack confirms.
        assert!(matches!(
            transport.acquire_or_renew_lease(&lease_a, now).await,
            Ok(LeaseVerdict::Acquired(_))
        ));
        {
            let guard = broker.kv.lock().await;
            let (seq, _) = guard
                .get("$KV.NEUROMESH_LEASES.task-lease-1")
                .expect("lease row exists");
            assert_eq!(*seq, 1, "fresh acquire must advance to seq 1");
        }
        // Equal same-holder renewal is a no-op: no CAS publish, seq stays 1.
        match transport.acquire_or_renew_lease(&lease_a, now).await {
            Ok(LeaseVerdict::Acquired(held)) => assert_eq!(held, lease_a),
            other => panic!("expected Acquired(lease_a), got {other:?}"),
        }
        {
            let guard = broker.kv.lock().await;
            let (seq, _) = guard
                .get("$KV.NEUROMESH_LEASES.task-lease-1")
                .expect("lease row exists");
            assert_eq!(*seq, 1, "equal renewal must not publish (seq stays 1)");
        }
        // Strictly newer same-holder renewal acquires (seq == 2).
        let lease_a_renewed = TaskLease {
            task_id: "task-lease-1".into(),
            holder_node_id: "did:key:zBBB".into(),
            session_id: "ses-a".into(),
            lamport_ts: 2,
            ttl_ms: 60_000,
            expires_at_ms: 2_200_000,
        };
        match transport
            .acquire_or_renew_lease(&lease_a_renewed, now)
            .await
        {
            Ok(LeaseVerdict::Acquired(held)) => assert_eq!(held, lease_a_renewed),
            other => panic!("expected Acquired(renewed), got {other:?}"),
        }
        {
            let guard = broker.kv.lock().await;
            let (seq, _) = guard
                .get("$KV.NEUROMESH_LEASES.task-lease-1")
                .expect("lease row exists");
            assert_eq!(*seq, 2, "stronger renewal must advance to seq 2");
        }
        // Delayed stale same-holder renewal never regresses the frontier:
        // returns the frontier lease without a KV write (seq stays 2).
        let lease_a_stale = TaskLease {
            task_id: "task-lease-1".into(),
            holder_node_id: "did:key:zBBB".into(),
            session_id: "ses-a".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 1_900_000,
        };
        match transport.acquire_or_renew_lease(&lease_a_stale, now).await {
            Ok(LeaseVerdict::Acquired(held)) => assert_eq!(held, lease_a_renewed),
            other => panic!("expected Acquired(frontier), got {other:?}"),
        }
        {
            let guard = broker.kv.lock().await;
            let (seq, data) = guard
                .get("$KV.NEUROMESH_LEASES.task-lease-1")
                .expect("lease row exists");
            assert_eq!(*seq, 2, "stale renewal must not publish (seq stays 2)");
            let row: TaskLease = serde_json::from_slice(data).unwrap();
            assert_eq!(row, lease_a_renewed);
        }
        // Live peer lease with a weaker (lamport, holder) tiebreak loses and
        // sees the exact held lease, mirroring the p2p predicate.
        let lease_c = TaskLease {
            task_id: "task-lease-1".into(),
            holder_node_id: "did:key:zCCC".into(),
            session_id: "ses-c".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        match transport.acquire_or_renew_lease(&lease_c, now).await {
            Ok(LeaseVerdict::HeldByPeer(held)) => assert_eq!(held, lease_a_renewed),
            other => panic!("expected HeldByPeer, got {other:?}"),
        }
        // A deterministically stronger tiebreak does NOT displace a live
        // holder under non-displacing parity with the P2P transport.
        let lease_d = TaskLease {
            task_id: "task-lease-1".into(),
            holder_node_id: "did:key:zAAA".into(),
            session_id: "ses-d".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_500_000,
        };
        match transport.acquire_or_renew_lease(&lease_d, now).await {
            Ok(LeaseVerdict::HeldByPeer(held)) => assert_eq!(held, lease_a_renewed),
            other => panic!("expected HeldByPeer, got {other:?}"),
        }
        // An expired lease is fair game for any claimant.
        let lease_g = TaskLease {
            task_id: "task-lease-1".into(),
            holder_node_id: "did:key:zZZZ".into(),
            session_id: "ses-g".into(),
            lamport_ts: 9,
            ttl_ms: 60_000,
            expires_at_ms: 9_000_000,
        };
        assert!(matches!(
            transport.acquire_or_renew_lease(&lease_g, 3_000_000).await,
            Ok(LeaseVerdict::Acquired(_))
        ));
        // The KV row really holds the last winning lease.
        {
            let guard = broker.kv.lock().await;
            let (seq, data) = guard
                .get("$KV.NEUROMESH_LEASES.task-lease-1")
                .expect("lease row exists");
            assert_eq!(*seq, 3, "CAS must have advanced the stream sequence");
            let row: TaskLease = serde_json::from_slice(data).unwrap();
            assert_eq!(row, lease_g);
        }
        // A CAS rejection is an explicit error, never a fake Acquired.
        broker.reject_cas.store(true, Ordering::Relaxed);
        let lease_e = TaskLease {
            task_id: "task-lease-2".into(),
            holder_node_id: "did:key:zEEE".into(),
            session_id: "ses-e".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        match transport.acquire_or_renew_lease(&lease_e, now).await {
            Err(MeshTransportError::Io(msg)) => {
                assert!(msg.contains("400"), "unexpected error: {msg}");
            }
            other => panic!("expected Io error, got {other:?}"),
        }
    }

    /// A subject-relay stub broker: forwards every PUB/HPUB it reads to all
    /// connected clients as MSG/HMSG (preserving the reply subject), which is
    /// all the catch-up request/reply contract needs from a hub.
    async fn spawn_router_broker(listener: TcpListener) {
        let (router_tx, _) = broadcast::channel::<(String, Option<String>, usize, Vec<u8>)>(64);
        let main = router_tx.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let router = main.clone();
                let mut rx = router.subscribe();
                tokio::spawn(async move {
                    let (read_half, mut w) = stream.into_split();
                    let _ = w
                        .write_all(b"INFO {\"server_id\":\"router\",\"headers\":true}\r\n")
                        .await;
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    let mut subscribed = false;
                    loop {
                        tokio::select! {
                            res = reader.read_line(&mut line) => {
                                let Ok(n) = res else { break };
                                if n == 0 { break; }
                                let trimmed =
                                    line.trim_end_matches(&['\r', '\n'][..]).to_string();
                                line.clear();
                                if trimmed.starts_with("SUB ") {
                                    subscribed = true;
                                } else if trimmed == "PING" {
                                    let _ = w.write_all(b"PONG\r\n").await;
                                } else if let Some(rest) = trimmed.strip_prefix("PUB ") {
                                    // PUB <subject> [reply] <size>
                                    let parts: Vec<&str> =
                                        rest.split_whitespace().collect();
                                    let (reply, len) = match parts.len() {
                                        2 => (None, parts[1]),
                                        3 => (Some(parts[1].to_string()), parts[2]),
                                        _ => continue,
                                    };
                                    let len: usize = match len.parse() {
                                        Ok(v) => v,
                                        Err(_) => continue,
                                    };
                                    let mut buf = vec![0u8; len + 2];
                                    if reader.read_exact(&mut buf).await.is_err() {
                                        break;
                                    }
                                    let _ = router.send((
                                        parts[0].to_string(),
                                        reply,
                                        0,
                                        buf[..len].to_vec(),
                                    ));
                                } else if let Some(rest) = trimmed.strip_prefix("HPUB ") {
                                    // HPUB <subject> [reply] <hdr> <total>
                                    let parts: Vec<&str> =
                                        rest.split_whitespace().collect();
                                    let (reply, hdr_len, total_len) = match parts.len() {
                                        3 => (
                                            None,
                                            parts[1].parse().unwrap_or(0),
                                            parts[2].parse().unwrap_or(0),
                                        ),
                                        4 => (
                                            Some(parts[1].to_string()),
                                            parts[2].parse().unwrap_or(0),
                                            parts[3].parse().unwrap_or(0),
                                        ),
                                        _ => continue,
                                    };
                                    if total_len < hdr_len {
                                        continue;
                                    }
                                    let mut buf = vec![0u8; total_len + 2];
                                    if reader.read_exact(&mut buf).await.is_err() {
                                        break;
                                    }
                                    let _ = router.send((
                                        parts[0].to_string(),
                                        reply,
                                        hdr_len,
                                        buf[..total_len].to_vec(),
                                    ));
                                }
                            }
                            relay = rx.recv(), if subscribed => {
                                let Ok((subj, reply, hdr_len, data)) = relay else { break };
                                // Relay in real NATS token order:
                                // MSG/HMSG <subject> <sid> [reply] <sizes>.
                                let head = match (&reply, hdr_len) {
                                    (Some(r), 0) => format!("MSG {subj} 1 {r} {}\r\n", data.len()),
                                    (None, 0) => format!("MSG {subj} 1 {}\r\n", data.len()),
                                    (Some(r), h) => format!("HMSG {subj} 1 {r} {h} {}\r\n", data.len()),
                                    (None, h) => format!("HMSG {subj} 1 {h} {}\r\n", data.len()),
                                };
                                if w.write_all(head.as_bytes()).await.is_err()
                                    || w.write_all(&data).await.is_err()
                                    || w.write_all(b"\r\n").await.is_err()
                                {
                                    break;
                                }
                                let _ = w.flush().await;
                            }
                        }
                    }
                });
            }
        });
    }

    #[tokio::test]
    async fn nats_subscribe_fails_closed_and_keeps_peer_count_zero() {
        let tmp = tempfile::tempdir().unwrap();

        // (a) TCP listener immediately closes.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let outbox = Arc::new(Outbox::open(&tmp.path().join("closed.outbox")).unwrap());
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
        let err = transport.subscribe().await.unwrap_err();
        assert!(matches!(err, MeshTransportError::Io(_)), "{err:?}");
        assert_eq!(transport.status().peers_connected, 0);

        // (b) Non-NATS TCP listener returns HTTP.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
                let _ = stream.flush().await;
                let mut drain = [0u8; 256];
                let _ =
                    tokio::time::timeout(Duration::from_millis(200), stream.read(&mut drain)).await;
            }
        });
        let outbox = Arc::new(Outbox::open(&tmp.path().join("http.outbox")).unwrap());
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
        let err = transport.subscribe().await.unwrap_err();
        assert!(matches!(err, MeshTransportError::Io(_)), "{err:?}");
        assert_eq!(transport.status().peers_connected, 0);

        // (c) Broker replies -ERR to CONNECT.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream
                    .write_all(
                        b"INFO {\"server_id\":\"bad\"}\r\n-ERR 'Authorization Violation'\r\n",
                    )
                    .await;
            }
        });
        let outbox = Arc::new(Outbox::open(&tmp.path().join("auth.outbox")).unwrap());
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
        let err = transport.subscribe().await.unwrap_err();
        assert!(matches!(err, MeshTransportError::Auth(_)), "{err:?}");
        assert_eq!(transport.status().peers_connected, 0);

        // (d) Broker replies -ERR to SUB (after successful CONNECT handshake).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                // Complete CONNECT+PING/PONG handshake.
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                    if trimmed == "PING" {
                        let _ = write_half
                            .write_all(b"INFO {\"server_id\":\"suberr\"}\r\nPONG\r\n")
                            .await;
                        let _ = write_half.flush().await;
                        break;
                    }
                }
                // Then reject SUB.
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                    if trimmed.starts_with("SUB ") {
                        let _ = write_half
                            .write_all(b"-ERR 'Permissions Violation'\r\n")
                            .await;
                        let _ = write_half.flush().await;
                        return;
                    }
                }
            }
        });
        let outbox = Arc::new(Outbox::open(&tmp.path().join("suberr.outbox")).unwrap());
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
        let err = transport.subscribe().await.unwrap_err();
        assert!(matches!(err, MeshTransportError::Auth(_)), "{err:?}");
        assert_eq!(transport.status().peers_connected, 0);
    }

    #[tokio::test]
    async fn nats_subscribe_rejects_oversized_msg_and_hmsg_without_oom() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, bad_line) in [
            ("msg", "MSG neuromesh.m.1.ns.fact.1 1 999999999999\r\n"),
            (
                "hmsg-hdr",
                "HMSG neuromesh.m.1.ns.fact.1 1 1000000000 1000000010\r\n",
            ),
            (
                "hmsg-total",
                "HMSG neuromesh.m.1.ns.fact.1 1 0 999999999999\r\n",
            ),
            (
                "usize-max",
                "MSG neuromesh.m.1.ns.fact.1 1 18446744073709551615\r\n",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let bad_line = bad_line.to_string();
            tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed == "PING" {
                            let _ = write_half
                                .write_all(b"INFO {\"server_id\":\"big\"}\r\nPONG\r\n")
                                .await;
                            let _ = write_half.flush().await;
                            break;
                        }
                    }
                    loop {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                        if trimmed.starts_with("SUB ") {
                            let _ = write_half.write_all(bad_line.as_bytes()).await;
                            let _ = write_half.flush().await;
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            return;
                        }
                        if trimmed == "PING" {
                            let _ = write_half.write_all(b"PONG\r\n").await;
                            let _ = write_half.flush().await;
                        }
                    }
                }
            });
            let outbox =
                Arc::new(Outbox::open(&tmp.path().join(format!("{name}.outbox"))).unwrap());
            let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
            let err = transport.subscribe().await.unwrap_err();
            assert!(
                matches!(err, MeshTransportError::FrameTooLarge(_)),
                "{name}: {err:?}"
            );
            assert!(transport.status().frames_rejected >= 1, "{name}");
            assert_eq!(transport.status().peers_connected, 0, "{name}");
        }
    }

    #[tokio::test]
    async fn nats_subscribe_fails_closed_on_malformed_msg_and_hmsg_arity() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, bad_line, expected_substr) in [
            (
                "msg-arity",
                "MSG neuromesh.m.1.ns.fact.1 1\r\nhello\r\n",
                "malformed NATS MSG line",
            ),
            (
                "hmsg-arity",
                "HMSG neuromesh.m.1.ns.fact.1 1 0\r\n",
                "malformed NATS HMSG line",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let bad_line = bad_line.to_string();
            tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed == "PING" {
                            let _ = write_half
                                .write_all(b"INFO {\"server_id\":\"arity\"}\r\nPONG\r\n")
                                .await;
                            let _ = write_half.flush().await;
                            break;
                        }
                    }
                    loop {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                        if trimmed.starts_with("SUB ") {
                            let _ = write_half.write_all(bad_line.as_bytes()).await;
                            let _ = write_half.flush().await;
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            return;
                        }
                        if trimmed == "PING" {
                            let _ = write_half.write_all(b"PONG\r\n").await;
                            let _ = write_half.flush().await;
                        }
                    }
                }
            });
            let outbox =
                Arc::new(Outbox::open(&tmp.path().join(format!("{name}.outbox"))).unwrap());
            let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
            let err = transport.subscribe().await.unwrap_err();
            assert!(
                matches!(err, MeshTransportError::Io(ref msg) if msg.contains(expected_substr)),
                "{name}: expected {expected_substr}, got {err:?}"
            );
            assert!(transport.status().frames_rejected >= 1, "{name}");
            assert_eq!(transport.status().peers_connected, 0, "{name}");
        }
    }

    #[tokio::test]
    async fn nats_subscribe_times_out_on_stalled_handshake_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                    if trimmed == "PING" {
                        let _ = write_half
                            .write_all(b"INFO {\"server_id\":\"stall\"}\r\nPONG\r\n")
                            .await;
                        let _ = write_half.flush().await;
                        break;
                    }
                }
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                    if trimmed.starts_with("SUB ") {
                        let _ = write_half
                            .write_all(b"MSG neuromesh.m.1.ns.fact.1 1 64\r\n")
                            .await;
                        let _ = write_half.flush().await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        return;
                    }
                    if trimmed == "PING" {
                        let _ = write_half.write_all(b"PONG\r\n").await;
                        let _ = write_half.flush().await;
                    }
                }
            }
        });
        let outbox = Arc::new(Outbox::open(&tmp.path().join("stall.outbox")).unwrap());
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
        let err = tokio::time::timeout(Duration::from_secs(10), transport.subscribe())
            .await
            .expect("subscribe must not hang")
            .unwrap_err();
        assert!(matches!(err, MeshTransportError::Io(_)), "{err:?}");
    }

    #[tokio::test]
    async fn nats_reactor_publish_appends_single_wal_line() {
        use crate::synaptic_mesh::attention::AttentionFilter;
        use crate::synaptic_mesh::reactor::MeshReactor;

        let tmp = tempfile::tempdir().unwrap();
        let outbox_dir = tmp.path().join("nats-reactor.outbox");
        let outbox = Arc::new(Outbox::open(&outbox_dir).unwrap());
        let (pkey, did, _) = generate_keypair().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker_addr = listener.local_addr().unwrap();
        spawn_router_broker(listener).await;

        let transport: Arc<dyn MeshTransport> = Arc::new(NatsMeshTransport::new(
            format!("nats://{broker_addr}"),
            outbox.clone(),
        ));
        let mut rx = transport.subscribe().await.unwrap();
        let reactor = MeshReactor::new(
            "m-reactor".into(),
            1,
            did,
            pkey,
            outbox.clone(),
            transport,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("conflicts"),
        );

        let frame = reactor
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::SyncHello(SyncHello {
                    node_id: "node-a".into(),
                    mesh_id: "m-reactor".into(),
                    epoch: 1,
                    peer_cursors: BTreeMap::new(),
                    endpoint: None,
                }),
            )
            .await
            .unwrap();

        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.seq, frame.seq);
        assert_eq!(received.mesh_id, "m-reactor");

        let wal = std::fs::read_to_string(outbox_dir.join("frames.wal")).unwrap();
        let non_empty: Vec<&str> = wal.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            non_empty.len(),
            1,
            "WAL must contain exactly one frame: {wal:?}"
        );
        assert_eq!(outbox.max_seq_for(&frame.origin_node_id).unwrap(), 1);
    }

    fn catchup_test_frame(
        pkey: &openssl::pkey::PKey<openssl::pkey::Private>,
        origin: &str,
        seq: u64,
        lamport_ts: u64,
    ) -> MeshFrame {
        let mut frame = MeshFrame {
            mesh_id: "m-nats-catchup".into(),
            epoch: 1,
            origin_node_id: origin.into(),
            seq,
            lamport_ts,
            timestamp_ms: 1_700_000_000_000 + seq as i64,
            namespace: "ns".into(),
            visible_to: vec![],
            kind: MeshPayloadKind::SyncHello(SyncHello {
                node_id: origin.into(),
                mesh_id: "m-nats-catchup".into(),
                epoch: 1,
                peer_cursors: BTreeMap::new(),
                endpoint: None,
            }),
            signature: String::new(),
        };
        frame.sign_frame(pkey).unwrap();
        frame
    }

    #[tokio::test]
    async fn nats_catchup_request_reply_union_over_real_wire() {
        let tmp = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp.path().join("req.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp.path().join("resp.outbox")).unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        spawn_router_broker(listener).await;

        // Responder: subscribed to the mesh and holding seq 1..=3 of origin
        // did:key:zRespNode in its WAL.
        let (pkey_b, _, _) = generate_keypair().unwrap();
        let transport_b = NatsMeshTransport::new(format!("nats://{addr}"), outbox_b.clone());
        let _rx_b = transport_b.subscribe().await.unwrap();
        let responder_origin = "did:key:zRespNode".to_string();
        for seq in 1..=3u64 {
            let frame = catchup_test_frame(&pkey_b, &responder_origin, seq, seq);
            outbox_b.append_frame(&frame).unwrap();
        }

        // Requester: asks with cursor 1, so must receive exactly seq 2..=3.
        let transport_a = NatsMeshTransport::new(format!("nats://{addr}"), outbox_a.clone());
        let hello = SyncHello {
            node_id: "did:key:zReq".into(),
            mesh_id: "m-nats-catchup".into(),
            epoch: 1,
            peer_cursors: BTreeMap::from([(responder_origin.clone(), 1)]),
            endpoint: None,
        };
        let caught = transport_a.request_catchup(hello).await.unwrap();
        assert_eq!(
            caught.iter().map(|f| f.seq).collect::<Vec<_>>(),
            vec![2, 3],
            "catch-up must replay exactly the missing frames"
        );
        assert!(caught.iter().all(|f| f.origin_node_id == responder_origin));

        // Union: preload the requester's own WAL with seq 7 of a second
        // origin. The catch-up answer must union local replay with the (now
        // empty) peer answer instead of dropping local frames.
        let (pkey_a, _, _) = generate_keypair().unwrap();
        let local_origin = "did:key:zReqNode".to_string();
        let local_frame = catchup_test_frame(&pkey_a, &local_origin, 7, 5);
        outbox_a.append_frame(&local_frame).unwrap();
        let hello2 = SyncHello {
            node_id: "did:key:zReq".into(),
            mesh_id: "m-nats-catchup".into(),
            epoch: 1,
            peer_cursors: BTreeMap::from([
                (responder_origin.clone(), 3),
                (local_origin.clone(), 6),
            ]),
            endpoint: None,
        };
        let caught2 = transport_a.request_catchup(hello2).await.unwrap();
        assert_eq!(caught2.len(), 1);
        assert_eq!(caught2[0].seq, 7);
        assert_eq!(caught2[0].origin_node_id, local_origin);

        // Zero responders (fresh broker, nobody subscribed): the degenerate
        // hub-only case still answers from the local WAL, without error.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        spawn_router_broker(listener2).await;
        let transport_c = NatsMeshTransport::new(format!("nats://{addr2}"), outbox_a.clone());
        let hello3 = SyncHello {
            node_id: "did:key:zReq".into(),
            mesh_id: "m-nats-catchup".into(),
            epoch: 1,
            peer_cursors: BTreeMap::from([(local_origin.clone(), 6)]),
            endpoint: None,
        };
        let caught3 = transport_c.request_catchup(hello3).await.unwrap();
        assert_eq!(caught3.len(), 1);
        assert_eq!(caught3[0].seq, 7);
    }

    #[tokio::test]
    async fn nats_publish_rejects_non_nats_and_answers_server_ping() {
        let tmp = tempfile::tempdir().unwrap();
        let (pkey, did, _) = generate_keypair().unwrap();
        let mut frame = MeshFrame {
            mesh_id: "m-nats-pub".into(),
            epoch: 1,
            origin_node_id: did.clone(),
            seq: 1,
            lamport_ts: 1,
            timestamp_ms: 1_700_000_000_000,
            namespace: "ns".into(),
            visible_to: vec![],
            kind: MeshPayloadKind::SyncHello(SyncHello {
                node_id: did.clone(),
                mesh_id: "m-nats-pub".into(),
                epoch: 1,
                peer_cursors: BTreeMap::new(),
                endpoint: None,
            }),
            signature: String::new(),
        };
        frame.sign_frame(&pkey).unwrap();

        // (a) Non-NATS HTTP listener fails closed during the handshake.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
                let _ = stream.flush().await;
                let mut drain = [0u8; 256];
                let _ =
                    tokio::time::timeout(Duration::from_millis(200), stream.read(&mut drain)).await;
            }
        });
        let outbox = Arc::new(Outbox::open(&tmp.path().join("pub-http.outbox")).unwrap());
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
        let err = transport.publish(&frame).await.unwrap_err();
        assert!(
            matches!(err, MeshTransportError::Io(ref msg) if msg.contains("unexpected NATS handshake line")),
            "publish to HTTP must fail closed with handshake error, got {err:?}"
        );

        // (b) Broker answers handshake PING->PONG, reads HPUB + client PING,
        // sends a server PING, waits for client PONG, then sends PONG.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut w) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let _ = w.write_all(b"INFO {\"server_id\":\"pingpong\"}\r\n").await;
                let _ = w.flush().await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    if line.trim_end_matches(&['\r', '\n'][..]) == "PING" {
                        let _ = w.write_all(b"PONG\r\n").await;
                        let _ = w.flush().await;
                        break;
                    }
                }
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                let Some(rest) = trimmed.strip_prefix("HPUB ") else {
                    return;
                };
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.len() != 3 {
                    return;
                }
                let hdr_len: usize = parts[1].parse().unwrap_or(0);
                let total_len: usize = parts[2].parse().unwrap_or(0);
                if total_len < hdr_len {
                    return;
                }
                let mut buf = vec![0u8; total_len + 2];
                if reader.read_exact(&mut buf).await.is_err() {
                    return;
                }
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    return;
                };
                if n == 0 || line.trim_end_matches(&['\r', '\n'][..]) != "PING" {
                    return;
                }
                let _ = w.write_all(b"PING\r\n").await;
                let _ = w.flush().await;
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    return;
                };
                if n == 0 || line.trim_end_matches(&['\r', '\n'][..]) != "PONG" {
                    return;
                }
                let _ = w.write_all(b"PONG\r\n").await;
                let _ = w.flush().await;
            }
        });
        let outbox2 = Arc::new(Outbox::open(&tmp.path().join("pub-ping.outbox")).unwrap());
        let transport2 = NatsMeshTransport::new(format!("nats://{addr}"), outbox2);
        let receipt = transport2.publish(&frame).await.unwrap();
        assert_eq!(receipt.delivered_peers, 1);
        assert!(!receipt.queued_in_wal);
    }

    #[tokio::test]
    async fn nats_read_message_times_out_on_stalled_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut w) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let _ = w.write_all(b"INFO {\"server_id\":\"stall\"}\r\n").await;
                let _ = w.flush().await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    if line.trim_end_matches(&['\r', '\n'][..]) == "PING" {
                        let _ = w.write_all(b"PONG\r\n").await;
                        let _ = w.flush().await;
                        break;
                    }
                }
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                let Some(rest) = trimmed.strip_prefix("PUB ") else {
                    return;
                };
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.len() != 3 {
                    return;
                }
                let reply = parts[1].to_string();
                let len: usize = parts[2].parse().unwrap_or(0);
                let mut buf = vec![0u8; len + 2];
                if reader.read_exact(&mut buf).await.is_err() {
                    return;
                }
                let _ = w
                    .write_all(format!("MSG {reply} 1 100\r\n").as_bytes())
                    .await;
                let _ = w.flush().await;
                let _ = w.write_all(b"partial").await;
                let _ = w.flush().await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        let outbox = Arc::new(Outbox::open(&tmp.path().join("stall.outbox")).unwrap());
        let transport = NatsMeshTransport::new(format!("nats://{addr}"), outbox);
        let lease = TaskLease {
            task_id: "task-stall".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            transport.acquire_or_renew_lease(&lease, 1_500_000),
        )
        .await;
        assert!(
            matches!(outcome, Ok(Err(MeshTransportError::Io(ref msg))) if msg.contains("timeout")),
            "stalled payload must fail closed with timeout Io error, got {outcome:?}"
        );
    }
}
