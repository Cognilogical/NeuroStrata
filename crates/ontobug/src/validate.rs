//! SHACL and ShEx validation with [rudof](https://rudof-project.github.io/).
//!
//! The engines run unchanged over rudof's in-memory graph. [`Report`] flattens rudof's
//! validation report into plain strings so callers need not depend on rudof's types.

use crate::error::{Error, Result};
use oxrdf::vocab::{rdf, rdfs};
use oxrdf::{NamedOrBlankNode, Term};
use oxrdfio::{RdfFormat, RdfParser};
use std::collections::{BTreeMap, HashSet};
use std::fmt;

// The rudof SHACL engine types; underlying rudof::ir::IRSchema etc.
use rudof_iri::IriS;
use rudof_rdf::rdf_core::term::Object;
pub use rudof_rdf::rdf_core::RDFFormat;
use rudof_rdf::rdf_impl::{OxigraphInMemory, ReaderMode};
use shacl::ir::IRSchema;
use shacl::rdf::ShaclParser;
use shacl::types::Target;
use shacl::validator::engine::{Engine, NativeEngine, SparqlEngine};
use shacl::validator::processor::ShaclProcessor;
use shacl::validator::report::ValidationReport;
use shacl::validator::ShaclConfig;
pub use shacl::validator::ShaclValidationMode as Mode;
use shex_ast::compact::ShapeMapParser;
use shex_ast::ir::map_state::MapState;
use shex_ast::ir::schema_ir::SchemaIR;
use shex_ast::ir::semantic_actions_registry::SemanticActionsRegistry;
use shex_ast::{ResolveMethod, ShExParser};
use shex_validation::{Validator, ValidatorConfig};

/// One SHACL validation result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// `Violation`, `Warning` or `Info`.
    pub severity: String,
    pub focus: String,
    pub path: Option<String>,
    pub value: Option<String>,
    /// The constraint component, e.g. `sh:MinCountConstraintComponent`.
    pub component: String,
    /// The shape that produced the result.
    pub source: Option<String>,
    pub message: Option<String>,
}

/// The outcome of a SHACL validation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub conforms: bool,
    pub results: Vec<Finding>,
}

impl Report {
    /// Results of severity `Violation`.
    pub fn violations(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.severity == "Violation")
            .count()
    }

    fn from_rudof(r: &ValidationReport) -> Self {
        let mut results: Vec<Finding> = r
            .results()
            .iter()
            .map(|v| {
                let msg = v
                    .message()
                    .iter()
                    .map(|(_, m)| m.clone())
                    .collect::<Vec<_>>();
                Finding {
                    severity: v.severity().to_string(),
                    focus: v.focus_node().to_string(),
                    path: v.path().map(ToString::to_string),
                    value: v.value().map(ToString::to_string),
                    component: v.constraint_component().to_string(),
                    source: v.source().map(ToString::to_string),
                    message: (!msg.is_empty()).then(|| msg.join(" / ")),
                }
            })
            .collect();
        results.sort_by(|a, b| {
            (&a.focus, &a.path, &a.component).cmp(&(&b.focus, &b.path, &b.component))
        });
        Self {
            conforms: r.conforms(),
            results,
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.conforms {
            return writeln!(f, "conforms: yes");
        }
        writeln!(f, "conforms: no ({} results)", self.results.len())?;
        for r in &self.results {
            write!(f, "- {} {}", r.severity, r.focus)?;
            if let Some(p) = &r.path {
                write!(f, " {p}")?;
            }
            if let Some(v) = &r.value {
                write!(f, " = {v}")?;
            }
            writeln!(f)?;
            writeln!(f, "    {}", short(&r.component))?;
            if let Some(m) = &r.message {
                writeln!(f, "    {m}")?;
            }
        }
        Ok(())
    }
}

/// `sh:MinCountConstraintComponent` for the full IRI.
fn short(iri: &str) -> String {
    iri.trim_matches(|c| c == '<' || c == '>')
        .replace("http://www.w3.org/ns/shacl#", "sh:")
}

/// Parse RDF content into an Oxigraph in-memory graph.
fn graph(data: &str, format: &RDFFormat) -> Result<OxigraphInMemory> {
    let data = OxigraphInMemory::from_str(data, format, None, &ReaderMode::Strict)
        .map_err(|e| Error::Validation(format!("data graph: {e}")))?;
    #[cfg(feature = "compile-counter")]
    DATA_PARSED.with(|count| count.set(count.get() + 1));
    Ok(data)
}

#[cfg(feature = "compile-counter")]
thread_local! {
    static SHAPES_COMPILED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DATA_PARSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Data graphs this thread has parsed so far; failed attempts do not count.
#[cfg(feature = "compile-counter")]
pub fn data_graphs_parsed_on_this_thread() -> usize {
    DATA_PARSED.with(std::cell::Cell::get)
}

/// Shapes graphs this thread has compiled so far; failed attempts do not
/// count. Per thread, so tests that run at the same time do not count each
/// other's work.
#[cfg(feature = "compile-counter")]
pub fn shapes_compiled_on_this_thread() -> usize {
    SHAPES_COMPILED.with(std::cell::Cell::get)
}

/// Parses a SHACL shapes graph and compiles it.
pub fn shacl_schema(shapes: &str, format: &RDFFormat) -> Result<IRSchema> {
    let graph = OxigraphInMemory::from_str(shapes, format, None, &ReaderMode::Strict)
        .map_err(|e| Error::Shapes(e.to_string()))?;
    let ast = ShaclParser::new(graph)
        .parse()
        .map_err(|e| Error::Shapes(e.to_string()))?;
    let schema = IRSchema::try_from(ast).map_err(|e| Error::Shapes(e.to_string()))?;
    #[cfg(feature = "compile-counter")]
    SHAPES_COMPILED.with(|count| count.set(count.get() + 1));
    Ok(schema)
}

struct Processor {
    data: OxigraphInMemory,
}

impl ShaclProcessor<OxigraphInMemory> for Processor {
    fn store(&self) -> &OxigraphInMemory {
        &self.data
    }

    fn runner(mode: &Mode, config: &ShaclConfig) -> Box<dyn Engine<OxigraphInMemory>> {
        match mode {
            Mode::Native => Box::new(NativeEngine::new(config.recursion_semantics())),
            Mode::Sparql => Box::new(SparqlEngine::new(config.recursion_semantics())),
        }
    }
}

fn check(data: OxigraphInMemory, schema: &IRSchema, mode: &Mode) -> Result<Report> {
    let report = Processor { data }
        .validate(schema, mode, &ShaclConfig::default())
        .map_err(|e| Error::Validation(e.to_string()))?;
    Ok(Report::from_rudof(&report))
}

/// Validates N-Triples data against N-Triples (or Turtle) shapes.
pub fn shacl(data: &str, shapes: &str, shapes_format: &RDFFormat, mode: &Mode) -> Result<Report> {
    let schema = shacl_schema(shapes, shapes_format)?;
    check(graph(data, &RDFFormat::NTriples)?, &schema, mode)
}

/// Parses and compiles a ShEx schema (ShExC).
pub fn shex_schema(schema: &str, base: &str) -> Result<SchemaIR> {
    let base = IriS::new(base).map_err(|e| Error::Shapes(e.to_string()))?;
    let ast = ShExParser::parse(schema, Some(base.clone()), &base)
        .map_err(|e| Error::Shapes(e.to_string()))?;
    let config = ValidatorConfig::default();
    let mut map_state = MapState::default();
    let registry = SemanticActionsRegistry::default();
    registry.set_map_state(&mut map_state);
    let mut compiler = shex_ast::ir::ast2ir::AST2IR::new(&ResolveMethod::default(), map_state);
    let mut compiled = SchemaIR::new(registry);
    compiler
        .compile(
            &ast,
            &base,
            &Some(base.clone()),
            &mut compiled,
            config.external_resolvers(),
        )
        .map_err(|e| Error::Shapes(e.to_string()))?;
    Ok(compiled)
}

/// One node/shape pair of a ShEx result shape map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShexResult {
    pub node: String,
    pub shape: String,
    pub conformant: bool,
    pub reason: String,
}

/// Validates N-Triples data against a ShExC schema for the nodes of a shape map
/// (compact syntax, e.g. `<http://ex/a>@<http://ex/S>`).
pub fn shex(data: &str, shexc: &str, base: &str, shape_map: &str) -> Result<Vec<ShexResult>> {
    let schema = shex_schema(shexc, base)?;
    let data = graph(data, &RDFFormat::NTriples)?;
    let nodes_pm = Some(data.prefixmap().clone());
    let shapes_pm = Some(schema.prefixmap());
    let map = ShapeMapParser::parse(shape_map, &nodes_pm, &None, &shapes_pm, &None)
        .map_err(|e| Error::Shapes(e.to_string()))?;
    let validator = Validator::new(&schema, &ValidatorConfig::default())
        .map_err(|e| Error::Validation(e.to_string()))?;
    let result = validator
        .validate_shapemap(&map, &data, &schema, &nodes_pm)
        .map_err(|e| Error::Validation(e.to_string()))?;
    let mut out: Vec<ShexResult> = result
        .iter()
        .map(|(node, shape, status)| ShexResult {
            node: node.to_string(),
            shape: shape.to_string(),
            conformant: status.is_conformant(),
            reason: status.reason(),
        })
        .collect();
    out.sort_by(|a, b| (&a.node, &a.shape).cmp(&(&b.node, &b.shape)));
    Ok(out)
}

/// A SHACL shape distilled from a shapes graph: its IRI, optional target class, and the
/// property constraints it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedShaclShape {
    pub shape_iri: String,
    pub target_class: Option<String>,
    pub property_constraints: Vec<ExtractedShaclProperty>,
    pub min_counts: BTreeMap<String, i64>,
    pub max_counts: BTreeMap<String, i64>,
    pub datatypes: BTreeMap<String, String>,
    pub node_kinds: BTreeMap<String, String>,
    pub in_values: BTreeMap<String, Vec<String>>,
    pub messages: BTreeMap<String, String>,
}

/// One property constraint extracted from a SHACL NodeShape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedShaclProperty {
    pub path: String,
    pub min_count: Option<i64>,
    pub max_count: Option<i64>,
    pub datatype: Option<String>,
    pub node_kind: Option<String>,
    pub in_values: Vec<String>,
    pub message: Option<String>,
}

/// Validate data as Turtle against shapes as Turtle.
pub fn shacl_turtle(data_ttl: &str, shapes_ttl: &str, mode: &Mode) -> Result<Report> {
    let schema = shacl_schema(shapes_ttl, &RDFFormat::Turtle)?;
    check(graph(data_ttl, &RDFFormat::Turtle)?, &schema, mode)
}

/// A shapes graph that is parsed and compiled once and used for many checks.
/// Compiling costs far more than checking one small data graph.
pub struct CompiledShapes {
    schema: IRSchema,
    /// The classes the shapes are for, when classes are all they target.
    target_classes: Option<HashSet<String>>,
}

impl CompiledShapes {
    pub fn from_turtle(shapes_ttl: &str) -> Result<Self> {
        let schema = shacl_schema(shapes_ttl, &RDFFormat::Turtle)?;
        let target_classes = schema
            .iter_with_targets()
            .flat_map(|(_, shape)| shape.targets())
            .map(|target| match target {
                Target::Class(Object::Iri(class)) => Some(class.as_str().to_owned()),
                _ => None,
            })
            .collect();
        Ok(Self {
            schema,
            target_classes,
        })
    }
}

/// A data graph that is parsed once and checked against several shapes graphs.
pub struct DataGraph {
    data: OxigraphInMemory,
    /// The IRI objects of its `rdf:type` triples, unless it also declares
    /// subclasses. A blank-node class can't match a `sh:targetClass` IRI.
    classes: Option<HashSet<String>>,
}

impl DataGraph {
    pub fn from_turtle(data_ttl: &str) -> Result<Self> {
        let data = graph(data_ttl, &RDFFormat::Turtle)?;
        let mut classes = Some(HashSet::new());
        for quad in data.quads() {
            if quad.predicate.as_ref() == rdfs::SUB_CLASS_OF {
                classes = None;
                break;
            }
            if let (true, Term::NamedNode(class), Some(classes)) = (
                quad.predicate.as_ref() == rdf::TYPE,
                quad.object,
                classes.as_mut(),
            ) {
                classes.insert(class.into_string());
            }
        }
        Ok(Self { data, classes })
    }

    /// Whether the shapes may have something to check here. No only when no
    /// node is of a class they target; unsure counts as yes.
    pub fn may_be_targeted_by(&self, shapes: &CompiledShapes) -> bool {
        match (&self.classes, &shapes.target_classes) {
            (Some(classes), Some(targets)) => !classes.is_disjoint(targets),
            _ => true,
        }
    }

    pub fn validate(&self, shapes: &CompiledShapes, mode: &Mode) -> Result<Report> {
        Ok(self.validate_if_targeted(shapes, mode)?.unwrap_or(Report {
            conforms: true,
            results: Vec::new(),
        }))
    }

    /// As `validate`, but `None` when the shapes were skipped because nothing
    /// here can be targeted by them. Lets callers and tests see the skip.
    pub fn validate_if_targeted(
        &self,
        shapes: &CompiledShapes,
        mode: &Mode,
    ) -> Result<Option<Report>> {
        if !self.may_be_targeted_by(shapes) {
            return Ok(None);
        }
        // A clone shares the parsed triples.
        check(self.data.clone(), &shapes.schema, mode).map(Some)
    }
}

/// One RDF triple from a parsed Turtle document.
#[derive(Debug, Clone)]
struct Triple {
    subject: String,
    predicate: String,
    object: String,
}

/// Extract SHACL NodeShape definitions from a Turtle shapes graph.
///
/// Parses Turtle via `oxrdfio::RdfParser`, resolves `rdf:first`/`rdf:rest` list
/// chains regardless of triple emission order, and extracts `sh:NodeShape`
/// targetClass, property constraints (`sh:path`, `sh:minCount`, `sh:maxCount`,
/// `sh:datatype`, `sh:nodeKind`, `sh:in`, `sh:message`).
pub fn extract_shacl_shapes(ttl: &str) -> Result<Vec<ExtractedShaclShape>> {
    /// Parse Turtle triples from the given Turtle string.
    fn parse_turtle(ttl: &str) -> Result<Vec<Triple>> {
        let parser = RdfParser::from_format(RdfFormat::Turtle);
        let mut triples = Vec::new();
        for q_result in parser.for_slice(ttl.as_bytes()) {
            let q = q_result.map_err(|e| Error::Shapes(e.to_string()))?;
            let s = match q.subject {
                NamedOrBlankNode::NamedNode(n) => n.as_str().to_owned(),
                NamedOrBlankNode::BlankNode(b) => format!("_:{}", b.as_str()),
            };
            let p = q.predicate.as_str().to_owned();
            let o = match &q.object {
                Term::NamedNode(n) => n.as_str().to_owned(),
                Term::Literal(l) => l.value().to_owned(),
                _ => q.object.to_string(),
            };
            triples.push(Triple {
                subject: s,
                predicate: p,
                object: o,
            });
        }
        Ok(triples)
    }

    /// Group triples by subject IRI.
    fn by_subject(triples: &[Triple]) -> BTreeMap<String, Vec<(String, String)>> {
        let mut by_subj: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for t in triples {
            by_subj
                .entry(t.subject.clone())
                .or_default()
                .push((t.predicate.clone(), t.object.clone()));
        }
        by_subj
    }

    /// Resolve an RDF list (rdf:first / rdf:rest chain) starting from `head`.
    fn resolve_rdf_list(
        by_subj: &BTreeMap<String, Vec<(String, String)>>,
        head: &str,
        first_iri: &str,
        rest_iri: &str,
    ) -> Vec<String> {
        let mut values = Vec::new();
        let mut cur = head.to_string();
        let mut hops = 0usize;
        while !cur.is_empty() && hops < 10_000 {
            let firsts: Option<Vec<String>> = by_subj.get(&cur).map(|v| {
                v.iter()
                    .filter(|(p, _)| p == first_iri)
                    .map(|(_, o)| o.clone())
                    .collect()
            });
            if let Some(firsts) = firsts {
                if let Some(f) = firsts.first() {
                    values.push(f.clone());
                } else {
                    break;
                }
            } else {
                break;
            }
            let rests: Option<Vec<String>> = by_subj.get(&cur).map(|v| {
                v.iter()
                    .filter(|(p, _)| p == rest_iri)
                    .map(|(_, o)| o.clone())
                    .collect()
            });
            if let Some(rests) = rests {
                if let Some(r) = rests.first() {
                    if !r.is_empty() {
                        cur = r.clone();
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
            hops += 1;
        }
        values
    }

    /// Parse `sh:in` values, handling both inline quoted literals/IRI tokens and
    /// rdf:first/rdf:rest list chains anchored at a blank node.
    fn parse_shacl_in_values(input: &str) -> Vec<String> {
        let mut out = Vec::new();
        let chars: Vec<char> = input.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i].is_whitespace() {
                i += 1;
            } else if chars[i] == '"' {
                i += 1;
                let mut val = String::new();
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        val.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    val.push(chars[i]);
                    i += 1;
                }
                out.push(val);
            } else if chars[i] == '<' {
                i += 1;
                let mut val = String::new();
                while i < chars.len() && chars[i] != '>' {
                    val.push(chars[i]);
                    i += 1;
                }
                i += 1;
                out.push(val);
            } else {
                i += 1;
            }
        }
        out
    }

    let triples = parse_turtle(ttl)?;
    let by_subj = by_subject(&triples);

    // IRIs used throughout
    let rdf_type = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    let sh_node_shape = "http://www.w3.org/ns/shacl#NodeShape";
    let sh_target_class = "http://www.w3.org/ns/shacl#targetClass";
    let sh_property = "http://www.w3.org/ns/shacl#property";
    let sh_path = "http://www.w3.org/ns/shacl#path";
    let sh_min_count = "http://www.w3.org/ns/shacl#minCount";
    let sh_max_count = "http://www.w3.org/ns/shacl#maxCount";
    let sh_datatype = "http://www.w3.org/ns/shacl#datatype";
    let sh_node_kind = "http://www.w3.org/ns/shacl#nodeKind";
    let sh_in = "http://www.w3.org/ns/shacl#in";
    let sh_message = "http://www.w3.org/ns/shacl#message";

    // Find sh:NodeShape subjects and build extracted shapes.
    let mut shapes = Vec::new();

    for (subj, subj_triples) in &by_subj {
        // A shape subject is typed as `a sh:NodeShape` (rdf:type object = sh:NodeShape).
        let is_node_shape = subj_triples
            .iter()
            .any(|(p, o)| p == rdf_type && o == sh_node_shape);
        if !is_node_shape {
            continue;
        }

        // Extract targetClass
        let target_class = subj_triples
            .iter()
            .filter(|(p, _)| p == sh_target_class)
            .map(|(_, o)| o.clone())
            .next();

        // Collect property constraints from sh:property blank-node constraints
        let mut property_constraints: Vec<ExtractedShaclProperty> = Vec::new();
        let mut seen_prop_nodes: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();

        for (p, o) in subj_triples {
            if *p != sh_property {
                continue;
            }
            // sh:property may reference either a blank node or a named property
            // shape (IRI); both are keyed in by_subj, so resolve either the same way.
            let o_str: String = o.clone();
            if seen_prop_nodes.contains(&o_str) {
                continue;
            }
            seen_prop_nodes.insert(o_str.clone());
            let mut constraint = ExtractedShaclProperty {
                path: String::new(),
                min_count: None,
                max_count: None,
                datatype: None,
                node_kind: None,
                in_values: Vec::new(),
                message: None,
            };

            let prop_constraints_triples: Vec<(String, String)> =
                by_subj.get(&o_str).cloned().unwrap_or_default();
            for (constr_path, constr_val) in &prop_constraints_triples {
                let p = constr_path.as_str();
                if p == sh_path {
                    constraint.path = constr_val.clone();
                } else if p == sh_min_count {
                    if let Ok(v) = constr_val.parse::<i64>() {
                        constraint.min_count = Some(v);
                    }
                } else if p == sh_max_count {
                    if let Ok(v) = constr_val.parse::<i64>() {
                        constraint.max_count = Some(v);
                    }
                } else if p == sh_datatype {
                    constraint.datatype = Some(constr_val.clone());
                } else if p == sh_node_kind {
                    constraint.node_kind = Some(constr_val.clone());
                } else if p == sh_in {
                    if constr_val.starts_with("_:") {
                        let resolved = resolve_rdf_list(
                            &by_subj,
                            constr_val,
                            "http://www.w3.org/1999/02/22-rdf-syntax-ns#first",
                            "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest",
                        );
                        constraint.in_values = resolved;
                    } else {
                        constraint.in_values = parse_shacl_in_values(constr_val);
                    }
                } else if p == sh_message {
                    constraint.message = Some(constr_val.clone());
                }
            }

            property_constraints.push(constraint);
        }

        shapes.push(ExtractedShaclShape {
            shape_iri: subj.clone(),
            target_class,
            property_constraints,
            min_counts: BTreeMap::new(),
            max_counts: BTreeMap::new(),
            datatypes: BTreeMap::new(),
            node_kinds: BTreeMap::new(),
            in_values: BTreeMap::new(),
            messages: BTreeMap::new(),
        });
    }

    Ok(shapes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EX: &str = "http://example.org/";
    const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
    const SH: &str = "http://www.w3.org/ns/shacl#";

    /// A named-node IRI used as `sh:property` must contribute its constraints.
    /// Regression: named property shapes were skipped, dropping minCount/datatype.
    #[test]
    fn named_node_property_shape_constraints_are_extracted() {
        let ttl = format!(
            "@prefix sh: <{SH}> .\n\
             @prefix ex: <{EX}> .\n\
             @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
             ex:PersonShape a sh:NodeShape ;\n\
                 sh:targetClass ex:Person ;\n\
                 sh:property ex:nameProperty .\n\
             ex:nameProperty a sh:PropertyShape ;\n\
                 sh:path ex:name ;\n\
                 sh:minCount 1 ;\n\
                 sh:datatype xsd:string ."
        );

        let shapes = extract_shacl_shapes(&ttl).expect("parse shapes");
        assert_eq!(shapes.len(), 1, "one NodeShape");
        let shape = &shapes[0];
        assert_eq!(shape.shape_iri, format!("{EX}PersonShape"));
        assert_eq!(shape.property_constraints.len(), 1, "named property kept");
        let prop = &shape.property_constraints[0];
        assert_eq!(prop.path, format!("{EX}name"));
        assert_eq!(prop.min_count, Some(1));
        assert_eq!(prop.datatype.as_deref(), Some(XSD_STRING));
    }

    /// Blank-node property shapes must keep working alongside named nodes.
    #[test]
    fn blank_node_property_shape_constraints_still_extracted() {
        let ttl = format!(
            "@prefix sh: <{SH}> .\n\
             @prefix ex: <{EX}> .\n\
             @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
             ex:PersonShape a sh:NodeShape ;\n\
                 sh:targetClass ex:Person ;\n\
                 sh:property [ sh:path ex:age ; sh:minCount 2 ; sh:datatype xsd:integer ] ."
        );

        let shapes = extract_shacl_shapes(&ttl).expect("parse shapes");
        assert_eq!(shapes.len(), 1, "one NodeShape");
        let prop = &shapes[0].property_constraints[0];
        assert_eq!(prop.path, format!("{EX}age"));
        assert_eq!(prop.min_count, Some(2));
    }

    /// Skipping shapes that target no class in the data must never change an
    /// answer: also for a class reached through a subclass, and for shapes
    /// that find their nodes another way.
    #[test]
    fn compiled_shapes_answer_the_same_when_nothing_is_targeted() {
        let prefixes = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             @prefix ex: <http://example.org/> .\n";
        // Named, because an unnamed property gets a new id on every parse.
        let name = "sh:property ex:P . ex:P sh:path ex:name ; sh:minCount 1 .";
        let shapes = [
            format!("{prefixes}ex:S a sh:NodeShape ; sh:targetClass ex:Person ; {name}"),
            format!("{prefixes}ex:S a sh:NodeShape ; sh:targetNode ex:a ; {name}"),
            format!("{prefixes}ex:S a sh:NodeShape ; sh:targetSubjectsOf ex:age ; {name}"),
            format!("{prefixes}ex:S a sh:PropertyShape ; sh:path ex:name ; sh:minCount 1 ."),
            format!(
                "{prefixes}ex:S a sh:NodeShape ; sh:targetClass ex:Person ; \
                 sh:targetNode ex:a ; {name}"
            ),
        ];
        let data = [
            "ex:a a ex:Person .",
            "ex:a a ex:Robot ; ex:age 3 .",
            "ex:a a ex:Student . ex:Student rdfs:subClassOf ex:Person .",
        ];
        let mut conforming = Vec::new();
        let mut skipped = Vec::new();
        for shapes in &shapes {
            let compiled = CompiledShapes::from_turtle(shapes).expect("shapes compile");
            for data in data {
                let data = format!("{prefixes}{data}");
                let always_run = shacl_turtle(&data, shapes, &Mode::Native).expect("validates");
                let graph = DataGraph::from_turtle(&data).expect("data parses");
                let report = graph.validate(&compiled, &Mode::Native).expect("validates");
                assert_eq!(report, always_run, "{shapes}\n{data}");
                conforming.push(report.conforms);
                let checked = graph
                    .validate_if_targeted(&compiled, &Mode::Native)
                    .expect("validates");
                skipped.push(checked.is_none());
            }
        }
        let expected = [
            [false, true, false],
            [false, false, false],
            [true, false, true],
            [true, true, true],
            [false, false, false],
        ];
        assert_eq!(conforming, expected.concat());
        // Skipped: a class target with no node of that class, and shapes with
        // no target at all. Never when the data declares a subclass, and never
        // when a class target sits beside a target of another kind.
        let expected_skips = [
            [false, true, false],
            [false, false, false],
            [false, false, false],
            [true, true, false],
            [false, false, false],
        ];
        assert_eq!(skipped, expected_skips.concat());
    }

    /// The skip rule reads only `sh:targetClass` IRIs; every other target kind
    /// falls to its catch-all and means "never skip". Pin the kinds the test
    /// above does not reach, one row each: implicit class, objects-of, where.
    #[test]
    fn shapes_with_other_target_kinds_are_never_skipped() {
        let prefixes = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             @prefix ex: <http://example.org/> .\n";
        let name = "sh:property ex:P . ex:P sh:path ex:name ; sh:minCount 1 .";
        type Case = (
            &'static str,
            String,
            fn(&shacl::ir::IRTarget) -> bool,
            [(&'static str, bool); 2],
        );
        let cases: [Case; 3] = [
            (
                "implicit class",
                format!("{prefixes}ex:S a sh:NodeShape, rdfs:Class ; {name}"),
                |target| matches!(target, Target::ImplicitClass(_)),
                [("ex:a a ex:S .", false), ("ex:a a ex:Robot .", true)],
            ),
            (
                "objects of",
                format!("{prefixes}ex:S a sh:NodeShape ; sh:targetObjectsOf ex:knows ; {name}"),
                |target| matches!(target, Target::ObjectsOf(_)),
                [
                    ("ex:x a ex:Robot ; ex:knows ex:a .", false),
                    ("ex:x a ex:Robot .", true),
                ],
            ),
            (
                "where",
                format!(
                    "{prefixes}ex:S a sh:NodeShape ; sh:targetWhere ex:W ; {name}\n\
                     ex:W a sh:NodeShape ; sh:class ex:Robot ."
                ),
                |target| matches!(target, Target::Where(_)),
                [("ex:a a ex:Robot .", false), ("ex:a a ex:Person .", true)],
            ),
        ];
        for (kind, shapes, has_kind, data) in &cases {
            let compiled = CompiledShapes::from_turtle(shapes).expect("shapes compile");
            let has_kind = compiled
                .schema
                .iter_with_targets()
                .flat_map(|(_, shape)| shape.targets())
                .any(has_kind);
            assert!(has_kind, "{kind}: target kind not parsed");
            assert_eq!(compiled.target_classes, None, "{kind}: classes only?");
            for (data, conforms) in data {
                let data = format!("{prefixes}{data}");
                let always_run = shacl_turtle(&data, shapes, &Mode::Native).expect("validates");
                let graph = DataGraph::from_turtle(&data).expect("data parses");
                let checked = graph
                    .validate_if_targeted(&compiled, &Mode::Native)
                    .expect("validates");
                let report = checked.unwrap_or_else(|| panic!("{kind}: skipped\n{data}"));
                assert_eq!(report, always_run, "{kind}\n{data}");
                assert_eq!(report.conforms, *conforms, "{kind}\n{data}");
            }
        }
    }

    const NT_SHAPES: &str = "\
        <http://example.org/S> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#NodeShape> .\n\
        <http://example.org/S> <http://www.w3.org/ns/shacl#targetClass> <http://example.org/Person> .\n\
        <http://example.org/S> <http://www.w3.org/ns/shacl#property> <http://example.org/P> .\n\
        <http://example.org/P> <http://www.w3.org/ns/shacl#path> <http://example.org/name> .\n\
        <http://example.org/P> <http://www.w3.org/ns/shacl#minCount> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n";
    const NT_PERSON: &str =
        "<http://example.org/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .\n";
    const NT_NAME: &str = "<http://example.org/a> <http://example.org/name> \"Ada\" .\n";

    /// `shacl` as it was before `check` was split out: the always-run
    /// reference for N-Triples data.
    fn shacl_reference(data: &str, shapes: &str, shapes_format: &RDFFormat) -> Result<Report> {
        let schema = shacl_schema(shapes, shapes_format)?;
        let report = Processor {
            data: graph(data, &RDFFormat::NTriples)?,
        }
        .validate(&schema, &Mode::Native, &ShaclConfig::default())
        .map_err(|e| Error::Validation(e.to_string()))?;
        Ok(Report::from_rudof(&report))
    }

    /// The N-Triples entry point answers as the reference does: for data that
    /// conforms, data that does not, and data or shapes that do not parse.
    #[test]
    fn shacl_on_n_triples_answers_as_the_reference_does() {
        let conforming = format!("{NT_PERSON}{NT_NAME}");
        // Expected: Some((conforms, results)) for a report, None for an error.
        let cases = [
            (conforming.as_str(), NT_SHAPES, Some((true, 0))),
            (NT_PERSON, NT_SHAPES, Some((false, 1))),
            ("not n-triples", NT_SHAPES, None),
            (NT_PERSON, "not n-triples", None),
        ];
        for (data, shapes, expected) in cases {
            let answer = shacl(data, shapes, &RDFFormat::NTriples, &Mode::Native);
            let reference = shacl_reference(data, shapes, &RDFFormat::NTriples);
            match (&answer, &reference, expected) {
                (Ok(answer), Ok(reference), Some((conforms, results))) => {
                    assert_eq!(answer.conforms, conforms, "{data}");
                    assert_eq!(answer.results.len(), results, "{answer:?}");
                    assert_eq!(answer, reference, "{data}");
                }
                (Err(answer), Err(reference), None) => {
                    assert_eq!(answer.to_string(), reference.to_string(), "{data}");
                }
                _ => panic!("{data}\n{shapes}\n{answer:?}\n{reference:?}"),
            }
        }
    }
}
