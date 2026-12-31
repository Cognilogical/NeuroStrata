/// Normalize a raw domain or tag into a lowercase-kebab slug token.
/// Returns None when nothing usable remains.
use serde_json::Value;

pub fn normalize_domain_slug(raw: &str) -> Option<String> {
    let mut slug = String::with_capacity(raw.len());
    let mut separator_pending = false;
    for ch in raw.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            // A separator is only written once an alphanumeric follows it, so
            // leading and trailing runs never reach the slug.
            if separator_pending && !slug.is_empty() {
                slug.push('-');
            }
            separator_pending = false;
            slug.push(ch);
        } else {
            separator_pending = true;
        }
    }
    if slug.is_empty() { None } else { Some(slug) }
}

/// The normalized slug of a metadata object's `domain` field.
/// Returns None when the field is absent, is not a string, or does not normalize.
pub fn domain_key(metadata: &serde_json::Value) -> Option<String> {
    metadata
        .get("domain")
        .and_then(|value| value.as_str())
        .and_then(normalize_domain_slug)
}

/// All normalized slugs for a metadata object's `domain` field, which may be
/// a string or an array of strings (F9).
pub fn domain_keys(metadata: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    match metadata.get("domain") {
        Some(Value::String(s)) => {
            if let Some(k) = normalize_domain_slug(s) {
                out.push(k);
            }
        }
        Some(Value::Array(arr)) => {
            for v in arr {
                if let Some(s) = v.as_str()
                    && let Some(k) = normalize_domain_slug(s)
                    && !out.contains(&k)
                {
                    out.push(k);
                }
            }
        }
        _ => {}
    }
    out
}

/// The DR-1 namespace cap: 1 to 64 ASCII characters.
pub const MAX_NAMESPACE_CHARS: usize = 64;

/// The DR-2 bare-id cap: 1 to 128 ASCII characters.
pub const MAX_ID_CHARS: usize = 128;

/// The separator between a namespace and the path it qualifies.
pub const NAMESPACE_SEPARATOR: &str = "::";

/// A namespace or id refused by the shared DR-1/DR-2 rules.
///
/// The payload names the rejected value and the rule it broke; `Display`
/// renders the `ERROR [NAMESPACE]: …` / `ERROR [ID]: …` shape every entry
/// point surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    Namespace(String),
    Id(String),
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ValidationError::Namespace(detail) => write!(f, "ERROR [NAMESPACE]: {detail}"),
            ValidationError::Id(detail) => write!(f, "ERROR [ID]: {detail}"),
        }
    }
}

impl std::error::Error for ValidationError {}

fn namespace_rule_reason(ns: &str) -> Option<String> {
    let len = ns.chars().count();
    if !(1..=MAX_NAMESPACE_CHARS).contains(&len) {
        return Some(format!(
            "must be 1 to {MAX_NAMESPACE_CHARS} characters (got {len})"
        ));
    }
    if !ns.is_ascii() {
        return Some("must contain only ASCII characters".to_string());
    }
    // DR-1: characters from [A-Za-z0-9._-], leading dot prohibited. A leading
    // dot would read as a path step; `:` stays banned so `<ns>::<id>` splits
    // unambiguously.
    let first = ns.chars().next().expect("length checked above");
    if first == '.' {
        return Some("must not start with '.'".to_string());
    }
    if let Some(ch) = ns
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
    {
        return Some(format!(
            "contains disallowed character {:?}; allowed: A-Z a-z 0-9 . _ -",
            ch
        ));
    }
    None
}

/// Validate a namespace under DR-1: 1 to 64 ASCII characters from
/// `[A-Za-z0-9._-]`, and must not start with `.`. `:` is banned so a
/// `<namespace>::<path>` id always splits unambiguously.
pub fn validate_namespace(ns: &str) -> Result<(), ValidationError> {
    match namespace_rule_reason(ns) {
        None => Ok(()),
        Some(reason) => Err(ValidationError::Namespace(format!(
            "'{}' is not a valid namespace: {reason}",
            ns.escape_debug()
        ))),
    }
}

/// A JSON value's shape, for a typed refusal that names what arrived.
fn json_shape(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// The caller's optional `namespace` argument, validated before any store or
/// connector access.
///
/// An absent argument keeps the surface's documented `default`. A present
/// string is checked unchanged by [`validate_namespace`]: argument syntax is
/// not laundered through `trim`, so an explicit empty or padded value is a
/// refused address rather than a silent default. Any other JSON shape is a
/// typed `ERROR [NAMESPACE]` refusal, not an absent argument.
pub fn optional_namespace_arg<'a>(
    args: &'a Value,
    default: &'a str,
) -> Result<&'a str, ValidationError> {
    match args.get("namespace") {
        None => Ok(default),
        Some(Value::String(raw)) => {
            validate_namespace(raw)?;
            Ok(raw)
        }
        Some(other) => Err(ValidationError::Namespace(format!(
            "'namespace' must be a string, got {}",
            json_shape(other)
        ))),
    }
}

fn bare_id_rule_reason(id: &str) -> Option<String> {
    let len = id.chars().count();
    if !(1..=MAX_ID_CHARS).contains(&len) {
        return Some(format!(
            "must be 1 to {MAX_ID_CHARS} characters (got {len})"
        ));
    }
    if let Some(ch) = id
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-')))
    {
        return Some(format!(
            "contains disallowed character {:?}; allowed: A-Z a-z 0-9 . _ : -",
            ch
        ));
    }
    None
}

/// Validate an id under DR-2.
///
/// A bare id is 1 to 128 ASCII characters from `[A-Za-z0-9._:-]`. A qualified
/// id `<namespace>::<path>` validates compositely: the prefix is 1 to 64
/// characters under DR-1, the path is non-empty, and the path carries no
/// quotes, backslashes or control characters. The 128-character cap applies to
/// a bare id only: a qualified id is bounded by its DR-1 prefix and its
/// non-empty path, so a long file path behind a `::` stays addressable.
/// Spaces and `/` stay legal in the path, as file paths need them.
pub fn validate_id(id: &str) -> Result<(), ValidationError> {
    if let Some(pos) = id.find(NAMESPACE_SEPARATOR) {
        let (prefix, qualified) = id.split_at(pos);
        let path = &qualified[NAMESPACE_SEPARATOR.len()..];
        if let Some(reason) = namespace_rule_reason(prefix) {
            return Err(ValidationError::Id(format!(
                "'{}' is not a valid qualified id: namespace prefix '{}' {reason}",
                id.escape_debug(),
                prefix.escape_debug()
            )));
        }
        if path.is_empty() {
            return Err(ValidationError::Id(format!(
                "'{}' is not a valid qualified id: the path after '{}' must be non-empty",
                id.escape_debug(),
                NAMESPACE_SEPARATOR
            )));
        }
        if path
            .chars()
            .any(|c| matches!(c, '\'' | '"' | '\\') || c.is_control())
        {
            return Err(ValidationError::Id(format!(
                "'{}' is not a valid qualified id: the path must not contain quotes, backslashes or control characters",
                id.escape_debug()
            )));
        }
        return Ok(());
    }
    match bare_id_rule_reason(id) {
        None => Ok(()),
        Some(reason) => Err(ValidationError::Id(format!(
            "'{}' is not a valid id: {reason}",
            id.escape_debug()
        ))),
    }
}

/// Shape of a namespace persisted by an older release. Colon-bearing names
/// remain discoverable when read from an already-written root marker or an
/// existing row. Otherwise this follows DR-1 literally: leading `-` and `_`
/// are allowed, only a leading `.` is prohibited. New writes use
/// `validate_namespace`; this helper never launders a caller argument.
pub fn validate_namespace_legacy(ns: &str) -> Result<(), ValidationError> {
    let invalid = (|| {
        let len = ns.chars().count();
        if !(1..=MAX_NAMESPACE_CHARS).contains(&len) {
            return Some(format!(
                "must be 1 to {MAX_NAMESPACE_CHARS} characters (got {len})"
            ));
        }
        if !ns.is_ascii() {
            return Some("must contain only ASCII characters".to_string());
        }
        let first = ns.chars().next().expect("length checked above");
        if first == '.' {
            return Some("must not start with '.'".to_string());
        }
        ns.chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ':')))
            .map(|ch| format!("contains disallowed character {ch:?}"))
    })();
    match invalid {
        None => Ok(()),
        Some(reason) => Err(ValidationError::Namespace(format!(
            "'{}' is not a legacy namespace: {reason}",
            ns.escape_debug()
        ))),
    }
}

/// A bare id that earlier releases wrote as a relative or absolute file
/// path. It must contain a path separator, stay inside DR-2's cap, and avoid
/// the characters a qualified path forbids. The leaf may be any non-empty
/// path step except `.` and `..`: older stores hold extensionless files
/// (`src/Makefile`) and extensions longer than the guard once assumed, and a
/// false refusal strands a row its owner can no longer address. Whitespace is
/// refused in every form, including non-ASCII, because no stored path shape
/// legitimately carries it and it hides an address from equality checks.
fn is_legacy_file_path_id(id: &str) -> bool {
    if id.is_empty() || id.chars().count() > MAX_ID_CHARS || !id.contains('/') {
        return false;
    }
    if id.contains(':')
        || id
            .chars()
            .any(|c| matches!(c, '\'' | '"' | '\\') || c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let leaf = id.rsplit('/').next().unwrap_or("");
    !leaf.is_empty() && leaf != "." && leaf != ".."
}

/// A bare id an earlier release wrote with the historical `file:` prefix in
/// front of a path. Only the prefix is peeled; the rest must be a valid
/// legacy path under the same cap. Reads accept the spelling, writes never
/// mint a new one.
fn is_historical_file_prefixed_id(id: &str) -> bool {
    if id.chars().count() > MAX_ID_CHARS {
        return false;
    }
    id.strip_prefix("file:")
        .map(is_legacy_file_path_id)
        .unwrap_or(false)
}

/// The caller-facing read gate. Strict DR-2 ids pass, and so do bare file
/// path ids that earlier releases persisted (reads and updates of those rows
/// must keep working), the historical `file:<path>` spelling, and the narrow
/// pre-DR-2 tilde taxonomy spelling. Qualified ids are unchanged: their paths
/// already allow `/` and spaces, and their prefixes still obey DR-1.
pub fn validate_id_for_read(id: &str) -> Result<(), ValidationError> {
    match validate_id(id) {
        Ok(()) => Ok(()),
        Err(err) => {
            if is_legacy_file_path_id(id)
                || is_historical_file_prefixed_id(id)
                || is_legacy_taxonomy_row_id(id)
            {
                Ok(())
            } else {
                let reason = err.to_string();
                let reason = reason
                    .split_once(" is not a valid qualified id: ")
                    .or_else(|| reason.split_once(" is not a valid id: "))
                    .map(|(_, r)| r)
                    .unwrap_or("it does not satisfy DR-2");
                Err(ValidationError::Id(format!(
                    "'{}' is not a valid id for read: {reason}",
                    id.escape_debug()
                )))
            }
        }
    }
}

/// A qualified id names the namespace that owns its row. Applying this at
/// address lookups and writes stops an id from being stored or mutated in a
/// namespace its prefix contradicts, regardless of whether a row exists.
pub fn validate_id_for_namespace(id: &str, namespace: &str) -> Result<(), ValidationError> {
    if let Some(pos) = id.find(NAMESPACE_SEPARATOR) {
        let prefix = &id[..pos];
        if !prefix.eq_ignore_ascii_case(namespace) {
            return Err(ValidationError::Id(format!(
                "'{}' names namespace '{}' but the row belongs to '{}'",
                id.escape_debug(),
                prefix.escape_debug(),
                namespace.escape_debug()
            )));
        }
    }
    Ok(())
}

/// Re-spell a qualified id's namespace prefix with the exact stored namespace.
///
/// Ownership is still checked case-insensitively: a prefix that names another
/// namespace is refused rather than rewritten. Bare ids have no prefix and are
/// returned unchanged, so legacy file-path spellings keep their identity.
pub fn canonicalize_id_for_namespace(id: &str, namespace: &str) -> Result<String, ValidationError> {
    validate_id_for_namespace(id, namespace)?;
    match id.find(NAMESPACE_SEPARATOR) {
        Some(pos) => {
            let path = &id[pos + NAMESPACE_SEPARATOR.len()..];
            Ok(format!("{namespace}{NAMESPACE_SEPARATOR}{path}"))
        }
        None => Ok(id.to_string()),
    }
}

/// Reserved marker for content-addressed physical ids minted by
/// [`generated_id`]. A literal id that starts with it is escaped into the hash
/// input, so a generated id can never alias a caller-chosen literal id.
pub const GENERATED_ID_PREFIX: &str = "genid1-";

const GENERATED_ID_DOMAIN: &str = "neurostrata.generated-id.v1";

/// Return a deterministic physical id for a composed logical key.
///
/// `raw` is the readable spelling callers already used (and may have persisted).
/// When it is a valid bare DR-2 id it is returned byte-identical, so existing
/// rows keep their identity. Otherwise `parts` — an unambiguous tuple such as
/// `["twin", namespace, twin_id, version, suffix]` or
/// `["data_pool", namespace, connector_id, pool_id]` — is length-prefixed and
/// SHA-256 hashed into a bounded id under [`GENERATED_ID_PREFIX`]. The tuple is
/// the hash input, not `raw`, so two different tuples cannot collide merely by
/// moving characters across separators.
///
/// The raw path stays bare: a candidate carrying `::` is hashed because its
/// prefix would name a namespace other than the row's. The reserved prefix
/// keeps a minted id from colliding with a literal id, and a literal that
/// claims the prefix is escaped into a distinct hash input.
pub fn generated_id(raw: &str, parts: &[&str]) -> String {
    let raw_is_bare_and_bounded =
        raw.chars().count() <= MAX_ID_CHARS && !raw.contains(NAMESPACE_SEPARATOR);
    let raw_is_valid = raw_is_bare_and_bounded && validate_id(raw).is_ok();
    if raw_is_valid && !raw.starts_with(GENERATED_ID_PREFIX) {
        return raw.to_string();
    }
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hash_component(&mut hasher, GENERATED_ID_DOMAIN);
    if raw_is_valid {
        // Legal but inside the reserved namespace: hash the literal under a
        // distinct marker so it cannot equal the fallback minted for `parts`.
        hash_component(&mut hasher, "literal");
        hash_component(&mut hasher, raw);
    } else {
        hash_component(&mut hasher, "tuple");
        for part in parts {
            hash_component(&mut hasher, part);
        }
    }
    format!("{GENERATED_ID_PREFIX}{}", hex::encode(hasher.finalize()))
}

fn hash_component(hasher: &mut sha2::Sha256, component: &str) {
    use sha2::Digest;
    hasher.update((component.len() as u64).to_le_bytes());
    hasher.update(component.as_bytes());
}

/// Walk the namespace token a pre-DR-2 taxonomy row id carries.
///
/// That token used `[A-Za-z0-9_~-]`, where `~hh` escaped one non-charset byte
/// and a single closing `~` could follow the escape (`~hh~`). The walk is
/// strict: every `~` must open an escape or close one that was just consumed,
/// and the token must contain at least one escape. This accepts `~2e`, `~2e~`,
/// adjacent escapes (`~2e~2e`), and a closing tilde between them
/// (`~2e~~2e~`), while rejecting a stray `~`, `~zz`, and any character outside
/// the token set.
fn legacy_namespace_token_is_valid(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    let mut escapes = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'~' => {
                if i + 2 >= bytes.len()
                    || !bytes[i + 1].is_ascii_hexdigit()
                    || !bytes[i + 2].is_ascii_hexdigit()
                {
                    return false;
                }
                escapes += 1;
                i += 3;
                // A closing `~` may follow the escape, unless the bytes there
                // open another escape (then the tilde belongs to that one).
                let opens_escape = i + 2 < bytes.len()
                    && bytes[i] == b'~'
                    && bytes[i + 1].is_ascii_hexdigit()
                    && bytes[i + 2].is_ascii_hexdigit();
                if i < bytes.len() && bytes[i] == b'~' && !opens_escape {
                    i += 1;
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' => i += 1,
            _ => return false,
        }
    }
    escapes > 0
}

/// A taxonomy row id written before the namespace token became DR-2 clean.
///
/// Those releases escaped namespace characters as `~xx` (single tilde, e.g.
/// `team~2eproj`) or `~xx~`; `~` is outside DR-2, so such a row cannot be
/// re-minted today, but it still exists and must be retirable. Only the exact
/// historical structure is accepted, so no other `~`-bearing address can slip
/// through the read bridge:
///
/// - `thesis-<token>--v<digits>`
/// - `concept-<token>--<slug>-v<digits>`
///
/// A token is walked byte by byte (see `legacy_namespace_token_is_valid`);
/// a concept slug is lowercase kebab. The whole id is ASCII, within the DR-2
/// cap, and uses only `[A-Za-z0-9_~-]`. No `::` is allowed: this is a bare
/// address only.
pub fn is_legacy_taxonomy_row_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_ID_CHARS || !id.is_ascii() {
        return false;
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'~' | b'-'))
    {
        return false;
    }
    if let Some(rest) = id.strip_prefix("thesis-") {
        let Some((token, version)) = rest.rsplit_once("--v") else {
            return false;
        };
        return !token.is_empty()
            && !version.is_empty()
            && version.bytes().all(|b| b.is_ascii_digit())
            && legacy_namespace_token_is_valid(token);
    }
    if let Some(rest) = id.strip_prefix("concept-") {
        let Some((token, tail)) = rest.rsplit_once("--") else {
            return false;
        };
        let Some((slug, version)) = tail.rsplit_once("-v") else {
            return false;
        };
        return !token.is_empty()
            && !slug.is_empty()
            && !version.is_empty()
            && version.bytes().all(|b| b.is_ascii_digit())
            && slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && legacy_namespace_token_is_valid(token);
    }
    false
}

/// Whether a page fell back from the asked domains: it shows a row of none
/// of them. A store that chose no rows by domain but shows only rows of the
/// asked domains did not fall back.
pub fn page_fell_back(asked: &[String], rows: &[crate::traits::SearchResult]) -> bool {
    // A domain that did not normalize asked for nothing to fall back from.
    !asked.is_empty()
        && rows.iter().any(|r| {
            !domain_keys(&r.payload.metadata)
                .iter()
                .any(|k| asked.contains(k))
        })
}

// The module sits above the public handlers it exercises; moving them above
// it would churn far more than this lint is worth.
#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    #[test]
    fn a_page_falls_back_only_when_it_shows_a_row_of_another_domain() {
        let row = |domain: &str| crate::traits::SearchResult {
            id: domain.to_string(),
            score: 0.0,
            payload: crate::traits::MemoryPayload {
                content: String::new(),
                user_id: String::new(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: serde_json::json!({ "domain": domain }),
            },
            evidence: None,
        };
        let asked = vec!["release-flow".to_string()];
        let own = vec![row("release-flow"), row("release-flow")];
        assert!(!page_fell_back(&asked, &own));
        let mixed = vec![row("release-flow"), row("billing")];
        assert!(page_fell_back(&asked, &mixed));
        assert!(!page_fell_back(&[], &mixed));
    }

    use super::*;

    #[test]
    fn a_domain_normalizes_to_a_lowercase_kebab_slug() {
        assert_eq!(
            normalize_domain_slug("Database Access").as_deref(),
            Some("database-access")
        );
        assert_eq!(
            normalize_domain_slug("database_access").as_deref(),
            Some("database-access")
        );
        assert_eq!(
            normalize_domain_slug("database-access").as_deref(),
            Some("database-access")
        );
        assert_eq!(normalize_domain_slug("  Auth  ").as_deref(), Some("auth"));
        assert_eq!(
            normalize_domain_slug("eu-west-1 VPC").as_deref(),
            Some("eu-west-1-vpc")
        );
        assert_eq!(normalize_domain_slug("mTLS").as_deref(), Some("mtls"));
    }

    #[test]
    fn a_domain_that_normalizes_to_nothing_is_none() {
        assert_eq!(normalize_domain_slug("!!!").as_deref(), None);
        assert_eq!(normalize_domain_slug("   ").as_deref(), None);
        assert_eq!(normalize_domain_slug("").as_deref(), None);
    }

    #[test]
    fn a_non_string_domain_is_never_guessed() {
        assert_eq!(domain_key(&serde_json::json!({})), None);
        assert_eq!(domain_key(&serde_json::json!({"domain": 42})), None);
        assert_eq!(
            domain_key(&serde_json::json!({"domain": {"slug": "auth"}})),
            None
        );
        assert_eq!(
            domain_key(&serde_json::json!({"domain": "Database Access"})).as_deref(),
            Some("database-access")
        );
    }

    #[test]
    fn valid_namespaces_accepted() {
        let longest = "n".repeat(64);
        // DR-1 is literal: leading '-' and '_' are ordinary characters; only
        // a leading '.' is prohibited.
        for ok in [
            "a",
            "A1_b.c-d",
            "global",
            "NeuroStrata",
            "-abc",
            "_abc",
            "-",
            "_",
            "--help",
            longest.as_str(),
        ] {
            assert!(validate_namespace(ok).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn invalid_namespaces_rejected() {
        for bad in [
            "",
            " ",
            &"n".repeat(65),
            ".abc",
            "a:b",
            "team:proj",
            "a b",
            "a/b",
            "a\\b",
            "é",
            "a$b",
            "a\nb",
        ] {
            let err = validate_namespace(bad).expect_err(bad);
            assert!(
                err.to_string().starts_with("ERROR [NAMESPACE]:"),
                "{bad:?}: {err}"
            );
        }
        let too_long = "n".repeat(65);
        let err = validate_namespace(&too_long).expect_err("65 chars must be refused");
        assert!(err.to_string().contains("64"), "{err}");
    }

    #[test]
    fn valid_ids_accepted() {
        let longest = "i".repeat(128);
        let longest_qualified = format!("probe::{}", "i".repeat(121));
        let long_qualified_path = format!("probe::{}", "docs/nested/".repeat(64));
        let very_long_qualified_path = format!("probe::{}", "i".repeat(500));
        for ok in [
            "a",
            "memory-1",
            "550e8400-e29b-41d4-a716-446655440000",
            "a:b",
            longest.as_str(),
            "probe::src/a.rs",
            "probe::src/with space.rs",
            "probe::generation::src/a.rs",
            longest_qualified.as_str(),
            long_qualified_path.as_str(),
            very_long_qualified_path.as_str(),
        ] {
            assert!(validate_id(ok).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn invalid_ids_rejected() {
        let too_long = "i".repeat(129);
        for bad in [
            "",
            too_long.as_str(),
            "a b",
            "a/b",
            "a~b",
            "a$b",
            "é",
            "a\nb",
            "::src/a.rs",
            "probe::",
            "bad/ns::src/a.rs",
            "team:proj::src/a.rs",
            "probe::src/a'b.rs",
            "probe::src/a\"b.rs",
            "probe::src/a\\b.rs",
            "probe::src/a\nb.rs",
        ] {
            let err = validate_id(bad).expect_err(bad);
            assert!(err.to_string().starts_with("ERROR [ID]:"), "{bad:?}: {err}");
        }
        let err = validate_id(&too_long).expect_err("129 chars must be refused");
        assert!(err.to_string().contains("128"), "{err}");
    }

    #[test]
    fn generated_ids_preserve_valid_raw_spellings_byte_identically() {
        let twin = "twin-boiler-room-v2-abcdef123456";
        assert_eq!(
            generated_id(twin, &["twin", "ops", "boiler-room", "2", "abcdef123456"]),
            twin
        );
        let pool = "__data_pool__:ops:memory_pool:retired_pool";
        assert_eq!(
            generated_id(pool, &["data_pool", "ops", "memory_pool", "retired_pool"]),
            pool
        );
    }

    #[test]
    fn generated_ids_hash_invalid_and_overlong_spellings_into_bounded_dr2_ids() {
        let overlong = "t".repeat(MAX_ID_CHARS + 1);
        let cases = [
            (
                "twin-boiler room-v2-abc",
                vec!["twin", "ops", "boiler room", "2"],
            ),
            (
                "__data_pool__:ops:memory_pool:sales/eu",
                vec!["data_pool", "ops", "memory_pool", "sales/eu"],
            ),
            (overlong.as_str(), vec!["twin", "ops", "too-long"]),
        ];
        for (raw, parts) in cases {
            let id = generated_id(raw, &parts);
            assert!(id.starts_with(GENERATED_ID_PREFIX), "{id}");
            assert!(validate_id(&id).is_ok(), "{id}");
            assert!(id.chars().count() <= MAX_ID_CHARS, "{id}");
        }
    }

    #[test]
    fn generated_ids_are_deterministic_and_distinct_tuple_components_cannot_collide() {
        let left = generated_id("same invalid raw", &["data_pool", "ops", "sales", "eu"]);
        let same = generated_id("same invalid raw", &["data_pool", "ops", "sales", "eu"]);
        let moved_separator =
            generated_id("same invalid raw", &["data_pool", "ops", "sale", "seu"]);
        let other_namespace =
            generated_id("same invalid raw", &["data_pool", "other", "sales", "eu"]);
        assert_eq!(left, same);
        assert_ne!(left, moved_separator);
        assert_ne!(left, other_namespace);
    }

    #[test]
    fn generated_ids_cannot_alias_a_literal_id_claiming_the_reserved_prefix() {
        let parts = ["data_pool", "ops", "memory_pool", "sales/eu"];
        let minted = generated_id("__data_pool__:ops:memory_pool:sales/eu", &parts);
        assert!(minted.starts_with(GENERATED_ID_PREFIX));
        let escaped = generated_id(&minted, &parts);
        assert_ne!(escaped, minted);
        assert!(validate_id(&escaped).is_ok(), "{escaped}");
    }

    #[test]
    fn read_validators_enforce_the_same_dr1_dr2_rules_as_writes() {
        // Issue #412: a name refused at one surface is refused at all of them.
        // Caller-facing reads now share `validate_namespace` with writes; the
        // only read-side tolerance is for ids already persisted as file paths.
        for bad in ["", "team:proj", "a b", "a/b", "a\\b", "é", "a\nb"] {
            assert!(validate_namespace(bad).is_err(), "write accepted {bad:?}");
        }
        for bad in [
            "",
            "a b",
            "a/b",
            "file:src/lib.rs",
            "a~b",
            "a$b",
            "é",
            "a\nb",
        ] {
            assert!(validate_id(bad).is_err(), "write accepted {bad:?}");
            // The read bridge now accepts `a/b` and `file:src/lib.rs`, but a
            // value with no path separator, whitespace, or a hostile character
            // stays refused on both surfaces.
            if matches!(bad, "a/b" | "file:src/lib.rs") {
                assert!(
                    validate_id_for_read(bad).is_ok(),
                    "read must accept the legacy path spelling {bad:?}"
                );
            } else {
                assert!(validate_id_for_read(bad).is_err(), "read accepted {bad:?}");
            }
        }
        // The 128-character cap is a bare-id rule: a long qualified path is a
        // spec-valid address on both the write and read surfaces.
        let long_qualified = format!("probe::{}", "i".repeat(4_000));
        assert!(validate_id(&long_qualified).is_ok(), "{long_qualified:?}");
        assert!(
            validate_id_for_read(&long_qualified).is_ok(),
            "{long_qualified:?}"
        );
        // A long bare id stays refused, and the read gate does not launder it.
        let long_bare = "i".repeat(4_000);
        assert!(validate_id(&long_bare).is_err());
        assert!(validate_id_for_read(&long_bare).is_err());
    }

    #[test]
    fn legacy_qualified_ids_and_valid_namespaces_stay_addressable_on_read() {
        for ok in ["a", "A1_b.c-d", "global", "NeuroStrata"] {
            assert!(validate_namespace(ok).is_ok(), "{ok:?}");
        }
        // A qualified id's path keeps its slash and spaces; that shape is
        // valid under DR-2 and must survive the read-side gate unchanged.
        for ok in [
            "a",
            "memory-1",
            "a:b",
            "probe::src/a.rs",
            "probe::src/with space.rs",
            "probe::generation::src/a.rs",
        ] {
            assert!(validate_id(ok).is_ok(), "{ok:?}");
            assert!(validate_id_for_read(ok).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn qualified_ids_validate_compositively() {
        assert!(validate_id("probe::src/a.rs").is_ok());
        assert!(validate_id("probe::generation::src/a.rs").is_ok());
        // No whole-address cap: DR-1 bounds the prefix, the path only has to
        // be non-empty and free of quotes, backslashes and control characters.
        assert!(
            validate_id(&format!("probe::{}", "i".repeat(500))).is_ok(),
            "a long qualified path must stay addressable"
        );
        assert!(
            validate_id(&format!("probe::{}", "docs/".repeat(1_024))).is_ok(),
            "a deeply nested qualified path must stay addressable"
        );
        // A long bare id is the shape the 128-character cap still governs.
        let err = validate_id(&"i".repeat(129)).expect_err("a long bare id must be refused");
        assert!(err.to_string().contains("128"), "{err}");
        let err = validate_id("bad/ns::src/a.rs").expect_err("bad prefix must be refused");
        assert!(err.to_string().contains("namespace prefix"), "{err}");
        let err = validate_id("probe::").expect_err("empty path must be refused");
        assert!(err.to_string().contains("non-empty"), "{err}");
        for (bad, needle) in [
            ("probe::src/a'b.rs", "quotes"),
            ("probe::src/a\"b.rs", "quotes"),
            ("probe::src/a\\b.rs", "quotes, backslashes or control"),
            ("probe::src/a\nb.rs", "quotes, backslashes or control"),
            ("probe::src/a\u{7f}b.rs", "quotes, backslashes or control"),
        ] {
            let err = validate_id(bad).expect_err(bad);
            assert!(err.to_string().contains(needle), "{bad:?}: {err}");
        }
    }

    #[test]
    fn legacy_namespace_shape_keeps_colon_bearing_markers_readable() {
        // A stored marker must survive an upgrade; a caller must not be able
        // to address the same colon spelling on the write or resolve surface.
        // Leading '-'/'_' are DR-1-valid and therefore legacy-valid too.
        for ok in [
            "team:proj",
            "a:b",
            "example-project",
            "a",
            "-x",
            "--help",
            "_x",
        ] {
            assert!(validate_namespace_legacy(ok).is_ok(), "{ok:?}");
        }
        for bad in ["", ".x", "a b", "a/b", "é"] {
            assert!(validate_namespace_legacy(bad).is_err(), "{bad:?}");
            assert!(validate_namespace(bad).is_err(), "{bad:?}");
        }
        assert!(validate_namespace("team:proj").is_err());
    }

    #[test]
    fn read_gate_keeps_the_specific_qualified_id_reason() {
        // The read bridge only widens bare file paths; a malformed qualified
        // id is still refused with the rule it broke, not a generic DR-2 line.
        let err = validate_id_for_read("bad/ns::src/a.rs")
            .expect_err("an illegal namespace prefix must be refused");
        assert!(err.to_string().contains("namespace prefix"), "{err}");
        let err =
            validate_id_for_read("probe::").expect_err("an empty qualified path must be refused");
        assert!(err.to_string().contains("non-empty"), "{err}");
    }

    #[test]
    fn legacy_bare_file_path_ids_stay_readable_but_not_writable() {
        for path in ["src/lib.rs", "/abs/a.rs", "./README.md", "docs/a/b.md"] {
            assert!(
                validate_id(path).is_err(),
                "write must stay strict: {path:?}"
            );
            assert!(
                validate_id_for_read(path).is_ok(),
                "read must accept {path:?}"
            );
        }
        // Older stores hold extensionless files, long extensions, and
        // non-ASCII names. A read bridge that refused them would strand the
        // rows; a write bridge still refuses every one of them.
        for path in [
            "src/Makefile",
            "src/a.superlongextension",
            "src/naïve.rs",
            "docs/日本語.md",
        ] {
            assert!(
                validate_id(path).is_err(),
                "write must stay strict: {path:?}"
            );
            assert!(
                validate_id_for_read(path).is_ok(),
                "read must accept {path:?}"
            );
        }
        for bad in [
            "a b",
            "a\\b",
            "src/a'.rs",
            "src/",
            "src/.",
            "src/..",
            "src/a b.rs",
            "src/a\u{a0}b.rs",
        ] {
            assert!(
                validate_id_for_read(bad).is_err(),
                "read must refuse {bad:?}"
            );
        }
    }

    #[test]
    fn historical_file_prefixed_ids_are_read_only() {
        for ok in ["file:src/lib.rs", "file:/abs/a.rs", "file:docs/a/b.md"] {
            assert!(validate_id(ok).is_err(), "write must stay strict: {ok:?}");
            assert!(validate_id_for_read(ok).is_ok(), "read must accept {ok:?}");
        }
        for bad in [
            "file:src/",
            "file:a b",
            "file:src/a b.rs",
            "file:src/a\\b.rs",
            "file:src/a:b.rs",
            "file:src/a'.rs",
        ] {
            assert!(
                validate_id_for_read(bad).is_err(),
                "read must refuse {bad:?}"
            );
        }
        // `file:` alone is an ordinary DR-2 bare id (colon is allowed there);
        // it is not a historical path and stays writable on its own terms.
        assert!(validate_id("file:").is_ok());
        let too_long = format!("file:src/{}", "a".repeat(130));
        assert!(
            validate_id_for_read(&too_long).is_err(),
            "the whole prefixed id stays inside the cap"
        );
    }

    #[test]
    fn only_narrow_legacy_taxonomy_ids_are_recognized() {
        for ok in [
            "thesis-team~2eproj--v1",
            "concept-team~2eproj--slug-v1",
            "thesis-team~2e~proj--v1",
            "concept-a~2d~b--core-v7",
        ] {
            assert!(is_legacy_taxonomy_row_id(ok), "{ok:?}");
            assert!(validate_id(ok).is_err(), "write must stay strict: {ok:?}");
            assert!(
                validate_id_for_read(ok).is_ok(),
                "read must accept the legacy taxonomy row: {ok:?}"
            );
        }
        // Boundary forms the token walk must keep: a closing tilde between
        // adjacent escapes, and a trailing hyphen in the namespace token.
        for ok in [
            "thesis-a~2e~2eb--v1",
            "thesis-a~2e---v1",
            "thesis-a~2e~~2e~--v1",
            "concept-a~2e-b--a1-v2",
        ] {
            assert!(is_legacy_taxonomy_row_id(ok), "{ok:?}");
            assert!(validate_id(ok).is_err(), "write must stay strict: {ok:?}");
            assert!(
                validate_id_for_read(ok).is_ok(),
                "read must accept the legacy taxonomy row: {ok:?}"
            );
        }
        for bad in [
            "thesis-team.proj--v1",
            "concept-team.proj--slug-v1",
            "rule-team~2eproj",
            "fact-team~2eproj",
            "thesis-team~zzproj--v1",
            "thesis-team~2eproj::x",
            "thesis-team~2e proj--v1",
            "thesis-team~2e'proj--v1",
            // Gemini Stage 1 findings: no other `~`-bearing spelling may be
            // laundered by the read bridge.
            "thesis-team~2e$bad--v1",
            "thesis-team~2e/bad--v1",
            "thesis-team~2e-b~zz--v1",
            "thesis-team~2eproj",
            "thesis-team~2eé--v1",
            "concept-team~2eproj--Slug-v1",
        ] {
            assert!(!is_legacy_taxonomy_row_id(bad), "{bad:?}");
        }
        let too_long = format!("thesis-{}~2e-v1", "a".repeat(130));
        assert!(!is_legacy_taxonomy_row_id(&too_long));
        for bad in [
            "thesis-team~zzproj--v1",
            "thesis-team~2e proj--v1",
            "thesis-team~2e$bad--v1",
        ] {
            assert!(!is_legacy_taxonomy_row_id(bad), "{bad:?}");
            assert!(validate_id_for_read(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn canonicalization_replaces_only_the_owned_prefix() {
        assert_eq!(
            canonicalize_id_for_namespace("Team.Proj::src/a.rs", "team.proj").unwrap(),
            "team.proj::src/a.rs"
        );
        assert_eq!(
            canonicalize_id_for_namespace("probe::src/a.rs", "probe").unwrap(),
            "probe::src/a.rs"
        );
        assert_eq!(
            canonicalize_id_for_namespace("bare-id", "probe").unwrap(),
            "bare-id"
        );
        let err = canonicalize_id_for_namespace("other::src/a.rs", "probe")
            .expect_err("a foreign prefix must not be rewritten");
        assert!(err.to_string().contains("names namespace"), "{err}");
    }

    #[test]
    fn a_qualified_id_must_name_the_namespace_that_owns_the_row() {
        assert!(validate_id_for_namespace("probe::src/a.rs", "probe").is_ok());
        assert!(validate_id_for_namespace("a", "probe").is_ok());
        let err = validate_id_for_namespace("other::src/a.rs", "probe")
            .expect_err("a foreign prefix must be refused");
        assert!(err.to_string().contains("names namespace"), "{err}");
    }

    #[test]
    fn test_f16_compute_facets_and_predicates() {
        // Nested rule enforcement
        let meta = serde_json::json!({"enforcement": "ENFORCED"});
        assert!(compute_facets("rule", &meta).contains(&"enforced-rule".to_string()));
        // Flat rule_kind
        let meta2 = serde_json::json!({"rule_kind": "required"});
        assert!(compute_facets("rule", &meta2).contains(&"enforced-rule".to_string()));
        // Fact attempt failed nested
        let meta3 = serde_json::json!({"attempt": {"outcome": "failed"}});
        assert!(compute_facets("fact", &meta3).contains(&"failed-attempt".to_string()));
        // Flat attempt_status failed
        let meta4 = serde_json::json!({"attempt_status": "failed"});
        assert!(compute_facets("fact", &meta4).contains(&"failed-attempt".to_string()));
        // Fact decision nested
        let meta5 = serde_json::json!({"decision": {"status":"accepted"}});
        assert!(compute_facets("fact", &meta5).contains(&"architecture-decision".to_string()));
        // Flat decision_type
        let meta6 = serde_json::json!({"decision_type": "architecture"});
        assert!(compute_facets("fact", &meta6).contains(&"architecture-decision".to_string()));
        // Manual facets preserved
        let meta7 = serde_json::json!({"facets": ["manual-facet"]});
        assert!(compute_facets("rule", &meta7).contains(&"manual-facet".to_string()));
        assert!(compute_facets("rule", &meta7).contains(&"manual-facet".to_string()));
    }

    #[test]
    fn test_bitemporal_facet_materialization_and_retraction() {
        let mut meta = serde_json::json!({"enforcement": "ENFORCED"});
        materialize_facets_bitemporal("rule", &mut meta, 100);
        let facets = meta.get("facets").unwrap().as_array().unwrap();
        assert!(
            facets
                .iter()
                .any(|v| v.as_str().unwrap() == "enforced-rule")
        );
        let bt = meta.get("facets_bitemporal").unwrap().as_array().unwrap();
        assert!(bt.len() == 1);
        let entry: serde_json::Value = bt[0].clone();
        assert_eq!(
            entry.get("facet").unwrap().as_str().unwrap(),
            "enforced-rule"
        );
        assert!(entry.get("inferred").unwrap().as_bool().unwrap());
        assert!(entry.get("valid_to").unwrap().is_null());
        assert_eq!(entry.get("valid_from").unwrap().as_i64().unwrap(), 100);

        // Remove enforcement and re-run at now+10
        meta.as_object_mut().unwrap().remove("enforcement");
        materialize_facets_bitemporal("rule", &mut meta, 110);
        let bt2 = meta.get("facets_bitemporal").unwrap().as_array().unwrap();
        assert_eq!(bt2.len(), 1);
        let entry2: serde_json::Value = bt2[0].clone();
        assert_eq!(entry2.get("valid_to").unwrap().as_i64().unwrap(), 110);
        let facets2 = meta.get("facets").unwrap().as_array().unwrap();
        assert!(
            !facets2
                .iter()
                .any(|v| v.as_str().unwrap() == "enforced-rule")
        );

        // Manual facets should remain
        meta.as_object_mut().unwrap().insert(
            "facets".to_string(),
            serde_json::Value::Array(vec![serde_json::Value::String("manual".to_string())]),
        );
        meta.as_object_mut().unwrap().remove("enforcement");
        materialize_facets_bitemporal("rule", &mut meta, 120);
        let facets3 = meta.get("facets").unwrap().as_array().unwrap();
        assert!(facets3.iter().any(|v| v.as_str().unwrap() == "manual"));

        // Retract inferred facets
        meta.as_object_mut().unwrap().insert(
            "enforcement".to_string(),
            serde_json::Value::String("ENFORCED".to_string()),
        );
        materialize_facets_bitemporal("rule", &mut meta, 125);
        retract_inferred_facets(&mut meta, 130);
        let bt3 = meta.get("facets_bitemporal").unwrap().as_array().unwrap();
        assert!(
            bt3.iter()
                .all(|v| v.get("valid_to").unwrap().as_i64().is_some())
        );
        assert_eq!(
            bt3.last().unwrap().get("valid_to").unwrap().as_i64(),
            Some(130)
        );
    }

    #[test]
    fn test_f10_detect_conflicts_contradictory_and_near_duplicate() {
        use crate::traits::{MemoryPayload, SearchResult};
        fn make(id: &str, mem_type: &str, content: &str, meta: serde_json::Value) -> SearchResult {
            SearchResult {
                id: id.to_string(),
                score: 1.0,
                payload: MemoryPayload {
                    content: content.to_string(),
                    user_id: "u".to_string(),
                    memory_type: mem_type.to_string(),
                    agent_name: None,
                    location: "test".to_string(),
                    location_lines: "1".to_string(),
                    metadata: meta,
                },
                evidence: None,
            }
        }
        // (a) Contradictory pair on same location
        let a = make(
            "a1",
            "rule",
            "must use TLS",
            serde_json::json!({"location":"loc1","enforcement":"ENFORCED"}),
        );
        let b = make(
            "b1",
            "rule",
            "must not use TLS",
            serde_json::json!({"location":"loc1","enforcement":"NOT_ENFORCED"}),
        );
        let conflicts = detect_conflicts(&[a, b]);
        assert!(!conflicts.is_empty());
        // (b) Near-duplicate non-conflict (same polarity, not contradictory)
        let c = make(
            "c1",
            "rule",
            "always validate tokens",
            serde_json::json!({"location":"loc2","enforcement":"ENFORCED"}),
        );
        let d = make(
            "d1",
            "rule",
            "always validate tokens on ingress",
            serde_json::json!({"location":"loc2","enforcement":"ENFORCED"}),
        );
        let conflicts2 = detect_conflicts(&[c, d]);
        assert!(conflicts2.is_empty());
        // (c) Word-boundary: node/note/notification/canonical don't trigger "no" or "not"
        let e = make(
            "e1",
            "rule",
            "notification canonical",
            serde_json::json!({"location":"loc3"}),
        );
        let f = make(
            "f1",
            "rule",
            "node note notification",
            serde_json::json!({"location":"loc3"}),
        );
        let conflicts3 = detect_conflicts(&[e, f]);
        assert!(conflicts3.is_empty());
        // (d) Expired and archived rows are ignored
        let g = make(
            "g1",
            "rule",
            "old rule",
            serde_json::json!({"location":"loc4","valid_to":0,"archived":true}),
        );
        let h = make(
            "h1",
            "rule",
            "new rule",
            serde_json::json!({"location":"loc4","enforcement":"ENFORCED","valid_to":9999999999_i64}),
        );
        let conflicts4 = detect_conflicts(&[g, h]);
        assert!(conflicts4.is_empty());
        // (e) Unrelated rules sharing broad file location but no topic overlap -> no conflict
        let mut r1 = make(
            "r1",
            "rule",
            "Never use docker containers",
            serde_json::json!({"location":"AGENTS.md"}),
        );
        r1.payload.location = "AGENTS.md".to_string();
        let mut r2 = make(
            "r2",
            "rule",
            "Always use absolute file paths",
            serde_json::json!({"location":"AGENTS.md"}),
        );
        r2.payload.location = "AGENTS.md".to_string();
        assert!(detect_conflicts(&[r1, r2]).is_empty());
        // Unrelated rules sharing broad topology anchor (component+target_system) but no topic overlap -> no conflict
        let u1 = make(
            "u1",
            "rule",
            "Never expose internal tokens",
            serde_json::json!({"topology":{"component":"server","target_system":"mcp"}}),
        );
        let u2 = make(
            "u2",
            "rule",
            "Always validate JSON schema inputs",
            serde_json::json!({"topology":{"component":"server","target_system":"mcp"}}),
        );
        assert!(detect_conflicts(&[u1, u2]).is_empty());
        // Same topic + topology anchor with opposing negation -> conflict
        let s1 = make(
            "s1",
            "rule",
            "Never cache auth tokens in server",
            serde_json::json!({"topology":{"component":"server","target_system":"mcp"}}),
        );
        let s2 = make(
            "s2",
            "rule",
            "Always cache auth tokens in server",
            serde_json::json!({"topology":{"component":"server","target_system":"mcp"}}),
        );
        assert!(!detect_conflicts(&[s1, s2]).is_empty());
    }

    /// The all-pairs scan detect_conflicts used before it precomputed per-row
    /// data, kept verbatim as the reference the current version must match.
    #[allow(clippy::needless_range_loop)]
    fn detect_conflicts_reference(
        memories: &[crate::traits::SearchResult],
    ) -> Vec<(String, Vec<String>)> {
        let now = chrono::Utc::now().timestamp();
        let active: Vec<&crate::traits::SearchResult> = memories
            .iter()
            .filter(|m| {
                if crate::registry::is_registry_row(&m.payload.metadata) {
                    return false;
                }
                if crate::synaptic_mesh::conflict::is_conflicting(&m.payload) {
                    return false;
                }
                if crate::handlers::archive_memory::is_archived(&m.payload) {
                    return false;
                }
                match m.payload.metadata.get("valid_to") {
                    None => true,
                    Some(v) => v.is_null() || v.as_i64().unwrap_or(0) > now,
                }
            })
            .collect();

        let mut out = Vec::new();
        for i in 0..active.len() {
            let a = active[i];
            if a.payload.memory_type != "rule" && a.payload.memory_type != "fact" {
                continue;
            }
            let mut disputed_with = Vec::new();
            for j in 0..active.len() {
                if i == j {
                    continue;
                }
                let b = active[j];
                if b.payload.memory_type != "rule" && b.payload.memory_type != "fact" {
                    continue;
                }
                let loc_a = a.payload.location.trim();
                let loc_b = b.payload.location.trim();
                let valid_loc = !loc_a.is_empty()
                    && !matches!(
                        loc_a.to_ascii_lowercase().as_str(),
                        "n/a" | "none" | "unknown" | "global"
                    );
                let same_loc = valid_loc && loc_a == loc_b;
                let topo_a = a.payload.metadata.get("topology");
                let topo_b = b.payload.metadata.get("topology");
                let (same_topo_anchor, topo_differs) = match (topo_a, topo_b) {
                    (Some(ta), Some(tb)) => {
                        let same_anchor = ta.get("component") == tb.get("component")
                            && ta.get("target_system") == tb.get("target_system")
                            && (ta.get("component").is_some() || ta.get("target_system").is_some());
                        if !same_anchor {
                            (false, false)
                        } else {
                            let chan_diff = ta.get("channel") != tb.get("channel");
                            let cred_diff =
                                ta.get("credential_boundary") != tb.get("credential_boundary");
                            (true, chan_diff || cred_diff)
                        }
                    }
                    _ => (false, false),
                };
                let tokens = |s: &str| -> std::collections::BTreeSet<String> {
                    s.to_lowercase()
                        .split(|c: char| !c.is_alphanumeric())
                        .filter(|t| !t.is_empty())
                        .map(|t| t.to_string())
                        .collect()
                };
                let ta = tokens(&a.payload.content);
                let tb = tokens(&b.payload.content);
                let inter = ta.intersection(&tb).count();
                let union = ta.union(&tb).count().max(1);
                let sim = inter as f64 / union as f64;
                let high_cosine = sim >= 0.85;

                if !same_loc && !same_topo_anchor && !high_cosine {
                    continue;
                }

                let enf_a = a
                    .payload
                    .metadata
                    .get("enforcement")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let enf_b = b
                    .payload
                    .metadata
                    .get("enforcement")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let opposing_enf = (enf_a == "ENFORCED" && enf_b == "NOT_ENFORCED")
                    || (enf_a == "NOT_ENFORCED" && enf_b == "ENFORCED");

                let dec_a = a
                    .payload
                    .metadata
                    .get("decision")
                    .and_then(|d| d.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let dec_b = b
                    .payload
                    .metadata
                    .get("decision")
                    .and_then(|d| d.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let a_attempt_failed = a
                    .payload
                    .metadata
                    .get("attempt")
                    .and_then(|x| x.get("outcome"))
                    .and_then(|v| v.as_str())
                    == Some("failed");
                let b_attempt_failed = b
                    .payload
                    .metadata
                    .get("attempt")
                    .and_then(|x| x.get("outcome"))
                    .and_then(|v| v.as_str())
                    == Some("failed");
                let opposing_dec = (dec_a == "accepted"
                    && (dec_b == "withdrawn" || dec_b == "superseded" || b_attempt_failed))
                    || (dec_b == "accepted"
                        && (dec_a == "withdrawn" || dec_a == "superseded" || a_attempt_failed));

                let neg_tokens = ["not", "never", "no", "don't", "cannot", "must not"];
                let ca = a.payload.content.to_lowercase();
                let cb = b.payload.content.to_lowercase();
                let a_neg = contains_word_boundary(&ca, &neg_tokens);
                let b_neg = contains_word_boundary(&cb, &neg_tokens);
                let neg_opposition = a_neg != b_neg;

                let mut flag = false;
                if same_topo_anchor && topo_differs {
                    flag = true;
                }
                if same_loc || same_topo_anchor {
                    if opposing_enf || opposing_dec {
                        flag = true;
                    }
                    if neg_opposition && high_cosine {
                        flag = true;
                    }
                }
                if (same_topo_anchor || same_loc)
                    && sim >= 0.35
                    && neg_opposition
                    && (a.payload.memory_type == "rule" || b.payload.memory_type == "rule")
                {
                    flag = true;
                }
                if high_cosine && neg_opposition {
                    flag = true;
                }
                if flag {
                    disputed_with.push(b.id.clone());
                }
            }
            if !disputed_with.is_empty() {
                out.push((a.id.clone(), disputed_with));
            }
        }
        out
    }

    /// Deterministic xorshift generator, so a failing fixture can be replayed.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn pick<'v, T>(&mut self, items: &'v [T]) -> &'v T {
            &items[self.below(items.len())]
        }
    }

    fn row(
        id: String,
        mem_type: &str,
        location: &str,
        content: String,
        metadata: Value,
    ) -> crate::traits::SearchResult {
        crate::traits::SearchResult {
            id,
            score: 1.0,
            payload: crate::traits::MemoryPayload {
                content,
                user_id: "u".to_string(),
                memory_type: mem_type.to_string(),
                agent_name: None,
                location: location.to_string(),
                location_lines: "1".to_string(),
                metadata,
            },
            evidence: None,
        }
    }

    /// Rows that reach every branch of the pair check: shared and unusable
    /// locations, every topology shape, opposing enforcement and decisions,
    /// negation words and look-alikes, near-duplicate contents, non-ASCII
    /// text, duplicate ids, and rows the filters must drop.
    fn varied_fixture(seed: u64, n: usize) -> Vec<crate::traits::SearchResult> {
        let mut rng = Rng(seed);
        let types = [
            "rule",
            "rule",
            "rule",
            "fact",
            "fact",
            "task",
            "procedure",
            "directory",
        ];
        let locations = [
            "src/a.rs",
            " src/a.rs ",
            "src/b.rs",
            "AGENTS.md",
            "",
            "  ",
            "N/A",
            "none",
            "Unknown",
            "GLOBAL",
            "global ",
            "test",
        ];
        let topologies = [
            Value::Null,
            serde_json::json!("server"),
            serde_json::json!({}),
            serde_json::json!({"component": "server"}),
            serde_json::json!({"component": "server", "target_system": "mcp"}),
            serde_json::json!({"component": "server", "target_system": "mcp", "channel": "http"}),
            serde_json::json!({"component": "server", "target_system": "mcp", "channel": "stdio"}),
            serde_json::json!({"component": "server", "target_system": "mcp", "credential_boundary": "user"}),
            serde_json::json!({"target_system": "mcp"}),
            serde_json::json!({"component": 1}),
            serde_json::json!({"component": 1.0}),
            serde_json::json!({"channel": "http"}),
        ];
        let templates = [
            "must use TLS for every outbound connection",
            "always validate tokens on ingress before the handler runs",
            "cache auth tokens in the server process for five minutes",
            "use absolute file paths in every tool call",
            "run containers with podman and podman-compose",
            "the node note notification canonical form is kebab case",
            "Café ÜBER straße İstanbul x86_64 schema inputs",
            "json schema inputs are checked at the MCP boundary",
            "store embeddings next to the row they describe",
            "a",
            "",
        ];
        let negations = [
            "not", "never", "no", "don't", "cannot", "must not", "Never", "NOT", "nothing",
            "notation",
        ];
        let extras = [
            "really", "strictly", "tokens", "server", "mcp", "always", "now", "café", "x86",
        ];
        (0..n)
            .map(|k| {
                let id = if rng.below(25) == 0 {
                    "dup".to_string()
                } else {
                    format!("r{k}")
                };
                let mem_type = *rng.pick(&types);
                let location = *rng.pick(&locations);
                let mut words: Vec<String> = rng
                    .pick(&templates)
                    .split(' ')
                    .filter(|w| !w.is_empty())
                    .map(str::to_string)
                    .collect();
                match rng.below(6) {
                    0 => words.insert(rng.below(words.len() + 1), rng.pick(&negations).to_string()),
                    1 if !words.is_empty() => {
                        words.remove(rng.below(words.len()));
                    }
                    2 => words.push(rng.pick(&extras).to_string()),
                    3 => words.iter_mut().for_each(|w| *w = w.to_uppercase()),
                    _ => {}
                }
                let content = words.join(if rng.below(3) == 0 { ", " } else { " " });
                let mut meta = serde_json::Map::new();
                if rng.below(3) == 0 {
                    meta.insert("topology".into(), rng.pick(&topologies).clone());
                }
                match rng.below(5) {
                    0 => {
                        meta.insert("enforcement".into(), "ENFORCED".into());
                    }
                    1 => {
                        meta.insert("enforcement".into(), "NOT_ENFORCED".into());
                    }
                    2 => {
                        meta.insert("enforcement".into(), 5.into());
                    }
                    _ => {}
                }
                match rng.below(7) {
                    0 => {
                        meta.insert("decision".into(), serde_json::json!({"status": "accepted"}));
                    }
                    1 => {
                        meta.insert(
                            "decision".into(),
                            serde_json::json!({"status": "withdrawn"}),
                        );
                    }
                    2 => {
                        meta.insert(
                            "decision".into(),
                            serde_json::json!({"status": "superseded"}),
                        );
                    }
                    3 => {
                        meta.insert("decision".into(), "accepted".into());
                    }
                    _ => {}
                }
                match rng.below(5) {
                    0 => {
                        meta.insert("attempt".into(), serde_json::json!({"outcome": "failed"}));
                    }
                    1 => {
                        meta.insert("attempt".into(), serde_json::json!({"outcome": "ok"}));
                    }
                    _ => {}
                }
                match rng.below(20) {
                    0 => {
                        meta.insert("valid_to".into(), 0.into());
                    }
                    1 => {
                        meta.insert("valid_to".into(), Value::Null);
                    }
                    2 => {
                        meta.insert("valid_to".into(), 9_999_999_999_i64.into());
                    }
                    3 => {
                        meta.insert("valid_to".into(), "soon".into());
                    }
                    4 => {
                        meta.insert("archived".into(), true.into());
                    }
                    5 => {
                        meta.insert("archived".into(), "true".into());
                    }
                    6 => {
                        meta.insert("mesh".into(), serde_json::json!({"conflict": true}));
                    }
                    7 => {
                        meta.insert("domain_registry".into(), serde_json::json!({"domains": []}));
                    }
                    _ => {}
                }
                let metadata = if rng.below(40) == 0 {
                    serde_json::json!("not an object")
                } else {
                    Value::Object(meta)
                };
                row(id, mem_type, location, content, metadata)
            })
            .collect()
    }

    #[test]
    fn detect_conflicts_matches_the_all_pairs_reference() {
        let mut flagged = 0;
        for seed in [1_u64, 7, 42, 2026, 0x5eed_cafe] {
            let rows = varied_fixture(seed, 220);
            let expected = detect_conflicts_reference(&rows);
            assert_eq!(detect_conflicts(&rows), expected, "seed {seed}");
            flagged += expected.len();
        }
        // The fixture is only evidence if it actually produces conflicts.
        assert!(flagged > 50, "fixture flagged only {flagged} rows");
    }

    /// A namespace shaped like the one that took ~40 s per get_snapshot:
    /// ~830 rule rows of ~1,400 characters, most anchored to a file location.
    fn large_rule_set() -> Vec<crate::traits::SearchResult> {
        let mut rng = Rng(0x00c0_ffee);
        let vocabulary: Vec<String> = (0..3000).map(|k| format!("w{k}")).collect();
        let negations = ["not", "never", "no", "don't", "cannot"];
        let mut bases: Vec<Vec<String>> = Vec::new();
        (0..830)
            .map(|k| {
                // About one row in eight restates an earlier one with a small change.
                let mut words: Vec<String> = if !bases.is_empty() && rng.below(8) == 0 {
                    let mut w = bases[rng.below(bases.len())].clone();
                    let at = rng.below(w.len());
                    w[at] = rng.pick(&negations).to_string();
                    w
                } else {
                    (0..230).map(|_| rng.pick(&vocabulary).clone()).collect()
                };
                if rng.below(4) == 0 {
                    let at = rng.below(words.len());
                    words.insert(at, rng.pick(&negations).to_string());
                }
                bases.push(words.clone());
                let location = if rng.below(10) < 7 { format!("src/module_{}.rs", rng.below(40)) } else { String::new() };
                let metadata = if rng.below(10) == 0 {
                    serde_json::json!({"topology": {"component": format!("c{}", rng.below(5)), "target_system": "mcp"}})
                } else {
                    serde_json::json!({})
                };
                row(format!("rule-{k}"), "rule", &location, words.join(" "), metadata)
            })
            .collect()
    }

    #[test]
    fn detect_conflicts_stays_fast_on_a_large_rule_set() {
        let rows = large_rule_set();
        let started = std::time::Instant::now();
        let conflicts = detect_conflicts(&rows);
        let elapsed = started.elapsed();
        eprintln!(
            "detect_conflicts: {} rows, {} flagged, {elapsed:?}",
            rows.len(),
            conflicts.len()
        );
        // Generous on purpose: an unoptimized debug build must pass on a slow
        // runner. The per-pair re-tokenizing version took minutes here.
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "took {elapsed:?}"
        );
    }

    /// Prints the before/after timing on the large set. Ignored by default
    /// because the reference alone takes tens of seconds:
    /// `cargo test --release --bin neurostrata-mcp -- --ignored detect_conflicts_speedup`
    #[test]
    #[ignore]
    fn detect_conflicts_speedup_against_the_reference() {
        let rows = large_rule_set();
        let started = std::time::Instant::now();
        let current = detect_conflicts(&rows);
        let current_time = started.elapsed();
        let started = std::time::Instant::now();
        let reference = detect_conflicts_reference(&rows);
        let reference_time = started.elapsed();
        eprintln!(
            "detect_conflicts on {} rows ({} flagged): reference {reference_time:?}, current {current_time:?}",
            rows.len(),
            current.len()
        );
        assert_eq!(current, reference);
    }

    #[test]
    fn test_f17_canonical_entity_slug() {
        assert_eq!(canonical_entity_slug("LadybugDB"), "ladybugdb");
        assert_eq!(canonical_entity_slug("ladybug-db"), "ladybugdb");
        assert_eq!(canonical_entity_slug("ladybug_db"), "ladybugdb");
        assert_eq!(canonical_entity_slug("lbug"), "lbug");
    }

    /// The flat `rule_kind` signal is a second way to satisfy the rule check,
    /// not an alternative to it: `rule && (enforcement || rule_kind)` infers
    /// enforced-rule, and a non-rule row carrying a flat `rule_kind` does not.
    /// The let-chain collapse had flattened the grouping to
    /// `rule && enforcement || rule_kind`, which infers it on every row with a
    /// `rule_kind`, whatever its memory type. The other facet tests only feed
    /// `rule_kind` to memory_type "rule", so nothing else catches this.
    #[test]
    fn inferred_only_facets_keeps_the_rule_kind_disjunction_inside_the_rule_check() {
        let flat_kind = serde_json::json!({ "rule_kind": "required" });
        assert_eq!(
            inferred_only_facets("rule", &flat_kind),
            vec!["enforced-rule".to_string()]
        );
        assert!(
            inferred_only_facets("fact", &flat_kind).is_empty(),
            "a flat rule_kind alone must not infer enforced-rule on a non-rule row"
        );

        let enforced = serde_json::json!({ "enforcement": "ENFORCED" });
        assert_eq!(
            inferred_only_facets("rule", &enforced),
            vec!["enforced-rule".to_string()]
        );
        assert!(
            inferred_only_facets("fact", &enforced).is_empty(),
            "enforcement on a non-rule row must not infer enforced-rule"
        );
    }
}

/// Compute epistemic facets from a memory's metadata (F16).
pub fn compute_facets(memory_type: &str, metadata: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    if memory_type == "rule" && metadata.get("enforcement").is_some() {
        out.push("enforced-rule".to_string());
    }
    if memory_type == "fact" {
        if let Some(attempt) = metadata.get("attempt")
            && attempt.get("outcome").and_then(|v| v.as_str()) == Some("failed")
        {
            out.push("failed-attempt".to_string());
        }
        if metadata.get("decision").is_some() {
            out.push("architecture-decision".to_string());
        }
    }
    // preserve existing facets if present
    if let Some(existing) = metadata.get("facets").and_then(|v| v.as_array()) {
        for f in existing {
            if let Some(s) = f.as_str()
                && !out.contains(&s.to_string())
            {
                out.push(s.to_string());
            }
        }
    }
    // OWL/RDFS spec §11.7 metadata predicates
    if metadata
        .get("rule_kind")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        && !out.contains(&"enforced-rule".to_string())
    {
        out.push("enforced-rule".to_string());
    }
    if metadata.get("attempt_status").and_then(|v| v.as_str()) == Some("failed")
        && !out.contains(&"failed-attempt".to_string())
    {
        out.push("failed-attempt".to_string());
    }
    if metadata
        .get("decision_type")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        && !out.contains(&"architecture-decision".to_string())
    {
        out.push("architecture-decision".to_string());
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InferredFacetEntry {
    pub facet: String,
    pub inferred: bool,
    pub valid_from: i64,
    pub valid_to: Option<i64>,
}

/// Computes ONLY the rule/fact inferred facets (without copying metadata.facets).
pub fn inferred_only_facets(memory_type: &str, metadata: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    if memory_type == "rule"
        && (metadata.get("enforcement").is_some()
            || metadata
                .get("rule_kind")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false))
    {
        out.push("enforced-rule".to_string());
    }
    if memory_type == "fact" {
        if let Some(attempt) = metadata.get("attempt")
            && attempt.get("outcome").and_then(|v| v.as_str()) == Some("failed")
        {
            out.push("failed-attempt".to_string());
        }
        if metadata.get("attempt_status").and_then(|v| v.as_str()) == Some("failed") {
            out.push("failed-attempt".to_string());
        }
        if metadata.get("decision").is_some()
            || metadata
                .get("decision_type")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        {
            out.push("architecture-decision".to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Materializes bi-temporal facets: incremental truth maintenance and retraction.
pub fn materialize_facets_bitemporal(
    memory_type: &str,
    metadata: &mut serde_json::Value,
    now: i64,
) {
    let entailed = inferred_only_facets(memory_type, metadata);

    // Read existing bitemporal entries, skipping (and logging) malformed ones
    // so one bad entry cannot shadow the well-formed history.
    let mut existing_entries: Vec<InferredFacetEntry> =
        if let Some(arr) = metadata.get("facets_bitemporal").and_then(|v| v.as_array()) {
            arr.iter()
                .filter_map(
                    |v| match serde_json::from_value::<InferredFacetEntry>(v.clone()) {
                        Ok(entry) => Some(entry),
                        Err(e) => {
                            tracing::warn!("skipping malformed facets_bitemporal entry: {e}");
                            None
                        }
                    },
                )
                .collect()
        } else {
            Vec::new()
        };

    // Retract active entries whose facet is no longer entailed
    let entailed_set: std::collections::BTreeSet<String> = entailed.iter().cloned().collect();
    for entry in &mut existing_entries {
        if entry.inferred && entry.valid_to.is_none() && !entailed_set.contains(&entry.facet) {
            entry.valid_to = Some(now);
        }
    }

    // Add new entries for newly entailed facets that don't have an active entry
    let active_facets: std::collections::BTreeSet<String> = existing_entries
        .iter()
        .filter(|e| e.inferred && e.valid_to.is_none())
        .map(|e| e.facet.clone())
        .collect();
    for f in &entailed {
        if !active_facets.contains(f) {
            existing_entries.push(InferredFacetEntry {
                facet: f.clone(),
                inferred: true,
                valid_from: now,
                valid_to: None,
            });
        }
    }

    // Rebuild active facets: manual (non-inferred) + currently active inferred
    let manual_facets: std::collections::BTreeSet<String> =
        if let Some(arr) = metadata.get("facets").and_then(|v| v.as_array()) {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .filter(|s| {
                    // manual if never appeared as inferred true in bitemporal
                    !existing_entries.iter().any(|e| e.inferred && e.facet == *s)
                })
                .collect()
        } else {
            std::collections::BTreeSet::new()
        };
    let active_entailed: std::collections::BTreeSet<String> = existing_entries
        .iter()
        .filter(|e| e.inferred && e.valid_to.is_none())
        .map(|e| e.facet.clone())
        .collect();

    let mut rebuilt: Vec<String> = manual_facets.union(&active_entailed).cloned().collect();
    rebuilt.sort();
    rebuilt.dedup();

    if let Some(obj) = metadata.as_object_mut() {
        obj.insert(
            "facets".to_string(),
            serde_json::Value::Array(
                rebuilt
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
        );
        obj.insert(
            "facets_bitemporal".to_string(),
            serde_json::to_value(&existing_entries).unwrap(),
        );
    }
    // else: metadata is not an object — never panic on caller-provided values.
}

/// Retracts all currently active inferred facets by setting their valid_to.
pub fn retract_inferred_facets(metadata: &mut serde_json::Value, valid_to: i64) {
    let mut entries: Vec<InferredFacetEntry> =
        if let Some(arr) = metadata.get("facets_bitemporal").and_then(|v| v.as_array()) {
            arr.iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect()
        } else {
            Vec::new()
        };
    for entry in &mut entries {
        if entry.inferred && entry.valid_to.is_none() {
            entry.valid_to = Some(valid_to);
        }
    }
    // Rebuild active facets: manual + remaining active inferred
    let manual_facets: std::collections::BTreeSet<String> =
        if let Some(arr) = metadata.get("facets").and_then(|v| v.as_array()) {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .filter(|s| !entries.iter().any(|e| e.inferred && e.facet == *s))
                .collect()
        } else {
            std::collections::BTreeSet::new()
        };
    let active_inferred: std::collections::BTreeSet<String> = entries
        .iter()
        .filter(|e| e.inferred && e.valid_to.is_none())
        .map(|e| e.facet.clone())
        .collect();
    let mut rebuilt: Vec<String> = manual_facets.union(&active_inferred).cloned().collect();
    rebuilt.sort();
    rebuilt.dedup();
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert(
            "facets".to_string(),
            serde_json::Value::Array(
                rebuilt
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
        );
        obj.insert(
            "facets_bitemporal".to_string(),
            serde_json::to_value(&entries).unwrap(),
        );
    }
    // else: metadata is not an object — never panic on caller-provided values.
}

/// Negation words whose presence on one side only marks opposite polarity (F10-5).
const NEGATION_TOKENS: [&str; 6] = ["not", "never", "no", "don't", "cannot", "must not"];

/// Everything the pair check reads from one rule/fact row, computed once per
/// row so the pair loop does no tokenizing or lower-casing.
struct ConflictRow<'a> {
    id: &'a str,
    is_rule: bool,
    /// Trimmed location, or None when it cannot anchor a conflict.
    location: Option<&'a str>,
    /// (component, target_system), or None without topology or without either key.
    topo_anchor: Option<(Option<&'a Value>, Option<&'a Value>)>,
    topo_channel: Option<&'a Value>,
    topo_credential_boundary: Option<&'a Value>,
    enforcement: &'a str,
    decision_status: &'a str,
    attempt_failed: bool,
    negated: bool,
    /// Distinct content tokens as sorted interned ids.
    tokens: Vec<u32>,
}

impl<'a> ConflictRow<'a> {
    fn new(
        m: &'a crate::traits::SearchResult,
        interner: &mut std::collections::HashMap<String, u32>,
    ) -> Self {
        let meta = &m.payload.metadata;
        let loc = m.payload.location.trim();
        let location = (!loc.is_empty()
            && !matches!(
                loc.to_ascii_lowercase().as_str(),
                "n/a" | "none" | "unknown" | "global"
            ))
        .then_some(loc);
        let topology = meta.get("topology");
        let topo_get = |key: &str| topology.and_then(|t| t.get(key));
        let (component, target_system) = (topo_get("component"), topo_get("target_system"));
        let topo_anchor = (topology.is_some() && (component.is_some() || target_system.is_some()))
            .then_some((component, target_system));
        let content = m.payload.content.to_lowercase();
        let mut tokens: Vec<u32> = content
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(|t| match interner.get(t) {
                Some(&token_id) => token_id,
                None => {
                    let token_id = interner.len() as u32;
                    interner.insert(t.to_string(), token_id);
                    token_id
                }
            })
            .collect();
        tokens.sort_unstable();
        tokens.dedup();
        ConflictRow {
            id: &m.id,
            is_rule: m.payload.memory_type == "rule",
            location,
            topo_anchor,
            topo_channel: topo_get("channel"),
            topo_credential_boundary: topo_get("credential_boundary"),
            enforcement: meta
                .get("enforcement")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            decision_status: meta
                .get("decision")
                .and_then(|d| d.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            attempt_failed: meta
                .get("attempt")
                .and_then(|x| x.get("outcome"))
                .and_then(|v| v.as_str())
                == Some("failed"),
            negated: contains_word_boundary(&content, &NEGATION_TOKENS),
            tokens,
        }
    }
}

/// Token Jaccard similarity of two sorted, deduplicated token lists, or None
/// as soon as it is certain to be below `floor`.
///
/// The cut is exact: `upper` never undercounts the intersection, the union is
/// at least `|a| + |b| - upper`, and f64 division is monotonic, so the
/// computed bound is never below the computed similarity.
fn token_jaccard_at_least(a: &[u32], b: &[u32], floor: f64) -> Option<f64> {
    let below_floor =
        |upper: usize| (upper as f64 / (a.len() + b.len() - upper).max(1) as f64) < floor;
    let (mut i, mut j, mut inter) = (0, 0, 0usize);
    let (mut missing_a, mut missing_b) = (0usize, 0usize);
    if below_floor(a.len().min(b.len())) {
        return None;
    }
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => {
                missing_a += 1;
                i += 1;
                if below_floor((a.len() - missing_a).min(b.len() - missing_b)) {
                    return None;
                }
            }
            std::cmp::Ordering::Greater => {
                missing_b += 1;
                j += 1;
                if below_floor((a.len() - missing_a).min(b.len() - missing_b)) {
                    return None;
                }
            }
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = (a.len() + b.len() - inter).max(1);
    Some(inter as f64 / union as f64)
}

/// Whether one pair of rows is a conflict candidate. Symmetric in (a, b).
fn conflict_pair(a: &ConflictRow, b: &ConflictRow) -> bool {
    // same location or topology
    let same_loc = matches!((a.location, b.location), (Some(x), Some(y)) if x == y);
    // Topology conflict (K2): same (component, target_system) anchor but
    // differing channel or credential_boundary (or opposing enforcement/negation).
    let same_topo_anchor = matches!((&a.topo_anchor, &b.topo_anchor), (Some(x), Some(y)) if x == y);
    let shared_target = same_loc || same_topo_anchor;
    // negation token opposition (word-boundary)
    let neg_opposition = a.negated != b.negated;
    // Every similarity test below also needs neg_opposition, and without a
    // shared target only `high_cosine && neg_opposition` can flag.
    if !shared_target && !neg_opposition {
        return false;
    }

    // Topology facts: same anchor with differing channel/cred boundary -> conflict.
    if same_topo_anchor
        && (a.topo_channel != b.topo_channel
            || a.topo_credential_boundary != b.topo_credential_boundary)
    {
        return true;
    }
    if shared_target {
        // opposing enforcement: ENFORCED vs NOT_ENFORCED
        let opposing_enf = (a.enforcement == "ENFORCED" && b.enforcement == "NOT_ENFORCED")
            || (a.enforcement == "NOT_ENFORCED" && b.enforcement == "ENFORCED");
        // opposing decision status; attempt outcome on the *other* row
        let (dec_a, dec_b) = (a.decision_status, b.decision_status);
        let opposing_dec = (dec_a == "accepted"
            && (dec_b == "withdrawn" || dec_b == "superseded" || b.attempt_failed))
            || (dec_b == "accepted"
                && (dec_a == "withdrawn" || dec_a == "superseded" || a.attempt_failed));
        if opposing_enf || opposing_dec {
            return true;
        }
    }
    if !neg_opposition {
        return false;
    }

    // Pairwise content similarity (replaces query-score proxy). High when
    // token Jaccard similarity >= 0.85 (i.e. cosine distance <= 0.15).
    // Opposite polarity for rules governing the same target (topology or
    // location) also flags at topic overlap >= 0.35 when one side is a rule.
    let overlap_rule = shared_target && (a.is_rule || b.is_rule);
    let floor = if overlap_rule { 0.35 } else { 0.85 };
    match token_jaccard_at_least(&a.tokens, &b.tokens, floor) {
        None => false,
        Some(sim) => sim >= 0.85 || (overlap_rule && sim >= 0.35),
    }
}

/// Detect conflict candidates among active memories (F10). Returns (id, disputed_with_ids).
///
/// Order: one entry per flagged rule/fact row in input order, each listing the
/// rows it conflicts with in input order.
pub fn detect_conflicts(memories: &[crate::traits::SearchResult]) -> Vec<(String, Vec<String>)> {
    let now = chrono::Utc::now().timestamp();
    // Filter expired memories first (F10-6). Also skip archived/mesh-conflicting/registry
    // rows defensively; callers filter these too, but the function must not flag them.
    // Only rule and fact rows take part on either side of a pair.
    let mut interner = std::collections::HashMap::new();
    let rows: Vec<ConflictRow> = memories
        .iter()
        .filter(|m| {
            if crate::registry::is_registry_row(&m.payload.metadata) {
                return false;
            }
            if crate::synaptic_mesh::conflict::is_conflicting(&m.payload) {
                return false;
            }
            if crate::handlers::archive_memory::is_archived(&m.payload) {
                return false;
            }
            match m.payload.metadata.get("valid_to") {
                None => true,
                Some(v) => v.is_null() || v.as_i64().unwrap_or(0) > now,
            }
        })
        .filter(|m| m.payload.memory_type == "rule" || m.payload.memory_type == "fact")
        .map(|m| ConflictRow::new(m, &mut interner))
        .collect();

    // The pair check is symmetric, so each pair is checked once. Pushing j into
    // i's list and i into j's list while i and j both ascend leaves every list
    // in ascending row order, the order the all-pairs scan produced.
    let mut disputed: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    for i in 0..rows.len() {
        for j in (i + 1)..rows.len() {
            if conflict_pair(&rows[i], &rows[j]) {
                disputed[i].push(j);
                disputed[j].push(i);
            }
        }
    }
    rows.iter()
        .zip(disputed)
        .filter(|(_, with)| !with.is_empty())
        .map(|(row, with)| {
            (
                row.id.to_string(),
                with.into_iter().map(|j| rows[j].id.to_string()).collect(),
            )
        })
        .collect()
}

/// Word-boundary-aware negation token check (F10-5).
fn contains_word_boundary(text: &str, tokens: &[&str]) -> bool {
    for tok in tokens {
        // find all occurrences with boundary checks
        let mut start = 0;
        while let Some(pos) = text[start..].find(tok) {
            let abs = start + pos;
            let before_ok = abs == 0 || !text.as_bytes()[abs - 1].is_ascii_alphanumeric();
            let after = abs + tok.len();
            let after_ok = after == text.len() || !text.as_bytes()[after].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
            start = abs + 1;
            if start >= text.len() {
                break;
            }
        }
    }
    false
}

/// Canonical slug for an entity alias (F17). Lowercase, strip non-alnum.
pub fn canonical_entity_slug(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        }
    }
    out
}

/// The filters a search reply applies to the store's rows: facets, node sets
/// and the [`crate::search::SearchFilters`]. The handler drops rows with
/// it, and the store counts with it the rows a scan widened past unreadable
/// rows has kept, so both agree on what the reply can show.
#[derive(Debug, Clone, Default)]
pub struct ReplyFilters {
    pub facets: Vec<String>,
    pub node_sets: Vec<String>,
    /// Every listed node set must match, not just one.
    pub node_sets_all: bool,
    pub filters: crate::search::SearchFilters,
    /// `domain_expansion: false`: when the domain filter chose the rows, the
    /// reply keeps only rows of the asked domains, not of their child domains.
    pub asked_domains_only: bool,
}

impl ReplyFilters {
    pub fn keeps(&self, memory_type: &str, metadata: &Value, location: &str) -> bool {
        if !self.facets.is_empty() {
            let facets = compute_facets(memory_type, metadata);
            if !self.facets.iter().all(|f| facets.contains(f)) {
                return false;
            }
        }
        if !self.node_sets.is_empty() {
            let sets: Vec<&str> = match metadata.get("node_set") {
                Some(Value::String(s)) => vec![s.as_str()],
                Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            let has = |f: &String| sets.contains(&f.as_str());
            let keep = if self.node_sets_all {
                self.node_sets.iter().all(has)
            } else {
                self.node_sets.iter().any(has)
            };
            if !keep {
                return false;
            }
        }
        crate::search::passes_filters(memory_type, metadata, location, &self.filters)
    }
}
