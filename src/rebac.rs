use serde_json::Value;

/// §5.2 — allowed (exact per spec, no blanket grants, owner/admin bypass, viewer ACL).
pub fn allowed(user: &str, resource_owner: &str, relation: &str, acl: &[String]) -> bool {
    // Plain string entries have no role information: they grant "viewer" only.
    let entries: Vec<(String, String)> = acl
        .iter()
        .map(|s| (s.clone(), "viewer".to_string()))
        .collect();
    allowed_with_roles(user, resource_owner, relation, &entries)
}

/// §5.2 — role-aware check over (principal, role) ACL entries. A `"*"` entry
/// matches any user. Entry roles ladder: owner ⊃ editor ⊃ viewer.
pub fn allowed_with_roles(
    user: &str,
    resource_owner: &str,
    relation: &str,
    acl: &[(String, String)],
) -> bool {
    if user.trim().is_empty() {
        return false; // no anonymous or whitespace-only access
    }
    if user == "admin" {
        return true; // admin bypass
    }
    if !resource_owner.trim().is_empty() && check(resource_owner, user, "") {
        return true; // owner always allowed, via §5.2 exact-equality check
    }
    if acl.is_empty() {
        return relation == "viewer"; // unrestricted ACL grants read only
    }
    acl.iter().any(|(principal, role)| {
        (principal == "*" || principal == user)
            && matches!(
                (relation, role.as_str()),
                ("viewer", "viewer" | "editor" | "owner")
                    | ("editor", "editor" | "owner")
                    | ("owner", "owner")
            )
    })
}

/// §5.2 — check (exact equality only, no substring spoofing).
pub fn check(predicate: &str, user: &str, resource: &str) -> bool {
    if user.trim().is_empty() {
        return false;
    }
    predicate == user || predicate == resource || user == "admin"
}

/// Returns the process/request-authenticated principal for this runtime.
/// Precedence:
/// 1. If NEUROSTRATA_STRICT_REBAC is set (non-empty and not "0"/"false"), return
///    "anonymous": strict mode is fail-closed and overrides every other source,
///    the NEUROSTRATA_PRINCIPAL env var included (#707 P2-3).
/// 2. NEUROSTRATA_PRINCIPAL env var, trimmed, non-empty => exact value.
/// 3. The config file's `default_principal` (~/.config/neurostrata/config.json),
///    trimmed, non-empty => exact value (fail-soft on missing/invalid file;
///    re-read on every call so a config rewrite takes effect without restart).
/// 4. "anonymous" when nothing is configured (no implicit admin bypass).
///
/// Note: `src/rebac.rs` is compiled standalone into `tests/shacl_validation_test.rs` via `#[path = "../src/rebac.rs"]`,
/// so `src/rebac.rs` MUST NOT depend on `crate::config` (which is not included in `tests/shacl_validation_test.rs`).
pub fn current_authenticated_principal() -> String {
    let strict = std::env::var("NEUROSTRATA_STRICT_REBAC")
        .ok()
        .map(|v| {
            let t = v.trim();
            !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
        })
        .unwrap_or(false);
    if strict {
        // Never override strict mode silently: an operator who set both must
        // learn which one won.
        let overridden = std::env::var("NEUROSTRATA_PRINCIPAL")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if overridden {
            tracing::warn!(
                "NEUROSTRATA_STRICT_REBAC is set: ignoring the NEUROSTRATA_PRINCIPAL override"
            );
        }
        return "anonymous".to_string();
    }
    if let Ok(v) = std::env::var("NEUROSTRATA_PRINCIPAL") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(cfg_principal) = read_default_principal_from_config_json() {
        return cfg_principal;
    }
    "anonymous".to_string()
}

fn read_default_principal_from_config_json() -> Option<String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)?;
    let path = home.join(".config").join("neurostrata").join("config.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("default_principal")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// §5.3 — principal resolution; admin honors client claim, others ignored.
pub fn resolve_principal(
    authenticated_principal: &str,
    client_requested_principal: Option<&str>,
) -> String {
    if authenticated_principal == "admin" {
        client_requested_principal
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("admin")
            .to_string()
    } else {
        authenticated_principal.to_string()
    }
}

/// §5.6 / metadata helper — extract visible_to array as Vec<String>.
pub fn extract_visible_to(metadata: &Value) -> Vec<String> {
    if is_damaged_metadata(metadata) {
        return vec![DAMAGED_METADATA_PRINCIPAL.to_string()];
    }
    let Some(v) = metadata.get("visible_to") else {
        return Vec::new(); // absent => unrestricted
    };
    let Some(arr) = v.as_array() else {
        // Present but malformed type (string/object/null/number/bool): fail
        // closed so a mis-shaped ACL never grants access. ns-748.
        tracing::warn!("malformed visible_to (not an array); failing closed");
        return vec!["__invalid_acl__".to_string()];
    };
    let parsed: Vec<String> = arr
        .iter()
        .filter_map(|v| {
            if let Some(s) = v.as_str() {
                Some(s.to_string())
            } else {
                v.get("principal")
                    .and_then(|p| p.as_str())
                    .map(|p| p.to_string())
            }
        })
        .collect();
    // A non-empty array that parsed to nothing is malformed data, not
    // an unrestricted ACL: the empty Vec means public viewer access in
    // allowed_with_roles, so fail closed instead.
    if !arr.is_empty() && parsed.is_empty() {
        tracing::warn!("malformed non-empty visible_to ACL; failing closed");
        return vec!["__invalid_acl__".to_string()];
    }
    parsed
}

/// §5.6 — extract visible_to as (principal, role) pairs. Plain string entries
/// default to role "viewer"; {principal, role} objects carry their role
/// (unknown/missing roles coerce to "viewer").
pub fn extract_acl_with_roles(metadata: &Value) -> Vec<(String, String)> {
    if is_damaged_metadata(metadata) {
        return vec![(DAMAGED_METADATA_PRINCIPAL.to_string(), "viewer".to_string())];
    }
    let Some(v) = metadata.get("visible_to") else {
        return Vec::new(); // absent => unrestricted
    };
    let Some(arr) = v.as_array() else {
        // Present but malformed type (string/object/null/number/bool): fail
        // closed so a mis-shaped ACL never grants access. ns-748.
        tracing::warn!("malformed visible_to (not an array); failing closed");
        return vec![("__invalid_acl__".to_string(), "viewer".to_string())];
    };
    let parsed: Vec<(String, String)> = arr
        .iter()
        .filter_map(|v| {
            if let Some(s) = v.as_str() {
                Some((s.to_string(), "viewer".to_string()))
            } else if let Some(p) = v.get("principal").and_then(|p| p.as_str()) {
                let role = v
                    .get("role")
                    .and_then(|r| r.as_str())
                    .filter(|r| matches!(*r, "viewer" | "editor" | "owner"))
                    .unwrap_or("viewer");
                Some((p.to_string(), role.to_string()))
            } else {
                None
            }
        })
        .collect();
    // Same fail-closed rule as extract_visible_to: every element of a
    // non-empty array being malformed must not look like an
    // unrestricted ACL.
    if !arr.is_empty() && parsed.is_empty() {
        tracing::warn!("malformed non-empty visible_to ACL; failing closed");
        return vec![("__invalid_acl__".to_string(), "viewer".to_string())];
    }
    parsed
}

/// Validate `metadata.visible_to` shape for SHACL (`src/rdf/shacl.rs`).
pub fn validate_visible_to(vt: &Value) -> Vec<String> {
    let Some(arr) = vt.as_array() else {
        return vec!["visible_to must be an array".to_string()];
    };
    let mut errs = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        if let Some(s) = item.as_str() {
            if s.trim().is_empty() {
                errs.push(format!("visible_to[{idx}] must be a non-empty string"));
            }
        } else if let Some(obj) = item.as_object() {
            let p_ok = obj
                .get("principal")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !p_ok {
                errs.push(format!(
                    "visible_to[{idx}].principal must be a non-empty string"
                ));
            }
            if let Some(role) = obj.get("role").and_then(|v| v.as_str()) {
                if !matches!(role, "viewer" | "editor" | "owner") {
                    errs.push(format!(
                        "visible_to[{idx}].role must be viewer, editor, or owner"
                    ));
                }
            }
        } else {
            errs.push(format!(
                "visible_to[{idx}] must be a principal string or {{principal, role}} object"
            ));
        }
    }
    errs
}

/// §5.1 / §5.6 — derive resource owner from metadata fallbacks.
pub fn extract_resource_owner(user_id: &str, metadata: &Value) -> String {
    if !user_id.is_empty() {
        return user_id.to_string();
    }
    if let Some(s) = metadata.get("user_id").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    if let Some(s) = metadata
        .get("mesh")
        .and_then(|v| v.get("created_by"))
        .and_then(|v| v.as_str())
    {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    if let Some(s) = metadata
        .get("lifecycle")
        .and_then(|v| v.get("created_by"))
        .and_then(|v| v.as_str())
    {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    if let Some(s) = metadata
        .get("mesh")
        .and_then(|v| v.get("verified_signer_did"))
        .and_then(|v| v.as_str())
    {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    if let Some(s) = metadata.get("verified_signer_did").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    String::new()
}

/// §5.4 / §5.6 — read permission via allowed (viewer).
pub fn can_read_memory(principal: &str, user_id: &str, metadata: &Value) -> bool {
    allowed_with_roles(
        principal,
        &extract_resource_owner(user_id, metadata),
        "viewer",
        &extract_acl_with_roles(metadata),
    )
}

/// §5.4 / §5.6 — write permission via allowed (editor).
pub fn can_write_memory(principal: &str, user_id: &str, metadata: &Value) -> bool {
    allowed_with_roles(
        principal,
        &extract_resource_owner(user_id, metadata),
        "editor",
        &extract_acl_with_roles(metadata),
    )
}

/// True when a row carries an access list: `metadata.visible_to` is present,
/// even when JSON null. A malformed list (including null or a non-array)
/// still counts -- callers that gate writes on this must fail closed rather
/// than fall back to the no-access-list behavior.
pub fn has_access_list(metadata: &Value) -> bool {
    metadata.get("visible_to").is_some()
}

/// §5.4 / §5.6 — namespace write permission via ReBAC.
///
/// The namespace-level write gate:
/// - empty or whitespace-only namespace or principal is always denied
///   (fail-closed; blank credentials are not meaningful authorization inputs),
/// - `admin` always passes,
/// - a principal whose name exactly matches the namespace name is allowed
///   (namespace owner namesake convention),
/// - any other principal is denied (fail-closed).
pub fn can_write_namespace(
    _store: &crate::store::LadybugStore,
    namespace: &str,
    principal: Option<&str>,
) -> bool {
    let principal = principal.unwrap_or("");
    // Fail closed on blank credentials: an empty or whitespace-only namespace
    // or principal names nothing, so nothing can be authorized (R14 parity
    // with the store-level namespace guard).
    if namespace.trim().is_empty() || principal.trim().is_empty() {
        return false;
    }
    // admin bypass
    if principal == "admin" {
        return true;
    }
    // namespace owner namesake convention
    principal == namespace
}

/// Kinetic Action role check: verifies `principal` satisfies `required_role`
/// (`"editor"` or `"owner"`) on a target row.
pub fn can_execute_action_on_row(
    principal: &str,
    user_id: &str,
    required_role: &str,
    metadata: &Value,
) -> bool {
    if !matches!(required_role, "editor" | "owner") {
        return false;
    }
    allowed_with_roles(
        principal,
        &extract_resource_owner(user_id, metadata),
        required_role,
        &extract_acl_with_roles(metadata),
    )
}

/// Marker key placed on a synthetic metadata object when the stored JSON was
/// damaged/non-empty but unparseable. This must never be treated as public.
pub const DAMAGED_METADATA_SENTINEL_KEY: &str = "__ns_damaged_metadata__";
/// Principal token used in the synthetic ACL for damaged metadata.
pub const DAMAGED_METADATA_PRINCIPAL: &str = "__damaged_metadata__";

/// A metadata value that fails closed for non-admin visibility checks.
pub fn damaged_metadata_sentinel() -> Value {
    serde_json::json!({
        DAMAGED_METADATA_SENTINEL_KEY: true,
        "visible_to": [DAMAGED_METADATA_PRINCIPAL]
    })
}

/// True when `metadata` is the synthetic fail-closed sentinel for damaged JSON.
pub fn is_damaged_metadata(metadata: &Value) -> bool {
    metadata
        .get(DAMAGED_METADATA_SENTINEL_KEY)
        .and_then(Value::as_bool)
        == Some(true)
}

/// §5.6 — restricted when visible_to non-empty and lacks wildcard.
pub fn is_restricted(metadata: &Value) -> bool {
    if is_damaged_metadata(metadata) {
        return true;
    }
    let acl = extract_visible_to(metadata);
    !acl.is_empty() && !acl.iter().any(|e| e == "*")
}

/// §5.6 — publish allowed when unrestricted, wildcard, or peer intersection.
pub fn can_publish_to_mesh(metadata: &Value, peer_principals: &[String]) -> bool {
    if !is_restricted(metadata) {
        return true; // empty ACL or wildcard: nothing restricted to carve back
    }
    let acl = extract_visible_to(metadata);
    acl.iter().any(|e| peer_principals.iter().any(|p| p == e))
}

/// Shared lock for tests that mutate process-global env vars (`NEUROSTRATA_*`,
/// `HOME`/`USERPROFILE`). Daemon tests also take this lock so env-mutating
/// principal tests do not race across modules.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // §5.2 allowed — owner, stranger, wildcard, admin, empty user, unrestricted, restricted.
    #[test]
    fn allowed_owner_self() {
        assert!(allowed("alice", "alice", "viewer", &[]));
        assert!(allowed("alice", "alice", "editor", &[]));
    }

    #[test]
    fn allowed_stranger_restricted() {
        assert!(!allowed("bob", "alice", "viewer", &["alice".into()]));
        assert!(!allowed("bob", "alice", "editor", &["alice".into()]));
    }

    #[test]
    fn damaged_metadata_is_fail_closed_but_admin_and_owner_pass() {
        let damaged = damaged_metadata_sentinel();
        assert!(is_damaged_metadata(&damaged));
        assert!(is_restricted(&damaged));
        assert_eq!(
            extract_visible_to(&damaged),
            vec![DAMAGED_METADATA_PRINCIPAL.to_string()]
        );
        assert_eq!(
            extract_acl_with_roles(&damaged),
            vec![(DAMAGED_METADATA_PRINCIPAL.to_string(), "viewer".to_string())]
        );
        assert!(!can_read_memory("stranger", "alice", &damaged));
        assert!(can_read_memory("admin", "alice", &damaged));
        assert!(can_read_memory("alice", "alice", &damaged));
    }

    #[test]
    fn allowed_wildcard() {
        assert!(allowed("bob", "alice", "viewer", &["*".into()]));
        assert!(!allowed("bob", "alice", "editor", &["*".into()]));
    }

    #[test]
    fn allowed_admin_bypass() {
        assert!(allowed("admin", "alice", "viewer", &[]));
        assert!(allowed("admin", "alice", "editor", &[]));
    }

    #[test]
    fn allowed_empty_user_denied() {
        assert!(!allowed("", "alice", "viewer", &[]));
        assert!(!allowed("", "", "viewer", &[]));
        assert!(!allowed("   ", "alice", "viewer", &[]));
        assert!(!allowed("   ", "   ", "viewer", &[]));
    }

    #[test]
    fn allowed_unrestricted_empty_acl() {
        assert!(allowed("bob", "alice", "viewer", &[])); // owner handled above; stranger allowed when unrestricted
        assert!(allowed("charlie", "alice", "viewer", &[]));
    }

    #[test]
    fn allowed_restricted_acl_stranger_denied() {
        assert!(!allowed(
            "bob",
            "alice",
            "viewer",
            &["alice".into(), "charlie".into()]
        ));
    }

    // §5.2 check — exact match, no substring spoofing.
    #[test]
    fn check_exact_match() {
        assert!(check("alice", "alice", "resource"));
        assert!(check("resource", "alice", "resource"));
    }

    #[test]
    fn check_admin_bypass() {
        assert!(check("bob", "admin", "resource"));
    }

    #[test]
    fn check_negative_no_substring_spoof() {
        assert!(!check("alice", "malice", "resource")); // "alice" must NOT match "malice"
        assert!(!check("alice", "bob", "malice")); // exact only; predicate != resource when different
    }

    #[test]
    fn check_empty_user_denied() {
        assert!(!check("alice", "", "resource"));
        assert!(!check("alice", "   ", "resource"));
        assert!(!check("   ", "   ", "resource"));
    }

    // §5.3 resolve_principal — non-admin cannot spoof; admin can.
    #[test]
    fn resolve_principal_non_admin_ignored() {
        assert_eq!(resolve_principal("bob", Some("eve")), "bob");
        assert_eq!(resolve_principal("bob", None), "bob");
    }

    #[test]
    fn resolve_principal_admin_honors() {
        assert_eq!(resolve_principal("admin", Some("eve")), "eve");
        assert_eq!(resolve_principal("admin", Some("  eve  ")), "eve"); // trimmed
        assert_eq!(resolve_principal("admin", Some("")), "admin");
        assert_eq!(resolve_principal("admin", None), "admin");
        assert_eq!(resolve_principal("admin", Some("   ")), "admin");
    }

    pub(crate) struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }
    impl EnvGuard {
        pub(crate) fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            unsafe {
                std::env::set_var(key, val);
            }
            Self { key, prev }
        }
        pub(crate) fn unset(key: &'static str) -> Self {
            let prev = std::env::var(key).ok();
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, prev }
        }
        /// Change the value while keeping the original snapshot for `Drop`.
        pub(crate) fn update(&mut self, val: &str) {
            unsafe {
                std::env::set_var(self.key, val);
            }
        }
        /// Remove the key while keeping the original snapshot for `Drop`.
        pub(crate) fn clear(&mut self) {
            unsafe {
                std::env::remove_var(self.key);
            }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(v) = &self.prev {
                unsafe {
                    std::env::set_var(self.key, v);
                }
            } else {
                unsafe {
                    std::env::remove_var(self.key);
                }
            }
        }
    }

    /// Isolates `HOME`/`USERPROFILE` so tests never read the real user config.
    /// Lock-free (F0019): callers hold `ENV_LOCK` when the test mutates other
    /// environment variables; `HomeGuard` only owns the two home variables.
    pub(crate) struct HomeGuard {
        _dir: tempfile::TempDir,
        home: std::path::PathBuf,
        real_home: Option<std::path::PathBuf>,
        prev_home: Option<std::ffi::OsString>,
        prev_userprofile: Option<std::ffi::OsString>,
    }
    impl HomeGuard {
        pub(crate) fn empty() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let home = dir.path().to_path_buf();
            let real_home = crate::util::home_dir();
            let prev_home = std::env::var_os("HOME");
            let prev_userprofile = std::env::var_os("USERPROFILE");
            unsafe {
                std::env::set_var("HOME", &home);
            }
            unsafe {
                std::env::set_var("USERPROFILE", &home);
            }
            let guard = Self {
                _dir: dir,
                home,
                real_home,
                prev_home,
                prev_userprofile,
            };
            guard.assert_isolated();
            guard
        }
        /// The isolated home path tests build their fixtures under.
        pub(crate) fn home(&self) -> &std::path::Path {
            &self.home
        }
        /// F0019: prove home resolution reads only the isolated directory, not
        /// the developer's real `HOME`/`USERPROFILE`.
        pub(crate) fn assert_isolated(&self) {
            assert_eq!(
                std::env::var_os("HOME").map(std::path::PathBuf::from),
                Some(self.home.clone()),
                "HOME must resolve to the isolated test home"
            );
            assert_eq!(
                std::env::var_os("USERPROFILE").map(std::path::PathBuf::from),
                Some(self.home.clone()),
                "USERPROFILE must resolve to the isolated test home"
            );
            assert_eq!(
                crate::util::home_dir().as_deref(),
                Some(self.home.as_path()),
                "home resolution must not read the real user home"
            );
            if let Some(real) = &self.real_home {
                assert_ne!(
                    self.home.as_path(),
                    real.as_path(),
                    "the isolated home must differ from the real user home"
                );
            }
        }
        pub(crate) fn with_default_principal(principal: &str) -> Self {
            let g = Self::empty();
            g.publish_default_principal(principal);
            g
        }
        pub(crate) fn publish_default_principal(&self, principal: &str) {
            self.publish_config(&format!(r#"{{"default_principal":"{}"}}"#, principal));
        }
        /// Write the user config beside its final name and rename it into
        /// place: a store opening in another test must never read it half
        /// written.
        pub(crate) fn publish_config(&self, contents: &str) {
            let cfg_dir = self.home.join(".config").join("neurostrata");
            std::fs::create_dir_all(&cfg_dir).expect("mkdir config");
            let staged = cfg_dir.join("config.json.tmp");
            std::fs::write(&staged, contents).expect("write config");
            std::fs::rename(&staged, cfg_dir.join("config.json")).expect("publish config");
        }
    }
    impl Drop for HomeGuard {
        fn drop(&mut self) {
            if let Some(v) = &self.prev_home {
                unsafe {
                    std::env::set_var("HOME", v);
                }
            } else {
                unsafe {
                    std::env::remove_var("HOME");
                }
            }
            if let Some(v) = &self.prev_userprofile {
                unsafe {
                    std::env::set_var("USERPROFILE", v);
                }
            } else {
                unsafe {
                    std::env::remove_var("USERPROFILE");
                }
            }
        }
    }

    /// F0035: a config rewrite mid-process must be observed without restart.
    #[test]
    fn config_principal_rewrite_is_observed_without_restart() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = HomeGuard::with_default_principal("first-principal");
        let _p = EnvGuard::unset("NEUROSTRATA_PRINCIPAL");
        let _s = EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        assert_eq!(current_authenticated_principal(), "first-principal");
        home.publish_default_principal("second-principal");
        assert_eq!(current_authenticated_principal(), "second-principal");
        home.assert_isolated();
    }

    // Called by the ENV_LOCK poison regression test in src/server.rs.
    #[test]
    pub(crate) fn current_authenticated_principal_trims_and_ignores_empty() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = HomeGuard::empty();
        let _p = EnvGuard::set("NEUROSTRATA_PRINCIPAL", "  alice  ");
        let _s = EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        assert_eq!(current_authenticated_principal(), "alice");
    }

    /// #723 J-P1-5: a panicking env-mutating test must restore the variable
    /// through its RAII guard and must not make later env tests panic on the
    /// poisoned lock. Exercises the real lock and the converted site.
    #[test]
    fn a_panicking_env_test_restores_env_and_does_not_poison_other_tests() {
        let key = "NEUROSTRATA_STRICT_REBAC";
        let prev = {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::var(key).ok()
        };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _restore = EnvGuard::set(key, "1");
            panic!("simulated env test failure");
        }));
        assert!(panicked.is_err(), "the simulated test must panic");
        assert_eq!(
            std::env::var(key).ok(),
            prev,
            "a panicking env test must not leave the variable mutated"
        );
        assert!(
            ENV_LOCK.is_poisoned(),
            "the panic must have poisoned the lock so recovery is exercised"
        );
        // The real converted site and a fresh lock acquisition both recover.
        strict_mode_overrides_the_env_principal();
        current_authenticated_principal_trims_and_ignores_empty();
        drop(ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// #707 P2-3: strict mode is fail-closed and must not be overridable by the
    /// principal env var -- an override to "admin" included.
    #[test]
    pub(crate) fn strict_mode_overrides_the_env_principal() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = HomeGuard::empty();
        let _p = EnvGuard::set("NEUROSTRATA_PRINCIPAL", "admin");
        let _s = EnvGuard::set("NEUROSTRATA_STRICT_REBAC", "1");
        assert_eq!(current_authenticated_principal(), "anonymous");
    }

    // resolve_mcp_principal removed (dead in production; server::resolve_request_principal
    // is the request-path resolver). F12: split responsibilities documented at server resolver.
    // Coverage for resolve_request_principal lives in src/server.rs #[cfg(test)] mod tests
    // (kept out of rebac.rs because integration-test shims compile this module without mod server).

    /// #683: when nothing is configured, the default is non-privileged.
    // Called by the ENV_LOCK poison regression test in src/server.rs.
    #[test]
    pub(crate) fn default_principal_without_config_or_env_is_not_admin() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = HomeGuard::empty();
        let _p = EnvGuard::unset("NEUROSTRATA_PRINCIPAL");
        let _s = EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        let principal = current_authenticated_principal();
        assert_ne!(principal, "admin");
        assert_eq!(principal, "anonymous");
    }

    // §5.6 / §5.7 backward compatibility — visible_to absent → allowed.
    #[test]
    fn can_read_memory_backward_compat_no_visible_to() {
        let meta = serde_json::json!({"user_id":"alice"});
        assert!(can_read_memory("bob", "alice", &meta));
    }

    #[test]
    fn can_write_memory_backward_compat_no_visible_to() {
        let meta = serde_json::json!({"user_id":"alice"});
        assert!(!can_write_memory("bob", "alice", &meta)); // editor restricted to owner/admin
        assert!(can_write_memory("alice", "alice", &meta));
    }

    #[test]
    fn has_access_list_is_presence_not_permissiveness() {
        assert!(!has_access_list(&serde_json::json!({})));
        assert!(has_access_list(&serde_json::json!({ "visible_to": null })));
        assert!(has_access_list(&serde_json::json!({ "visible_to": [] })));
        assert!(has_access_list(
            &serde_json::json!({ "visible_to": "alice" })
        ));
    }

    #[test]
    fn can_read_memory_restricted_stranger_denied() {
        let meta = serde_json::json!({"visible_to":["alice"],"user_id":"alice"});
        assert!(!can_read_memory("bob", "alice", &meta));
        assert!(can_read_memory("alice", "alice", &meta));
    }

    #[test]
    fn extract_visible_to_empty_and_array() {
        assert!(extract_visible_to(&serde_json::json!({})).is_empty());
        assert_eq!(
            extract_visible_to(&serde_json::json!({"visible_to":["a","b"]})),
            vec!["a", "b"]
        );
    }

    // §5.6 role-aware ACLs — {principal, role} objects honor their role.
    #[test]
    fn extract_acl_with_roles_strings_default_viewer() {
        let entries = extract_acl_with_roles(
            &serde_json::json!({"visible_to":["bob", {"principal":"alice","role":"editor"}]}),
        );
        assert_eq!(
            entries,
            vec![
                ("bob".to_string(), "viewer".to_string()),
                ("alice".to_string(), "editor".to_string()),
            ]
        );
    }

    #[test]
    fn role_editor_entry_grants_editor_and_viewer_not_owner() {
        let meta = serde_json::json!({
            "user_id": "alice",
            "visible_to": [{ "principal": "bob", "role": "editor" }]
        });
        assert!(
            can_write_memory("bob", "alice", &meta),
            "editor entry grants editor"
        );
        assert!(
            can_read_memory("bob", "alice", &meta),
            "editor entry grants viewer"
        );
        assert!(
            !allowed_with_roles("bob", "alice", "owner", &extract_acl_with_roles(&meta)),
            "editor entry must NOT grant owner"
        );
    }

    #[test]
    fn wildcard_editor_entry_grants_editor_only() {
        let meta = serde_json::json!({
            "visible_to": [{ "principal": "*", "role": "editor" }]
        });
        assert!(allowed_with_roles(
            "stranger",
            "alice",
            "editor",
            &extract_acl_with_roles(&meta)
        ));
        assert!(allowed_with_roles(
            "stranger",
            "alice",
            "viewer",
            &extract_acl_with_roles(&meta)
        ));
        assert!(!allowed_with_roles(
            "stranger",
            "alice",
            "owner",
            &extract_acl_with_roles(&meta)
        ));
    }

    #[test]
    fn is_restricted_and_publish() {
        assert!(!is_restricted(&serde_json::json!({"visible_to":[]})));
        assert!(is_restricted(&serde_json::json!({"visible_to":["alice"]})));
        assert!(!is_restricted(&serde_json::json!({"visible_to":["*"]})));
        assert!(can_publish_to_mesh(
            &serde_json::json!({"visible_to":["alice"]}),
            &["alice".into()]
        ));
        assert!(can_publish_to_mesh(
            &serde_json::json!({"visible_to":["*"]}),
            &[]
        ));
    }

    // §5.6 fail-closed — a non-empty visible_to array whose every element is
    // malformed must NOT collapse to an unrestricted ACL (which
    // allowed_with_roles treats as public viewer access).
    #[test]
    fn malformed_non_empty_visible_to_fails_closed() {
        let meta = serde_json::json!({"user_id":"alice","visible_to":[42]});
        assert_eq!(extract_visible_to(&meta), vec!["__invalid_acl__"]);
        assert_eq!(
            extract_acl_with_roles(&meta),
            vec![("__invalid_acl__".to_string(), "viewer".to_string())]
        );
        assert!(!allowed(
            "bob",
            "alice",
            "viewer",
            &extract_visible_to(&meta)
        ));
        assert!(!can_read_memory("bob", "alice", &meta));
        // Malformed elements paired with a valid one still parse the valid one.
        let mixed = serde_json::json!({"user_id":"alice","visible_to":[42,"bob"]});
        assert!(can_read_memory("bob", "alice", &mixed));
        assert!(!can_read_memory("carol", "alice", &mixed));
    }

    // P1 (ns-748): a present but malformed visible_to (scalar/object/null) must
    // fail closed, not collapse to an unrestricted ACL. Absent visible_to keeps
    // the backward-compatible unrestricted read behavior.
    #[test]
    fn present_malformed_visible_to_scalar_fails_closed() {
        let meta = serde_json::json!({"user_id":"alice","visible_to":"alice"});
        assert_eq!(extract_visible_to(&meta), vec!["__invalid_acl__"]);
        assert_eq!(
            extract_acl_with_roles(&meta),
            vec![("__invalid_acl__".to_string(), "viewer".to_string())]
        );
        assert!(!can_read_memory("bob", "alice", &meta));
        // Owner/admin bypasses are independent of ACL parsing.
        assert!(can_read_memory("alice", "alice", &meta));
        assert!(can_read_memory("admin", "alice", &meta));
    }

    #[test]
    fn present_malformed_visible_to_object_fails_closed() {
        let meta = serde_json::json!({"user_id":"alice","visible_to":{"principal":"alice"}});
        assert_eq!(extract_visible_to(&meta), vec!["__invalid_acl__"]);
        assert!(!can_read_memory("bob", "alice", &meta));
    }

    #[test]
    fn present_malformed_visible_to_null_fails_closed() {
        let meta = serde_json::json!({"user_id":"alice","visible_to":null});
        assert_eq!(extract_visible_to(&meta), vec!["__invalid_acl__"]);
        assert!(!can_read_memory("bob", "alice", &meta));
    }

    // §5.4 / §5.6 namespace write gate must fail closed on blank credentials:
    // an empty or whitespace-only namespace or principal names nothing, so no
    // authorization can be meaningful. Adversarial cases: blank==blank used to
    // authorize via the namesake rule, and the admin bypass honored a blank
    // namespace.
    fn namespace_gate_store() -> (tempfile::TempDir, crate::store::LadybugStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("db");
        let store = crate::store::LadybugStore::new(path, 4).expect("store init");
        (dir, store)
    }

    #[test]
    fn can_write_namespace_rejects_blank_namespace() {
        let (_dir, store) = namespace_gate_store();
        assert!(
            !can_write_namespace(&store, "", None),
            "empty namespace, no principal"
        );
        assert!(
            !can_write_namespace(&store, "", Some("")),
            "empty namespace, empty principal"
        );
        assert!(
            !can_write_namespace(&store, "", Some("admin")),
            "empty namespace, admin"
        );
        assert!(
            !can_write_namespace(&store, "", Some("alice")),
            "empty namespace, owner namesake"
        );
        assert!(
            !can_write_namespace(&store, "   ", None),
            "spaces namespace"
        );
        assert!(
            !can_write_namespace(&store, "  ", Some("  ")),
            "spaces namespace, spaces principal"
        );
        assert!(
            !can_write_namespace(&store, "\t\n", Some("\t\n")),
            "control-whitespace match"
        );
        assert!(
            !can_write_namespace(&store, "  ", Some("admin")),
            "spaces namespace, admin"
        );
    }

    #[test]
    fn can_write_namespace_rejects_blank_principal() {
        let (_dir, store) = namespace_gate_store();
        assert!(
            !can_write_namespace(&store, "ns", Some("")),
            "empty principal"
        );
        assert!(
            !can_write_namespace(&store, "ns", Some("   ")),
            "spaces principal"
        );
        assert!(
            !can_write_namespace(&store, "ns", Some("\t")),
            "tab principal"
        );
        assert!(
            !can_write_namespace(&store, "  ", Some("")),
            "blank namespace, empty principal"
        );
        assert!(
            !can_write_namespace(&store, "", Some("   ")),
            "empty namespace, spaces principal"
        );
    }

    #[test]
    fn can_write_namespace_preserves_non_blank_behavior() {
        let (_dir, store) = namespace_gate_store();
        assert!(
            can_write_namespace(&store, "ns", Some("admin")),
            "admin bypass preserved"
        );
        assert!(
            can_write_namespace(&store, "ns", Some("ns")),
            "namesake convention preserved"
        );
        assert!(
            !can_write_namespace(&store, "ns", Some("bob")),
            "stranger denied"
        );
        assert!(
            !can_write_namespace(&store, "ns", None),
            "absent principal denied"
        );
        assert!(
            can_write_namespace(&store, " ns ", Some(" ns ")),
            "non-blank whitespace namesake kept"
        );
        assert!(
            !can_write_namespace(&store, "ns", Some(" ns ")),
            "exact match only, no trim-spoof"
        );
    }

    #[test]
    fn action_role_check_enforces_editor_or_owner_and_blocks_viewer() {
        let meta = serde_json::json!({
            "visible_to": [
                {"principal": "bob-viewer", "role": "viewer"},
                {"principal": "carol-editor", "role": "editor"},
                {"principal": "dave-owner", "role": "owner"}
            ]
        });
        assert!(!can_execute_action_on_row(
            "bob-viewer",
            "alice",
            "editor",
            &meta
        ));
        assert!(can_execute_action_on_row(
            "carol-editor",
            "alice",
            "editor",
            &meta
        ));
        assert!(!can_execute_action_on_row(
            "carol-editor",
            "alice",
            "owner",
            &meta
        ));
        assert!(can_execute_action_on_row(
            "dave-owner",
            "alice",
            "owner",
            &meta
        ));
        assert!(can_execute_action_on_row("alice", "alice", "owner", &meta));
        assert!(can_execute_action_on_row("admin", "alice", "owner", &meta));
    }
}
