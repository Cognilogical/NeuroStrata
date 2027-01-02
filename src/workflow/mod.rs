//! Pluggable Workflow/Lifecycle State Machine & Connector Interface.
//!
//! Decouples workspace identity, state receipts, changed-surface detection,
//! and lifecycle trigger installation from hardcoded Git commands.

pub mod connector;
pub mod machine;

pub use connector::resolve_workflow_connector;
pub use machine::{WORKFLOW_TABLE, WorkflowEvent, WorkflowStage, evaluate_workflow_transition};
