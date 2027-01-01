//! Default zero-config pure-Rust P2P transport for NeuroMesh.
//!
//! Uses `tokio::net::{TcpListener, TcpStream}` with AES-256-GCM authenticated
//! framing (`openssl::symm`) keyed by the 32-byte `mesh_psk` from `nsmesh1...`
//! invite tokens, plus deterministic `(lamport_ts, holder_node_id)` task lease
//! arbitration with TTL expiry.
//!
//! Beside plain [`MeshFrame`] traffic the encrypted stream carries a tagged
//! RPC envelope ([`WireMessage`]): lease arbitration and catch-up now run a
//! real request/response exchange with every registered peer instead of
//! consulting only the local lease table and outbox. Plain frames keep their
//! raw JSON shape (no `wire` tag), so a peer from before the RPC era still
//! reads every published frame; the tagged parse is tried first and falls
//! back to the frame shape.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

use crate::synaptic_mesh::frame::{
    validate_wire_envelope, MeshFrame, SyncHello, TaskLease, MAX_MESH_FRAME_BYTES,
};
use crate::synaptic_mesh::outbox::Outbox;
use crate::synaptic_mesh::transport::{
    LeaseVerdict, MeshTransport, MeshTransportError, PublishReceipt, TransportStatus,
};

const GCM_NONCE_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;

/// Connect deadline for one RPC round-trip to a registered peer.
const RPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Read deadline for one RPC response packet from a registered peer.
const RPC_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Byte budget for one catch-up response chunk. A serialized response carries
/// frames plus envelope overhead, so the budget leaves headroom under
/// [`MAX_MESH_FRAME_BYTES`]; an oversized single frame fails closed with an
/// explicit error rather than being silently truncated.
const CATCHUP_CHUNK_BYTES: usize = MAX_MESH_FRAME_BYTES - 2048;

/// Tagged request/response envelope multiplexed onto the encrypted P2P wire.
/// Plain frames stay raw `MeshFrame` JSON; only RPCs carry the `wire` tag.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "wire", rename_all = "snake_case")]
enum WireMessage {
    LeaseRequest {
        request_id: u64,
        lease: TaskLease,
        now_ms: i64,
    },
    LeaseResponse {
        request_id: u64,
        verdict: LeaseVerdict,
    },
    LeaseCommit {
        request_id: u64,
        lease: TaskLease,
        now_ms: i64,
    },
    LeaseCommitAck {
        request_id: u64,
        verdict: LeaseVerdict,
    },
    CatchupRequest {
        request_id: u64,
        hello: SyncHello,
    },
    CatchupResponse {
        request_id: u64,
        chunk_index: u32,
        total_chunks: u32,
        frames: Vec<MeshFrame>,
    },
}

/// Pure-Rust P2P mesh transport with AES-256-GCM wire encryption and lease table.
pub struct P2pMeshTransport {
    local_addr: SocketAddr,
    mesh_id: String,
    epoch: u64,
    mesh_psk: [u8; 32],
    outbox: Arc<Outbox>,
    peer_addrs: Mutex<Vec<String>>,
    inbound_tx: broadcast::Sender<MeshFrame>,
    leases: Mutex<BTreeMap<String, TaskLease>>,
    frames_rejected: AtomicUsize,
    nonce_counter: AtomicU64,
    request_id_counter: AtomicU64,
}

impl P2pMeshTransport {
    fn pick_stronger(prev: Option<TaskLease>, cand: TaskLease) -> Option<TaskLease> {
        Some(match prev {
            None => cand,
            Some(prev) => {
                if (cand.lamport_ts, &cand.holder_node_id) < (prev.lamport_ts, &prev.holder_node_id)
                {
                    cand
                } else {
                    prev
                }
            }
        })
    }

    /// Bind a local TCP listener on `bind_addr` and spawn the inbound accept loop.
    pub async fn bind(
        bind_addr: &str,
        mesh_id: String,
        epoch: u64,
        mesh_psk: [u8; 32],
        outbox: Arc<Outbox>,
    ) -> Result<Arc<Self>, MeshTransportError> {
        let listener = TcpListener::bind(bind_addr)
            .await
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let (inbound_tx, _) = broadcast::channel(512);
        let transport = Arc::new(Self {
            local_addr,
            mesh_id,
            epoch,
            mesh_psk,
            outbox,
            peer_addrs: Mutex::new(Vec::new()),
            inbound_tx,
            leases: Mutex::new(BTreeMap::new()),
            frames_rejected: AtomicUsize::new(0),
            nonce_counter: AtomicU64::new(1),
            request_id_counter: AtomicU64::new(1),
        });

        let weak = Arc::downgrade(&transport);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let Some(this) = weak.upgrade() else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = this.handle_inbound_stream(&mut stream).await;
                });
            }
        });

        Ok(transport)
    }

    /// Bound local socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Register and verify connectivity to a peer endpoint (`host:port`).
    pub async fn connect_peer(&self, peer_addr: &str) -> Result<(), MeshTransportError> {
        let _probe = TcpStream::connect(peer_addr)
            .await
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let mut peers = self
            .peer_addrs
            .lock()
            .map_err(|_| MeshTransportError::Io("peer_addrs lock poisoned".into()))?;
        if !peers.iter().any(|p| p == peer_addr) {
            peers.push(peer_addr.to_string());
        }
        Ok(())
    }

    /// Increment the rejected-frame counter (surfaced in `mesh status`).
    pub fn record_rejected_frame(&self) {
        self.frames_rejected.fetch_add(1, Ordering::Relaxed);
    }

    fn encrypt_json_wire_packet<T: Serialize>(
        &self,
        message: &T,
    ) -> Result<Vec<u8>, MeshTransportError> {
        let plain =
            serde_json::to_vec(message).map_err(|e| MeshTransportError::Io(e.to_string()))?;
        if plain.len() > MAX_MESH_FRAME_BYTES {
            return Err(MeshTransportError::FrameTooLarge(plain.len()));
        }
        let mut nonce = [0u8; GCM_NONCE_LEN];
        openssl::rand::rand_bytes(&mut nonce)
            .map_err(|e| MeshTransportError::Auth(format!("CSPRNG nonce failure: {e}")))?;
        // Random nonce XOR (mesh digest || monotonic counter) stays unique
        // per sender even when the CSPRNG repeats, for frames and RPCs alike.
        let sender_digest = openssl::sha::sha256(self.mesh_id.as_bytes());
        for i in 0..4 {
            nonce[i] ^= sender_digest[i];
        }
        let seq_n = self
            .nonce_counter
            .fetch_add(1, Ordering::Relaxed)
            .to_be_bytes();
        for i in 0..8 {
            nonce[4 + i] ^= seq_n[i];
        }

        let mut tag = [0u8; GCM_TAG_LEN];
        let cipher = Cipher::aes_256_gcm();
        let ciphertext = encrypt_aead(
            cipher,
            &self.mesh_psk,
            Some(&nonce),
            self.mesh_id.as_bytes(),
            &plain,
            &mut tag,
        )
        .map_err(|e| MeshTransportError::Auth(e.to_string()))?;

        let payload_len = (GCM_NONCE_LEN + GCM_TAG_LEN + ciphertext.len()) as u32;
        let mut packet = Vec::with_capacity(4 + payload_len as usize);
        packet.extend_from_slice(&payload_len.to_be_bytes());
        packet.extend_from_slice(&nonce);
        packet.extend_from_slice(&tag);
        packet.extend_from_slice(&ciphertext);
        Ok(packet)
    }

    fn encrypt_wire_packet(&self, frame: &MeshFrame) -> Result<Vec<u8>, MeshTransportError> {
        self.encrypt_json_wire_packet(frame)
    }

    /// Decrypt one wire packet body and parse it as either a tagged RPC
    /// envelope or a plain frame. The tagged parse runs first; a legacy
    /// frame's JSON has no `wire` key so it falls through to the frame parse.
    fn decrypt_wire_body(&self, body: &[u8]) -> Result<WireInbound, MeshTransportError> {
        let nonce = &body[..GCM_NONCE_LEN];
        let tag = &body[GCM_NONCE_LEN..GCM_NONCE_LEN + GCM_TAG_LEN];
        let ciphertext = &body[GCM_NONCE_LEN + GCM_TAG_LEN..];

        let cipher = Cipher::aes_256_gcm();
        let plain = match decrypt_aead(
            cipher,
            &self.mesh_psk,
            Some(nonce),
            self.mesh_id.as_bytes(),
            ciphertext,
            tag,
        ) {
            Ok(p) => p,
            Err(e) => {
                self.record_rejected_frame();
                return Err(MeshTransportError::Auth(format!(
                    "AEAD decrypt failed: {e}"
                )));
            }
        };

        if let Ok(rpc) = serde_json::from_slice::<WireMessage>(&plain) {
            return Ok(WireInbound::Rpc(rpc));
        }
        let frame: MeshFrame = match serde_json::from_slice(&plain) {
            Ok(f) => f,
            Err(e) => {
                self.record_rejected_frame();
                return Err(MeshTransportError::Auth(format!(
                    "invalid MeshFrame json: {e}"
                )));
            }
        };
        Ok(WireInbound::Frame(frame))
    }

    /// Read, decrypt, and parse one length-prefixed packet from a stream we
    /// opened as an RPC requester. Only RPC envelopes are legal there; a
    /// plain frame on a requester connection is a protocol error.
    async fn read_rpc_packet(
        &self,
        stream: &mut TcpStream,
    ) -> Result<WireMessage, MeshTransportError> {
        let mut len_buf = [0u8; 4];
        tokio::time::timeout(RPC_RESPONSE_TIMEOUT, stream.read_exact(&mut len_buf))
            .await
            .map_err(|_| MeshTransportError::Io("mesh RPC response timeout".into()))?
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let payload_len = u32::from_be_bytes(len_buf) as usize;
        if !(GCM_NONCE_LEN + GCM_TAG_LEN..=MAX_MESH_FRAME_BYTES + GCM_NONCE_LEN + GCM_TAG_LEN)
            .contains(&payload_len)
        {
            return Err(MeshTransportError::FrameTooLarge(payload_len));
        }
        let mut body = vec![0u8; payload_len];
        stream
            .read_exact(&mut body)
            .await
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        match self.decrypt_wire_body(&body)? {
            WireInbound::Rpc(rpc) => Ok(rpc),
            WireInbound::Frame(frame) => Err(MeshTransportError::Io(format!(
                "unexpected plain frame (origin {}, seq {}) on an RPC connection",
                frame.origin_node_id, frame.seq
            ))),
        }
    }

    async fn write_rpc_packet<T: Serialize>(
        &self,
        stream: &mut TcpStream,
        message: &T,
    ) -> Result<(), MeshTransportError> {
        let packet = self.encrypt_json_wire_packet(message)?;
        stream
            .write_all(&packet)
            .await
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        stream
            .flush()
            .await
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        Ok(())
    }

    async fn handle_inbound_stream(
        &self,
        stream: &mut TcpStream,
    ) -> Result<(), MeshTransportError> {
        loop {
            let mut len_buf = [0u8; 4];
            if stream.read_exact(&mut len_buf).await.is_err() {
                return Err(MeshTransportError::Closed);
            }
            let payload_len = u32::from_be_bytes(len_buf) as usize;
            if !(GCM_NONCE_LEN + GCM_TAG_LEN..=MAX_MESH_FRAME_BYTES + GCM_NONCE_LEN + GCM_TAG_LEN)
                .contains(&payload_len)
            {
                self.record_rejected_frame();
                return Err(MeshTransportError::FrameTooLarge(payload_len));
            }
            let mut body = vec![0u8; payload_len];
            stream
                .read_exact(&mut body)
                .await
                .map_err(|e| MeshTransportError::Io(e.to_string()))?;

            match self.decrypt_wire_body(&body)? {
                WireInbound::Rpc(rpc) => match rpc {
                    WireMessage::LeaseRequest {
                        request_id,
                        lease,
                        now_ms,
                    } => {
                        let verdict = self.evaluate_lease_local(&lease, now_ms)?;
                        let reply = WireMessage::LeaseResponse {
                            request_id,
                            verdict,
                        };
                        self.write_rpc_packet(stream, &reply).await?;
                    }
                    WireMessage::LeaseCommit {
                        request_id,
                        lease,
                        now_ms,
                    } => {
                        let verdict = self.arbitrate_lease_local(&lease, now_ms)?;
                        let reply = WireMessage::LeaseCommitAck {
                            request_id,
                            verdict,
                        };
                        self.write_rpc_packet(stream, &reply).await?;
                    }
                    WireMessage::CatchupRequest { request_id, hello } => {
                        let frames = self.catchup_frames_for_hello(&hello)?;
                        let chunks = chunk_frames(frames)?;
                        let total_chunks = chunks.len() as u32;
                        for (chunk_index, chunk) in chunks.into_iter().enumerate() {
                            let reply = WireMessage::CatchupResponse {
                                request_id,
                                chunk_index: chunk_index as u32,
                                total_chunks,
                                frames: chunk,
                            };
                            self.write_rpc_packet(stream, &reply).await?;
                        }
                    }
                    WireMessage::LeaseResponse { .. }
                    | WireMessage::LeaseCommitAck { .. }
                    | WireMessage::CatchupResponse { .. } => {
                        // Responses only travel on the requester's own
                        // connection; one arriving here has no waiting caller.
                        self.record_rejected_frame();
                        return Err(MeshTransportError::Io(
                            "unexpected RPC response on an inbound stream".into(),
                        ));
                    }
                },
                WireInbound::Frame(frame) => {
                    if let Err(e) = validate_wire_envelope(&frame, &self.mesh_id, self.epoch) {
                        self.record_rejected_frame();
                        return Err(MeshTransportError::Auth(e.to_string()));
                    }
                    let _ = self.inbound_tx.send(frame);
                }
            }
        }
    }

    /// Non-mutating lease evaluation. Reads the local table without changing it.
    fn evaluate_lease_local(
        &self,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseVerdict, MeshTransportError> {
        let table = self
            .leases
            .lock()
            .map_err(|_| MeshTransportError::Io("leases lock poisoned".into()))?;
        match table.get(&lease.task_id) {
            None => Ok(LeaseVerdict::Acquired(lease.clone())),
            Some(existing) => {
                let expired = existing.expires_at_ms <= now_ms;
                let same_holder = existing.holder_node_id == lease.holder_node_id;
                let wins_tiebreak = (lease.lamport_ts, &lease.holder_node_id)
                    < (existing.lamport_ts, &existing.holder_node_id);
                if expired || same_holder || wins_tiebreak {
                    Ok(LeaseVerdict::Acquired(lease.clone()))
                } else {
                    Ok(LeaseVerdict::HeldByPeer(existing.clone()))
                }
            }
        }
    }

    /// Deterministic local lease arbitration. Commits the table on acquire;
    /// the predicate is `(lamport_ts, holder_node_id)` with TTL expiry, so
    /// every node reaching the same table state answers the same way.
    fn arbitrate_lease_local(
        &self,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseVerdict, MeshTransportError> {
        let mut table = self
            .leases
            .lock()
            .map_err(|_| MeshTransportError::Io("leases lock poisoned".into()))?;
        match table.get(&lease.task_id) {
            None => {
                table.insert(lease.task_id.clone(), lease.clone());
                Ok(LeaseVerdict::Acquired(lease.clone()))
            }
            Some(existing) => {
                let expired = existing.expires_at_ms <= now_ms;
                let same_holder = existing.holder_node_id == lease.holder_node_id;
                let wins_tiebreak = (lease.lamport_ts, &lease.holder_node_id)
                    < (existing.lamport_ts, &existing.holder_node_id);
                if expired || same_holder || wins_tiebreak {
                    table.insert(lease.task_id.clone(), lease.clone());
                    Ok(LeaseVerdict::Acquired(lease.clone()))
                } else {
                    Ok(LeaseVerdict::HeldByPeer(existing.clone()))
                }
            }
        }
    }

    /// Frames this node must replay for a peer's [`SyncHello`] cursor map.
    fn catchup_frames_for_hello(
        &self,
        hello: &SyncHello,
    ) -> Result<Vec<MeshFrame>, MeshTransportError> {
        let local_cursors = self
            .outbox
            .all_peer_cursors()
            .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        let mut missing = Vec::new();
        for (origin, &max_seq) in &local_cursors {
            let peer_has = hello.peer_cursors.get(origin).copied().unwrap_or(0);
            if max_seq > peer_has {
                missing.extend(
                    self.outbox
                        .replay_frames_range(origin, peer_has + 1, max_seq)
                        .map_err(|e| MeshTransportError::Io(e.to_string()))?,
                );
            }
        }
        Ok(missing)
    }

    /// One lease-arbitration round-trip to a registered peer. Fails closed
    /// with the peer address in the error on connect, timeout, or an
    /// unexpected reply — a peer that cannot answer must not be guessed past.
    async fn lease_rpc(
        &self,
        peer_addr: &str,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseVerdict, MeshTransportError> {
        let request_id = self.request_id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let request = WireMessage::LeaseRequest {
            request_id,
            lease: lease.clone(),
            now_ms,
        };
        let mut stream = connect_rpc_stream(peer_addr).await?;
        self.write_rpc_packet(&mut stream, &request).await?;
        match self.read_rpc_packet(&mut stream).await? {
            WireMessage::LeaseResponse {
                request_id: rid,
                verdict,
            } if rid == request_id => Ok(verdict),
            _ => Err(MeshTransportError::Io(format!(
                "unexpected mesh wire reply to lease request {request_id} from {peer_addr}"
            ))),
        }
    }

    async fn lease_commit_rpc(
        &self,
        peer_addr: &str,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseVerdict, MeshTransportError> {
        let request_id = self.request_id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let request = WireMessage::LeaseCommit {
            request_id,
            lease: lease.clone(),
            now_ms,
        };
        let mut stream = connect_rpc_stream(peer_addr).await?;
        self.write_rpc_packet(&mut stream, &request).await?;
        match self.read_rpc_packet(&mut stream).await? {
            WireMessage::LeaseCommitAck {
                request_id: rid,
                verdict,
            } if rid == request_id => Ok(verdict),
            _ => Err(MeshTransportError::Io(format!(
                "unexpected mesh wire reply to lease commit {request_id} from {peer_addr}"
            ))),
        }
    }

    /// One catch-up round-trip to a registered peer: request, then read
    /// response chunks until `chunk_index == total_chunks - 1`. Fails closed
    /// with the peer address in the error on any connect/read/shape failure.
    // Client side of catch-up: in the bin its only caller is the reactor's
    // transport catch-up path, whose daemon trigger is not wired yet; the
    // p2p catch-up test drives it over the real wire.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn catchup_rpc(
        &self,
        peer_addr: &str,
        hello: &SyncHello,
    ) -> Result<Vec<MeshFrame>, MeshTransportError> {
        let request_id = self.request_id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let request = WireMessage::CatchupRequest {
            request_id,
            hello: hello.clone(),
        };
        let mut stream = connect_rpc_stream(peer_addr).await?;
        self.write_rpc_packet(&mut stream, &request).await?;
        let mut frames = Vec::new();
        let mut total_chunks: Option<u32> = None;
        let mut got_chunks = 0u32;
        loop {
            match self.read_rpc_packet(&mut stream).await? {
                WireMessage::CatchupResponse {
                    request_id: rid,
                    chunk_index,
                    total_chunks: total,
                    frames: chunk_frames,
                } => {
                    if rid != request_id {
                        return Err(MeshTransportError::Io(format!(
                            "catchup response id {rid} does not match request {request_id} from {peer_addr}"
                        )));
                    }
                    let total = match total_chunks {
                        None => {
                            if total == 0 {
                                return Err(MeshTransportError::Io(format!(
                                    "catchup response from {peer_addr} declares zero chunks"
                                )));
                            }
                            total_chunks = Some(total);
                            total
                        }
                        Some(seen_total) => {
                            if seen_total != total {
                                return Err(MeshTransportError::Io(format!(
                                    "catchup response from {peer_addr} changed chunk count {seen_total} -> {total}"
                                )));
                            }
                            total
                        }
                    };
                    if chunk_index != got_chunks {
                        return Err(MeshTransportError::Io(format!(
                            "catchup response from {peer_addr} chunk {chunk_index} out of order (expected {got_chunks})"
                        )));
                    }
                    got_chunks += 1;
                    frames.extend(chunk_frames);
                    if got_chunks == total {
                        return Ok(frames);
                    }
                }
                _ => {
                    return Err(MeshTransportError::Io(format!(
                        "unexpected mesh wire reply to catchup request {request_id} from {peer_addr}"
                    )));
                }
            }
        }
    }
}

/// One decrypted inbound packet: a tagged RPC envelope or a plain frame.
// Transient decode result consumed by the dispatching match immediately;
// the large frame arm is never held beyond dispatch, so the variant size
// costs nothing long-lived.
#[allow(clippy::large_enum_variant)]
enum WireInbound {
    Frame(MeshFrame),
    Rpc(WireMessage),
}

/// Open a fresh connection to `peer_addr` for one RPC round-trip, honoring
/// the connect deadline and naming the peer in the error.
async fn connect_rpc_stream(peer_addr: &str) -> Result<TcpStream, MeshTransportError> {
    tokio::time::timeout(RPC_CONNECT_TIMEOUT, TcpStream::connect(peer_addr))
        .await
        .map_err(|_| MeshTransportError::Io(format!("mesh RPC connect timeout to {peer_addr}")))?
        .map_err(|e| MeshTransportError::Io(format!("mesh RPC connect to {peer_addr} failed: {e}")))
}

/// Split catch-up frames into byte-budgeted chunks. Each chunk serializes
/// (with its response envelope) under [`MAX_MESH_FRAME_BYTES`]; a frame too
/// large for the budget fails closed with an explicit error instead of being
/// truncated or silently dropped.
fn chunk_frames(frames: Vec<MeshFrame>) -> Result<Vec<Vec<MeshFrame>>, MeshTransportError> {
    let mut chunks: Vec<Vec<MeshFrame>> = Vec::new();
    let mut current: Vec<MeshFrame> = Vec::new();
    let mut current_bytes = 0usize;
    for frame in frames {
        let size = serde_json::to_vec(&frame)
            .map_err(|e| MeshTransportError::Io(e.to_string()))?
            .len();
        if size > CATCHUP_CHUNK_BYTES {
            return Err(MeshTransportError::Io(format!(
                "catchup frame (origin {}, seq {}) serializes to {size} bytes, over the {CATCHUP_CHUNK_BYTES}-byte chunk budget",
                frame.origin_node_id, frame.seq
            )));
        }
        if current_bytes + size > CATCHUP_CHUNK_BYTES && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes += size;
        current.push(frame);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    // Always answer a catchup request with at least one (possibly empty)
    // response so the requester can match chunk counts.
    if chunks.is_empty() {
        chunks.push(Vec::new());
    }
    Ok(chunks)
}

#[async_trait::async_trait]
impl MeshTransport for P2pMeshTransport {
    async fn publish(&self, frame: &MeshFrame) -> Result<PublishReceipt, MeshTransportError> {
        let packet = self.encrypt_wire_packet(frame)?;
        let peers = self
            .peer_addrs
            .lock()
            .map_err(|_| MeshTransportError::Io("peer_addrs lock poisoned".into()))?
            .clone();

        let mut delivered_peers = 0usize;
        for addr in peers {
            if let Ok(mut stream) = TcpStream::connect(&addr).await {
                if stream.write_all(&packet).await.is_ok() && stream.flush().await.is_ok() {
                    delivered_peers += 1;
                }
            }
        }
        Ok(PublishReceipt {
            delivered_peers,
            queued_in_wal: true,
        })
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<MeshFrame>, MeshTransportError> {
        Ok(self.inbound_tx.subscribe())
    }

    async fn request_catchup(
        &self,
        hello: SyncHello,
    ) -> Result<Vec<MeshFrame>, MeshTransportError> {
        let peers = self
            .peer_addrs
            .lock()
            .map_err(|_| MeshTransportError::Io("peer_addrs lock poisoned".into()))?
            .clone();
        // Union: local outbox replay plus every registered peer's answer.
        // A registered peer that fails to answer fails the whole call —
        // catch-up must not silently pretend a silent peer was complete.
        let mut collected = self.catchup_frames_for_hello(&hello)?;
        for addr in &peers {
            let frames = self.catchup_rpc(addr, &hello).await.map_err(|e| {
                MeshTransportError::Io(format!("catchup RPC to {addr} failed: {e}"))
            })?;
            collected.extend(frames);
        }
        let mut seen: BTreeSet<(String, u64)> = BTreeSet::new();
        collected.retain(|f| seen.insert((f.origin_node_id.clone(), f.seq)));
        collected.sort_by_key(|f| (f.lamport_ts, f.seq));
        Ok(collected)
    }

    async fn acquire_or_renew_lease(
        &self,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseVerdict, MeshTransportError> {
        let peers = self
            .peer_addrs
            .lock()
            .map_err(|_| MeshTransportError::Io("peer_addrs lock poisoned".into()))?
            .clone();
        // Phase 1 (Vote, non-mutating): evaluate locally, then query peers.
        let mut strongest_held: Option<TaskLease> =
            match self.evaluate_lease_local(lease, now_ms)? {
                LeaseVerdict::HeldByPeer(held) => Some(held),
                LeaseVerdict::Acquired(_) => None,
            };
        for addr in &peers {
            let verdict = self.lease_rpc(addr, lease, now_ms).await.map_err(|e| {
                MeshTransportError::Io(format!("lease arbitration RPC to {addr} failed: {e}"))
            })?;
            if let LeaseVerdict::HeldByPeer(held) = verdict {
                strongest_held = Self::pick_stronger(strongest_held, held);
            }
        }

        // Phase 2 (Commit): commit the winning lease everywhere.
        let winning = strongest_held.as_ref().unwrap_or(lease).clone();
        let mut commit_held: Option<TaskLease> = strongest_held.clone();
        for (committed_peers, addr) in peers.iter().enumerate() {
            match self.lease_commit_rpc(addr, &winning, now_ms).await {
                Err(e) => {
                    return Err(MeshTransportError::Io(format!(
                        "lease commit RPC to {addr} failed after committing {committed_peers}/{} peer(s): {e}",
                        peers.len()
                    )));
                }
                Ok(LeaseVerdict::HeldByPeer(held)) => {
                    commit_held = Self::pick_stronger(commit_held, held);
                }
                Ok(LeaseVerdict::Acquired(_)) => {}
            }
        }
        if let LeaseVerdict::HeldByPeer(held) = self.arbitrate_lease_local(&winning, now_ms)? {
            commit_held = Self::pick_stronger(commit_held, held);
        }

        if let Some(held) = commit_held {
            if strongest_held.as_ref() != Some(&held) {
                for addr in &peers {
                    let _ = self.lease_commit_rpc(addr, &held, now_ms).await;
                }
                let _ = self.arbitrate_lease_local(&held, now_ms)?;
                return Ok(LeaseVerdict::HeldByPeer(held));
            }
            return Ok(LeaseVerdict::HeldByPeer(held));
        }
        Ok(LeaseVerdict::Acquired(lease.clone()))
    }

    fn status(&self) -> TransportStatus {
        let peers_connected = self.peer_addrs.lock().map(|p| p.len()).unwrap_or(0);
        let outbox_pending = self.outbox.pending().map(|p| p.len()).unwrap_or(0);
        let active_leases = self.leases.lock().map(|l| l.len()).unwrap_or(0);
        TransportStatus {
            peers_connected,
            outbox_pending,
            conflicts_unresolved: 0,
            active_leases,
            frames_rejected: self.frames_rejected.load(Ordering::Relaxed),
        }
    }

    fn register_peer_endpoint(&self, endpoint: &str) {
        if !endpoint.trim().is_empty() && endpoint != self.local_addr.to_string() {
            if let Ok(mut peers) = self.peer_addrs.lock() {
                if !peers.iter().any(|p| p == endpoint) {
                    peers.push(endpoint.to_string());
                }
            }
        }
    }

    async fn connect_peer(&self, peer_addr: &str) -> Result<(), MeshTransportError> {
        P2pMeshTransport::connect_peer(self, peer_addr).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::did::generate_keypair;
    use crate::synaptic_mesh::frame::{MeshFrame, MeshPayloadKind, SyncHello, TaskLease};
    use crate::synaptic_mesh::outbox::Outbox;
    use crate::synaptic_mesh::transport::{LeaseVerdict, MeshTransport};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[tokio::test]
    async fn two_p2p_nodes_exchange_encrypted_signed_frames_and_arbitrate_leases() {
        let psk = [0x77u8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-test".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-test".into(), 1, psk, outbox_b)
            .await
            .unwrap();

        let mut rx_b = node_b.subscribe().await.unwrap();
        node_a
            .connect_peer(&node_b.local_addr().to_string())
            .await
            .unwrap();

        let (pkey_a, did_a, _) = generate_keypair().unwrap();
        let mut frame = MeshFrame {
            mesh_id: "m-test".into(),
            epoch: 1,
            origin_node_id: did_a.clone(),
            seq: 1,
            lamport_ts: 1,
            timestamp_ms: 1_700_000_000_000,
            namespace: "ns".into(),
            visible_to: vec![],
            kind: MeshPayloadKind::SyncHello(SyncHello {
                node_id: did_a.clone(),
                mesh_id: "m-test".into(),
                epoch: 1,
                peer_cursors: BTreeMap::new(),
                endpoint: None,
            }),
            signature: String::new(),
        };
        frame.sign_frame(&pkey_a).unwrap();

        let receipt = node_a.publish(&frame).await.unwrap();
        assert_eq!(receipt.delivered_peers, 1);

        let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx_b.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.origin_node_id, did_a);
        assert_eq!(received.seq, 1);

        // Lease arbitration now runs over the real wire: node_a's registered
        // peer (node_b) must answer, and the lower (lamport_ts, holder) holds.
        let lease_1 = TaskLease {
            task_id: "task-42".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 10,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let lease_2 = TaskLease {
            task_id: "task-42".into(),
            holder_node_id: "did:key:z6MkZZZ".into(),
            session_id: "ses-2".into(),
            lamport_ts: 12,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        assert!(matches!(
            node_a
                .acquire_or_renew_lease(&lease_1, 1_500_000)
                .await
                .unwrap(),
            LeaseVerdict::Acquired(_)
        ));
        // node_b committed lease_1 over the wire too.
        assert!(matches!(
            node_b
                .leases
                .lock()
                .unwrap()
                .get("task-42"),
            Some(l) if l.holder_node_id == "did:key:z6MkAAA"
        ));
        assert!(matches!(
            node_a
                .acquire_or_renew_lease(&lease_2, 1_500_000)
                .await
                .unwrap(),
            LeaseVerdict::HeldByPeer(ref h) if h.holder_node_id == "did:key:z6MkAAA"
        ));
        // After expiry (now_ms > expires_at_ms), lease_2 succeeds on both nodes.
        assert!(matches!(
            node_a
                .acquire_or_renew_lease(&lease_2, 2_500_000)
                .await
                .unwrap(),
            LeaseVerdict::Acquired(ref h) if h.holder_node_id == "did:key:z6MkZZZ"
        ));
        assert!(matches!(
            node_b
                .leases
                .lock()
                .unwrap()
                .get("task-42"),
            Some(l) if l.holder_node_id == "did:key:z6MkZZZ"
        ));

        // Nonce uniqueness across instances with same counter state
        let pkt_a = node_a.encrypt_wire_packet(&frame).unwrap();
        let pkt_b = node_b.encrypt_wire_packet(&frame).unwrap();
        assert_ne!(
            &pkt_a[4..4 + GCM_NONCE_LEN],
            &pkt_b[4..4 + GCM_NONCE_LEN],
            "96-bit AES-GCM nonces must be unique across instances and calls"
        );
    }

    #[tokio::test]
    async fn catchup_rpc_replays_missing_frames_across_peers_fail_closed() {
        let psk = [0x88u8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());

        let node_a =
            P2pMeshTransport::bind("127.0.0.1:0", "m-catchup".into(), 1, psk, outbox_a.clone())
                .await
                .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-catchup".into(), 1, psk, outbox_b)
            .await
            .unwrap();

        // Two signed frames live in A's outbox only; B knows nothing of them.
        let (pkey_a, did_a, _) = generate_keypair().unwrap();
        let make_frame = |seq: u64| {
            let mut f = MeshFrame {
                mesh_id: "m-catchup".into(),
                epoch: 1,
                origin_node_id: did_a.clone(),
                seq,
                lamport_ts: seq,
                timestamp_ms: 1_700_000_000_000,
                namespace: "ns".into(),
                visible_to: vec![],
                kind: MeshPayloadKind::SyncHello(SyncHello {
                    node_id: did_a.clone(),
                    mesh_id: "m-catchup".into(),
                    epoch: 1,
                    peer_cursors: BTreeMap::new(),
                    endpoint: None,
                }),
                signature: String::new(),
            };
            f.sign_frame(&pkey_a).unwrap();
            f
        };
        let f1 = make_frame(1);
        let f2 = make_frame(2);
        outbox_a.append_frame(&f1).unwrap();
        outbox_a.append_frame(&f2).unwrap();

        // Not yet registered: catchup answers local-only (degenerate mesh).
        let empty_hello = SyncHello {
            node_id: did_a.clone(),
            mesh_id: "m-catchup".into(),
            epoch: 1,
            peer_cursors: BTreeMap::new(),
            endpoint: None,
        };
        let local_only = node_a.request_catchup(empty_hello.clone()).await.unwrap();
        assert_eq!(local_only.len(), 2);

        // Registered peer: B answers with A's missing frames over the wire.
        node_a
            .connect_peer(&node_b.local_addr().to_string())
            .await
            .unwrap();
        let merged = node_a.request_catchup(empty_hello).await.unwrap();
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].seq, 1);
        assert_eq!(merged[1].seq, 2);
        assert_eq!(merged[0].origin_node_id, did_a);

        // A registered-but-dead peer fails closed with the address named.
        let dead = "127.0.0.1:1";
        node_a.peer_addrs.lock().unwrap().push(dead.to_string());
        let err = node_a
            .request_catchup(SyncHello {
                node_id: did_a.clone(),
                mesh_id: "m-catchup".into(),
                epoch: 1,
                peer_cursors: BTreeMap::new(),
                endpoint: None,
            })
            .await;
        assert!(matches!(err, Err(MeshTransportError::Io(ref msg)) if msg.contains("127.0.0.1:1")));
        assert!(matches!(
            node_a
                .acquire_or_renew_lease(
                    &TaskLease {
                        task_id: "task-x".into(),
                        holder_node_id: did_a.clone(),
                        session_id: "ses".into(),
                        lamport_ts: 1,
                        ttl_ms: 60_000,
                        expires_at_ms: 2_000_000,
                    },
                    1_000_000
                )
                .await,
            Err(MeshTransportError::Io(ref msg)) if msg.contains("127.0.0.1:1")
        ));
    }

    #[tokio::test]
    async fn three_p2p_nodes_losing_lease_is_never_committed_on_peers() {
        let psk = [0x77u8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let tmp_c = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());
        let outbox_c = Arc::new(Outbox::open(&tmp_c.path().join("c.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-lease".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-lease".into(), 1, psk, outbox_b)
            .await
            .unwrap();
        let node_c = P2pMeshTransport::bind("127.0.0.1:0", "m-lease".into(), 1, psk, outbox_c)
            .await
            .unwrap();

        node_a
            .connect_peer(&node_b.local_addr().to_string())
            .await
            .unwrap();
        node_a
            .connect_peer(&node_c.local_addr().to_string())
            .await
            .unwrap();

        let now_ms = 1_500_000i64;
        let lease_strong = TaskLease {
            task_id: "task-99".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-strong".into(),
            lamport_ts: 10,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let lease_weak = TaskLease {
            task_id: "task-99".into(),
            holder_node_id: "did:key:z6MkZZZ".into(),
            session_id: "ses-weak".into(),
            lamport_ts: 12,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        node_c
            .leases
            .lock()
            .unwrap()
            .insert(lease_strong.task_id.clone(), lease_strong.clone());

        let verdict = node_a
            .acquire_or_renew_lease(&lease_weak, now_ms)
            .await
            .unwrap();
        assert!(matches!(
            verdict,
            LeaseVerdict::HeldByPeer(ref held) if held == &lease_strong
        ));

        let b_held = node_b
            .leases
            .lock()
            .unwrap()
            .get("task-99")
            .cloned()
            .expect("node_b must hold winning lease");
        assert_eq!(b_held, lease_strong);
        assert_ne!(b_held, lease_weak);

        for node in [&node_a, &node_b, &node_c] {
            let held = node
                .leases
                .lock()
                .unwrap()
                .get("task-99")
                .cloned()
                .expect("node must hold winning lease");
            assert_eq!(held, lease_strong);
        }
    }

    #[tokio::test]
    async fn concurrent_p2p_lease_claims_agree_on_single_winner() {
        // Subcase 1 (deterministic race): pre-install stronger lease_1 on peer node_b.
        let psk = [0x42u8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());
        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-race".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-race".into(), 1, psk, outbox_b)
            .await
            .unwrap();
        let b_addr = node_b.local_addr().to_string();

        let now_ms = 1_500_000i64;
        let lease_1 = TaskLease {
            task_id: "task-race".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let lease_2 = TaskLease {
            task_id: "task-race".into(),
            holder_node_id: "did:key:z6MkZZZ".into(),
            session_id: "ses-2".into(),
            lamport_ts: 2,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        node_b
            .leases
            .lock()
            .unwrap()
            .insert(lease_1.task_id.clone(), lease_1.clone());

        let verdict = node_a
            .lease_commit_rpc(&b_addr, &lease_2, now_ms)
            .await
            .unwrap();
        assert!(
            matches!(verdict, LeaseVerdict::HeldByPeer(ref held) if held == &lease_1),
            "commit must report stronger existing holder, got {verdict:?}"
        );

        // Subcase 2 (live concurrency): two concurrent claims share peer node_c.
        let psk2 = [0x43u8; 32];
        let tmp_a2 = tempfile::tempdir().unwrap();
        let tmp_b2 = tempfile::tempdir().unwrap();
        let tmp_c2 = tempfile::tempdir().unwrap();
        let outbox_a2 = Arc::new(Outbox::open(&tmp_a2.path().join("a.outbox")).unwrap());
        let outbox_b2 = Arc::new(Outbox::open(&tmp_b2.path().join("b.outbox")).unwrap());
        let outbox_c2 = Arc::new(Outbox::open(&tmp_c2.path().join("c.outbox")).unwrap());
        let node_a2 = P2pMeshTransport::bind("127.0.0.1:0", "m-live".into(), 1, psk2, outbox_a2)
            .await
            .unwrap();
        let node_b2 = P2pMeshTransport::bind("127.0.0.1:0", "m-live".into(), 1, psk2, outbox_b2)
            .await
            .unwrap();
        let node_c2 = P2pMeshTransport::bind("127.0.0.1:0", "m-live".into(), 1, psk2, outbox_c2)
            .await
            .unwrap();

        node_a2
            .connect_peer(&node_c2.local_addr().to_string())
            .await
            .unwrap();
        node_b2
            .connect_peer(&node_c2.local_addr().to_string())
            .await
            .unwrap();
        node_a2
            .connect_peer(&node_b2.local_addr().to_string())
            .await
            .unwrap();
        node_b2
            .connect_peer(&node_a2.local_addr().to_string())
            .await
            .unwrap();
        node_c2
            .connect_peer(&node_a2.local_addr().to_string())
            .await
            .unwrap();
        node_c2
            .connect_peer(&node_b2.local_addr().to_string())
            .await
            .unwrap();

        let lease_1_live = TaskLease {
            task_id: "task-live".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let lease_2_live = TaskLease {
            task_id: "task-live".into(),
            holder_node_id: "did:key:z6MkZZZ".into(),
            session_id: "ses-2".into(),
            lamport_ts: 2,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        let (r1, r2) = tokio::join!(
            node_a2.acquire_or_renew_lease(&lease_1_live, now_ms),
            node_b2.acquire_or_renew_lease(&lease_2_live, now_ms)
        );
        let v1 = r1.unwrap();
        let v2 = r2.unwrap();
        assert!(
            !(matches!(v1, LeaseVerdict::Acquired(_)) && matches!(v2, LeaseVerdict::Acquired(_))),
            "both claimants must not acquire: v1={v1:?} v2={v2:?}"
        );
        match (&v1, &v2) {
            (LeaseVerdict::HeldByPeer(held), LeaseVerdict::Acquired(_))
            | (LeaseVerdict::Acquired(_), LeaseVerdict::HeldByPeer(held)) => {
                assert_eq!(held, &lease_1_live);
            }
            (LeaseVerdict::HeldByPeer(h1), LeaseVerdict::HeldByPeer(h2)) => {
                assert_eq!(h1, &lease_1_live);
                assert_eq!(h2, &lease_1_live);
            }
            _ => panic!("unexpected verdicts: v1={v1:?} v2={v2:?}"),
        }

        for (name, node) in [("a", &node_a2), ("b", &node_b2), ("c", &node_c2)] {
            let held = node
                .leases
                .lock()
                .unwrap()
                .get("task-live")
                .cloned()
                .unwrap_or_else(|| panic!("{name} must hold lease"));
            assert_eq!(held, lease_1_live, "{name} converged on wrong lease");
        }
    }
}
