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
//! own CI run discharges them green at the same from-pin versions.
//!
//! A third commit updates thirteen expectations to the strings executed
//! at the to-pin versions (shex 0.3.42, rudof_iri 0.3.44): rudof PR #968
//! reworded the failure reasons (the new strings carry ShExPath naming,
//! e.g. `(at @ex:S~ex:age)`). No verdict and no failure classification
//! changed; each updated string is dispositioned against the programme's
//! pre-registered acceptance boundary in the Stage 1 record of the #616
//! upgrade programme. Fixture inputs are the Stage 0 fixture set of the programme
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
        reason: "ex:a does not conform to ex:S: property ex:age: Datatype error: found xsd:string, expected xsd:integer, lexical form \"30\" (at @ex:S~ex:age)",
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
        reason: "ex:a does not conform to ex:S: property ex:knows value \"Bob\": NodeKind error: NodeKind IRI but found \"Bob\" (at @ex:S~ex:knows)",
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
        reason: "ex:a does not conform to ex:S: property ex:status value ex:Pending: Value http://example.org/Pending not in [ex:Active ex:Retired ] (at @ex:S~ex:status)",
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
        reason: "ex:a does not conform to ex:S: property ex:code value \"abc123\": Pattern error: Error matching /^[A-Z]+$/ with abc123 (at @ex:S~ex:code)",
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
        reason: "ex:a does not conform to ex:S: property ex:score value \"5\"^^xsd:integer: MinInclusive error: NumericValue of \"5\"^^xsd:integer = 5 doesn't match minInclusive of 10 (at @ex:S~ex:score)",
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
        reason: "ex:a does not conform to ex:S: property ex:email: expected exactly 1 value, found 0 (at @ex:S~ex:email)",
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
        reason: "ex:a does not conform to ex:S: property ex:tag: expected at most 1 value, found 2 (at @ex:S~ex:tag)",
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
        reason: "ex:a does not conform to ex:S\n├── property ex:a: expected exactly 1 value, found 0 (at @ex:S~ex:a)\n└── property ex:b: expected exactly 1 value, found 0 (at @ex:S~ex:b)",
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
        reason: "Closed shape ex:S does not allow ex:extra (allowed: ex:name)",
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
        reason: "ex:a conforms to NOT ( {ex:banned .}), which a NOT forbids: Reference to  {ex:banned .} passes node ex:a",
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
        reason: "ex:a does not conform to any branch of the OR\n├── branch 0 (@ex:S/shapeExprs/*[0])\n│   └── property ex:a: expected exactly 1 value, found 0 (at @ex:S/shapeExprs/*[0]~ex:a)\n└── branch 1 (@ex:S/shapeExprs/*[1])\n    └── property ex:b: expected exactly 1 value, found 0 (at @ex:S/shapeExprs/*[1]~ex:b)",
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
        reason: "ex:a does not conform to ex:S\n└── property ex:friend value ex:b does not conform to ex:T\n    └── property ex:name: Datatype error: found xsd:integer, expected xsd:string, lexical form \"42\"^^xsd:integer (at @ex:T~ex:name)",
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
        reason: "ex:a does not conform to ex:S: property ex:label value \"éé\": MinLength error: MinLength of \"éé\" = 2 doesn't match 3 (at @ex:S~ex:label)",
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
    },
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
