//! ShEx fixture behaviour pins for the rudof family.
//!
//! Stage 1 of the Dependabot programme for upstream issue #616 moves the
//! root lock to shex_ast 0.3.42, shex_validation 0.3.42, and rudof_iri
//! 0.3.44. Validation failure reasons are user-visible (they surface
//! verbatim in `ShaclViolation.why` via `validate_shex_with_ontobug`),
//! and rudof reworked how those reasons are built between 0.3.39 and
//! 0.3.42, so this test pins the behaviour the bump is judged against:
//! for each fixture, the verdict and the full reason string produced by
//! `ontobug::validate::shex`.
//!
//! The expectations below were captured by executing this test against
//! the from-pin versions (shex 0.3.39, rudof_iri 0.3.43); the first executed
//! CI run of this test is the capture of record; the expectations below
//! are that capture, corrected into the test by a follow-up commit whose
//! own CI run discharges them green at the same from-pin versions. Fixture inputs are the Stage 0 fixture set of the programme
//! (15 cases: the `NoMatchReason` failure classes of shex_validation, a
//! conformant case, adjacent validator-error paths, and the non-ASCII
//! length-facet pair).

use ontobug::validate::shex;

const BASE: &str = "http://example.org/";
const SHAPE_MAP: &str = "<http://example.org/a>@<http://example.org/S>";
const NODE: &str = "http://example.org/a";
const SHAPE: &str = "http://example.org/S";

struct Fixture {
    id: &'static str,
    schema: &'static str,
    data: &'static str,
    conformant: bool,
    reason: &'static str,
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        id: "F01",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:name xsd:string }
"#,
        data: r#"<http://example.org/a> <http://example.org/name> "Alice" .
"#,
        conformant: true,
        reason: "Shape passed <http://example.org/a>@ex:S",
    },
    Fixture {
        id: "F02",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:age xsd:integer }
"#,
        data: r#"<http://example.org/a> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#string> .
"#,
        conformant: false,
        reason: "Datatype error on node ex:a for property ex:age: found xsd:string, expected xsd:integer, lexical form \"30\"",
    },
    Fixture {
        id: "F03",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:knows IRI }
"#,
        data: r#"<http://example.org/a> <http://example.org/knows> "Bob" .
"#,
        conformant: false,
        reason: "Condition failed on node ex:a for property ex:knows: NodeKind error: NodeKind IRI but found \"Bob\"",
    },
    Fixture {
        id: "F04",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:status [ ex:Active ex:Retired ] }
"#,
        data: r#"<http://example.org/a> <http://example.org/status> <http://example.org/Pending> .
"#,
        conformant: false,
        reason: "Condition failed on node ex:a for property ex:status: Value http://example.org/Pending not in [ex:Active ex:Retired ]",
    },
    Fixture {
        id: "F05",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:code xsd:string /^[A-Z]+$/ }
"#,
        data: r#"<http://example.org/a> <http://example.org/code> "abc123" .
"#,
        conformant: false,
        reason: "Condition failed on node ex:a for property ex:code: Pattern error: Error matching /^[A-Z]+$/ with abc123",
    },
    Fixture {
        id: "F06",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:score xsd:integer MinInclusive 10 }
"#,
        data: r#"<http://example.org/a> <http://example.org/score> "5"^^<http://www.w3.org/2001/XMLSchema#integer> .
"#,
        conformant: false,
        reason: "Condition failed on node ex:a for property ex:score: MinInclusive error: NumericValue of \"5\"^^xsd:integer = 5 doesn't match minInclusive of 10",
    },
    Fixture {
        id: "F07",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:name xsd:string ; ex:email xsd:string }
"#,
        data: r#"<http://example.org/a> <http://example.org/name> "Alice" .
"#,
        conformant: false,
        reason: "Shape ex:S failed for node <http://example.org/a>: no candidates matched the expression\n└── Candidate [<http://example.org/name> \"Alice\"] rejected: predicate <http://example.org/email> required cardinality {1, 1} but got 0",
    },
    Fixture {
        id: "F08",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:tag xsd:string ? }
"#,
        data: r#"<http://example.org/a> <http://example.org/tag> "x" .
<http://example.org/a> <http://example.org/tag> "y" .
"#,
        conformant: false,
        reason: "Shape ex:S failed for node <http://example.org/a>: no candidates matched the expression\n└── Candidate [<http://example.org/tag> \"x\", <http://example.org/tag> \"y\"] rejected: predicate <http://example.org/tag> required cardinality ? but got 2",
    },
    Fixture {
        id: "F09",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ( ex:a xsd:string | ex:b xsd:string ) + }
"#,
        data: r#"<http://example.org/a> <http://example.org/c> "z" .
"#,
        conformant: false,
        reason: "No candidates to match. Missing: [<http://example.org/a>, <http://example.org/b>]",
    },
    Fixture {
        id: "F10",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S CLOSED { ex:name xsd:string }
"#,
        data: r#"<http://example.org/a> <http://example.org/name> "Alice" .
<http://example.org/a> <http://example.org/extra> "e" .
"#,
        conformant: false,
        reason: "Closed shape but found extra properties\n├── Allowed properties: <http://example.org/name>\n└── Extra properties found: <http://example.org/extra>",
    },
    Fixture {
        id: "F11",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S NOT { ex:banned . }
"#,
        data: r#"<http://example.org/a> <http://example.org/banned> "x" .
"#,
        conformant: false,
        reason: "Not NOT ( {ex:banned .}): failed for node <http://example.org/a>\n└── Reference to  {ex:banned .} passes node <http://example.org/a>",
    },
    Fixture {
        id: "F12",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S ( { ex:a xsd:string } OR { ex:b xsd:string } )
"#,
        data: r#"<http://example.org/a> <http://example.org/c> "z" .
"#,
        conformant: false,
        reason: "OR error: all branches failed for node <http://example.org/a>\n├── Branch 1:\n│   └── Reference to  {ex:a xsd:string} fails for node <http://example.org/a>\n│       └── No candidates to match. Missing: [<http://example.org/a>]\n└── Branch 2:\n    └── Reference to  {ex:b xsd:string} fails for node <http://example.org/a>\n        └── No candidates to match. Missing: [<http://example.org/b>]",
    },
    Fixture {
        id: "F13",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:friend @ex:T }
ex:T { ex:name xsd:string }
"#,
        data: r#"<http://example.org/a> <http://example.org/friend> <http://example.org/b> .
<http://example.org/b> <http://example.org/name> "42"^^<http://www.w3.org/2001/XMLSchema#integer> .
"#,
        conformant: false,
        reason: "Shape ex:S failed for node <http://example.org/a>\n└── References failed:\n    └── Predicate <http://example.org/friend> -> <http://example.org/b> as ex:T\n        └── Shape ex:T failed for node <http://example.org/b>: no candidates matched the expression\n            └── Condition failed for predicate <http://example.org/name> on node \"42\"^^<http://www.w3.org/2001/XMLSchema#integer>: Datatype error: found <http://www.w3.org/2001/XMLSchema#integer>, expected <http://www.w3.org/2001/XMLSchema#string>, lexical form \"42\"^^<http://www.w3.org/2001/XMLSchema#integer>",
    },
    Fixture {
        id: "F14",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:label xsd:string MinLength 3 }
"#,
        data: r#"<http://example.org/a> <http://example.org/label> "éé" .
"#,
        conformant: false,
        reason: "Condition failed on node ex:a for property ex:label: MinLength error: MinLength of \"éé\" = 2 doesn't match 3",
    },
    Fixture {
        id: "F15",
        schema: r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:label xsd:string MaxLength 3 }
"#,
        data: r#"<http://example.org/a> <http://example.org/label> "éé" .
"#,
        conformant: true,
        reason: "Shape passed <http://example.org/a>@ex:S",
    }
];

/// The triples inside a `Candidate [...]` listing are a set: the engine
/// enumerates them in hash order, which varies between processes (the
/// F08 capture run and its discharge run listed the same two triples in
/// opposite orders). Sort that one segment on both sides so the pin
/// stays exact about everything else — verdict, failure class, counts,
/// and wording.
fn normalize_candidate_order(reason: &str) -> String {
    let Some(start) = reason.find("Candidate [") else {
        return reason.to_string();
    };
    let inner_start = start + "Candidate [".len();
    let Some(end_rel) = reason[inner_start..].find(']') else {
        return reason.to_string();
    };
    let inner = &reason[inner_start..inner_start + end_rel];
    if inner.is_empty() {
        return reason.to_string();
    }
    let mut items: Vec<&str> = inner.split(", ").collect();
    items.sort_unstable();
    format!(
        "{}Candidate [{}]{}",
        &reason[..start],
        items.join(", "),
        &reason[inner_start + end_rel + 1..]
    )
}

fn check(fx: &Fixture) {
    let results = shex(fx.data, fx.schema, BASE, SHAPE_MAP)
        .unwrap_or_else(|e| panic!("fixture {}: validation errored: {e}", fx.id));
    assert_eq!(
        results.len(),
        1,
        "fixture {}: expected exactly one result, got {results:?}",
        fx.id
    );
    let r = &results[0];
    let executed = format!(
        "{} | {} | {} | {:?}",
        r.node,
        r.shape,
        r.conformant,
        normalize_candidate_order(&r.reason)
    );
    let expected = format!(
        "{} | {} | {} | {:?}",
        NODE,
        SHAPE,
        fx.conformant,
        normalize_candidate_order(fx.reason)
    );
    assert_eq!(executed, expected, "fixture {}", fx.id);
}

#[test]
fn f01_shex_fixture() {
    check(&FIXTURES[0]);
}

#[test]
fn f02_shex_fixture() {
    check(&FIXTURES[1]);
}

#[test]
fn f03_shex_fixture() {
    check(&FIXTURES[2]);
}

#[test]
fn f04_shex_fixture() {
    check(&FIXTURES[3]);
}

#[test]
fn f05_shex_fixture() {
    check(&FIXTURES[4]);
}

#[test]
fn f06_shex_fixture() {
    check(&FIXTURES[5]);
}

#[test]
fn f07_shex_fixture() {
    check(&FIXTURES[6]);
}

#[test]
fn f08_shex_fixture() {
    check(&FIXTURES[7]);
}

#[test]
fn f09_shex_fixture() {
    check(&FIXTURES[8]);
}

#[test]
fn f10_shex_fixture() {
    check(&FIXTURES[9]);
}

#[test]
fn f11_shex_fixture() {
    check(&FIXTURES[10]);
}

#[test]
fn f12_shex_fixture() {
    check(&FIXTURES[11]);
}

#[test]
fn f13_shex_fixture() {
    check(&FIXTURES[12]);
}

#[test]
fn f14_shex_fixture() {
    check(&FIXTURES[13]);
}

#[test]
fn f15_shex_fixture() {
    check(&FIXTURES[14]);
}
