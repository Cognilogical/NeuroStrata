//! Single source of truth for the daemon's loopback bind/dial address.
//!
//! Every component that binds or dials the daemon resolves its address here:
//! the daemon entry point, the MCP proxy, CLI paths, and setup health checks.
//! The resolver accepts only numeric loopback addresses (`127.0.0.0/8` and
//! `::1`); a non-loopback value is refused with a named restriction error.

use std::net::SocketAddr;
use std::sync::OnceLock;

/// Process-wide address installed once by `run()` from the CLI flag,
/// environment, and config. Direct callers in tests fall back to resolving
/// live, so no component keeps a private copy of the address.
static INSTALLED: OnceLock<DaemonAddr> = OnceLock::new();

/// Default address, used when no flag, environment variable, or config field
/// selects one.
pub(crate) const DEFAULT_ADDR: &str = "127.0.0.1:34343";

/// Full `host:port` override.
pub(crate) const ENV_ADDR: &str = "NEUROSTRATA_DAEMON_ADDR";

/// Port-only compatibility override. It changes only the port of the address
/// selected by the config file (or the built-in default when no config field
/// is set).
pub(crate) const ENV_PORT: &str = "NEUROSTRATA_DAEMON_PORT";

/// Which precedence rung supplied the resolved address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonAddrSource {
    CliFlag,
    EnvAddr,
    EnvPort,
    Config,
    Default,
}

impl DaemonAddrSource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CliFlag => "--addr",
            Self::EnvAddr => ENV_ADDR,
            Self::EnvPort => ENV_PORT,
            Self::Config => "config daemon_addr",
            Self::Default => "default",
        }
    }
}

/// A validated loopback daemon address plus the source that selected it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DaemonAddr {
    addr: String,
    source: DaemonAddrSource,
}

impl DaemonAddr {
    fn new(socket: SocketAddr, source: DaemonAddrSource) -> Self {
        Self {
            addr: socket.to_string(),
            source,
        }
    }

    pub(crate) fn addr(&self) -> &str {
        &self.addr
    }

    pub(crate) fn source(&self) -> DaemonAddrSource {
        self.source
    }

    /// Full HTTP URL for a route such as `/health` or `/mcp`.
    pub(crate) fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    pub(crate) fn health_url(&self) -> String {
        self.url("/health")
    }

    /// Address and deciding source, for status and diagnostic output.
    pub(crate) fn status_description(&self) -> String {
        format!("{} (source: {})", self.addr, self.source.label())
    }
}

/// Validate a numeric loopback `host:port` value from a named origin.
pub(crate) fn validate_loopback_addr(raw: &str, origin: &str) -> anyhow::Result<SocketAddr> {
    let socket: SocketAddr = raw.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "loopback-only daemon address required: {origin} must be a numeric loopback \
             host:port in 127.0.0.0/8 or ::1 (got {raw:?})"
        )
    })?;
    if !socket.ip().is_loopback() {
        anyhow::bail!(
            "loopback-only daemon address required: {origin} selected non-loopback {} \
             (allowed: 127.0.0.0/8 or ::1)",
            socket.ip()
        );
    }
    if socket.port() == 0 {
        anyhow::bail!(
            "daemon address {origin} must not use port 0: clients and health checks \
             cannot reach the OS-assigned ephemeral port"
        );
    }
    Ok(socket)
}

/// Pure precedence resolver: CLI flag > `NEUROSTRATA_DAEMON_ADDR` >
/// `NEUROSTRATA_DAEMON_PORT` > config `daemon_addr` > built-in default.
pub(crate) fn resolve_from(
    cli_addr: Option<&str>,
    env_addr: Option<&str>,
    env_port: Option<&str>,
    config_addr: Option<&str>,
) -> anyhow::Result<DaemonAddr> {
    if let Some(raw) = cli_addr {
        return Ok(DaemonAddr::new(
            validate_loopback_addr(raw, "--addr")?,
            DaemonAddrSource::CliFlag,
        ));
    }
    if let Some(raw) = non_empty(env_addr) {
        return Ok(DaemonAddr::new(
            validate_loopback_addr(raw, ENV_ADDR)?,
            DaemonAddrSource::EnvAddr,
        ));
    }

    let config_raw = non_empty(config_addr);
    let (base, base_source) = match config_raw {
        Some(raw) => (
            validate_loopback_addr(raw, "config daemon_addr")?,
            DaemonAddrSource::Config,
        ),
        None => (
            validate_loopback_addr(DEFAULT_ADDR, "default")?,
            DaemonAddrSource::Default,
        ),
    };

    if let Some(raw) = non_empty(env_port) {
        let port: u16 = raw.trim().parse().map_err(|_| {
            anyhow::anyhow!(
                "invalid {ENV_PORT} port {raw:?}: expected an integer port in 1..=65535"
            )
        })?;
        if port == 0 {
            anyhow::bail!(
                "{ENV_PORT} must not use port 0: clients and health checks cannot reach \
                 the OS-assigned ephemeral port"
            );
        }
        return Ok(DaemonAddr::new(
            SocketAddr::new(base.ip(), port),
            DaemonAddrSource::EnvPort,
        ));
    }

    Ok(DaemonAddr::new(base, base_source))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// Resolve from the live environment and config file, with an optional CLI
/// `--addr` override.
pub(crate) fn resolve(cli_addr: Option<&str>) -> anyhow::Result<DaemonAddr> {
    let env_addr = std::env::var(ENV_ADDR).ok();
    let env_port = std::env::var(ENV_PORT).ok();
    if cli_addr.is_some() || non_empty(env_addr.as_deref()).is_some() {
        return resolve_from(cli_addr, env_addr.as_deref(), env_port.as_deref(), None);
    }

    let config_addr = match crate::config::Config::default_path() {
        Ok(path) if path.exists() => crate::config::Config::load_from(&path)?.daemon_addr,
        _ => None,
    };
    resolve_from(
        None,
        env_addr.as_deref(),
        env_port.as_deref(),
        config_addr.as_deref(),
    )
}

/// Resolve and install the process-wide address. Called once at CLI start so
/// every later component reads the same decision.
pub(crate) fn install(cli_addr: Option<&str>) -> anyhow::Result<DaemonAddr> {
    let addr = resolve(cli_addr)?;
    let _ = INSTALLED.set(addr.clone());
    Ok(addr)
}

/// The installed address, or a live resolution for callers that never went
/// through `run()` (unit tests and in-process helpers).
pub(crate) fn current_result() -> anyhow::Result<DaemonAddr> {
    if let Some(addr) = INSTALLED.get() {
        return Ok(addr.clone());
    }
    resolve(None)
}

/// Best-effort address for non-Result call sites. Before `run()` installs one,
/// this is the built-in default rather than an ambient environment read, so
/// unit tests never pick up another test's temporary environment.
pub(crate) fn current_or_default() -> DaemonAddr {
    if let Some(addr) = INSTALLED.get() {
        return addr.clone();
    }
    resolve_from(None, None, None, None).expect("built-in default is loopback")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rebac::tests::{EnvGuard, HomeGuard};
    use std::fs;

    fn resolved(
        cli: Option<&str>,
        env_addr: Option<&str>,
        env_port: Option<&str>,
        config: Option<&str>,
    ) -> DaemonAddr {
        resolve_from(cli, env_addr, env_port, config).expect("valid loopback address")
    }

    #[test]
    fn default_resolves_to_loopback_default_with_source_default() {
        let addr = resolved(None, None, None, None);
        assert_eq!(addr.addr(), "127.0.0.1:34343");
        assert_eq!(addr.source(), DaemonAddrSource::Default);
        assert_eq!(addr.health_url(), "http://127.0.0.1:34343/health");
        assert_eq!(addr.url("/mcp"), "http://127.0.0.1:34343/mcp");
        assert_eq!(
            addr.status_description(),
            "127.0.0.1:34343 (source: default)"
        );
    }

    #[test]
    fn config_rung_selects_the_configured_loopback_address() {
        let addr = resolved(None, None, None, Some("127.0.0.2:34444"));
        assert_eq!(addr.addr(), "127.0.0.2:34444");
        assert_eq!(addr.source(), DaemonAddrSource::Config);
        assert_eq!(
            addr.status_description(),
            "127.0.0.2:34444 (source: config daemon_addr)"
        );
    }

    #[test]
    fn env_port_overrides_only_the_port_of_the_lower_rung() {
        let from_config = resolved(None, None, Some("35555"), Some("127.0.0.2:34444"));
        assert_eq!(from_config.addr(), "127.0.0.2:35555");
        assert_eq!(from_config.source(), DaemonAddrSource::EnvPort);

        let from_default = resolved(None, None, Some("35555"), None);
        assert_eq!(from_default.addr(), "127.0.0.1:35555");
        assert_eq!(from_default.source(), DaemonAddrSource::EnvPort);
    }

    #[test]
    fn env_addr_overrides_env_port_and_config() {
        let addr = resolved(
            None,
            Some("127.0.0.3:36666"),
            Some("35555"),
            Some("127.0.0.2:34444"),
        );
        assert_eq!(addr.addr(), "127.0.0.3:36666");
        assert_eq!(addr.source(), DaemonAddrSource::EnvAddr);
        assert_eq!(
            addr.status_description(),
            "127.0.0.3:36666 (source: NEUROSTRATA_DAEMON_ADDR)"
        );
    }

    #[test]
    fn cli_flag_overrides_every_lower_rung() {
        let addr = resolved(
            Some("127.0.0.4:37777"),
            Some("127.0.0.3:36666"),
            Some("35555"),
            Some("127.0.0.2:34444"),
        );
        assert_eq!(addr.addr(), "127.0.0.4:37777");
        assert_eq!(addr.source(), DaemonAddrSource::CliFlag);
        assert_eq!(
            addr.status_description(),
            "127.0.0.4:37777 (source: --addr)"
        );
    }

    #[test]
    fn loopback_range_and_ipv6_loopback_are_accepted() {
        let range = resolved(Some("127.9.8.7:4000"), None, None, None);
        assert_eq!(range.addr(), "127.9.8.7:4000");
        assert_eq!(range.url("/info"), "http://127.9.8.7:4000/info");

        let ipv6 = resolved(Some("[::1]:4001"), None, None, None);
        assert_eq!(ipv6.addr(), "[::1]:4001");
        assert_eq!(ipv6.health_url(), "http://[::1]:4001/health");
    }

    #[test]
    fn non_loopback_values_are_refused_at_every_rung_with_the_named_restriction() {
        for (label, value, source_name) in [
            ("cli", "0.0.0.0:34343", "--addr"),
            ("env addr", "192.168.1.10:34343", ENV_ADDR),
            ("config", "[::]:34343", "config daemon_addr"),
            ("public v6", "[2001:db8::1]:34343", "config daemon_addr"),
        ] {
            let err = match label {
                "cli" => resolve_from(Some(value), None, None, None).unwrap_err(),
                "env addr" => resolve_from(None, Some(value), None, None).unwrap_err(),
                "config" | "public v6" => resolve_from(None, None, None, Some(value)).unwrap_err(),
                _ => unreachable!(),
            };
            let said = err.to_string();
            assert!(
                said.contains("loopback-only")
                    && said.contains("non-loopback")
                    && said.contains("127.0.0.0/8")
                    && said.contains("::1")
                    && said.contains(source_name),
                "{label}: the refusal must name the restriction and its source: {said}"
            );
        }
    }

    #[test]
    fn config_host_is_validated_before_an_env_port_override_is_applied() {
        let err = resolve_from(None, None, Some("35555"), Some("0.0.0.0:34343")).unwrap_err();
        let said = err.to_string();
        assert!(
            said.contains("loopback-only") && said.contains("daemon_addr"),
            "{said}"
        );
    }

    #[test]
    fn malformed_addresses_and_ports_are_refused_by_name() {
        let bad_addr = resolve_from(Some("localhost:34343"), None, None, None).unwrap_err();
        let said = bad_addr.to_string();
        assert!(
            said.contains("loopback-only") && said.contains("--addr"),
            "{said}"
        );

        let bad_port = resolve_from(None, None, Some("not-a-port"), None).unwrap_err();
        let said = bad_port.to_string();
        assert!(said.contains(ENV_PORT) && said.contains("port"), "{said}");
    }

    #[test]
    fn port_zero_is_refused_at_every_rung() {
        for (label, value, source_name) in [
            ("cli", "127.0.0.1:0", "--addr"),
            ("env addr", "127.0.0.1:0", ENV_ADDR),
            ("config", "127.0.0.1:0", "config daemon_addr"),
            ("ipv6", "[::1]:0", "--addr"),
        ] {
            let err = match label {
                "cli" | "ipv6" => resolve_from(Some(value), None, None, None).unwrap_err(),
                "env addr" => resolve_from(None, Some(value), None, None).unwrap_err(),
                "config" => resolve_from(None, None, None, Some(value)).unwrap_err(),
                _ => unreachable!(),
            };
            let said = err.to_string();
            assert!(
                said.contains("port 0") && said.contains(source_name),
                "{label}: port zero must be refused by name with its source: {said}"
            );
        }

        let env_port = resolve_from(None, None, Some("0"), None).unwrap_err();
        let said = env_port.to_string();
        assert!(said.contains("port 0") && said.contains(ENV_PORT), "{said}");
    }

    #[test]
    fn clean_environment_resolves_the_builtin_default() {
        let _env = crate::test_support::env_test_lock();
        let _home = HomeGuard::empty();
        let _addr = EnvGuard::unset(ENV_ADDR);
        let _port = EnvGuard::unset(ENV_PORT);

        let addr = resolve(None).expect("clean environment resolves the default");
        assert_eq!(addr.addr(), DEFAULT_ADDR);
        assert_eq!(addr.source(), DaemonAddrSource::Default);
    }

    #[test]
    fn live_resolution_reads_the_config_field_and_env_wins_over_it() {
        let _env = crate::test_support::env_test_lock();
        let home = HomeGuard::empty();
        let config_dir = home.home().join(".config").join("neurostrata");
        fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("config.json");
        fs::write(
            &config_path,
            r#"{"db_path":"test.db","daemon_addr":"127.0.0.5:34567"}"#,
        )
        .unwrap();
        let _addr = EnvGuard::unset(ENV_ADDR);
        let _port = EnvGuard::unset(ENV_PORT);

        let from_config = resolve(None).expect("config daemon_addr resolves");
        assert_eq!(from_config.addr(), "127.0.0.5:34567");
        assert_eq!(from_config.source(), DaemonAddrSource::Config);

        let _env_addr = EnvGuard::set(ENV_ADDR, "127.0.0.6:35678");
        let from_env = resolve(None).expect("env overrides config");
        assert_eq!(from_env.addr(), "127.0.0.6:35678");
        assert_eq!(from_env.source(), DaemonAddrSource::EnvAddr);
    }

    #[test]
    fn non_loopback_config_is_refused_when_resolved_live() {
        let _env = crate::test_support::env_test_lock();
        let home = HomeGuard::empty();
        let config_dir = home.home().join(".config").join("neurostrata");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.json"),
            r#"{"db_path":"test.db","daemon_addr":"0.0.0.0:34343"}"#,
        )
        .unwrap();
        let _addr = EnvGuard::unset(ENV_ADDR);
        let _port = EnvGuard::unset(ENV_PORT);

        let err = resolve(None).expect_err("non-loopback config must fail");
        let said = err.to_string();
        assert!(
            said.contains("loopback-only") && said.contains("daemon_addr"),
            "{said}"
        );
    }
}
