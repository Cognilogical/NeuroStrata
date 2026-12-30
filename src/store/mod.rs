pub mod ladybug;
pub mod ontology_catalog;
pub(crate) mod wal_accounting;
pub(crate) mod wal_header;

/// Compile-only probe of the `crate::store::ladybug` surface, from outside
/// that module so privacy and the re-exports are what it checks.
#[cfg(test)]
mod ladybug_api_probe;

pub use self::ladybug::{LadybugStore, reserve_normative_and_expansion_slots};
