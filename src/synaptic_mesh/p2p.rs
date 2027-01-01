//! Default zero-config pure-Rust P2P transport for NeuroMesh.
//!
//! Uses `tokio::net::{TcpListener, TcpStream}` with AES-256-GCM authenticated
//! framing (`openssl::symm`) keyed by the 32-byte `mesh_psk` from `nsmesh1...`
//! invite tokens, plus non-displacing Two-Phase Commit (2PC) task lease
//! arbitration with TTL expiry and rollback.
//!
//! Lease protocol (Prepare / Commit / Abort-with-Rollback):
//! - Phase 1 (Prepare) evaluates a proposal on every participant in a single
//!   total order without committing: a different unexpired committed holder
//!   answers `HeldByPeer` and is NEVER displaced, regardless of
//!   `(lamport_ts, holder_node_id)`.
//! - Phase 2 (Commit) requires a matching active prepare on every
//!   participant. The first `HeldByPeer` / `Contended` / `NotPrepared` / RPC
//!   failure aborts every already-committed participant (popping only the
//!   failing proposal's own stack entries), every not-yet-contacted
//!   participant's prepare, and best-effort aborts the failing participant
//!   itself, and fails closed (a still-unreachable failing peer falls back to
//!   TTL expiry and later reconcile).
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

/// How long a prepare reservation survives without its commit (rollback by
/// expiry; the committer's abort path is the primary cleanup).
const LEASE_PREPARE_TTL_MS: i64 = 2_000;
/// How many times a `Contended` 2PC attempt retries before failing closed.
const MAX_LEASE_CONTENTION_RETRIES: usize = 24;
/// Hard safety cap on simultaneous unexpired commit owners per task; expired
/// entries are pruned on prepare/commit and unexpired owners are never
/// silently evicted — hitting the cap fails closed.
const MAX_ACTIVE_COMMIT_OWNERS_PER_TASK: usize = 1024;
/// Linear backoff base between contention retries (`BASE * (attempt + 1)`).
const LEASE_CONTENTION_RETRY_BASE_MS: u64 = 10;

/// Tagged request/response envelope multiplexed onto the encrypted P2P wire.
/// Plain frames stay raw `MeshFrame` JSON; only RPCs carry the `wire` tag.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "wire", rename_all = "snake_case")]
enum WireMessage {
    LeasePrepare {
        request_id: u64,
        proposal_id: String,
        lease: TaskLease,
        now_ms: i64,
    },
    LeasePrepareAck {
        request_id: u64,
        verdict: LeasePrepareVerdict,
    },
    LeaseCommit {
        request_id: u64,
        proposal_id: String,
        lease: TaskLease,
        now_ms: i64,
    },
    LeaseCommitAck {
        request_id: u64,
        verdict: LeaseCommitVerdict,
    },
    LeaseAbort {
        request_id: u64,
        task_id: String,
        proposal_id: String,
    },
    LeaseAbortAck {
        request_id: u64,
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

/// Phase-1 verdict: reservation recorded, a foreign lease blocks, or a rival
/// proposal for the same task blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum LeasePrepareVerdict {
    Prepared,
    HeldByPeer(TaskLease),
    Contended(TaskLease),
}

/// Phase-2 verdict: committed, blocked by a foreign lease, blocked by a
/// rival prepare, or no matching prepare exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum LeaseCommitVerdict {
    Committed(TaskLease),
    HeldByPeer(TaskLease),
    Contended(TaskLease),
    NotPrepared,
}

/// One committed-lease stack entry: the effective frontier lease owned by this
/// proposal plus the original requested lease for exact duplicate-delivery
/// idempotency. Every same-holder commit (equal, older, or stronger) records
/// its own per-proposal entry so aborts pop only the aborting proposal's
/// entries and never steal another proposal's rollback ownership. The stack
/// stays sorted by `(expires_at_ms, lamport_ts, proposal_id.is_none())` so
/// `stack.last()` is always the maximum unexpired frontier (equal/older
/// commits never regress it) and ownerless `None` entries sort right of equal
/// owner entries (never evicted first). Expired entries are pruned on
/// prepare/commit; unexpired owners are never silently evicted — hitting
/// `MAX_ACTIVE_COMMIT_OWNERS_PER_TASK` fails closed.
#[derive(Debug, Clone)]
struct CommittedEntry {
    /// Effective frontier lease returned to and owned by this proposal.
    lease: TaskLease,
    /// Original requested lease for exact duplicate-delivery idempotency.
    requested_lease: TaskLease,
    proposal_id: Option<String>,
}

/// Phase-1 reservation: only the named proposal may commit it, and only
/// before `expires_at_ms`.
#[derive(Debug, Clone)]
struct PreparedLease {
    proposal_id: String,
    lease: TaskLease,
    expires_at_ms: i64,
}

/// Lease state: committed rollback stacks plus outstanding prepare reservations.
#[derive(Debug, Default)]
struct LeaseTable {
    committed: BTreeMap<String, Vec<CommittedEntry>>,
    prepared: BTreeMap<String, PreparedLease>,
}

/// Active (top-of-stack) committed entry for a task, if the stack is non-empty.
fn active_committed<'a>(table: &'a LeaseTable, task_id: &str) -> Option<&'a CommittedEntry> {
    table.committed.get(task_id).and_then(|stack| stack.last())
}

/// One 2PC participant: this node or a registered peer endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Participant {
    Local(String),
    Peer(String),
}

impl Participant {
    fn addr(&self) -> &str {
        match self {
            Self::Local(addr) | Self::Peer(addr) => addr,
        }
    }
}

/// Outcome of one full Prepare + Commit round.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TwoPhaseAttempt {
    Committed(TaskLease),
    HeldByPeer(TaskLease),
    Contended(TaskLease),
}

/// Pure-Rust P2P mesh transport with AES-256-GCM wire encryption and a 2PC
/// lease table.
pub struct P2pMeshTransport {
    local_addr: SocketAddr,
    mesh_id: String,
    epoch: u64,
    mesh_psk: [u8; 32],
    outbox: Arc<Outbox>,
    peer_addrs: Mutex<Vec<String>>,
    inbound_tx: broadcast::Sender<MeshFrame>,
    lease_table: Mutex<LeaseTable>,
    frames_rejected: AtomicUsize,
    nonce_counter: AtomicU64,
    request_id_counter: AtomicU64,
}

impl P2pMeshTransport {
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
            lease_table: Mutex::new(LeaseTable::default()),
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
        let trimmed = peer_addr.trim();
        if trimmed.is_empty() {
            return Err(MeshTransportError::Io("empty peer endpoint".into()));
        }
        if self.is_local_endpoint_alias(trimmed) {
            return Ok(());
        }
        let _probe = connect_rpc_stream(trimmed).await?;
        let mut peers = self
            .peer_addrs
            .lock()
            .map_err(|_| MeshTransportError::Io("peer_addrs lock poisoned".into()))?;
        if !peers.iter().any(|p| p == trimmed) {
            peers.push(trimmed.to_string());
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
        tokio::time::timeout(RPC_RESPONSE_TIMEOUT, stream.read_exact(&mut body))
            .await
            .map_err(|_| MeshTransportError::Io("mesh RPC response body timeout".into()))?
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
        tokio::time::timeout(RPC_RESPONSE_TIMEOUT, async {
            stream.write_all(&packet).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| MeshTransportError::Io("mesh RPC write timeout".into()))?
        .map_err(|e| MeshTransportError::Io(e.to_string()))?;
        Ok(())
    }

    async fn handle_inbound_stream(
        &self,
        stream: &mut TcpStream,
    ) -> Result<(), MeshTransportError> {
        loop {
            let mut len_buf = [0u8; 4];
            match tokio::time::timeout(RPC_RESPONSE_TIMEOUT, stream.read_exact(&mut len_buf)).await
            {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => return Err(MeshTransportError::Closed),
                Err(_) => {
                    return Err(MeshTransportError::Io(
                        "mesh inbound frame header timeout".into(),
                    ));
                }
            }
            let payload_len = u32::from_be_bytes(len_buf) as usize;
            if !(GCM_NONCE_LEN + GCM_TAG_LEN..=MAX_MESH_FRAME_BYTES + GCM_NONCE_LEN + GCM_TAG_LEN)
                .contains(&payload_len)
            {
                self.record_rejected_frame();
                return Err(MeshTransportError::FrameTooLarge(payload_len));
            }
            let mut body = vec![0u8; payload_len];
            tokio::time::timeout(RPC_RESPONSE_TIMEOUT, stream.read_exact(&mut body))
                .await
                .map_err(|_| MeshTransportError::Io("mesh inbound frame body timeout".into()))?
                .map_err(|e| MeshTransportError::Io(e.to_string()))?;

            match self.decrypt_wire_body(&body)? {
                WireInbound::Rpc(rpc) => match rpc {
                    WireMessage::LeasePrepare {
                        request_id,
                        proposal_id,
                        lease,
                        now_ms,
                    } => {
                        let verdict = self.prepare_lease_local(&proposal_id, &lease, now_ms)?;
                        let reply = WireMessage::LeasePrepareAck {
                            request_id,
                            verdict,
                        };
                        self.write_rpc_packet(stream, &reply).await?;
                    }
                    WireMessage::LeaseCommit {
                        request_id,
                        proposal_id,
                        lease,
                        now_ms,
                    } => {
                        let verdict = self.commit_lease_local(&proposal_id, &lease, now_ms)?;
                        let reply = WireMessage::LeaseCommitAck {
                            request_id,
                            verdict,
                        };
                        self.write_rpc_packet(stream, &reply).await?;
                    }
                    WireMessage::LeaseAbort {
                        request_id,
                        task_id,
                        proposal_id,
                    } => {
                        self.abort_lease_local(&task_id, &proposal_id)?;
                        let reply = WireMessage::LeaseAbortAck { request_id };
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
                    WireMessage::LeasePrepareAck { .. }
                    | WireMessage::LeaseCommitAck { .. }
                    | WireMessage::LeaseAbortAck { .. }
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

    /// Drop prepare reservations that have outlived their TTL, and prune
    /// expired committed entries (plus empty stacks) so the frontier stays
    /// unexpired.
    fn evict_expired_entries(table: &mut LeaseTable, now_ms: i64) {
        let expired: Vec<String> = table
            .prepared
            .iter()
            .filter(|(_, p)| p.expires_at_ms <= now_ms)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            table.prepared.remove(&key);
        }
        table.committed.retain(|_, stack| {
            stack.retain(|e| e.lease.expires_at_ms > now_ms);
            !stack.is_empty()
        });
    }

    /// Phase-1 local decision. Records a prepare reservation unless a
    /// different holder's unexpired committed lease blocks (never displaced)
    /// or a rival proposal for the same task is already prepared.
    fn prepare_lease_local(
        &self,
        proposal_id: &str,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeasePrepareVerdict, MeshTransportError> {
        let mut table = self
            .lease_table
            .lock()
            .map_err(|_| MeshTransportError::Io("lease_table lock poisoned".into()))?;
        Self::evict_expired_entries(&mut table, now_ms);
        if let Some(existing) = active_committed(&table, &lease.task_id) {
            if existing.lease.expires_at_ms > now_ms
                && existing.lease.holder_node_id != lease.holder_node_id
            {
                return Ok(LeasePrepareVerdict::HeldByPeer(existing.lease.clone()));
            }
        }
        if let Some(prepared) = table.prepared.get(&lease.task_id) {
            if prepared.proposal_id != proposal_id || prepared.lease != *lease {
                return Ok(LeasePrepareVerdict::Contended(prepared.lease.clone()));
            }
            return Ok(LeasePrepareVerdict::Prepared);
        }
        if table.committed.get(&lease.task_id).is_some_and(|s| {
            s.len() >= MAX_ACTIVE_COMMIT_OWNERS_PER_TASK
                && !s.iter().any(|e| {
                    e.proposal_id.as_deref() == Some(proposal_id) && e.requested_lease == *lease
                })
        }) {
            return Err(MeshTransportError::Io(format!(
                "lease commit owner table for task {} reached cap of {} unexpired proposals; failing closed",
                lease.task_id, MAX_ACTIVE_COMMIT_OWNERS_PER_TASK
            )));
        }
        table.prepared.insert(
            lease.task_id.clone(),
            PreparedLease {
                proposal_id: proposal_id.to_string(),
                lease: lease.clone(),
                expires_at_ms: now_ms.saturating_add(LEASE_PREPARE_TTL_MS),
            },
        );
        Ok(LeasePrepareVerdict::Prepared)
    }

    /// Phase-2 local decision. Per-proposal idempotent retries (matching
    /// `requested_lease`) return the owning proposal's effective frontier lease
    /// before any prepare check, so a rival's prepare is never dropped or
    /// reported as `Contended` on a duplicate delivery; otherwise commits only
    /// under a matching active prepare. A different holder's unexpired
    /// committed lease is never displaced, and every same-holder commit —
    /// equal, older, or stronger — records its own per-proposal stack entry
    /// holding the effective frontier lease (`max(existing, requested)` by
    /// `(expires_at_ms, lamport_ts)`). The stack stays sorted by
    /// `(expires_at_ms, lamport_ts, proposal_id.is_none())` so
    /// `stack.last()` is always the maximum unexpired frontier and
    /// equal/older commits never regress it. Expired entries are pruned on
    /// entry; unexpired owners are never silently evicted — hitting
    /// `MAX_ACTIVE_COMMIT_OWNERS_PER_TASK` fails closed.
    fn commit_lease_local(
        &self,
        proposal_id: &str,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseCommitVerdict, MeshTransportError> {
        let mut table = self
            .lease_table
            .lock()
            .map_err(|_| MeshTransportError::Io("lease_table lock poisoned".into()))?;
        Self::evict_expired_entries(&mut table, now_ms);
        if let Some(existing) = active_committed(&table, &lease.task_id) {
            if existing.lease.expires_at_ms > now_ms
                && existing.lease.holder_node_id != lease.holder_node_id
            {
                let held = existing.lease.clone();
                let drop_prepare = table
                    .prepared
                    .get(&lease.task_id)
                    .is_some_and(|p| p.proposal_id == proposal_id);
                if drop_prepare {
                    table.prepared.remove(&lease.task_id);
                }
                return Ok(LeaseCommitVerdict::HeldByPeer(held));
            }
        }
        if let Some(entry) = table.committed.get(&lease.task_id).and_then(|stack| {
            stack.iter().find(|e| {
                e.proposal_id.as_deref() == Some(proposal_id) && e.requested_lease == *lease
            })
        }) {
            let owned = entry.lease.clone();
            let drop_own_prepare = table
                .prepared
                .get(&lease.task_id)
                .is_some_and(|p| p.proposal_id == proposal_id && p.lease == *lease);
            if drop_own_prepare {
                table.prepared.remove(&lease.task_id);
            }
            return Ok(LeaseCommitVerdict::Committed(owned));
        }
        match table.prepared.get(&lease.task_id) {
            Some(prepared) if prepared.proposal_id == proposal_id && prepared.lease == *lease => {
                table.prepared.remove(&lease.task_id);
            }
            Some(prepared) => {
                return Ok(LeaseCommitVerdict::Contended(prepared.lease.clone()));
            }
            None => return Ok(LeaseCommitVerdict::NotPrepared),
        }
        if let Some(existing) = active_committed(&table, &lease.task_id).cloned() {
            if existing.lease.expires_at_ms > now_ms
                && existing.lease.holder_node_id == lease.holder_node_id
            {
                let effective_lease = if (existing.lease.expires_at_ms, existing.lease.lamport_ts)
                    >= (lease.expires_at_ms, lease.lamport_ts)
                {
                    existing.lease.clone()
                } else {
                    lease.clone()
                };
                let stack = table
                    .committed
                    .get_mut(&lease.task_id)
                    .expect("active committed implies stack exists");
                if stack.len() >= MAX_ACTIVE_COMMIT_OWNERS_PER_TASK {
                    return Err(MeshTransportError::Io(format!(
                        "lease commit owner table for task {} reached cap of {} unexpired proposals; failing closed",
                        lease.task_id, MAX_ACTIVE_COMMIT_OWNERS_PER_TASK
                    )));
                }
                stack.push(CommittedEntry {
                    lease: effective_lease.clone(),
                    requested_lease: lease.clone(),
                    proposal_id: Some(proposal_id.to_string()),
                });
                stack.sort_by_key(|e| {
                    (
                        e.lease.expires_at_ms,
                        e.lease.lamport_ts,
                        e.proposal_id.is_none(),
                    )
                });
                return Ok(LeaseCommitVerdict::Committed(effective_lease));
            }
        }
        table.committed.insert(
            lease.task_id.clone(),
            vec![CommittedEntry {
                lease: lease.clone(),
                requested_lease: lease.clone(),
                proposal_id: Some(proposal_id.to_string()),
            }],
        );
        Ok(LeaseCommitVerdict::Committed(lease.clone()))
    }

    /// Abort path: drop this proposal's prepare reservation, and pop only
    /// this proposal's entries from the committed rollback stack (nested
    /// proposals keep their own ownership).
    fn abort_lease_local(
        &self,
        task_id: &str,
        proposal_id: &str,
    ) -> Result<(), MeshTransportError> {
        let mut table = self
            .lease_table
            .lock()
            .map_err(|_| MeshTransportError::Io("lease_table lock poisoned".into()))?;
        if let Some(prepared) = table.prepared.get(task_id) {
            if prepared.proposal_id == proposal_id {
                table.prepared.remove(task_id);
            }
        }
        if let Some(stack) = table.committed.get_mut(task_id) {
            stack.retain(|e| e.proposal_id.as_deref() != Some(proposal_id));
            if stack.is_empty() {
                table.committed.remove(task_id);
            }
        }
        Ok(())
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

    /// One prepare round-trip to a registered peer. Fails closed with the
    /// peer address in the error on connect, timeout, or an unexpected reply.
    /// A connect failure means the peer never saw the prepare; any failure
    /// after the socket connects may have reached the peer, so the caller
    /// best-effort aborts the unacknowledged peer to bound the TTL window.
    async fn lease_prepare_rpc(
        &self,
        peer_addr: &str,
        proposal_id: &str,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeasePrepareVerdict, RpcCallError> {
        let request_id = self.request_id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let request = WireMessage::LeasePrepare {
            request_id,
            proposal_id: proposal_id.to_string(),
            lease: lease.clone(),
            now_ms,
        };
        let mut stream = connect_rpc_stream(peer_addr)
            .await
            .map_err(RpcCallError::ConnectFailed)?;
        self.write_rpc_packet(&mut stream, &request)
            .await
            .map_err(RpcCallError::PostSendFailed)?;
        match self.read_rpc_packet(&mut stream).await {
            Ok(WireMessage::LeasePrepareAck {
                request_id: rid,
                verdict,
            }) if rid == request_id => Ok(verdict),
            Ok(_) => Err(RpcCallError::PostSendFailed(MeshTransportError::Io(
                format!(
                    "unexpected mesh wire reply to lease prepare {request_id} from {peer_addr}"
                ),
            ))),
            Err(e) => Err(RpcCallError::PostSendFailed(e)),
        }
    }

    /// One commit round-trip to a registered peer. Fails closed with the peer
    /// address in the error on connect, timeout, or an unexpected reply.
    /// A connect failure means the peer never saw the commit; any failure
    /// after the socket connects may have reached the peer, so the caller
    /// best-effort aborts the unacknowledged peer to bound the TTL window.
    async fn lease_commit_rpc(
        &self,
        peer_addr: &str,
        proposal_id: &str,
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseCommitVerdict, RpcCallError> {
        let request_id = self.request_id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let request = WireMessage::LeaseCommit {
            request_id,
            proposal_id: proposal_id.to_string(),
            lease: lease.clone(),
            now_ms,
        };
        let mut stream = connect_rpc_stream(peer_addr)
            .await
            .map_err(RpcCallError::ConnectFailed)?;
        self.write_rpc_packet(&mut stream, &request)
            .await
            .map_err(RpcCallError::PostSendFailed)?;
        match self.read_rpc_packet(&mut stream).await {
            Ok(WireMessage::LeaseCommitAck {
                request_id: rid,
                verdict,
            }) if rid == request_id => Ok(verdict),
            Ok(_) => Err(RpcCallError::PostSendFailed(MeshTransportError::Io(
                format!("unexpected mesh wire reply to lease commit {request_id} from {peer_addr}"),
            ))),
            Err(e) => Err(RpcCallError::PostSendFailed(e)),
        }
    }

    /// One abort round-trip to a registered peer. The peer drops this
    /// proposal's prepare and rolls back its commit, then acknowledges.
    async fn lease_abort_rpc(
        &self,
        peer_addr: &str,
        task_id: &str,
        proposal_id: &str,
    ) -> Result<(), MeshTransportError> {
        let request_id = self.request_id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let request = WireMessage::LeaseAbort {
            request_id,
            task_id: task_id.to_string(),
            proposal_id: proposal_id.to_string(),
        };
        let mut stream = connect_rpc_stream(peer_addr).await?;
        self.write_rpc_packet(&mut stream, &request).await?;
        match self.read_rpc_packet(&mut stream).await? {
            WireMessage::LeaseAbortAck { request_id: rid } if rid == request_id => Ok(()),
            _ => Err(MeshTransportError::Io(format!(
                "unexpected mesh wire reply to lease abort {request_id} from {peer_addr}"
            ))),
        }
    }

    /// True when `peer_addr` names this node's own listener through a
    /// different spelling (literal self address, the same socket address, or
    /// a `localhost:<port>` alias for a loopback/unspecified listener).
    fn is_local_endpoint_alias(&self, peer_addr: &str) -> bool {
        let trimmed = peer_addr.trim();
        if trimmed == self.local_addr.to_string() {
            return true;
        }
        if let Ok(sa) = trimmed.parse::<SocketAddr>() {
            return sa == self.local_addr
                || (sa.is_ipv4() == self.local_addr.is_ipv4()
                    && sa.port() == self.local_addr.port()
                    && ((self.local_addr.ip().is_unspecified() && sa.ip().is_loopback())
                        || (sa.ip().is_unspecified() && self.local_addr.ip().is_loopback())));
        }
        if let Some((host, port_str)) = trimmed.rsplit_once(':') {
            if host.eq_ignore_ascii_case("localhost")
                && port_str.parse::<u16>().ok() == Some(self.local_addr.port())
                && (self.local_addr.ip().is_loopback() || self.local_addr.ip().is_unspecified())
            {
                return true;
            }
        }
        false
    }

    /// Every node acquires Phase-1 prepare locks in this identical total
    /// order (deadlock-free): self plus deduplicated peers, sorted by address.
    fn sorted_lease_participants(&self) -> Result<Vec<Participant>, MeshTransportError> {
        let peers = self
            .peer_addrs
            .lock()
            .map_err(|_| MeshTransportError::Io("peer_addrs lock poisoned".into()))?
            .clone();
        let self_addr = self.local_addr.to_string();
        let mut ordered = BTreeSet::new();
        ordered.insert(self_addr.clone());
        for peer in peers {
            if peer != self_addr && !self.is_local_endpoint_alias(&peer) {
                ordered.insert(peer);
            }
        }
        Ok(ordered
            .into_iter()
            .map(|addr| {
                if addr == self_addr {
                    Participant::Local(addr)
                } else {
                    Participant::Peer(addr)
                }
            })
            .collect())
    }

    /// Abort this proposal on EVERY participant in the slice, never
    /// short-circuiting; every failure is collected for the fail-closed error.
    async fn abort_participants(
        &self,
        participants: &[Participant],
        task_id: &str,
        proposal_id: &str,
    ) -> Vec<String> {
        let mut errors = Vec::new();
        for participant in participants {
            let outcome: Result<(), MeshTransportError> = match participant {
                Participant::Local(_) => self.abort_lease_local(task_id, proposal_id),
                Participant::Peer(addr) => self.lease_abort_rpc(addr, task_id, proposal_id).await,
            };
            if let Err(e) = outcome {
                errors.push(format!("abort {} failed: {e}", participant.addr()));
            }
        }
        errors
    }

    /// One full Prepare + Commit round for `lease` across `participants`.
    /// Never displaces a different unexpired committed holder; any mid-round
    /// refusal or RPC failure rolls back and fails closed.
    async fn run_lease_two_phase(
        &self,
        participants: &[Participant],
        lease: &TaskLease,
        now_ms: i64,
    ) -> Result<TwoPhaseAttempt, MeshTransportError> {
        let proposal_id = format!(
            "{}:{}",
            self.local_addr,
            self.request_id_counter.fetch_add(1, Ordering::Relaxed) + 1
        );

        // Phase 1 (Prepare): reserve on every participant in total order.
        let mut prepared_so_far: Vec<Participant> = Vec::new();
        for participant in participants {
            let verdict: Result<LeasePrepareVerdict, RpcCallError> = match participant {
                Participant::Local(_) => self
                    .prepare_lease_local(&proposal_id, lease, now_ms)
                    .map_err(RpcCallError::ConnectFailed),
                Participant::Peer(addr) => {
                    self.lease_prepare_rpc(addr, &proposal_id, lease, now_ms)
                        .await
                }
            };
            match verdict {
                Ok(LeasePrepareVerdict::Prepared) => prepared_so_far.push(participant.clone()),
                Ok(LeasePrepareVerdict::HeldByPeer(held)) => {
                    let abort_errors = self
                        .abort_participants(&prepared_so_far, &lease.task_id, &proposal_id)
                        .await;
                    if !abort_errors.is_empty() {
                        return Err(MeshTransportError::Io(format!(
                            "lease prepare for task {} held by peer; rollback of {} prepared participant(s) failed: {}",
                            lease.task_id,
                            prepared_so_far.len(),
                            abort_errors.join("; ")
                        )));
                    }
                    return Ok(TwoPhaseAttempt::HeldByPeer(held));
                }
                Ok(LeasePrepareVerdict::Contended(other)) => {
                    let abort_errors = self
                        .abort_participants(&prepared_so_far, &lease.task_id, &proposal_id)
                        .await;
                    if !abort_errors.is_empty() {
                        return Err(MeshTransportError::Io(format!(
                            "lease prepare for task {} contended; rollback of {} prepared participant(s) failed: {}",
                            lease.task_id,
                            prepared_so_far.len(),
                            abort_errors.join("; ")
                        )));
                    }
                    return Ok(TwoPhaseAttempt::Contended(other));
                }
                Err(err) => {
                    let confirmed_abort_errors = self
                        .abort_participants(&prepared_so_far, &lease.task_id, &proposal_id)
                        .await;
                    let unacked_abort_errors = if matches!(&err, RpcCallError::PostSendFailed(_)) {
                        self.abort_participants(
                            std::slice::from_ref(participant),
                            &lease.task_id,
                            &proposal_id,
                        )
                        .await
                    } else {
                        Vec::new()
                    };
                    let e = err.into_inner();
                    if !confirmed_abort_errors.is_empty() {
                        let mut msg = format!(
                            "lease prepare RPC to {} failed for task {}: {e}; rollback of {} confirmed prepared participant(s) failed: {}",
                            participant.addr(),
                            lease.task_id,
                            prepared_so_far.len(),
                            confirmed_abort_errors.join("; ")
                        );
                        if !unacked_abort_errors.is_empty() {
                            msg.push_str(&format!(
                                "; unacknowledged peer abort also failed: {}",
                                unacked_abort_errors.join("; ")
                            ));
                        }
                        return Err(MeshTransportError::Io(msg));
                    }
                    if !unacked_abort_errors.is_empty() {
                        return Err(MeshTransportError::Io(format!(
                            "lease prepare RPC to {} failed for task {}: {e}; rolled back {} confirmed prepared participant(s); best-effort abort of unacknowledged peer failed (falls back to TTL): {}",
                            participant.addr(),
                            lease.task_id,
                            prepared_so_far.len(),
                            unacked_abort_errors.join("; ")
                        )));
                    }
                    return Err(MeshTransportError::Io(format!(
                        "lease prepare RPC to {} failed for task {}: {e}; rolled back {} confirmed prepared participant(s)",
                        participant.addr(),
                        lease.task_id,
                        prepared_so_far.len()
                    )));
                }
            }
        }

        // Phase 2 (Commit): every participant prepared, so commit in order.
        let mut committed_so_far: Vec<Participant> = Vec::new();
        let mut final_committed: Option<TaskLease> = None;
        for (idx, participant) in participants.iter().enumerate() {
            let verdict: Result<LeaseCommitVerdict, RpcCallError> = match participant {
                Participant::Local(_) => self
                    .commit_lease_local(&proposal_id, lease, now_ms)
                    .map_err(RpcCallError::ConnectFailed),
                Participant::Peer(addr) => {
                    self.lease_commit_rpc(addr, &proposal_id, lease, now_ms)
                        .await
                }
            };
            match verdict {
                Ok(LeaseCommitVerdict::Committed(committed)) => {
                    committed_so_far.push(participant.clone());
                    final_committed = match final_committed {
                        None => Some(committed),
                        Some(prev)
                            if (committed.expires_at_ms, committed.lamport_ts)
                                > (prev.expires_at_ms, prev.lamport_ts) =>
                        {
                            Some(committed)
                        }
                        Some(prev) => Some(prev),
                    };
                }
                Ok(LeaseCommitVerdict::HeldByPeer(held)) => {
                    let mut rollback = committed_so_far.clone();
                    rollback.extend(participants[idx + 1..].iter().cloned());
                    let abort_errors = self
                        .abort_participants(&rollback, &lease.task_id, &proposal_id)
                        .await;
                    if !abort_errors.is_empty() {
                        return Err(MeshTransportError::Io(format!(
                            "lease commit for task {} held by peer; rollback of {} participant(s) failed: {}",
                            lease.task_id,
                            rollback.len(),
                            abort_errors.join("; ")
                        )));
                    }
                    return Ok(TwoPhaseAttempt::HeldByPeer(held));
                }
                Ok(LeaseCommitVerdict::Contended(other)) => {
                    let mut rollback = committed_so_far.clone();
                    rollback.extend(participants[idx + 1..].iter().cloned());
                    let abort_errors = self
                        .abort_participants(&rollback, &lease.task_id, &proposal_id)
                        .await;
                    if !abort_errors.is_empty() {
                        return Err(MeshTransportError::Io(format!(
                            "lease commit for task {} contended; rollback of {} participant(s) failed: {}",
                            lease.task_id,
                            rollback.len(),
                            abort_errors.join("; ")
                        )));
                    }
                    return Ok(TwoPhaseAttempt::Contended(other));
                }
                Ok(LeaseCommitVerdict::NotPrepared) => {
                    let mut rollback = committed_so_far.clone();
                    rollback.extend(participants[idx + 1..].iter().cloned());
                    let abort_errors = self
                        .abort_participants(&rollback, &lease.task_id, &proposal_id)
                        .await;
                    if !abort_errors.is_empty() {
                        return Err(MeshTransportError::Io(format!(
                            "lease commit for task {} hit NotPrepared; rollback of {} participant(s) failed: {}",
                            lease.task_id,
                            rollback.len(),
                            abort_errors.join("; ")
                        )));
                    }
                    return Ok(TwoPhaseAttempt::Contended(lease.clone()));
                }
                Err(err) => {
                    // A connect failure means the peer never saw the commit
                    // (no redial); any post-send failure may have committed
                    // before dropping the ack, so the unacknowledged peer is
                    // rolled back best-effort too, falling back to TTL expiry
                    // plus a later reconcile when still unreachable.
                    let mut confirmed_rollback = committed_so_far.clone();
                    confirmed_rollback.extend(participants[idx + 1..].iter().cloned());
                    let confirmed_abort_errors = self
                        .abort_participants(&confirmed_rollback, &lease.task_id, &proposal_id)
                        .await;
                    let unacked_abort_errors = if matches!(&err, RpcCallError::PostSendFailed(_)) {
                        self.abort_participants(
                            std::slice::from_ref(participant),
                            &lease.task_id,
                            &proposal_id,
                        )
                        .await
                    } else {
                        Vec::new()
                    };
                    let e = err.into_inner();
                    if !confirmed_abort_errors.is_empty() {
                        let mut msg = format!(
                            "lease commit RPC to {} failed for task {} after committing {}/{} participant(s); rollback of {} confirmed participant(s) failed: {}",
                            participant.addr(),
                            lease.task_id,
                            committed_so_far.len(),
                            participants.len(),
                            confirmed_rollback.len(),
                            confirmed_abort_errors.join("; ")
                        );
                        if !unacked_abort_errors.is_empty() {
                            msg.push_str(&format!(
                                "; unacknowledged peer abort also failed: {}",
                                unacked_abort_errors.join("; ")
                            ));
                        }
                        msg.push_str(&format!("; {e}"));
                        return Err(MeshTransportError::Io(msg));
                    }
                    if !unacked_abort_errors.is_empty() {
                        return Err(MeshTransportError::Io(format!(
                            "lease commit RPC to {} failed for task {} after committing {}/{} participant(s); rolled back {} confirmed participant(s); best-effort abort of unacknowledged peer failed (falls back to TTL): {}; {e}",
                            participant.addr(),
                            lease.task_id,
                            committed_so_far.len(),
                            participants.len(),
                            confirmed_rollback.len(),
                            unacked_abort_errors.join("; ")
                        )));
                    }
                    return Err(MeshTransportError::Io(format!(
                        "lease commit RPC to {} failed for task {} after committing {}/{} participant(s), rolled back {} confirmed participant(s): {e}",
                        participant.addr(),
                        lease.task_id,
                        committed_so_far.len(),
                        participants.len(),
                        confirmed_rollback.len()
                    )));
                }
            }
        }
        Ok(TwoPhaseAttempt::Committed(
            final_committed.unwrap_or_else(|| lease.clone()),
        ))
    }

    /// Reconcile a stronger holder seen during arbitration: run a full 2PC
    /// round for `held` so every participant converges on it. Fails closed on
    /// any RPC/rollback error or a conflicting holder; only a round where all
    /// participants committed `held` reports it.
    async fn reconcile_held_lease(
        &self,
        participants: &[Participant],
        held: &TaskLease,
        now_ms: i64,
    ) -> Result<LeaseVerdict, MeshTransportError> {
        let mut elapsed_ms: i64 = 0;
        for attempt in 0..=MAX_LEASE_CONTENTION_RETRIES {
            let current_now_ms = now_ms.saturating_add(elapsed_ms);
            if held.expires_at_ms <= current_now_ms {
                return Err(MeshTransportError::Io(format!(
                    "held lease for task {} expired during reconcile; failing closed",
                    held.task_id
                )));
            }
            match self
                .run_lease_two_phase(participants, held, current_now_ms)
                .await?
            {
                TwoPhaseAttempt::Committed(committed) => {
                    return Ok(LeaseVerdict::HeldByPeer(committed));
                }
                TwoPhaseAttempt::HeldByPeer(other) => {
                    return Err(MeshTransportError::Io(format!(
                        "lease reconcile for task {} found conflicting holder {} (expected {}); failing closed",
                        held.task_id, other.holder_node_id, held.holder_node_id
                    )));
                }
                TwoPhaseAttempt::Contended(_) => {
                    if attempt == MAX_LEASE_CONTENTION_RETRIES {
                        return Err(MeshTransportError::Io(format!(
                            "lease reconcile for task {} exhausted {} contention retries; failing closed",
                            held.task_id,
                            MAX_LEASE_CONTENTION_RETRIES + 1
                        )));
                    }
                    let delay_ms = LEASE_CONTENTION_RETRY_BASE_MS * (attempt as u64 + 1);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    elapsed_ms = elapsed_ms.saturating_add(delay_ms as i64);
                }
            }
        }
        Err(MeshTransportError::Io(format!(
            "lease reconcile for task {} exhausted contention retries; failing closed",
            held.task_id
        )))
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

/// RPC failure class: a connect failure means the peer never saw the
/// request (no unacknowledged side effect), while any post-send failure may
/// have reached the peer and needs a best-effort abort of the unacknowledged
/// peer alongside the confirmed rollback.
#[derive(Debug)]
enum RpcCallError {
    ConnectFailed(MeshTransportError),
    PostSendFailed(MeshTransportError),
}

impl RpcCallError {
    fn into_inner(self) -> MeshTransportError {
        match self {
            Self::ConnectFailed(e) | Self::PostSendFailed(e) => e,
        }
    }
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
            if let Ok(Ok(mut stream)) =
                tokio::time::timeout(RPC_CONNECT_TIMEOUT, TcpStream::connect(&addr)).await
            {
                if matches!(
                    tokio::time::timeout(RPC_RESPONSE_TIMEOUT, async {
                        stream.write_all(&packet).await?;
                        stream.flush().await
                    })
                    .await,
                    Ok(Ok(()))
                ) {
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
        let participants = self.sorted_lease_participants()?;
        let mut elapsed_ms: i64 = 0;
        for attempt in 0..=MAX_LEASE_CONTENTION_RETRIES {
            match self
                .run_lease_two_phase(&participants, lease, now_ms.saturating_add(elapsed_ms))
                .await?
            {
                TwoPhaseAttempt::Committed(committed) => {
                    return Ok(LeaseVerdict::Acquired(committed));
                }
                TwoPhaseAttempt::Contended(_) => {
                    if attempt == MAX_LEASE_CONTENTION_RETRIES {
                        return Err(MeshTransportError::Io(format!(
                            "lease claim for task {} exhausted {} contention retries; failing closed",
                            lease.task_id,
                            MAX_LEASE_CONTENTION_RETRIES + 1
                        )));
                    }
                    let delay_ms = LEASE_CONTENTION_RETRY_BASE_MS * (attempt as u64 + 1);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    elapsed_ms = elapsed_ms.saturating_add(delay_ms as i64);
                }
                TwoPhaseAttempt::HeldByPeer(held) => {
                    return self
                        .reconcile_held_lease(
                            &participants,
                            &held,
                            now_ms.saturating_add(elapsed_ms),
                        )
                        .await;
                }
            }
        }
        Err(MeshTransportError::Io(format!(
            "lease claim for task {} exhausted contention retries; failing closed",
            lease.task_id
        )))
    }

    fn status(&self) -> TransportStatus {
        let peers_connected = self.peer_addrs.lock().map(|p| p.len()).unwrap_or(0);
        let outbox_pending = self.outbox.pending().map(|p| p.len()).unwrap_or(0);
        let active_leases = self
            .lease_table
            .lock()
            .map(|t| t.committed.values().filter(|s| !s.is_empty()).count())
            .unwrap_or(0);
        TransportStatus {
            peers_connected,
            outbox_pending,
            conflicts_unresolved: 0,
            active_leases,
            frames_rejected: self.frames_rejected.load(Ordering::Relaxed),
        }
    }

    fn register_peer_endpoint(&self, endpoint: &str) {
        let trimmed = endpoint.trim();
        if !trimmed.is_empty() && !self.is_local_endpoint_alias(trimmed) {
            if let Ok(mut peers) = self.peer_addrs.lock() {
                if !peers.iter().any(|p| p == trimmed) {
                    peers.push(trimmed.to_string());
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

    fn insert_committed(node: &P2pMeshTransport, lease: &TaskLease) {
        node.lease_table.lock().unwrap().committed.insert(
            lease.task_id.clone(),
            vec![CommittedEntry {
                lease: lease.clone(),
                requested_lease: lease.clone(),
                proposal_id: None,
            }],
        );
    }

    fn committed_lease(node: &P2pMeshTransport, task_id: &str) -> Option<TaskLease> {
        node.lease_table
            .lock()
            .unwrap()
            .committed
            .get(task_id)
            .and_then(|stack| stack.last())
            .map(|c| c.lease.clone())
    }

    fn has_prepare(node: &P2pMeshTransport, task_id: &str) -> bool {
        node.lease_table
            .lock()
            .unwrap()
            .prepared
            .contains_key(task_id)
    }

    /// Encrypted mock peer that acknowledges every prepare/abort but drops the
    /// connection on every commit (no ack). Binds on 127.0.0.2 when possible
    /// so its address sorts strictly after every 127.0.0.1 participant;
    /// otherwise retries 127.0.0.1 until its address sorts after `earlier`.
    async fn spawn_close_on_commit_mock(
        psk: [u8; 32],
        mesh_id: String,
        earlier: &[String],
    ) -> String {
        async fn encrypt_reply(
            psk: &[u8; 32],
            mesh_id: &str,
            msg: &WireMessage,
        ) -> Result<Vec<u8>, String> {
            let plain = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
            let mut nonce = [0u8; GCM_NONCE_LEN];
            openssl::rand::rand_bytes(&mut nonce).map_err(|e| e.to_string())?;
            let mut tag = [0u8; GCM_TAG_LEN];
            let ciphertext = encrypt_aead(
                Cipher::aes_256_gcm(),
                psk,
                Some(&nonce),
                mesh_id.as_bytes(),
                &plain,
                &mut tag,
            )
            .map_err(|e| e.to_string())?;
            let payload_len = (GCM_NONCE_LEN + GCM_TAG_LEN + ciphertext.len()) as u32;
            let mut packet = Vec::with_capacity(4 + payload_len as usize);
            packet.extend_from_slice(&payload_len.to_be_bytes());
            packet.extend_from_slice(&nonce);
            packet.extend_from_slice(&tag);
            packet.extend_from_slice(&ciphertext);
            Ok(packet)
        }

        async fn serve(
            mut stream: TcpStream,
            psk: [u8; 32],
            mesh_id: String,
        ) -> Result<(), String> {
            loop {
                let mut len_buf = [0u8; 4];
                if stream.read_exact(&mut len_buf).await.is_err() {
                    return Ok(());
                }
                let payload_len = u32::from_be_bytes(len_buf) as usize;
                if payload_len > MAX_MESH_FRAME_BYTES + GCM_NONCE_LEN + GCM_TAG_LEN {
                    return Ok(());
                }
                let mut body = vec![0u8; payload_len];
                if stream.read_exact(&mut body).await.is_err() {
                    return Ok(());
                }
                let nonce = body[..GCM_NONCE_LEN].to_vec();
                let tag = body[GCM_NONCE_LEN..GCM_NONCE_LEN + GCM_TAG_LEN].to_vec();
                let ciphertext = body[GCM_NONCE_LEN + GCM_TAG_LEN..].to_vec();
                let plain = decrypt_aead(
                    Cipher::aes_256_gcm(),
                    &psk,
                    Some(&nonce),
                    mesh_id.as_bytes(),
                    &ciphertext,
                    &tag,
                )
                .map_err(|e| e.to_string())?;
                let rpc: WireMessage = serde_json::from_slice(&plain).map_err(|e| e.to_string())?;
                match rpc {
                    WireMessage::LeasePrepare {
                        request_id,
                        proposal_id: _,
                        lease: _,
                        now_ms: _,
                    } => {
                        let reply = WireMessage::LeasePrepareAck {
                            request_id,
                            verdict: LeasePrepareVerdict::Prepared,
                        };
                        let packet = encrypt_reply(&psk, &mesh_id, &reply).await?;
                        stream.write_all(&packet).await.map_err(|e| e.to_string())?;
                        stream.flush().await.map_err(|e| e.to_string())?;
                    }
                    WireMessage::LeaseAbort {
                        request_id,
                        task_id: _,
                        proposal_id: _,
                    } => {
                        let reply = WireMessage::LeaseAbortAck { request_id };
                        let packet = encrypt_reply(&psk, &mesh_id, &reply).await?;
                        stream.write_all(&packet).await.map_err(|e| e.to_string())?;
                        stream.flush().await.map_err(|e| e.to_string())?;
                    }
                    // Commit: close without answering (mid-commit failure).
                    WireMessage::LeaseCommit { .. } => return Ok(()),
                    _ => return Ok(()),
                }
            }
        }

        let mut chosen = None;
        if let Ok(listener) = TcpListener::bind("127.0.0.2:0").await {
            let addr = listener.local_addr().unwrap().to_string();
            if earlier.iter().all(|e| addr > *e) {
                chosen = Some((listener, addr));
            }
        }
        if chosen.is_none() {
            for _ in 0..32 {
                if let Ok(listener) = TcpListener::bind("127.0.0.1:0").await {
                    let addr = listener.local_addr().unwrap().to_string();
                    if earlier.iter().all(|e| addr > *e) {
                        chosen = Some((listener, addr));
                        break;
                    }
                }
            }
        }
        let (listener, addr) = chosen.unwrap_or_else(|| {
            panic!("cannot bind close-on-commit mock peer sorting after {earlier:?}")
        });
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let psk = psk;
                let mesh_id = mesh_id.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, psk, mesh_id).await;
                });
            }
        });
        addr
    }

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

        // Lease arbitration now runs a 2PC round over the real wire: node_a's
        // registered peer (node_b) must prepare and commit with it.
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
            committed_lease(&node_b, "task-42"),
            Some(l) if l.holder_node_id == "did:key:z6MkAAA"
        ));
        assert!(!has_prepare(&node_a, "task-42"));
        assert!(!has_prepare(&node_b, "task-42"));
        // A different holder never displaces an unexpired committed lease,
        // even with a higher lamport timestamp; the round reconciles to it.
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
            committed_lease(&node_b, "task-42"),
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
        // Lease 2PC also fails closed naming the dead peer (prepare connect).
        // A connect failure rolls back zero confirmed prepares and never
        // reports a confirmed-rollback failure.
        let lease_err = node_a
            .acquire_or_renew_lease(
                &TaskLease {
                    task_id: "task-x".into(),
                    holder_node_id: did_a.clone(),
                    session_id: "ses".into(),
                    lamport_ts: 1,
                    ttl_ms: 60_000,
                    expires_at_ms: 2_000_000,
                },
                1_000_000,
            )
            .await
            .expect_err("dead peer lease must fail closed");
        let msg = lease_err.to_string();
        assert!(
            msg.contains("127.0.0.1:1")
                && msg.contains("rolled back 0 confirmed prepared participant(s)")
                && !msg.contains("rollback of"),
            "dead-peer lease error must name peer with zero confirmed rollback: {msg}"
        );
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

        insert_committed(&node_c, &lease_strong);

        let verdict = node_a
            .acquire_or_renew_lease(&lease_weak, now_ms)
            .await
            .unwrap();
        assert!(matches!(
            verdict,
            LeaseVerdict::HeldByPeer(ref held) if held == &lease_strong
        ));

        let b_held = committed_lease(&node_b, "task-99").expect("node_b must hold winning lease");
        assert_eq!(b_held, lease_strong);
        assert_ne!(b_held, lease_weak);

        for node in [&node_a, &node_b, &node_c] {
            let held = committed_lease(node, "task-99").expect("node must hold winning lease");
            assert_eq!(held, lease_strong);
            assert!(!has_prepare(node, "task-99"));
        }
    }

    #[tokio::test]
    async fn weaker_lease_commit_first_blocks_slower_stronger_claimant() {
        let psk = [0x99u8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let tmp_c = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());
        let outbox_c = Arc::new(Outbox::open(&tmp_c.path().join("c.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-weak".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-weak".into(), 1, psk, outbox_b)
            .await
            .unwrap();
        let node_c = P2pMeshTransport::bind("127.0.0.1:0", "m-weak".into(), 1, psk, outbox_c)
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
        let lease_weak = TaskLease {
            task_id: "task-weak-first".into(),
            holder_node_id: "did:key:z6MkWWW".into(),
            session_id: "ses-weak".into(),
            lamport_ts: 20,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let lease_strong = TaskLease {
            task_id: "task-weak-first".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-strong".into(),
            lamport_ts: 5,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        // (a) Prepare the weaker lease on all three nodes; a stronger
        // claimant's prepare and commit against a rival prepare contend.
        for node in [&node_a, &node_b, &node_c] {
            assert!(matches!(
                node.prepare_lease_local("weak-prep-1", &lease_weak, now_ms),
                Ok(LeasePrepareVerdict::Prepared)
            ));
        }
        let b_addr = node_b.local_addr().to_string();
        assert!(matches!(
            node_a
                .lease_prepare_rpc(&b_addr, "strong-prep-1", &lease_strong, now_ms)
                .await
                .unwrap(),
            LeasePrepareVerdict::Contended(ref l) if l == &lease_weak
        ));
        assert!(matches!(
            node_a
                .lease_commit_rpc(&b_addr, "strong-commit-1", &lease_strong, now_ms)
                .await
                .unwrap(),
            LeaseCommitVerdict::Contended(ref l) if l == &lease_weak
        ));

        // (b) Commit the weaker lease on all three nodes.
        for node in [&node_a, &node_b, &node_c] {
            assert!(matches!(
                node.commit_lease_local("weak-prep-1", &lease_weak, now_ms),
                Ok(LeaseCommitVerdict::Committed(ref l)) if l == &lease_weak
            ));
        }

        // (c) A direct commit of the stronger lease reports HeldByPeer and
        // never overwrites the weaker committed lease.
        assert!(matches!(
            node_a
                .lease_commit_rpc(&b_addr, "strong-commit-2", &lease_strong, now_ms)
                .await
                .unwrap(),
            LeaseCommitVerdict::HeldByPeer(ref l) if l == &lease_weak
        ));
        assert_eq!(
            committed_lease(&node_b, "task-weak-first"),
            Some(lease_weak.clone())
        );

        // (d) The full 2PC path agrees: HeldByPeer(weak), no displacement,
        // no leftover prepares anywhere.
        assert!(matches!(
            node_a
                .acquire_or_renew_lease(&lease_strong, now_ms)
                .await
                .unwrap(),
            LeaseVerdict::HeldByPeer(ref h) if h == &lease_weak
        ));
        for node in [&node_a, &node_b, &node_c] {
            assert_eq!(
                committed_lease(node, "task-weak-first"),
                Some(lease_weak.clone())
            );
            assert!(!has_prepare(node, "task-weak-first"));
        }
    }

    #[tokio::test]
    async fn concurrent_p2p_lease_claims_agree_on_single_winner() {
        // Subcase 1 (deterministic race): pre-install stronger lease_1 on peer
        // node_b; a direct commit of the weaker lease must report HeldByPeer
        // and leave node_b's committed lease untouched.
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

        insert_committed(&node_b, &lease_1);

        let verdict = node_a
            .lease_commit_rpc(&b_addr, "race-proposal-1", &lease_2, now_ms)
            .await
            .unwrap();
        assert!(
            matches!(verdict, LeaseCommitVerdict::HeldByPeer(ref held) if held == &lease_1),
            "commit must report stronger existing holder, got {verdict:?}"
        );
        assert_eq!(committed_lease(&node_b, "task-race"), Some(lease_1.clone()));

        // Subcase 2 (live concurrency): five join! rounds over distinct task
        // ids. In every round EXACTLY ONE claimant acquires and the other
        // reconciles to the same winner on all three nodes, with no leftover
        // prepares.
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

        for (left, right) in [
            (&node_a2, &node_b2),
            (&node_a2, &node_c2),
            (&node_b2, &node_c2),
            (&node_c2, &node_a2),
            (&node_b2, &node_a2),
            (&node_c2, &node_b2),
        ] {
            left.connect_peer(&right.local_addr().to_string())
                .await
                .unwrap();
        }

        for round in 0..5 {
            let task_id = format!("task-live-{round}");
            let lease_1_live = TaskLease {
                task_id: task_id.clone(),
                holder_node_id: "did:key:z6MkAAA".into(),
                session_id: "ses-1".into(),
                lamport_ts: 1,
                ttl_ms: 60_000,
                expires_at_ms: 2_000_000,
            };
            let lease_2_live = TaskLease {
                task_id: task_id.clone(),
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
            let winner = match (&v1, &v2) {
                (LeaseVerdict::Acquired(w), LeaseVerdict::HeldByPeer(held)) if held == w => {
                    w.clone()
                }
                (LeaseVerdict::HeldByPeer(held), LeaseVerdict::Acquired(w)) if held == w => {
                    w.clone()
                }
                _ => panic!("round {round}: exactly one winner required: v1={v1:?} v2={v2:?}"),
            };
            assert!(
                winner == lease_1_live || winner == lease_2_live,
                "round {round}: winner must be one of the two claimants, got {winner:?}"
            );

            for (name, node) in [("a", &node_a2), ("b", &node_b2), ("c", &node_c2)] {
                let held = committed_lease(node, &task_id)
                    .unwrap_or_else(|| panic!("{name} must hold lease in round {round}"));
                assert_eq!(held, winner, "{name} converged on wrong lease");
                assert!(!has_prepare(node, &task_id));
            }
        }
    }

    #[tokio::test]
    async fn mid_commit_peer_failure_rolls_back_earlier_participants_and_fails_closed() {
        let psk = [0xABu8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-midfail".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-midfail".into(), 1, psk, outbox_b)
            .await
            .unwrap();

        let a_addr = node_a.local_addr().to_string();
        let b_addr = node_b.local_addr().to_string();
        let mock_addr =
            spawn_close_on_commit_mock(psk, "m-midfail".into(), &[a_addr.clone(), b_addr.clone()])
                .await;
        assert!(
            mock_addr > a_addr && mock_addr > b_addr,
            "mock {mock_addr} must sort after real participants {a_addr}, {b_addr}"
        );

        node_a.connect_peer(&b_addr).await.unwrap();
        node_a.connect_peer(&mock_addr).await.unwrap();

        let now_ms = 1_500_000i64;
        let lease = TaskLease {
            task_id: "task-midfail".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        let err = node_a
            .acquire_or_renew_lease(&lease, now_ms)
            .await
            .expect_err("mid-commit peer failure must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains(&mock_addr),
            "error must name failing peer {mock_addr}: {msg}"
        );
        assert!(
            msg.contains("rolled back"),
            "error must report rollback: {msg}"
        );

        for node in [&node_a, &node_b] {
            assert_eq!(committed_lease(node, "task-midfail"), None);
            assert!(!has_prepare(node, "task-midfail"));
        }
    }

    #[tokio::test]
    async fn reconcile_held_lease_failure_fails_closed_and_preserves_existing_holder() {
        let psk = [0xCDu8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-recon".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-recon".into(), 1, psk, outbox_b)
            .await
            .unwrap();

        let a_addr = node_a.local_addr().to_string();
        let b_addr = node_b.local_addr().to_string();
        let mock_addr =
            spawn_close_on_commit_mock(psk, "m-recon".into(), &[a_addr.clone(), b_addr.clone()])
                .await;
        assert!(
            mock_addr > a_addr && mock_addr > b_addr,
            "mock {mock_addr} must sort after real participants {a_addr}, {b_addr}"
        );

        node_a.connect_peer(&b_addr).await.unwrap();
        node_a.connect_peer(&mock_addr).await.unwrap();

        let now_ms = 1_500_000i64;
        let lease_strong = TaskLease {
            task_id: "task-recon".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-strong".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let lease_weak = TaskLease {
            task_id: "task-recon".into(),
            holder_node_id: "did:key:z6MkZZZ".into(),
            session_id: "ses-weak".into(),
            lamport_ts: 2,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        insert_committed(&node_b, &lease_strong);

        // node_a claims the weaker lease; reconcile of the stronger lease hits
        // the close-on-commit mock and must fail closed — never Ok(HeldByPeer).
        let err = node_a
            .acquire_or_renew_lease(&lease_weak, now_ms)
            .await
            .expect_err("reconcile failure must fail closed, not report HeldByPeer");
        let msg = err.to_string();
        assert!(
            msg.contains(&mock_addr),
            "error must name failing peer {mock_addr}: {msg}"
        );

        // The pre-existing holder on node_b survives the rolled-back reconcile.
        assert_eq!(
            committed_lease(&node_b, "task-recon"),
            Some(lease_strong.clone())
        );
        assert!(!has_prepare(&node_b, "task-recon"));
        // The failed claimant holds neither a commit nor a leftover prepare.
        assert_eq!(committed_lease(&node_a, "task-recon"), None);
        assert!(!has_prepare(&node_a, "task-recon"));
    }

    #[tokio::test]
    async fn reconcile_does_not_steal_commit_rollback_ownership_and_nested_renewals_rollback_cleanly(
    ) {
        let psk = [0xDDu8; 32];
        let tmp = tempfile::tempdir().unwrap();
        let outbox = Arc::new(Outbox::open(&tmp.path().join("stack.outbox")).unwrap());
        let node_p = P2pMeshTransport::bind("127.0.0.1:0", "m-stack".into(), 1, psk, outbox)
            .await
            .unwrap();
        let now_ms = 1_500_000i64;
        let task_id = "task-stack".to_string();

        // (a) Equal-lease ownership in BOTH abort orders. Each same-holder
        // commit records its own per-proposal entry, so aborting one proposal
        // never steals the other's rollback ownership.
        let lease_a = TaskLease {
            task_id: task_id.clone(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        assert!(matches!(
            node_p.prepare_lease_local("P1", &lease_a, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P1", &lease_a, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        assert!(matches!(
            node_p.prepare_lease_local("P_rec", &lease_a, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        // Idempotent re-commit of the identical lease under the same proposal
        // also succeeds (never NotPrepared).
        assert!(matches!(
            node_p.commit_lease_local("P_rec", &lease_a, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        assert!(matches!(
            node_p.commit_lease_local("P_rec", &lease_a, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        node_p.abort_lease_local(&task_id, "P_rec").unwrap();
        assert_eq!(committed_lease(&node_p, &task_id), Some(lease_a.clone()));
        node_p.abort_lease_local(&task_id, "P1").unwrap();
        assert_eq!(committed_lease(&node_p, &task_id), None);

        // Reverse order (exact P2 repro): abort P1 FIRST while P_rec stands.
        let task_rev = "task-stack-rev".to_string();
        let lease_rev = TaskLease {
            task_id: task_rev.clone(),
            ..lease_a.clone()
        };
        assert!(matches!(
            node_p.prepare_lease_local("P1", &lease_rev, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P1", &lease_rev, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        assert!(matches!(
            node_p.prepare_lease_local("P_rec", &lease_rev, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P_rec", &lease_rev, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        node_p.abort_lease_local(&task_rev, "P1").unwrap();
        assert_eq!(committed_lease(&node_p, &task_rev), Some(lease_rev.clone()));
        // Per-proposal idempotent retry without a fresh prepare still commits.
        assert!(matches!(
            node_p.commit_lease_local("P_rec", &lease_rev, now_ms),
            Ok(LeaseCommitVerdict::Committed(ref c)) if c == &lease_rev
        ));
        node_p.abort_lease_local(&task_rev, "P_rec").unwrap();
        assert_eq!(committed_lease(&node_p, &task_rev), None);

        // (b) Multi-proposal no-op idempotency (exact P3 #1 repro): three
        // proposals commit the identical lease; a retry under P_a is NOT
        // clobbered by P_b, and aborting P1+P_b leaves P_a standing.
        let task_multi = "task-stack-multi".to_string();
        let lease_m = TaskLease {
            task_id: task_multi.clone(),
            ..lease_a.clone()
        };
        for pid in ["P1", "P_a", "P_b"] {
            assert!(
                matches!(
                    node_p.prepare_lease_local(pid, &lease_m, now_ms),
                    Ok(LeasePrepareVerdict::Prepared)
                ),
                "prepare {pid} must succeed"
            );
            assert!(
                matches!(
                    node_p.commit_lease_local(pid, &lease_m, now_ms),
                    Ok(LeaseCommitVerdict::Committed(_))
                ),
                "commit {pid} must succeed"
            );
        }
        assert!(matches!(
            node_p.commit_lease_local("P_a", &lease_m, now_ms),
            Ok(LeaseCommitVerdict::Committed(ref c)) if c == &lease_m
        ));
        node_p.abort_lease_local(&task_multi, "P1").unwrap();
        node_p.abort_lease_local(&task_multi, "P_b").unwrap();
        assert_eq!(committed_lease(&node_p, &task_multi), Some(lease_m.clone()));
        node_p.abort_lease_local(&task_multi, "P_a").unwrap();
        assert_eq!(committed_lease(&node_p, &task_multi), None);

        // (c1) Pure nested same-holder renewals: P1 commits L1, P2 commits
        // strictly stronger L2; aborting P2 pops only L2 (L1 restored), then
        // aborting P1 empties the stack.
        let task_id2 = "task-nested".to_string();
        let l1 = TaskLease {
            task_id: task_id2.clone(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let l2 = TaskLease {
            task_id: task_id2.clone(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 2,
            ttl_ms: 60_000,
            expires_at_ms: 2_500_000,
        };
        assert!(matches!(
            node_p.prepare_lease_local("P1", &l1, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P1", &l1, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        assert!(matches!(
            node_p.prepare_lease_local("P2", &l2, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P2", &l2, now_ms),
            Ok(LeaseCommitVerdict::Committed(ref c)) if c == &l2
        ));
        node_p.abort_lease_local(&task_id2, "P2").unwrap();
        assert_eq!(committed_lease(&node_p, &task_id2), Some(l1.clone()));
        node_p.abort_lease_local(&task_id2, "P1").unwrap();
        assert_eq!(committed_lease(&node_p, &task_id2), None);

        // (c2) Older same-holder commit under a stronger frontier plus
        // rival-prepare idempotency: P1 commits L1, P2 commits L2, P_old
        // commits L1 and owns the L2 frontier; aborting P2 must NOT regress
        // below P_old's returned verdict, and a duplicate P_old commit under
        // a rival prepare returns P_old's owned frontier (never Contended)
        // without touching the rival prepare.
        let task_older = "task-older-frontier".to_string();
        let ol1 = TaskLease {
            task_id: task_older.clone(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        let ol2 = TaskLease {
            task_id: task_older.clone(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 2,
            ttl_ms: 60_000,
            expires_at_ms: 2_500_000,
        };
        let ol3 = TaskLease {
            task_id: task_older.clone(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 3,
            ttl_ms: 60_000,
            expires_at_ms: 3_000_000,
        };
        assert!(matches!(
            node_p.prepare_lease_local("P1", &ol1, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P1", &ol1, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        assert!(matches!(
            node_p.prepare_lease_local("P2", &ol2, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P2", &ol2, now_ms),
            Ok(LeaseCommitVerdict::Committed(ref c)) if c == &ol2
        ));
        assert!(matches!(
            node_p.prepare_lease_local("P_old", &ol1, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P_old", &ol1, now_ms),
            Ok(LeaseCommitVerdict::Committed(ref c)) if c == &ol2
        ));
        node_p.abort_lease_local(&task_older, "P2").unwrap();
        assert_eq!(committed_lease(&node_p, &task_older), Some(ol2.clone()));
        assert!(matches!(
            node_p.prepare_lease_local("P_rival", &ol3, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_p.commit_lease_local("P_old", &ol1, now_ms),
            Ok(LeaseCommitVerdict::Committed(ref c)) if c == &ol2
        ));
        assert!(has_prepare(&node_p, &task_older));
        node_p.abort_lease_local(&task_older, "P_rival").unwrap();
        node_p.abort_lease_local(&task_older, "P_old").unwrap();
        assert_eq!(committed_lease(&node_p, &task_older), Some(ol1.clone()));
        node_p.abort_lease_local(&task_older, "P1").unwrap();
        assert_eq!(committed_lease(&node_p, &task_older), None);

        // (d) Busy task: >32 unexpired same-holder commits are never silently
        // evicted — the fail-closed owner cap replaces the old 32-entry drain.
        let task_busy = "task-busy-40".to_string();
        let mut busy_leases = Vec::new();
        for i in 0..40u64 {
            let li = TaskLease {
                task_id: task_busy.clone(),
                holder_node_id: "did:key:z6MkAAA".into(),
                session_id: "ses-1".into(),
                lamport_ts: i,
                ttl_ms: 60_000,
                expires_at_ms: 2_000_000 + (i as i64) * 10_000,
            };
            let pid = format!("P{i}");
            assert!(
                matches!(
                    node_p.prepare_lease_local(&pid, &li, now_ms),
                    Ok(LeasePrepareVerdict::Prepared)
                ),
                "prepare {pid} must succeed"
            );
            assert!(
                matches!(
                    node_p.commit_lease_local(&pid, &li, now_ms),
                    Ok(LeaseCommitVerdict::Committed(_))
                ),
                "commit {pid} must succeed"
            );
            busy_leases.push(li);
        }
        let l0 = &busy_leases[0];
        let l39 = &busy_leases[39];
        assert!(matches!(
            node_p.commit_lease_local("P0", l0, now_ms),
            Ok(LeaseCommitVerdict::Committed(ref c)) if c == l0
        ));
        node_p.abort_lease_local(&task_busy, "P0").unwrap();
        assert!(matches!(
            node_p.commit_lease_local("P0", l0, now_ms),
            Ok(LeaseCommitVerdict::NotPrepared)
        ));
        assert_eq!(committed_lease(&node_p, &task_busy), Some(l39.clone()));
    }

    #[tokio::test]
    async fn local_listener_alias_does_not_fail_with_not_prepared() {
        let psk = [0xEEu8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-alias".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let now_ms = 1_500_000i64;
        let lease = TaskLease {
            task_id: "task-alias".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        // A localhost:<port> spelling of our own listener is an alias, so the
        // 2PC round must not dial it (which would fail with NotPrepared or a
        // connect error).
        node_a
            .peer_addrs
            .lock()
            .unwrap()
            .push(format!("localhost:{}", node_a.local_addr().port()));
        assert!(matches!(
            node_a.acquire_or_renew_lease(&lease, now_ms).await.unwrap(),
            LeaseVerdict::Acquired(_)
        ));

        // Idempotent same-proposal commits never report NotPrepared.
        let lease2 = TaskLease {
            task_id: "task-alias-dup".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        assert!(matches!(
            node_a.prepare_lease_local("dup-p", &lease2, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));
        assert!(matches!(
            node_a.commit_lease_local("dup-p", &lease2, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));
        assert!(matches!(
            node_a.commit_lease_local("dup-p", &lease2, now_ms),
            Ok(LeaseCommitVerdict::Committed(_))
        ));

        // Symmetric same-IP-family alias: 0.0.0.0:<port> matches a 127.0.0.1
        // listener, but an IPv6 [::1]:<port> spelling never aliases IPv4.
        assert!(node_a.is_local_endpoint_alias(&format!("0.0.0.0:{}", node_a.local_addr().port())));
        assert!(!node_a.is_local_endpoint_alias(&format!("[::1]:{}", node_a.local_addr().port())));
        // register_peer_endpoint trims and rejects local aliases.
        let peers_before = node_a.peer_addrs.lock().unwrap().len();
        node_a.register_peer_endpoint(&format!(" localhost:{} ", node_a.local_addr().port()));
        assert_eq!(node_a.peer_addrs.lock().unwrap().len(), peers_before);
        // connect_peer shares the same trim + alias rejection hygiene.
        node_a
            .connect_peer(&format!(" localhost:{} ", node_a.local_addr().port()))
            .await
            .unwrap();
        assert_eq!(node_a.peer_addrs.lock().unwrap().len(), peers_before);
        assert!(node_a.connect_peer("   ").await.is_err());
    }

    /// Stateful encrypted mock peer that really commits into its own
    /// `LeaseTable` on `LeaseCommit` but drops the connection WITHOUT sending
    /// `LeaseCommitAck` (commit-then-ack-lost). Aborts really roll back. Binds
    /// on 127.0.0.2 when possible so its address sorts strictly after every
    /// 127.0.0.1 participant; otherwise retries 127.0.0.1 until it sorts
    /// after `earlier`.
    async fn spawn_commit_then_drop_mock(
        psk: [u8; 32],
        mesh_id: String,
        earlier: &[String],
        table: Arc<Mutex<LeaseTable>>,
        commits_applied: Arc<AtomicUsize>,
    ) -> String {
        async fn encrypt_reply(
            psk: &[u8; 32],
            mesh_id: &str,
            msg: &WireMessage,
        ) -> Result<Vec<u8>, String> {
            let plain = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
            let mut nonce = [0u8; GCM_NONCE_LEN];
            openssl::rand::rand_bytes(&mut nonce).map_err(|e| e.to_string())?;
            let mut tag = [0u8; GCM_TAG_LEN];
            let ciphertext = encrypt_aead(
                Cipher::aes_256_gcm(),
                psk,
                Some(&nonce),
                mesh_id.as_bytes(),
                &plain,
                &mut tag,
            )
            .map_err(|e| e.to_string())?;
            let payload_len = (GCM_NONCE_LEN + GCM_TAG_LEN + ciphertext.len()) as u32;
            let mut packet = Vec::with_capacity(4 + payload_len as usize);
            packet.extend_from_slice(&payload_len.to_be_bytes());
            packet.extend_from_slice(&nonce);
            packet.extend_from_slice(&tag);
            packet.extend_from_slice(&ciphertext);
            Ok(packet)
        }

        async fn serve(
            mut stream: TcpStream,
            psk: [u8; 32],
            mesh_id: String,
            table: Arc<Mutex<LeaseTable>>,
            commits_applied: Arc<AtomicUsize>,
        ) -> Result<(), String> {
            loop {
                let mut len_buf = [0u8; 4];
                if stream.read_exact(&mut len_buf).await.is_err() {
                    return Ok(());
                }
                let payload_len = u32::from_be_bytes(len_buf) as usize;
                if payload_len > MAX_MESH_FRAME_BYTES + GCM_NONCE_LEN + GCM_TAG_LEN {
                    return Ok(());
                }
                let mut body = vec![0u8; payload_len];
                if stream.read_exact(&mut body).await.is_err() {
                    return Ok(());
                }
                let nonce = body[..GCM_NONCE_LEN].to_vec();
                let tag = body[GCM_NONCE_LEN..GCM_NONCE_LEN + GCM_TAG_LEN].to_vec();
                let ciphertext = body[GCM_NONCE_LEN + GCM_TAG_LEN..].to_vec();
                let plain = decrypt_aead(
                    Cipher::aes_256_gcm(),
                    &psk,
                    Some(&nonce),
                    mesh_id.as_bytes(),
                    &ciphertext,
                    &tag,
                )
                .map_err(|e| e.to_string())?;
                let rpc: WireMessage = serde_json::from_slice(&plain).map_err(|e| e.to_string())?;
                match rpc {
                    WireMessage::LeasePrepare {
                        request_id,
                        proposal_id,
                        lease,
                        now_ms,
                    } => {
                        let verdict = {
                            let mut guard = table.lock().map_err(|e| e.to_string())?;
                            let expired: Vec<String> = guard
                                .prepared
                                .iter()
                                .filter(|(_, p)| p.expires_at_ms <= now_ms)
                                .map(|(k, _)| k.clone())
                                .collect();
                            for key in expired {
                                guard.prepared.remove(&key);
                            }
                            if let Some(existing) = active_committed(&guard, &lease.task_id) {
                                if existing.lease.expires_at_ms > now_ms
                                    && existing.lease.holder_node_id != lease.holder_node_id
                                {
                                    LeasePrepareVerdict::HeldByPeer(existing.lease.clone())
                                } else if let Some(prepared) = guard.prepared.get(&lease.task_id) {
                                    if prepared.proposal_id != proposal_id
                                        || prepared.lease != lease
                                    {
                                        LeasePrepareVerdict::Contended(prepared.lease.clone())
                                    } else {
                                        LeasePrepareVerdict::Prepared
                                    }
                                } else {
                                    guard.prepared.insert(
                                        lease.task_id.clone(),
                                        PreparedLease {
                                            proposal_id: proposal_id.clone(),
                                            lease: lease.clone(),
                                            expires_at_ms: now_ms
                                                .saturating_add(LEASE_PREPARE_TTL_MS),
                                        },
                                    );
                                    LeasePrepareVerdict::Prepared
                                }
                            } else if let Some(prepared) = guard.prepared.get(&lease.task_id) {
                                if prepared.proposal_id != proposal_id || prepared.lease != lease {
                                    LeasePrepareVerdict::Contended(prepared.lease.clone())
                                } else {
                                    LeasePrepareVerdict::Prepared
                                }
                            } else {
                                guard.prepared.insert(
                                    lease.task_id.clone(),
                                    PreparedLease {
                                        proposal_id: proposal_id.clone(),
                                        lease: lease.clone(),
                                        expires_at_ms: now_ms.saturating_add(LEASE_PREPARE_TTL_MS),
                                    },
                                );
                                LeasePrepareVerdict::Prepared
                            }
                        };
                        let reply = WireMessage::LeasePrepareAck {
                            request_id,
                            verdict,
                        };
                        let packet = encrypt_reply(&psk, &mesh_id, &reply).await?;
                        stream.write_all(&packet).await.map_err(|e| e.to_string())?;
                        stream.flush().await.map_err(|e| e.to_string())?;
                    }
                    WireMessage::LeaseCommit {
                        proposal_id,
                        lease,
                        now_ms,
                        ..
                    } => {
                        {
                            let mut guard = table.lock().map_err(|e| e.to_string())?;
                            let expired: Vec<String> = guard
                                .prepared
                                .iter()
                                .filter(|(_, p)| p.expires_at_ms <= now_ms)
                                .map(|(k, _)| k.clone())
                                .collect();
                            for key in expired {
                                guard.prepared.remove(&key);
                            }
                            let prepared_ok = matches!(
                                guard.prepared.get(&lease.task_id),
                                Some(p) if p.proposal_id == proposal_id && p.lease == lease
                            );
                            if prepared_ok {
                                guard.prepared.remove(&lease.task_id);
                                let stack =
                                    guard.committed.entry(lease.task_id.clone()).or_default();
                                stack.retain(|e| e.lease.expires_at_ms > now_ms);
                                stack.push(CommittedEntry {
                                    lease: lease.clone(),
                                    requested_lease: lease.clone(),
                                    proposal_id: Some(proposal_id.clone()),
                                });
                                commits_applied.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        // Commit-then-ack-lost: drop without answering.
                        return Ok(());
                    }
                    WireMessage::LeaseAbort {
                        request_id,
                        task_id,
                        proposal_id,
                    } => {
                        {
                            let mut guard = table.lock().map_err(|e| e.to_string())?;
                            if let Some(prepared) = guard.prepared.get(&task_id) {
                                if prepared.proposal_id == proposal_id {
                                    guard.prepared.remove(&task_id);
                                }
                            }
                            if let Some(stack) = guard.committed.get_mut(&task_id) {
                                stack.retain(|e| e.proposal_id.as_deref() != Some(&proposal_id));
                                if stack.is_empty() {
                                    guard.committed.remove(&task_id);
                                }
                            }
                        }
                        let reply = WireMessage::LeaseAbortAck { request_id };
                        let packet = encrypt_reply(&psk, &mesh_id, &reply).await?;
                        stream.write_all(&packet).await.map_err(|e| e.to_string())?;
                        stream.flush().await.map_err(|e| e.to_string())?;
                    }
                    _ => return Ok(()),
                }
            }
        }

        let mut chosen = None;
        if let Ok(listener) = TcpListener::bind("127.0.0.2:0").await {
            let addr = listener.local_addr().unwrap().to_string();
            if earlier.iter().all(|e| addr > *e) {
                chosen = Some((listener, addr));
            }
        }
        if chosen.is_none() {
            for _ in 0..32 {
                if let Ok(listener) = TcpListener::bind("127.0.0.1:0").await {
                    let addr = listener.local_addr().unwrap().to_string();
                    if earlier.iter().all(|e| addr > *e) {
                        chosen = Some((listener, addr));
                        break;
                    }
                }
            }
        }
        let (listener, addr) = chosen.unwrap_or_else(|| {
            panic!("cannot bind commit-then-drop mock peer sorting after {earlier:?}")
        });
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let psk = psk;
                let mesh_id = mesh_id.clone();
                let table = table.clone();
                let commits_applied = commits_applied.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, psk, mesh_id, table, commits_applied).await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn mid_commit_ack_lost_after_peer_commit_rolls_back_failing_peer() {
        let psk = [0xBDu8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-acklost".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-acklost".into(), 1, psk, outbox_b)
            .await
            .unwrap();

        let a_addr = node_a.local_addr().to_string();
        let b_addr = node_b.local_addr().to_string();
        let mock_table: Arc<Mutex<LeaseTable>> = Arc::new(Mutex::new(LeaseTable::default()));
        let commits_applied = Arc::new(AtomicUsize::new(0));
        let mock_addr = spawn_commit_then_drop_mock(
            psk,
            "m-acklost".into(),
            &[a_addr.clone(), b_addr.clone()],
            mock_table.clone(),
            commits_applied.clone(),
        )
        .await;
        assert!(
            mock_addr > a_addr && mock_addr > b_addr,
            "mock {mock_addr} must sort after real participants {a_addr}, {b_addr}"
        );

        node_a.connect_peer(&b_addr).await.unwrap();
        node_a.connect_peer(&mock_addr).await.unwrap();

        let now_ms = 1_500_000i64;
        let lease = TaskLease {
            task_id: "task-acklost".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        let err = node_a
            .acquire_or_renew_lease(&lease, now_ms)
            .await
            .expect_err("commit-then-ack-lost must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains(&mock_addr),
            "error must name failing peer {mock_addr}: {msg}"
        );
        assert!(
            msg.contains("rolled back"),
            "error must report rollback: {msg}"
        );

        assert_eq!(
            commits_applied.load(Ordering::Relaxed),
            1,
            "mock must have applied the commit before dropping the ack"
        );
        // Every participant — including the mock that committed before
        // dropping the ack — rolls back via the best-effort abort.
        for node in [&node_a, &node_b] {
            assert_eq!(committed_lease(node, "task-acklost"), None);
            assert!(!has_prepare(node, "task-acklost"));
        }
        let guard = mock_table.lock().unwrap();
        assert!(
            guard
                .committed
                .get("task-acklost")
                .is_none_or(|s| s.is_empty()),
            "mock must have empty committed stack"
        );
        assert!(
            !guard.prepared.contains_key("task-acklost"),
            "mock must have empty prepare"
        );
    }

    #[tokio::test]
    async fn phase2_commit_connect_failure_rolls_back_confirmed_without_redialing_dead_peer() {
        let psk = [0xC4u8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-ph2conn".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-ph2conn".into(), 1, psk, outbox_b)
            .await
            .unwrap();

        let a_addr = node_a.local_addr().to_string();
        let b_addr = node_b.local_addr().to_string();
        let earlier = [a_addr.clone(), b_addr.clone()];

        // Bind a one-shot mock sorting after both real participants.
        let mut chosen = None;
        if let Ok(listener) = TcpListener::bind("127.0.0.2:0").await {
            let addr = listener.local_addr().unwrap().to_string();
            if earlier.iter().all(|e| addr > *e) {
                chosen = Some((listener, addr));
            }
        }
        if chosen.is_none() {
            for _ in 0..32 {
                if let Ok(listener) = TcpListener::bind("127.0.0.1:0").await {
                    let addr = listener.local_addr().unwrap().to_string();
                    if earlier.iter().all(|e| addr > *e) {
                        chosen = Some((listener, addr));
                        break;
                    }
                }
            }
        }
        let (listener, mock_addr) =
            chosen.unwrap_or_else(|| panic!("cannot bind one-shot mock sorting after {earlier:?}"));
        assert!(
            mock_addr > a_addr && mock_addr > b_addr,
            "mock {mock_addr} must sort after real participants {a_addr}, {b_addr}"
        );

        // One-shot mock: accept in a loop because connect_peer's probe hits
        // EOF cleanly; on the connection carrying LeasePrepare, drop the
        // listener BEFORE flushing LeasePrepareAck::Prepared so Phase-2 commit
        // deterministically hits connection refused (ConnectFailed, never
        // redialed). Spawn before connect_peer so the accept loop is live.
        let psk_mock = psk;
        let mesh_id_mock = "m-ph2conn".to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut len_buf = [0u8; 4];
                if stream.read_exact(&mut len_buf).await.is_err() {
                    continue;
                }
                let payload_len = u32::from_be_bytes(len_buf) as usize;
                if payload_len > MAX_MESH_FRAME_BYTES + GCM_NONCE_LEN + GCM_TAG_LEN {
                    continue;
                }
                let mut body = vec![0u8; payload_len];
                if stream.read_exact(&mut body).await.is_err() {
                    continue;
                }
                let nonce = &body[..GCM_NONCE_LEN];
                let tag = &body[GCM_NONCE_LEN..GCM_NONCE_LEN + GCM_TAG_LEN];
                let ciphertext = &body[GCM_NONCE_LEN + GCM_TAG_LEN..];
                let Ok(plain) = decrypt_aead(
                    Cipher::aes_256_gcm(),
                    &psk_mock,
                    Some(nonce),
                    mesh_id_mock.as_bytes(),
                    ciphertext,
                    tag,
                ) else {
                    continue;
                };
                let Ok(rpc) = serde_json::from_slice::<WireMessage>(&plain) else {
                    continue;
                };
                if let WireMessage::LeasePrepare { request_id, .. } = rpc {
                    drop(listener);
                    let reply = WireMessage::LeasePrepareAck {
                        request_id,
                        verdict: LeasePrepareVerdict::Prepared,
                    };
                    let plain = serde_json::to_vec(&reply).unwrap();
                    let mut nonce = [0u8; GCM_NONCE_LEN];
                    openssl::rand::rand_bytes(&mut nonce).unwrap();
                    let mut tag = [0u8; GCM_TAG_LEN];
                    let ciphertext = encrypt_aead(
                        Cipher::aes_256_gcm(),
                        &psk_mock,
                        Some(&nonce),
                        mesh_id_mock.as_bytes(),
                        &plain,
                        &mut tag,
                    )
                    .unwrap();
                    let packet_len = (GCM_NONCE_LEN + GCM_TAG_LEN + ciphertext.len()) as u32;
                    let mut packet = Vec::with_capacity(4 + packet_len as usize);
                    packet.extend_from_slice(&packet_len.to_be_bytes());
                    packet.extend_from_slice(&nonce);
                    packet.extend_from_slice(&tag);
                    packet.extend_from_slice(&ciphertext);
                    let _ = stream.write_all(&packet).await;
                    let _ = stream.flush().await;
                    break;
                }
            }
        });

        node_a.connect_peer(&b_addr).await.unwrap();
        node_a.connect_peer(&mock_addr).await.unwrap();

        let now_ms = 1_500_000i64;
        let lease = TaskLease {
            task_id: "task-ph2conn".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };

        let err = node_a
            .acquire_or_renew_lease(&lease, now_ms)
            .await
            .expect_err("Phase-2 connect failure must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains(&mock_addr),
            "error must name failing peer {mock_addr}: {msg}"
        );
        assert!(
            msg.contains("rolled back 2 confirmed participant(s)"),
            "error must report 2 confirmed rollbacks: {msg}"
        );
        assert!(
            !msg.contains("rollback of"),
            "ConnectFailed must not report confirmed-rollback failure: {msg}"
        );
        assert!(
            !msg.contains("unacknowledged peer abort"),
            "ConnectFailed must not redial dead peer: {msg}"
        );

        for node in [&node_a, &node_b] {
            assert_eq!(committed_lease(node, "task-ph2conn"), None);
            assert!(!has_prepare(node, "task-ph2conn"));
        }
    }

    #[tokio::test]
    async fn stale_prepare_expires_within_contention_retry_budget() {
        let psk = [0xBEu8; 32];
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp_a.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp_b.path().join("b.outbox")).unwrap());

        let node_a = P2pMeshTransport::bind("127.0.0.1:0", "m-ttl".into(), 1, psk, outbox_a)
            .await
            .unwrap();
        let node_b = P2pMeshTransport::bind("127.0.0.1:0", "m-ttl".into(), 1, psk, outbox_b)
            .await
            .unwrap();

        node_a
            .connect_peer(&node_b.local_addr().to_string())
            .await
            .unwrap();

        let now_ms = 1_500_000i64;
        // Orphaned prepare on node_b (never committed/aborted); it expires
        // after LEASE_PREPARE_TTL_MS (2s), inside the 3s retry budget.
        let other_lease = TaskLease {
            task_id: "task-ttl".into(),
            holder_node_id: "did:key:z6MkZZZ".into(),
            session_id: "ses-rival".into(),
            lamport_ts: 9,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        assert!(matches!(
            node_b.prepare_lease_local("orphan-p", &other_lease, now_ms),
            Ok(LeasePrepareVerdict::Prepared)
        ));

        let lease = TaskLease {
            task_id: "task-ttl".into(),
            holder_node_id: "did:key:z6MkAAA".into(),
            session_id: "ses-1".into(),
            lamport_ts: 1,
            ttl_ms: 60_000,
            expires_at_ms: 2_000_000,
        };
        assert!(matches!(
            node_a.acquire_or_renew_lease(&lease, now_ms).await.unwrap(),
            LeaseVerdict::Acquired(_)
        ));
        for node in [&node_a, &node_b] {
            assert_eq!(committed_lease(node, "task-ttl"), Some(lease.clone()));
            assert!(!has_prepare(node, "task-ttl"));
        }
    }
}
