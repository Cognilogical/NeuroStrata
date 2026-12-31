//! The context read-planning boundary.
//!
//! `context/` owns read planning and rendering only. It does not own
//! publication, receipts, or host egress: storage owns generations, stubs,
//! and receipts; adapters own host-side injection policy; the server owns
//! ranking policy.
//!
//! Nothing in this module may compute freshness or rank independently of the
//! shared service -- one plan, one renderer, one answer, so the adapter and
//! the server can never disagree about what was planned.

pub mod delivered;
pub mod golden_rules;
#[cfg(test)]
mod golden_rules_bench;

pub use neurostrata_core::context::freshness;
pub use neurostrata_core::context::model;
#[allow(unused_imports)]
pub use neurostrata_core::context::plan;
#[allow(unused_imports)]
pub use neurostrata_core::context::render;
#[allow(unused_imports)]
pub use neurostrata_core::context::service;
pub use neurostrata_core::context::source;

pub use neurostrata_core::context::render_plan_text;
pub use neurostrata_core::context::Budget;
pub use neurostrata_core::context::ContextService;
pub use neurostrata_core::context::{ContextItem, CONTEXT_PLAN_SCHEMA_VERSION};
#[cfg(test)]
pub use neurostrata_core::context::{ContextRequest, EgressPolicy, SourceIdentity};
