//! SynapticMesh — the inter-instance synaptic layer that complements the
//! intra-instance SynapticGraph. See `docs/superpowers/specs/2026-10-10-synaptic-mesh-design.md`.
//!
//! Slice 1 landed the on-disk schemas (manifest, record); slice 2 landed the
//! daemon-owned storage (git checkout per mesh), the CLI dispatch surface,
//! and the MCP tool schemas. Slice 3 landed the publish path: the durable
//! outbox and the mesh-worker that drains it. The implemented surface covers
//! init, status, push, pull/replay, conflict preservation, and lifecycle
//! enforcement, so a peer's tombstones and shared records arrive without
//! clobbering local history.

pub mod attention;
pub mod cli;
pub mod conflict;
pub mod federation;
pub mod frame;
pub mod import;
pub mod manifest;
pub mod mesh_service;
// Declared unconditionally; the file carries its own inner
// `#![cfg(feature = "nats-mesh")]` so it parses into every dep-info set.
pub mod nats;
pub mod outbox;
pub mod p2p;
pub mod reactor;
pub mod record;
pub mod shareable;
pub mod storage;
pub mod storage_api;
pub mod tools;
pub mod transport;
pub mod worker;

#[cfg(test)]
mod acceptance;

// The daemon entrypoints are public surface for downstream crates, but this
// is a bin crate, so the re-export is never "used" in-crate.
#[allow(unused_imports)]
pub use cli::{
    ActiveMeshNode, MeshContext, SynapticMeshCommands, daemon_mesh_join_token,
    daemon_mesh_join_token_at, daemon_mesh_peers_status, daemon_mesh_up_at,
    forget_active_mesh_node, handle_synaptic_mesh_command, spawn_on_mesh_runtime,
    start_daemon_mesh_up,
};
pub use mesh_service::{
    MeshService, conventional_base_root, handle_mesh_tool_call, resolve_node_id,
};
pub use tools::synaptic_mesh_tool_definitions;
// manifest/record/storage/storage_api types are reached through their module
// paths by internal consumers (`storage::MeshStorage`, `super::manifest::…`);
// re-exporting names no external caller uses yet is noise, not surface.
