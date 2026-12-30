//! The SHACL shapes shipped in the binary, compiled once and run over one
//! data graph at a time.

use std::sync::OnceLock;

use ontobug::validate::{CompiledShapes, DataGraph, Mode, Report};

static EMBEDDED_SHAPES: &[(&str, &str)] = &[
    (
        "memory-shapes.v1.ttl",
        include_str!("../schemas/shacl/memory-shapes.v1.ttl"),
    ),
    ("fact.ttl", include_str!("../schemas/shacl/fact.ttl")),
    ("rule.ttl", include_str!("../schemas/shacl/rule.ttl")),
    (
        "attempt-shapes.v1.ttl",
        include_str!("../schemas/shacl/attempt-shapes.v1.ttl"),
    ),
    (
        "edge-shapes.v1.ttl",
        include_str!("../schemas/shacl/edge-shapes.v1.ttl"),
    ),
    (
        "topology-shapes.v1.ttl",
        include_str!("../schemas/shacl/topology-shapes.v1.ttl"),
    ),
    (
        "mesh-record-shapes.v1.ttl",
        include_str!("../schemas/shacl/mesh-record-shapes.v1.ttl"),
    ),
    (
        "multimodal-shapes.v1.ttl",
        include_str!("../schemas/shacl/multimodal-shapes.v1.ttl"),
    ),
];

pub fn embedded_ttl_shapes() -> &'static [(&'static str, &'static str)] {
    EMBEDDED_SHAPES
}

type CompiledShape = Result<CompiledShapes, String>;

/// The embedded shapes, compiled once per process. They never change, and
/// compiling them for every memory made a check of a whole namespace take
/// minutes.
///
/// One answer changes with this. The trigger property of a procedure has two
/// untagged `sh:message` values, and the parser keeps one of them in no set
/// order. It shows when a procedure's trigger is missing or not a string. When
/// it is missing, the procedure gets one or two trigger violations once merged
/// with the hand-written check in `validate_memory`. When it is not a string,
/// it always gets two, and only the text varies. The pick is now fixed for the
/// process; before, it was picked again for each memory.
fn compiled_embedded_shapes() -> &'static [(&'static str, CompiledShape)] {
    static COMPILED: OnceLock<Vec<(&'static str, CompiledShape)>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        embedded_ttl_shapes()
            .iter()
            .map(|(name, content)| {
                // A failure here means the shipped schemas drifted from strict
                // W3C SHACL-Core compliance.
                let shapes = CompiledShapes::from_turtle(content).map_err(|e| e.to_string());
                if shapes.is_err() {
                    tracing::warn!(shape = %name, "embedded SHACL shape failed to parse");
                }
                (*name, shapes)
            })
            .collect()
    })
}

pub fn parse_embedded_shapes() -> usize {
    compiled_embedded_shapes()
        .iter()
        .filter(|(_, shapes)| shapes.is_ok())
        .count()
}

/// One shapes graph's report. `Ok(None)` means it was skipped because no
/// node in the data can be targeted by it.
pub(super) type ShapesCheck = Result<Option<Report>, String>;

/// Check one Turtle data graph against every embedded shapes graph, in order.
/// The data is parsed once. A shapes graph that cannot be checked reports its
/// error under its own name.
pub(super) fn check_embedded_shapes(data_ttl: &str) -> Vec<(&'static str, ShapesCheck)> {
    let data = DataGraph::from_turtle(data_ttl).map_err(|e| e.to_string());
    compiled_embedded_shapes()
        .iter()
        .map(|(name, shapes)| {
            let checked = match (shapes, &data) {
                (Err(e), _) | (_, Err(e)) => Err(e.clone()),
                (Ok(shapes), Ok(data)) => data
                    .validate_if_targeted(shapes, &Mode::Native)
                    .map_err(|e| e.to_string()),
            };
            (*name, checked)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_embedded_shapes_returns_count() {
        assert!(
            parse_embedded_shapes() > 0,
            "embedded SHACL .ttl shapes must parse"
        );
    }

    #[test]
    fn embedded_shape_inventory_is_exactly_eight() {
        assert_eq!(embedded_ttl_shapes().len(), 8);
        assert_eq!(parse_embedded_shapes(), 8);
    }

    #[test]
    fn the_shapes_are_compiled_once() {
        assert!(std::ptr::eq(
            compiled_embedded_shapes(),
            compiled_embedded_shapes()
        ));
    }
}
