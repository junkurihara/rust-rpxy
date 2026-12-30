use crate::{
  constants::*,
  error::{anyhow, ensure},
  log::warn,
};
use ahash::HashMap;
use rpxy_lib::{AppConfig, AppConfigList, ProxyConfig, ReverseProxyConfig, TlsConfig, UpstreamUri, reexports::Uri};
// `IpNet` parses proxy-protocol trusted-proxy CIDRs (proxy-protocol only) and is also exercised
// feature-independently by the unit tests, which reach it through `use super::*`.
#[cfg(any(feature = "proxy-protocol", test))]
use rpxy_lib::reexports::IpNet;
use rpxy_trusted_proxies::resolve_trusted_proxy_entries;
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use tokio::time::Duration;

#[cfg(feature = "proxy-protocol")]
use rpxy_lib::TcpRecvProxyProtocolConfig;

#[cfg(feature = "health-check")]
use rpxy_lib::{HealthCheckConfig, HealthCheckType, LOAD_BALANCE_PRIMARY_BACKUP};

#[cfg(feature = "sticky-cookie")]
use std::sync::Arc;

#[cfg(feature = "sticky-cookie")]
use rpxy_lib::{LOAD_BALANCE_STICKY_ROUND_ROBIN, StickyCookieSecret, validate_sticky_cookie_aad_component};

/// Helper type that accepts both a single string and an array of strings in TOML.
///
/// This enables backward-compatible multi-value support:
/// ```toml
/// listen_address_v4 = '192.168.1.1'          # single
/// listen_address_v4 = ['192.168.1.1', '10.0.0.1']  # multiple
/// ```
#[derive(Deserialize, Debug, PartialEq, Eq, Clone)]
#[serde(untagged)]
pub enum OneOrMany {
  One(String),
  Many(Vec<String>),
}

impl OneOrMany {
  /// Convert into a `Vec<String>` regardless of variant.
  pub fn into_vec(self) -> Vec<String> {
    match self {
      OneOrMany::One(s) => vec![s],
      OneOrMany::Many(v) => v,
    }
  }
}

/// Accepts either a TOML integer (bytes) or a string with an optional binary
/// suffix (`"256k"`, `"10m"`, `"1g"`) or the literal `"unlimited"`.
/// Used for `request_max_body_size` at the top-level config.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum BodySizeValue {
  Integer(i64),
  String(String),
}

fn parse_body_size(value: BodySizeValue, key_name: &str) -> Result<Option<usize>, anyhow::Error> {
  match value {
    BodySizeValue::Integer(n) => {
      ensure!(n >= 0, "{key_name} must not be negative, got {n}");
      if n == 0 {
        Ok(None)
      } else {
        Ok(Some(usize::try_from(n).map_err(|_| {
          anyhow!("{key_name} value {n} overflows platform address space")
        })?))
      }
    }
    BodySizeValue::String(s) => parse_body_size_string(&s, key_name),
  }
}

fn parse_body_size_string(s: &str, key_name: &str) -> Result<Option<usize>, anyhow::Error> {
  let s = s.trim();
  ensure!(!s.is_empty(), "{key_name} must not be an empty string");
  if s.eq_ignore_ascii_case("unlimited") {
    return Ok(None);
  }
  let (digits, multiplier) = if let Some(d) = s.strip_suffix(|c: char| "kKmMgG".contains(c)) {
    let suffix = s.as_bytes()[s.len() - 1];
    let mult: u64 = match suffix {
      b'k' | b'K' => 1024,
      b'm' | b'M' => 1024 * 1024,
      b'g' | b'G' => 1024 * 1024 * 1024,
      _ => unreachable!(),
    };
    (d.trim(), mult)
  } else {
    (s, 1u64)
  };
  // Enforce digits-only (the approved grammar is `^\s*(\d+)\s*([kKmMgG])?\s*$`).
  // `u64::from_str` would otherwise accept a leading `+` (e.g. "+1", "+1m").
  ensure!(
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
    "{key_name} has invalid format: {s:?}"
  );
  let n: u64 = digits.parse().map_err(|_| anyhow!("{key_name} has invalid format: {s:?}"))?;
  if n == 0 {
    return Ok(None);
  }
  let bytes = n
    .checked_mul(multiplier)
    .ok_or_else(|| anyhow!("{key_name} value {s:?} overflows u64"))?;
  let result = usize::try_from(bytes).map_err(|_| anyhow!("{key_name} value {s:?} overflows platform address space"))?;
  Ok(Some(result))
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
/// Main configuration structure parsed from the TOML file.
///
/// # Fields
/// - `listen_port`: Optional TCP port for HTTP.
/// - `listen_port_tls`: Optional TCP port for HTTPS/TLS.
/// - `listen_address_v4`: Optional IPv4 address(es) to bind (default: 0.0.0.0). Accepts a single string or an array.
/// - `listen_address_v6`: Optional IPv6 address(es) to bind (default: ::). Accepts a single string or an array.
/// - `listen_ipv6`: Enable IPv6 listening. If listen_address_v6 is not specified, binds to '::' when true, and disables IPv6 when false (default: false).
/// - `public_https_port`: Optional client-visible HTTPS/H3 port used for redirects and Alt-Svc.
/// - `tcp_listen_backlog`: Optional TCP backlog size.
/// - `max_concurrent_streams`: Optional max concurrent streams.
/// - `max_clients`: Optional process-wide shared H1/H2 connection cap.
/// - `max_clients_per_ip`: Removed-key tombstone; any configured value is rejected.
/// - `trusted_forwarded_proxies`: Optional CIDR(s) or built-in alias names whose incoming forwarding headers are trusted.
/// - `redact_query_in_access_log`: Optional. Redact query-string values in the access log (default: false).
/// - `request_max_body_size`: Optional maximum inbound request body size (h1/h2/h3 by default). Defaults to 256 MiB. Accepts an integer (bytes) or a string with a suffix (`"256k"`, `"10m"`, `"1g"`); set `0` or `"unlimited"` for no limit.
/// - `apps`: Optional application definitions.
/// - `default_app`: Optional default application name.
/// - `experimental`: Optional experimental features.
pub struct ConfigToml {
  pub listen_port: Option<u16>,
  pub listen_port_tls: Option<u16>,
  pub listen_address_v4: Option<OneOrMany>,
  pub listen_address_v6: Option<OneOrMany>,
  pub listen_ipv6: Option<bool>,
  pub public_https_port: Option<u16>,
  /// Removed in 0.13. Keep this tombstone so old configs fail with a clear error
  /// instead of being accepted as an ignored unknown field.
  pub https_redirection_port: Option<u16>,
  pub tcp_listen_backlog: Option<u32>,
  pub max_concurrent_streams: Option<u32>,
  pub max_clients: Option<u32>,
  /// Removed in 0.14.0. Keep this tombstone through the 0.14.x line so old configs
  /// fail with migration guidance instead of being accepted as ignored unknown fields.
  pub max_clients_per_ip: Option<u32>,
  #[cfg(feature = "sticky-cookie")]
  pub sticky_cookie_secret: Option<String>,
  pub trusted_forwarded_proxies: Option<OneOrMany>,
  pub redact_query_in_access_log: Option<bool>,
  /// Maximum inbound request body size (h1/h2/h3 by default). Accepts an integer
  /// (bytes) or a string with a binary suffix (`"256k"`, `"10m"`, `"1g"`). Set to
  /// `0` or `"unlimited"` for no limit. When unset the loader substitutes the
  /// default (`DEFAULTS::REQUEST_MAX_BODY_SIZE`, 256 MiB).
  pub request_max_body_size: Option<BodySizeValue>,
  pub apps: Option<Apps>,
  pub default_app: Option<String>,
  pub experimental: Option<Experimental>,
}

/// Extension trait for config validation and building
pub trait ConfigTomlExt {
  fn validate_and_build_settings(&self) -> Result<(ProxyConfig, AppConfigList), anyhow::Error>;
  #[cfg(feature = "sticky-cookie")]
  fn validate_and_build_sticky_cookie_secret(&self) -> Result<Option<Arc<StickyCookieSecret>>, anyhow::Error>;
}

impl ConfigTomlExt for ConfigToml {
  fn validate_and_build_settings(&self) -> Result<(ProxyConfig, AppConfigList), anyhow::Error> {
    let proxy_config: ProxyConfig = self.try_into()?;
    let apps = self.apps.as_ref().ok_or(anyhow!("Missing application spec"))?;

    // Ensure at least one app is defined
    ensure!(!apps.0.is_empty(), "Wrong application spec.");

    // Helper: all apps have TLS
    let all_apps_have_tls = apps.0.values().all(|app| app.tls.is_some());

    // Helper: all apps have https_redirection unset
    let all_apps_no_https_redirection = apps.0.values().all(|app| {
      if let Some(tls) = app.tls.as_ref() {
        tls.https_redirection.is_none()
      } else {
        true
      }
    });

    if proxy_config.http_port.is_none() {
      ensure!(all_apps_have_tls, "Some apps serve only plaintext HTTP");
    }
    if proxy_config.public_https_port.is_some() {
      // When public_https_port is specified or derived, at least TLS is enabled globally.
      // This includes a case that plaintext HTTP listener is not enabled.
      ensure!(
        proxy_config.https_port.is_some(),
        "`public_https_port` can only be set when the TLS listener `listen_port_tls` is configured"
      );
    }
    if !(proxy_config.https_port.is_some() && proxy_config.http_port.is_some()) {
      ensure!(
        all_apps_no_https_redirection,
        "https_redirection can be specified only when both http_port and https_port are specified. Just remove https_redirection settings in each app."
      );
    }

    // Build AppConfigList
    let mut app_config_list_inner = Vec::<AppConfig>::new();
    for (app_name, app) in apps.0.iter() {
      let _server_name_string = app.server_name.as_ref().ok_or(anyhow!("No server name"))?;
      let registered_app_name = app_name.to_ascii_lowercase();
      let app_config = app.build_app_config(&registered_app_name)?;
      app_config_list_inner.push(app_config);
    }
    let app_config_list = AppConfigList {
      inner: app_config_list_inner,
      default_app: self.default_app.clone().map(|v| v.to_ascii_lowercase()),
    };

    Ok((proxy_config, app_config_list))
  }

  #[cfg(feature = "sticky-cookie")]
  fn validate_and_build_sticky_cookie_secret(&self) -> Result<Option<Arc<StickyCookieSecret>>, anyhow::Error> {
    let apps = self.apps.as_ref().ok_or(anyhow!("Missing application spec"))?;
    let mut uses_sticky = false;

    for app in apps.0.values() {
      let server_name = app.server_name.as_ref().ok_or(anyhow!("Missing server_name"))?;
      let reverse_proxy = app.reverse_proxy.as_ref().ok_or(anyhow!("Missing reverse_proxy"))?;
      for rpo in reverse_proxy {
        if rpo.load_balance.as_deref() == Some(LOAD_BALANCE_STICKY_ROUND_ROBIN) {
          uses_sticky = true;
          validate_sticky_cookie_aad_component("domain", server_name)?;
          validate_sticky_cookie_aad_component("path", rpo.path.as_deref().unwrap_or("/"))?;
        }
      }
    }

    if !uses_sticky {
      return Ok(None);
    }

    let Some(secret) = self.sticky_cookie_secret.as_deref() else {
      return Err(anyhow!(
        "sticky_cookie_secret is required when any reverse_proxy entry uses load_balance = \"sticky\""
      ));
    };

    StickyCookieSecret::try_from_config_value(secret)
      .map(Arc::new)
      .map(Some)
      .map_err(|e| anyhow!("{e}"))
  }
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
/// HTTP/3 protocol options for server configuration.
///
/// # Fields
/// - `alt_svc_max_age`: Optional max age for Alt-Svc header.
/// - `request_max_body_size`: Removed-key tombstone retained for migration errors.
/// - `max_concurrent_connections`: Optional maximum H3 connections per endpoint/listener.
/// - `max_concurrent_bidistream`: Optional maximum concurrent bidirectional streams.
/// - `max_concurrent_unistream`: Optional maximum concurrent unidirectional streams.
/// - `max_idle_timeout`: Optional maximum idle timeout in milliseconds.
pub struct Http3Option {
  pub alt_svc_max_age: Option<u32>,
  /// Removed in 0.14.0. Kept through the 0.14.x line so old configs fail with
  /// migration guidance instead of being accepted as an ignored unknown field.
  pub request_max_body_size: Option<usize>,
  pub max_concurrent_connections: Option<u32>,
  pub max_concurrent_bidistream: Option<u32>,
  pub max_concurrent_unistream: Option<u32>,
  pub max_idle_timeout: Option<u64>,
}

#[cfg(feature = "cache")]
#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct CacheOption {
  pub cache_dir: Option<String>,
  pub max_cache_entry: Option<usize>,
  pub max_cache_each_size: Option<usize>,
  pub max_cache_each_size_on_memory: Option<usize>,
  /// Ceiling on the total bytes retained by the cache (both tiers). Accepts an integer
  /// (bytes) or a string with a binary suffix (`"256m"`, `"1g"`); `"unlimited"` (or `0`)
  /// disables the ceiling. Note the different `0` semantics of the sibling
  /// `max_cache_each_size_on_memory`, where `0` means "always file cache".
  pub max_cache_total_size: Option<BodySizeValue>,
}

#[cfg(feature = "acme")]
#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct AcmeOption {
  pub dir_url: Option<String>,
  pub email: String,
  pub registry_path: Option<String>,
  pub profile: Option<String>,
}

#[cfg(feature = "proxy-protocol")]
#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct TcpRecvProxyProtocolOption {
  pub trusted_proxies: Vec<String>,
  pub timeout: Option<u64>,
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct Experimental {
  pub h3: Option<Http3Option>,

  #[cfg(feature = "cache")]
  pub cache: Option<CacheOption>,

  #[cfg(feature = "acme")]
  pub acme: Option<AcmeOption>,

  pub ignore_sni_consistency: Option<bool>,
  pub connection_handling_timeout: Option<u64>,

  #[cfg(feature = "proxy-protocol")]
  pub tcp_recv_proxy_protocol: Option<TcpRecvProxyProtocolOption>,
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct Apps(pub HashMap<String, Application>);

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct Application {
  pub server_name: Option<String>,
  pub reverse_proxy: Option<Vec<ReverseProxyOption>>,
  pub tls: Option<TlsOption>,
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct TlsOption {
  pub tls_cert_path: Option<String>,
  pub tls_cert_key_path: Option<String>,
  pub https_redirection: Option<bool>,
  pub client_ca_cert_path: Option<String>,
  #[cfg(feature = "acme")]
  pub acme: Option<bool>,
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct ReverseProxyOption {
  pub path: Option<String>,
  pub replace_path: Option<String>,
  pub upstream: Vec<UpstreamParams>,
  pub upstream_options: Option<Vec<String>>,
  pub load_balance: Option<String>,
  #[cfg(feature = "health-check")]
  pub health_check: Option<HealthCheckOption>,
}

#[cfg(feature = "health-check")]
/// TOML deserialization: accepts both `true` and `{ type = "http", ... }`
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum HealthCheckOption {
  /// Simple boolean: `health_check = true` -> TCP with defaults
  Enabled(bool),
  /// Full config table: `[....health_check] type = "http" ...`
  Config(HealthCheckDetailOption),
}

#[cfg(feature = "health-check")]
/// Hand-written instead of `#[serde(untagged)]`: an untagged enum buffers its input and
/// deserializes the chosen variant outside the `serde_ignored` wrapper, so unknown keys inside the
/// table would be dropped without the unsupported-field warning. Dispatching on the input type
/// keeps the table's `MapAccess` wrapped.
impl<'de> Deserialize<'de> for HealthCheckOption {
  fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
  where
    D: serde::Deserializer<'de>,
  {
    struct HealthCheckOptionVisitor;

    impl<'de> serde::de::Visitor<'de> for HealthCheckOptionVisitor {
      type Value = HealthCheckOption;

      fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a boolean or a health check table")
      }

      fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E>
      where
        E: serde::de::Error,
      {
        Ok(HealthCheckOption::Enabled(value))
      }

      fn visit_map<A>(self, map: A) -> std::result::Result<Self::Value, A::Error>
      where
        A: serde::de::MapAccess<'de>,
      {
        HealthCheckDetailOption::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(HealthCheckOption::Config)
      }
    }

    deserializer.deserialize_any(HealthCheckOptionVisitor)
  }
}

#[cfg(feature = "health-check")]
#[derive(Deserialize, Debug, PartialEq, Eq, Clone)]
pub struct HealthCheckDetailOption {
  #[serde(default, rename = "type")]
  pub check_type: Option<String>,
  pub interval: Option<u64>,
  pub timeout: Option<u64>,
  pub unhealthy_threshold: Option<u32>,
  pub healthy_threshold: Option<u32>,
  // HTTP-specific
  pub path: Option<String>,
  pub expected_status: Option<u16>,
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone)]
pub struct UpstreamParams {
  pub location: String,
  pub tls: Option<bool>,
}

impl TryInto<ProxyConfig> for &ConfigToml {
  type Error = anyhow::Error;

  fn try_into(self) -> std::result::Result<ProxyConfig, Self::Error> {
    ensure!(
      self.https_redirection_port.is_none(),
      "`https_redirection_port` was renamed to `public_https_port` in 0.13; update your config"
    );
    ensure!(
      self.max_clients_per_ip.is_none(),
      "`max_clients_per_ip` was removed in 0.14.0; remove the key from the configuration and enforce source-IP admission at the network/L4 edge if required. `max_clients` is now the process-wide H1/H2 connection cap; see the 0.14.0 migration notes."
    );
    ensure!(
      self
        .experimental
        .as_ref()
        .and_then(|experimental| experimental.h3.as_ref())
        .and_then(|h3| h3.request_max_body_size)
        .is_none(),
      "`experimental.h3.request_max_body_size` was removed in 0.14.0; remove the key and use the top-level `request_max_body_size`, which applies to HTTP/1.1, HTTP/2, and HTTP/3."
    );

    let mut proxy_config = ProxyConfig {
      // listen port and socket
      http_port: self.listen_port,
      https_port: self.listen_port_tls,
      public_https_port: self.public_https_port.or(self.listen_port_tls),
      ..Default::default()
    };
    ensure!(
      proxy_config.http_port.is_some() || proxy_config.https_port.is_some(),
      anyhow!("Either/Both of http_port or https_port must be specified")
    );
    if let Some(http_port) = proxy_config.http_port
      && let Some(https_port) = proxy_config.https_port
    {
      ensure!(http_port != https_port, anyhow!("http_port and https_port must be different"));
    }
    if self.public_https_port.is_some() {
      ensure!(
        proxy_config.https_port.is_some(),
        "`public_https_port` can only be set when the TLS listener `listen_port_tls` is configured"
      );
    }

    let v4_addrs = self.listen_address_v4.clone().map(|o| o.into_vec());
    let v6_addrs = self.listen_address_v6.clone().map(|o| o.into_vec());
    proxy_config.listen_sockets = build_listen_sockets(
      &v4_addrs,
      &v6_addrs,
      self.listen_ipv6.unwrap_or(false),
      proxy_config.http_port,
      proxy_config.https_port,
    )?;

    // tcp backlog
    if let Some(backlog) = self.tcp_listen_backlog {
      proxy_config.tcp_listen_backlog = backlog;
    }

    // max values
    if let Some(c) = self.max_clients {
      proxy_config.max_clients = c as usize;
    }
    if let Some(c) = self.max_concurrent_streams {
      proxy_config.max_concurrent_streams = c;
    }
    if let Some(entries) = &self.trusted_forwarded_proxies {
      proxy_config.trusted_forwarded_proxies = resolve_trusted_proxy_entries(entries.clone().into_vec())?.cidrs;
    }
    if let Some(redact) = self.redact_query_in_access_log {
      proxy_config.redact_query_in_access_log = redact;
    }

    if let Some(v) = self.request_max_body_size.clone() {
      proxy_config.request_max_body_size = parse_body_size(v, "request_max_body_size")?;
      if proxy_config.request_max_body_size.is_none() {
        warn!(
          "request_max_body_size disables the request body size limit for HTTP/1.1, HTTP/2, and HTTP/3. \
           Ensure external controls (load balancer, WAF, firewall) are in place."
        );
      }
    }

    // experimental
    if let Some(exp) = &self.experimental {
      #[cfg(any(feature = "http3-quinn", feature = "http3-s2n"))]
      {
        if let Some(h3option) = &exp.h3 {
          proxy_config.http3 = true;
          if let Some(x) = h3option.alt_svc_max_age {
            proxy_config.h3_alt_svc_max_age = x;
          }
          if let Some(x) = h3option.max_concurrent_connections {
            proxy_config.h3_max_concurrent_connections = x;
          }
          if let Some(x) = h3option.max_concurrent_bidistream {
            proxy_config.h3_max_concurrent_bidistream = x;
          }
          if let Some(x) = h3option.max_concurrent_unistream {
            proxy_config.h3_max_concurrent_unistream = x;
          }
          if let Some(x) = h3option.max_idle_timeout {
            if x == 0u64 {
              proxy_config.h3_max_idle_timeout = None;
            } else {
              proxy_config.h3_max_idle_timeout = Some(Duration::from_secs(x))
            }
          }
        }
      }

      if let Some(ignore) = exp.ignore_sni_consistency {
        proxy_config.sni_consistency = !ignore;
      }

      if let Some(timeout) = exp.connection_handling_timeout {
        if timeout == 0u64 {
          proxy_config.connection_handling_timeout = None;
        } else {
          proxy_config.connection_handling_timeout = Some(Duration::from_secs(timeout));
        }
      }

      #[cfg(feature = "cache")]
      if let Some(cache_option) = &exp.cache {
        proxy_config.cache_enabled = true;
        proxy_config.cache_dir = match &cache_option.cache_dir {
          Some(cache_dir) => Some(std::path::PathBuf::from(cache_dir)),
          None => Some(std::path::PathBuf::from(CACHE_DIR)),
        };
        if let Some(num) = cache_option.max_cache_entry {
          proxy_config.cache_max_entry = num;
        }
        if let Some(num) = cache_option.max_cache_each_size {
          proxy_config.cache_max_each_size = num;
        }
        if let Some(num) = cache_option.max_cache_each_size_on_memory {
          proxy_config.cache_max_each_size_on_memory = num;
        }
        if let Some(v) = cache_option.max_cache_total_size.clone() {
          proxy_config.cache_max_total_size = parse_body_size(v, "max_cache_total_size")?;
          if proxy_config.cache_max_total_size.is_none() {
            warn!(
              "max_cache_total_size disables the total cache size ceiling; \
               retained cache bytes are then bounded only by max_cache_entry x max_cache_each_size."
            );
          }
        }
      }

      #[cfg(feature = "proxy-protocol")]
      if let Some(pp_option) = &exp.tcp_recv_proxy_protocol {
        ensure!(
          !pp_option.trusted_proxies.is_empty(),
          "tcp_recv_proxy_protocol.trusted_proxies must not be empty"
        );
        let trusted_proxies = pp_option
          .trusted_proxies
          .iter()
          .map(|s| {
            s.parse::<IpNet>()
              .map_err(|e| anyhow!("Invalid CIDR in trusted_proxies: {s}: {e}"))
          })
          .collect::<Result<Vec<_>, _>>()?;
        let timeout = match pp_option.timeout {
          None => Duration::from_millis(rpxy_lib::proxy_protocol_defaults::TIMEOUT_MSEC),
          Some(0) => Duration::ZERO,
          Some(ms) => Duration::from_millis(ms),
        };
        proxy_config.tcp_recv_proxy_protocol = Some(std::sync::Arc::new(TcpRecvProxyProtocolConfig {
          trusted_proxies,
          timeout,
        }));
      }
    }

    Ok(proxy_config)
  }
}

/// Validate and normalize listen address strings, then combine with ports to build socket addresses.
/// Each field accepts one or more addresses. Accepts both bracketed (`[::1]`) and bare (`::1`) forms for IPv6.
fn build_listen_sockets(
  listen_addresses_v4: &Option<Vec<String>>,
  listen_addresses_v6: &Option<Vec<String>>,
  listen_ipv6: bool,
  http_port: Option<u16>,
  https_port: Option<u16>,
) -> Result<Vec<SocketAddr>, anyhow::Error> {
  let mut listen_ips: Vec<IpAddr> = Vec::new();

  // IPv4
  if let Some(addrs) = listen_addresses_v4 {
    ensure!(!addrs.is_empty(), "listen_address_v4 must not be an empty array");

    let listen_v4_ips = addrs
      .iter()
      .map(|addr_str| {
        addr_str
          .parse::<Ipv4Addr>()
          .map_err(|e| anyhow!("Invalid listen_address_v4 '{addr_str}': {e}"))
      })
      .collect::<Result<std::collections::HashSet<_>, _>>()?;
    // Reject unspecified (wildcard) address mixed with specific addresses
    if listen_v4_ips.len() > 1 {
      ensure!(
        !listen_v4_ips.iter().any(|ip| ip.is_unspecified()),
        "listen_address_v4 must not contain the wildcard address '0.0.0.0' when multiple addresses are specified"
      );
    }
    listen_ips.extend(listen_v4_ips.into_iter().map(IpAddr::V4));
  } else {
    listen_ips.push(DEFAULT_LISTEN_ADDRESS_V4.parse().unwrap());
  }

  // IPv6
  if let Some(addrs) = listen_addresses_v6 {
    ensure!(!addrs.is_empty(), "listen_address_v6 must not be an empty array");
    let listen_v6_ips = addrs
      .iter()
      .map(|addr_str| {
        // Strip surrounding brackets if present (e.g. "[::1]" -> "::1") for user convenience
        let stripped = addr_str
          .strip_prefix('[')
          .and_then(|s| s.strip_suffix(']'))
          .unwrap_or(addr_str);
        stripped
          .parse::<Ipv6Addr>()
          .map_err(|e| anyhow!("Invalid listen_address_v6 '{addr_str}': {e}"))
      })
      .collect::<Result<std::collections::HashSet<_>, _>>()?;

    // Reject unspecified (wildcard) address mixed with specific addresses
    if listen_v6_ips.len() > 1 {
      // let v6_unspecified: Ipv6Addr = "::".parse().unwrap();
      ensure!(
        !listen_v6_ips.iter().any(|ip| ip.is_unspecified()),
        "listen_address_v6 must not contain the wildcard address '::' when multiple addresses are specified"
      );
    }
    listen_ips.extend(listen_v6_ips.into_iter().map(IpAddr::V6));
  } else if listen_ipv6 {
    listen_ips.push(DEFAULT_LISTEN_ADDRESS_V6.parse().unwrap());
  }

  // Combine each IP with the configured ports
  let sockets = listen_ips
    .iter()
    .flat_map(|ip| {
      let mut v: Vec<SocketAddr> = vec![];
      if let Some(port) = http_port {
        v.push(SocketAddr::new(*ip, port));
      }
      if let Some(port) = https_port {
        v.push(SocketAddr::new(*ip, port));
      }
      v
    })
    .collect();

  Ok(sockets)
}

impl ConfigToml {
  pub(crate) fn parse(config_str: &str) -> std::result::Result<Self, anyhow::Error> {
    let (config, unsupported_fields) = Self::deserialize_with_unsupported_fields(config_str)?;

    if !unsupported_fields.is_empty() {
      warn!(
        "Configuration file contains unsupported fields. Check typos:\n{}",
        unsupported_fields.join("\n")
      );
    }

    Ok(config)
  }

  fn deserialize_with_unsupported_fields(config_str: &str) -> std::result::Result<(Self, Vec<String>), anyhow::Error> {
    let deserializer = toml::Deserializer::parse(config_str)?;
    let mut unsupported_fields = Vec::new();
    let config = serde_ignored::deserialize(deserializer, |path| {
      unsupported_fields.push(Self::normalize_unsupported_path(&path.to_string()));
    })
    .map_err(|e| anyhow!(e))?;

    unsupported_fields.sort_unstable();
    unsupported_fields.dedup();

    Ok((config, unsupported_fields))
  }

  fn normalize_unsupported_path(path: &str) -> String {
    // serde_ignored uses `?` for synthetic Option/untagged-wrapper segments that are meaningless to operators.
    path
      .split('.')
      .filter(|segment| *segment != "?")
      .collect::<Vec<_>>()
      .join(".")
  }
}

impl Application {
  pub fn build_app_config(&self, app_name: &str) -> std::result::Result<AppConfig, anyhow::Error> {
    let server_name_string = self.server_name.as_ref().ok_or(anyhow!("Missing server_name"))?;
    validate_server_name(server_name_string)?;

    // reverse proxy settings
    let reverse_proxy_config: Vec<ReverseProxyConfig> = self.try_into()?;

    // validate load balance + health check combinations
    #[cfg(feature = "health-check")]
    reverse_proxy_config
      .iter()
      .try_for_each(|rpc| validate_lb_health_check(server_name_string, rpc.load_balance.as_deref(), &rpc.health_check))?;

    // tls settings
    let tls_config = if let Some(tls) = self.tls.as_ref() {
      #[cfg(not(feature = "acme"))]
      ensure!(tls.tls_cert_key_path.is_some() && tls.tls_cert_path.is_some());

      #[cfg(feature = "acme")]
      {
        if tls.acme.unwrap_or(false) {
          ensure!(tls.tls_cert_key_path.is_none() && tls.tls_cert_path.is_none());
        } else {
          ensure!(tls.tls_cert_key_path.is_some() && tls.tls_cert_path.is_some());
        }
      }

      // Default to true when unspecified.
      let https_redirection = tls.https_redirection.unwrap_or(true);

      Some(TlsConfig {
        mutual_tls: tls.client_ca_cert_path.is_some(),
        https_redirection,
        #[cfg(feature = "acme")]
        acme: tls.acme.unwrap_or(false),
      })
    } else {
      None
    };

    Ok(AppConfig {
      app_name: app_name.to_owned(),
      server_name: server_name_string.to_owned(),
      reverse_proxy: reverse_proxy_config,
      tls: tls_config,
    })
  }
}

impl TryInto<Vec<ReverseProxyConfig>> for &Application {
  type Error = anyhow::Error;

  fn try_into(self) -> std::result::Result<Vec<ReverseProxyConfig>, Self::Error> {
    let _server_name_string = self.server_name.as_ref().ok_or(anyhow!("Missing server_name"))?;
    let rp_settings = self.reverse_proxy.as_ref().ok_or(anyhow!("Missing reverse_proxy"))?;

    let mut reverse_proxies: Vec<ReverseProxyConfig> = Vec::new();

    for rpo in rp_settings.iter() {
      if rpo.upstream.is_empty() {
        return Err(anyhow!("[{}] At least one upstream must be specified", _server_name_string));
      }
      let upstream_res: Vec<Option<UpstreamUri>> = rpo.upstream.iter().map(|v| v.try_into().ok()).collect();
      if !upstream_res.iter().all(|v| v.is_some()) {
        return Err(anyhow!("[{}] Upstream uri is invalid", _server_name_string));
      }
      let upstream = upstream_res.into_iter().map(|v| v.unwrap()).collect();

      #[cfg(feature = "health-check")]
      let health_check = rpo
        .health_check
        .as_ref()
        .map(|hc| build_health_check_config(hc, _server_name_string))
        .transpose()?
        .flatten();

      reverse_proxies.push(ReverseProxyConfig {
        path: rpo.path.clone(),
        replace_path: rpo.replace_path.clone(),
        upstream,
        upstream_options: rpo.upstream_options.clone(),
        load_balance: rpo.load_balance.clone(),
        #[cfg(feature = "health-check")]
        health_check,
      })
    }

    Ok(reverse_proxies)
  }
}

impl TryInto<UpstreamUri> for &UpstreamParams {
  type Error = anyhow::Error;

  fn try_into(self) -> std::result::Result<UpstreamUri, Self::Error> {
    let scheme = match self.tls {
      Some(true) => "https",
      _ => "http",
    };
    let location = format!("{}://{}", scheme, self.location);
    Ok(UpstreamUri {
      inner: location.parse::<Uri>().map_err(|e| anyhow!("{}", e))?,
    })
  }
}

#[cfg(feature = "health-check")]
/// Convert TOML health check option to internal config, with validation
fn build_health_check_config(option: &HealthCheckOption, server_name: &str) -> Result<Option<HealthCheckConfig>, anyhow::Error> {
  use rpxy_lib::health_check_defaults as hc_defaults;

  match option {
    HealthCheckOption::Enabled(false) => Ok(None),
    HealthCheckOption::Enabled(true) => {
      // TCP check with all defaults
      Ok(Some(HealthCheckConfig {
        check_type: HealthCheckType::Tcp,
        interval: Duration::from_secs(hc_defaults::DEFAULT_INTERVAL_SEC),
        timeout: Duration::from_secs(hc_defaults::DEFAULT_TIMEOUT_SEC),
        unhealthy_threshold: hc_defaults::DEFAULT_UNHEALTHY_THRESHOLD,
        healthy_threshold: hc_defaults::DEFAULT_HEALTHY_THRESHOLD,
      }))
    }
    HealthCheckOption::Config(detail) => {
      let check_type_str = detail.check_type.as_deref().unwrap_or("tcp");
      let check_type = match check_type_str {
        "tcp" => HealthCheckType::Tcp,
        "http" => {
          let path = detail
            .path
            .as_ref()
            .ok_or_else(|| anyhow!("[{server_name}] health_check.path is required when type = \"http\""))?;
          ensure!(
            path.starts_with('/'),
            "[{server_name}] health_check.path must start with \"/\" (got \"{path}\")",
          );
          let expected_status = detail.expected_status.unwrap_or(hc_defaults::DEFAULT_EXPECTED_STATUS);
          HealthCheckType::Http {
            path: path.clone(),
            expected_status,
          }
        }
        other => {
          return Err(anyhow!("[{server_name}] Unknown health_check type: \"{other}\""));
        }
      };

      let interval = Duration::from_secs(detail.interval.unwrap_or(hc_defaults::DEFAULT_INTERVAL_SEC));
      let timeout = Duration::from_secs(detail.timeout.unwrap_or(hc_defaults::DEFAULT_TIMEOUT_SEC));

      ensure!(
        timeout < interval,
        "[{server_name}] health_check.timeout ({timeout:?}) must be less than interval ({interval:?})",
      );

      let unhealthy_threshold = detail.unhealthy_threshold.unwrap_or(hc_defaults::DEFAULT_UNHEALTHY_THRESHOLD);
      let healthy_threshold = detail.healthy_threshold.unwrap_or(hc_defaults::DEFAULT_HEALTHY_THRESHOLD);

      ensure!(
        unhealthy_threshold >= 1,
        "[{server_name}] health_check.unhealthy_threshold must be >= 1",
      );
      ensure!(
        healthy_threshold >= 1,
        "[{server_name}] health_check.healthy_threshold must be >= 1",
      );

      Ok(Some(HealthCheckConfig {
        check_type,
        interval,
        timeout,
        unhealthy_threshold,
        healthy_threshold,
      }))
    }
  }
}

#[cfg(feature = "health-check")]
/// Validate load balance + health check combinations
/// Currently only "primary_backup" requires health check, and other load balance strategies don't have specific requirements for health checks.
fn validate_lb_health_check(
  server_name: &str,
  load_balance: Option<&str>,
  health_check: &Option<HealthCheckConfig>,
) -> Result<(), anyhow::Error> {
  if load_balance == Some(LOAD_BALANCE_PRIMARY_BACKUP) && health_check.is_none() {
    return Err(anyhow!(
      "[{server_name}] load_balance = \"primary_backup\" requires health_check to be enabled",
    ));
  }
  Ok(())
}

/// Validate that `server_name` is a syntactically valid hostname before it is used as an
/// SNI key, a Host rewrite value, or an ACME filesystem path component.
///
/// Each dot-separated label must be 1..=63 chars, start and end alphanumeric, and contain
/// only alphanumerics and `-`; the whole name is 1..=253 chars and ASCII. This rejects path
/// traversal, absolute paths, wildcards, underscores, IPv6 literals, and non-ASCII; IPv4
/// literals are accepted.
pub(crate) fn validate_server_name(server_name: &str) -> Result<(), anyhow::Error> {
  if server_name.is_empty() || server_name.len() > 253 {
    return Err(anyhow!(
      "Invalid server_name {server_name:?}: length must be between 1 and 253 characters"
    ));
  }
  if !server_name.is_ascii() {
    return Err(anyhow!(
      "Invalid server_name {server_name:?}: must be ASCII (use punycode for internationalized names)"
    ));
  }
  for label in server_name.split('.') {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
      return Err(anyhow!(
        "Invalid server_name {server_name:?}: each dot-separated label must be between 1 and 63 characters"
      ));
    }
    let first = *bytes.first().unwrap();
    let last = *bytes.last().unwrap();
    if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
      return Err(anyhow!(
        "Invalid server_name {server_name:?}: label {label:?} must start and end with an alphanumeric character"
      ));
    }
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
      return Err(anyhow!(
        "Invalid server_name {server_name:?}: label {label:?} may contain only alphanumerics and '-'"
      ));
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::{Arc, Mutex};

  #[cfg(feature = "acme")]
  #[test]
  fn deserialize_acme_profile() {
    let config: ConfigToml = toml::from_str(
      r#"
[experimental.acme]
email = "test@example.com"
profile = "shortlived"
"#,
    )
    .unwrap();
    let acme = config.experimental.unwrap().acme.unwrap();
    assert_eq!(acme.profile.as_deref(), Some("shortlived"));
  }

  #[derive(Clone, Default)]
  struct TestWriter {
    buffer: Arc<Mutex<Vec<u8>>>,
  }

  impl TestWriter {
    fn contents(&self) -> String {
      String::from_utf8(self.buffer.lock().unwrap().clone()).unwrap()
    }
  }

  struct TestWriterGuard {
    buffer: Arc<Mutex<Vec<u8>>>,
  }

  impl std::io::Write for TestWriterGuard {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
      self.buffer.lock().unwrap().extend_from_slice(bytes);
      Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestWriter {
    type Writer = TestWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
      TestWriterGuard {
        buffer: self.buffer.clone(),
      }
    }
  }

  #[cfg(feature = "sticky-cookie")]
  const VALID_STICKY_COOKIE_SECRET: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

  const MISPLACED_UPSTREAM_OPTIONS_CONFIG: &str = r#"
    [apps.testdomain]
    server_name = "example.com"
    upstream_options = ["force_http11_upstream"]

    [[apps.testdomain.reverse_proxy]]
    upstream = [{ location = "backend.example", tls = true }]
  "#;

  #[test]
  fn misplaced_app_upstream_options_is_reported_as_unsupported() {
    let (_, unsupported_fields) = ConfigToml::deserialize_with_unsupported_fields(MISPLACED_UPSTREAM_OPTIONS_CONFIG).unwrap();

    assert_eq!(unsupported_fields, vec!["apps.testdomain.upstream_options"]);
  }

  #[test]
  fn reverse_proxy_upstream_options_is_supported() {
    let config = r#"
      [apps.testdomain]
      server_name = "example.com"

      [[apps.testdomain.reverse_proxy]]
      upstream = [{ location = "backend.example", tls = true }]
      upstream_options = ["force_http11_upstream"]
    "#;

    let (_, unsupported_fields) = ConfigToml::deserialize_with_unsupported_fields(config).unwrap();

    assert!(unsupported_fields.is_empty());
  }

  #[test]
  fn unsupported_fields_are_sorted_and_unique() {
    let config = r#"
      z_unknown = true
      a_unknown = true

      [apps.testdomain]
      server_name = "example.com"
      app_unknown = true
    "#;

    let (_, unsupported_fields) = ConfigToml::deserialize_with_unsupported_fields(config).unwrap();

    assert_eq!(
      unsupported_fields,
      vec!["a_unknown", "apps.testdomain.app_unknown", "z_unknown"]
    );
  }

  #[test]
  fn centralized_parser_preserves_toml_errors() {
    assert!(ConfigToml::parse("listen_port = \"not-a-port\"").is_err());
    assert!(ConfigToml::parse("[apps").is_err());
  }

  #[test]
  fn centralized_parser_warns_with_unsupported_path_only() {
    let writer = TestWriter::default();
    let subscriber = tracing_subscriber::fmt()
      .without_time()
      .with_ansi(false)
      .with_writer(writer.clone())
      .finish();

    tracing::subscriber::with_default(subscriber, || {
      ConfigToml::parse(MISPLACED_UPSTREAM_OPTIONS_CONFIG).unwrap();
    });

    let output = writer.contents();
    assert!(output.contains("Configuration file contains unsupported fields. Check typos:"));
    assert!(output.contains("apps.testdomain.upstream_options"));
    assert!(!output.contains("force_http11_upstream"));
  }

  #[cfg(feature = "sticky-cookie")]
  fn config_with_reverse_proxy(load_balance: Option<&str>, path: Option<&str>, secret: Option<&str>) -> ConfigToml {
    let mut apps = ahash::HashMap::default();
    apps.insert(
      "app".to_string(),
      Application {
        server_name: Some("example.com".to_string()),
        reverse_proxy: Some(vec![ReverseProxyOption {
          path: path.map(str::to_string),
          replace_path: None,
          upstream: vec![UpstreamParams {
            location: "backend.local:8080".to_string(),
            tls: None,
          }],
          upstream_options: None,
          load_balance: load_balance.map(str::to_string),
          #[cfg(feature = "health-check")]
          health_check: None,
        }]),
        tls: None,
      },
    );

    ConfigToml {
      listen_port: Some(8080),
      #[cfg(feature = "sticky-cookie")]
      sticky_cookie_secret: secret.map(str::to_string),
      apps: Some(Apps(apps)),
      ..Default::default()
    }
  }

  #[cfg(feature = "health-check")]
  fn http_health_check_option(
    path: Option<&str>,
    interval: Option<u64>,
    timeout: Option<u64>,
    unhealthy_threshold: Option<u32>,
    healthy_threshold: Option<u32>,
  ) -> HealthCheckOption {
    HealthCheckOption::Config(HealthCheckDetailOption {
      check_type: Some("http".to_string()),
      interval,
      timeout,
      unhealthy_threshold,
      healthy_threshold,
      path: path.map(str::to_string),
      expected_status: None,
    })
  }

  #[test]
  fn one_or_many_deserialize_single_string() {
    let toml_str = r#"val = '192.168.1.1'"#;
    #[derive(Deserialize)]
    struct T {
      val: OneOrMany,
    }
    let t: T = toml::from_str(toml_str).unwrap();
    assert_eq!(t.val.into_vec(), vec!["192.168.1.1".to_string()]);
  }

  #[test]
  fn one_or_many_deserialize_array() {
    let toml_str = r#"val = ['192.168.1.1', '10.0.0.1']"#;
    #[derive(Deserialize)]
    struct T {
      val: OneOrMany,
    }
    let t: T = toml::from_str(toml_str).unwrap();
    assert_eq!(t.val.into_vec(), vec!["192.168.1.1".to_string(), "10.0.0.1".to_string()]);
  }

  #[test]
  fn build_sockets_single_v4() {
    let sockets = build_listen_sockets(&Some(vec!["127.0.0.1".into()]), &None, false, Some(8080), None).unwrap();
    assert_eq!(sockets, vec!["127.0.0.1:8080".parse::<SocketAddr>().unwrap()]);
  }

  #[test]
  fn build_sockets_multiple_v4() {
    let addrs = Some(vec!["192.168.1.1".into(), "10.0.0.1".into()]);
    let sockets = build_listen_sockets(&addrs, &None, false, Some(80), Some(443)).unwrap();
    assert_eq!(sockets.len(), 4);
    assert!(sockets.contains(&"192.168.1.1:80".parse::<SocketAddr>().unwrap()));
    assert!(sockets.contains(&"192.168.1.1:443".parse::<SocketAddr>().unwrap()));
    assert!(sockets.contains(&"10.0.0.1:80".parse::<SocketAddr>().unwrap()));
    assert!(sockets.contains(&"10.0.0.1:443".parse::<SocketAddr>().unwrap()));
  }

  #[test]
  fn build_sockets_default_v4_when_none() {
    let sockets = build_listen_sockets(&None, &None, false, Some(8080), None).unwrap();
    assert_eq!(sockets, vec!["0.0.0.0:8080".parse::<SocketAddr>().unwrap()]);
  }

  #[test]
  fn build_sockets_v6_with_brackets() {
    let sockets = build_listen_sockets(&None, &Some(vec!["[::1]".into()]), false, Some(8080), None).unwrap();
    assert!(sockets.contains(&"[::1]:8080".parse::<SocketAddr>().unwrap()));
  }

  #[test]
  fn build_sockets_multiple_v6() {
    let v6 = Some(vec!["::1".into(), "fe80::1".into()]);
    let sockets = build_listen_sockets(&None, &v6, false, Some(80), None).unwrap();
    assert_eq!(sockets.len(), 3); // default v4 + 2 v6
    assert!(sockets.contains(&"[::1]:80".parse::<SocketAddr>().unwrap()));
    assert!(sockets.contains(&"[fe80::1]:80".parse::<SocketAddr>().unwrap()));
  }

  #[test]
  fn build_sockets_duplicate_v4_deduplicated() {
    let addrs = Some(vec!["10.0.0.1".into(), "10.0.0.1".into()]);
    let sockets = build_listen_sockets(&addrs, &None, false, Some(80), None).unwrap();
    assert_eq!(sockets.len(), 1);
  }

  #[test]
  fn build_sockets_empty_array_rejected() {
    let result = build_listen_sockets(&Some(vec![]), &None, false, Some(80), None);
    assert!(result.is_err());
  }

  #[test]
  fn build_sockets_ipv6_in_v4_field_rejected() {
    let result = build_listen_sockets(&Some(vec!["::1".into()]), &None, false, Some(80), None);
    assert!(result.is_err());
  }

  #[test]
  fn build_sockets_ipv4_in_v6_field_rejected() {
    let result = build_listen_sockets(&None, &Some(vec!["127.0.0.1".into()]), false, Some(80), None);
    assert!(result.is_err());
  }

  #[test]
  fn build_sockets_wildcard_v4_with_multiple_rejected() {
    let addrs = Some(vec!["0.0.0.0".into(), "192.168.1.1".into()]);
    let result = build_listen_sockets(&addrs, &None, false, Some(80), None);
    assert!(result.is_err());
  }

  #[test]
  fn build_sockets_wildcard_v6_with_multiple_rejected() {
    let result = build_listen_sockets(&None, &Some(vec!["::".into(), "::1".into()]), false, Some(80), None);
    assert!(result.is_err());
  }

  #[test]
  fn build_sockets_wildcard_v4_single_allowed() {
    let sockets = build_listen_sockets(&Some(vec!["0.0.0.0".into()]), &None, false, Some(80), None).unwrap();
    assert_eq!(sockets.len(), 1);
  }

  #[test]
  fn build_sockets_wildcard_v6_single_allowed() {
    let sockets = build_listen_sockets(&None, &Some(vec!["::".into()]), false, Some(80), None).unwrap();
    assert_eq!(sockets.len(), 2); // default v4 + single v6
  }

  #[test]
  fn config_toml_single_address_backward_compat() {
    let toml_str = r#"
      listen_port = 8080
      listen_address_v4 = '127.0.0.1'
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    assert_eq!(config.listen_address_v4.unwrap().into_vec(), vec!["127.0.0.1".to_string()]);
  }

  #[test]
  fn config_toml_multiple_addresses() {
    let toml_str = r#"
      listen_port = 8080
      listen_address_v4 = ['192.168.1.1', '10.0.0.1']
      listen_address_v6 = ['::1', 'fe80::1']
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    assert_eq!(
      config.listen_address_v4.unwrap().into_vec(),
      vec!["192.168.1.1".to_string(), "10.0.0.1".to_string()]
    );
    assert_eq!(
      config.listen_address_v6.unwrap().into_vec(),
      vec!["::1".to_string(), "fe80::1".to_string()]
    );
  }

  #[test]
  fn trusted_forwarded_proxies_default_to_empty() {
    let toml_str = r#"
      listen_port = 8080
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert!(proxy_config.trusted_forwarded_proxies.is_empty());
  }

  #[test]
  fn max_clients_per_ip_absent_keeps_max_clients_behavior() {
    let toml_str = r#"
      listen_port = 8080
      max_clients = 16
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.max_clients, 16);
  }

  #[test]
  fn max_clients_per_ip_zero_is_rejected_as_removed() {
    let toml_str = r#"
      listen_port = 8080
      max_clients_per_ip = 0
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let result: Result<ProxyConfig, _> = (&config).try_into();
    let error = result.err().expect("removed key must be rejected").to_string();
    assert!(error.contains("max_clients_per_ip"));
    assert!(error.contains("removed in 0.14.0"));
    assert!(error.contains("remove the key"));
  }

  #[test]
  fn max_clients_per_ip_positive_value_is_rejected_as_removed() {
    let toml_str = r#"
      listen_port = 8080
      max_clients_per_ip = 16
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let result: Result<ProxyConfig, _> = (&config).try_into();
    let error = result.err().expect("removed key must be rejected").to_string();
    assert!(error.contains("max_clients_per_ip"));
    assert!(error.contains("network/L4 edge"));
  }

  #[test]
  fn max_clients_per_ip_wrong_type_fails_toml_parsing() {
    let toml_str = r#"
      listen_port = 8080
      max_clients_per_ip = "16"
    "#;
    let error = toml::from_str::<ConfigToml>(toml_str).unwrap_err().to_string();
    assert!(error.contains("max_clients_per_ip"));
  }

  #[test]
  fn public_https_port_defaults_to_listen_port_tls() {
    let toml_str = r#"
      listen_port_tls = 2443
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.public_https_port, Some(2443));
  }

  #[test]
  fn public_https_port_accepts_https_only_without_listen_port() {
    let toml_str = r#"
      listen_port_tls = 2443
      public_https_port = 443
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.http_port, None);
    assert_eq!(proxy_config.https_port, Some(2443));
    assert_eq!(proxy_config.public_https_port, Some(443));
  }

  #[test]
  fn public_https_port_requires_https_port() {
    let toml_str = r#"
      listen_port = 8080
      public_https_port = 443
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let result: Result<ProxyConfig, _> = (&config).try_into();
    assert!(result.is_err());
    assert!(result.err().unwrap().to_string().contains("public_https_port"));
  }

  #[test]
  fn old_https_redirection_port_is_rejected() {
    let toml_str = r#"
      listen_port_tls = 2443
      https_redirection_port = 443
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let result: Result<ProxyConfig, _> = (&config).try_into();
    assert!(result.is_err());
    assert!(result.err().unwrap().to_string().contains("public_https_port"));
  }

  #[test]
  fn redact_query_in_access_log_defaults_to_false() {
    let toml_str = r#"
      listen_port = 8080
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert!(!proxy_config.redact_query_in_access_log);
  }

  #[test]
  fn redact_query_in_access_log_is_applied() {
    let toml_str = r#"
      listen_port = 8080
      redact_query_in_access_log = true
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert!(proxy_config.redact_query_in_access_log);
  }

  #[test]
  fn trusted_forwarded_proxies_accept_single_and_many() {
    let single = r#"
      listen_port = 8080
      trusted_forwarded_proxies = "10.0.0.0/8"
    "#;
    let config: ConfigToml = toml::from_str(single).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.trusted_forwarded_proxies.len(), 1);
    assert_eq!(
      proxy_config.trusted_forwarded_proxies[0],
      "10.0.0.0/8".parse::<IpNet>().unwrap()
    );

    let many = r#"
      listen_port = 8080
      trusted_forwarded_proxies = ["10.0.0.0/8", "192.168.0.0/16"]
    "#;
    let config: ConfigToml = toml::from_str(many).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.trusted_forwarded_proxies.len(), 2);
    assert_eq!(
      proxy_config.trusted_forwarded_proxies[1],
      "192.168.0.0/16".parse::<IpNet>().unwrap()
    );
  }

  #[test]
  fn trusted_forwarded_proxies_accept_builtin_aliases() {
    let alias = r#"
      listen_port = 8080
      trusted_forwarded_proxies = "cloudflare"
    "#;
    let config: ConfigToml = toml::from_str(alias).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert!(
      proxy_config
        .trusted_forwarded_proxies
        .contains(&"173.245.48.0/20".parse::<IpNet>().unwrap())
    );
    assert!(
      proxy_config
        .trusted_forwarded_proxies
        .contains(&"2400:cb00::/32".parse::<IpNet>().unwrap())
    );
  }

  #[test]
  fn trusted_forwarded_proxies_accept_cloudfront_alias() {
    let alias = r#"
      listen_port = 8080
      trusted_forwarded_proxies = "cloudfront"
    "#;
    let config: ConfigToml = toml::from_str(alias).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert!(
      proxy_config
        .trusted_forwarded_proxies
        .contains(&"120.52.22.96/27".parse::<IpNet>().unwrap())
    );
    assert!(
      proxy_config
        .trusted_forwarded_proxies
        .contains(&"13.35.0.0/16".parse::<IpNet>().unwrap())
    );
  }

  #[test]
  fn trusted_forwarded_proxies_accept_mixed_alias_and_cidr() {
    let alias = r#"
      listen_port = 8080
      trusted_forwarded_proxies = ["fastly", "10.0.0.0/8"]
    "#;
    let config: ConfigToml = toml::from_str(alias).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert!(
      proxy_config
        .trusted_forwarded_proxies
        .contains(&"23.235.32.0/20".parse::<IpNet>().unwrap())
    );
    assert!(
      proxy_config
        .trusted_forwarded_proxies
        .contains(&"2a04:4e40::/32".parse::<IpNet>().unwrap())
    );
    assert!(
      proxy_config
        .trusted_forwarded_proxies
        .contains(&"10.0.0.0/8".parse::<IpNet>().unwrap())
    );
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn build_health_check_config_enabled_true_uses_tcp_defaults() {
    let config = build_health_check_config(&HealthCheckOption::Enabled(true), "example.com").unwrap();
    let config = config.expect("health check config must exist");

    assert_eq!(config.check_type, HealthCheckType::Tcp);
    assert_eq!(
      config.interval,
      Duration::from_secs(rpxy_lib::health_check_defaults::DEFAULT_INTERVAL_SEC)
    );
    assert_eq!(
      config.timeout,
      Duration::from_secs(rpxy_lib::health_check_defaults::DEFAULT_TIMEOUT_SEC)
    );
    assert_eq!(
      config.unhealthy_threshold,
      rpxy_lib::health_check_defaults::DEFAULT_UNHEALTHY_THRESHOLD
    );
    assert_eq!(
      config.healthy_threshold,
      rpxy_lib::health_check_defaults::DEFAULT_HEALTHY_THRESHOLD
    );
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn build_health_check_config_http_requires_path() {
    let err = build_health_check_config(
      &http_health_check_option(None, Some(10), Some(5), Some(2), Some(2)),
      "example.com",
    )
    .unwrap_err();

    assert!(err.to_string().contains("health_check.path is required"));
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn build_health_check_config_http_path_must_start_with_slash() {
    let err = build_health_check_config(
      &http_health_check_option(Some("health"), Some(10), Some(5), Some(2), Some(2)),
      "example.com",
    )
    .unwrap_err();

    assert!(err.to_string().contains("health_check.path must start with"));
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn build_health_check_config_timeout_must_be_less_than_interval() {
    let err = build_health_check_config(
      &http_health_check_option(Some("/health"), Some(5), Some(5), Some(2), Some(2)),
      "example.com",
    )
    .unwrap_err();

    assert!(err.to_string().contains("health_check.timeout"));
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn build_health_check_config_thresholds_must_be_positive() {
    let err = build_health_check_config(
      &http_health_check_option(Some("/health"), Some(10), Some(5), Some(0), Some(1)),
      "example.com",
    )
    .unwrap_err();
    assert!(err.to_string().contains("unhealthy_threshold"));

    let err = build_health_check_config(
      &http_health_check_option(Some("/health"), Some(10), Some(5), Some(1), Some(0)),
      "example.com",
    )
    .unwrap_err();
    assert!(err.to_string().contains("healthy_threshold"));
  }

  /// Single-app config whose only reverse proxy ends with `health_check_toml`.
  #[cfg(feature = "health-check")]
  fn config_with_health_check(health_check_toml: &str) -> String {
    format!(
      r#"
      [apps.testdomain]
      server_name = "example.com"

      [[apps.testdomain.reverse_proxy]]
      upstream = [{{ location = "backend.example", tls = true }}]
      {health_check_toml}
      "#
    )
  }

  /// Deserialize `config_with_health_check(health_check_toml)` and return the health check option
  /// together with the reported unsupported fields.
  #[cfg(feature = "health-check")]
  fn parse_health_check_option(health_check_toml: &str) -> (Option<HealthCheckOption>, Vec<String>) {
    let config = config_with_health_check(health_check_toml);
    let (config, unsupported_fields) = ConfigToml::deserialize_with_unsupported_fields(&config).unwrap();
    let mut apps = config.apps.unwrap().0;
    let mut reverse_proxy = apps.remove("testdomain").unwrap().reverse_proxy.unwrap();
    (reverse_proxy.remove(0).health_check, unsupported_fields)
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn health_check_bool_is_deserialized() {
    for enabled in [true, false] {
      let (health_check, unsupported_fields) = parse_health_check_option(&format!("health_check = {enabled}"));
      assert_eq!(health_check, Some(HealthCheckOption::Enabled(enabled)));
      assert!(unsupported_fields.is_empty());
    }
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn health_check_table_is_deserialized_without_unsupported_fields() {
    let (health_check, unsupported_fields) = parse_health_check_option(
      r#"
      [apps.testdomain.reverse_proxy.health_check]
      type = "http"
      interval = 10
      timeout = 5
      unhealthy_threshold = 3
      healthy_threshold = 2
      path = "/health"
      expected_status = 204
      "#,
    );

    assert_eq!(
      health_check,
      Some(HealthCheckOption::Config(HealthCheckDetailOption {
        check_type: Some("http".to_string()),
        interval: Some(10),
        timeout: Some(5),
        unhealthy_threshold: Some(3),
        healthy_threshold: Some(2),
        path: Some("/health".to_string()),
        expected_status: Some(204),
      }))
    );
    assert!(unsupported_fields.is_empty());
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn health_check_unknown_fields_are_reported() {
    let inline_table = r#"health_check = { type = "tcp", unhealthy_threshhold = 1 }"#;
    let sub_table = r#"
      [apps.testdomain.reverse_proxy.health_check]
      type = "tcp"
      unhealthy_threshhold = 1
      "#;

    for health_check_toml in [inline_table, sub_table] {
      let (health_check, unsupported_fields) = parse_health_check_option(health_check_toml);

      // Known fields are still applied; only the misspelled key is reported.
      let Some(HealthCheckOption::Config(detail)) = health_check else {
        panic!("health_check table was not deserialized as Config: {health_check:?}");
      };
      assert_eq!(detail.check_type.as_deref(), Some("tcp"));
      assert_eq!(detail.unhealthy_threshold, None);
      assert_eq!(
        unsupported_fields,
        vec!["apps.testdomain.reverse_proxy.0.health_check.unhealthy_threshhold"]
      );
    }
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn health_check_invalid_types_are_rejected() {
    for health_check_toml in [
      "health_check = 1",
      r#"health_check = "true""#,
      r#"health_check = { unhealthy_threshold = "x" }"#,
    ] {
      assert!(
        ConfigToml::parse(&config_with_health_check(health_check_toml)).is_err(),
        "accepted invalid health_check: {health_check_toml}"
      );
    }
  }

  #[test]
  fn empty_upstream_list_is_rejected() {
    let app = Application {
      server_name: Some("example.com".into()),
      reverse_proxy: Some(vec![ReverseProxyOption {
        path: None,
        replace_path: None,
        upstream: vec![],
        upstream_options: None,
        load_balance: None,
        #[cfg(feature = "health-check")]
        health_check: None,
      }]),
      tls: None,
    };
    let result: Result<Vec<ReverseProxyConfig>, _> = (&app).try_into();
    assert!(result.is_err());
    let err = result.err().unwrap();
    assert!(err.to_string().contains("At least one upstream must be specified"));
  }

  #[cfg(feature = "sticky-cookie")]
  #[test]
  fn sticky_cookie_secret_not_required_without_sticky_routes() {
    let config = config_with_reverse_proxy(Some("round_robin"), None, None);
    assert!(config.validate_and_build_sticky_cookie_secret().unwrap().is_none());
  }

  #[cfg(feature = "sticky-cookie")]
  #[test]
  fn sticky_cookie_secret_required_for_sticky_routes() {
    let config = config_with_reverse_proxy(Some(LOAD_BALANCE_STICKY_ROUND_ROBIN), None, None);
    let err = match config.validate_and_build_sticky_cookie_secret() {
      Ok(_) => panic!("sticky-cookie config without a secret must fail"),
      Err(e) => e,
    };
    assert!(err.to_string().contains("sticky_cookie_secret is required"));
  }

  #[cfg(feature = "sticky-cookie")]
  #[test]
  fn sticky_cookie_secret_accepts_valid_config_secret() {
    let config = config_with_reverse_proxy(Some(LOAD_BALANCE_STICKY_ROUND_ROBIN), None, Some(VALID_STICKY_COOKIE_SECRET));
    assert!(config.validate_and_build_sticky_cookie_secret().unwrap().is_some());
  }

  #[cfg(feature = "sticky-cookie")]
  #[test]
  fn sticky_cookie_secret_rejects_malformed_config_secret() {
    let config = config_with_reverse_proxy(Some(LOAD_BALANCE_STICKY_ROUND_ROBIN), None, Some("not*base64url"));
    let err = match config.validate_and_build_sticky_cookie_secret() {
      Ok(_) => panic!("malformed sticky-cookie secret must fail"),
      Err(e) => e,
    };
    assert!(err.to_string().contains("sticky_cookie_secret"));
  }

  #[cfg(feature = "sticky-cookie")]
  #[test]
  fn sticky_cookie_aad_components_reject_nul_bytes() {
    let config = config_with_reverse_proxy(
      Some(LOAD_BALANCE_STICKY_ROUND_ROBIN),
      Some("/tenant\0shadow"),
      Some(VALID_STICKY_COOKIE_SECRET),
    );
    let err = match config.validate_and_build_sticky_cookie_secret() {
      Ok(_) => panic!("sticky-cookie AAD components containing NUL must fail"),
      Err(e) => e,
    };
    assert!(err.to_string().contains("must not contain NUL"));
  }

  #[cfg(feature = "health-check")]
  #[test]
  fn validate_lb_health_check_primary_backup_requires_health_check() {
    let err = validate_lb_health_check("example.com", Some(LOAD_BALANCE_PRIMARY_BACKUP), &None).unwrap_err();
    assert!(err.to_string().contains("requires health_check to be enabled"));

    let health_check = Some(HealthCheckConfig {
      check_type: HealthCheckType::Tcp,
      interval: Duration::from_secs(10),
      timeout: Duration::from_secs(5),
      unhealthy_threshold: 2,
      healthy_threshold: 2,
    });
    assert!(validate_lb_health_check("example.com", Some(LOAD_BALANCE_PRIMARY_BACKUP), &health_check).is_ok());
  }

  #[test]
  fn validate_server_name_accepts_valid_hostnames() {
    for name in [
      "example.com",
      "sub.example.co.jp",
      "a-b.example.com",
      "localhost",
      "127.0.0.1", // IPv4 literal accepted (each label is alphanumeric)
      "kubernetes.docker.internal",
      "localhost.localdomain",
    ] {
      assert!(validate_server_name(name).is_ok(), "expected accept: {name}");
    }
  }

  #[test]
  fn validate_server_name_rejects_path_traversal_and_separators() {
    for name in ["../../etc", "a/b", "a\\b", "..", "/abs/path", "a.b\0.c"] {
      assert!(validate_server_name(name).is_err(), "expected reject: {name:?}");
    }
  }

  #[test]
  fn validate_server_name_rejects_invalid_label_syntax() {
    for name in ["", ".example.com", "example.com.", "a..b.com", "-bad.example", "bad-.example"] {
      assert!(validate_server_name(name).is_err(), "expected reject: {name:?}");
    }
    // over-long label (64 chars) and over-long name (>253 chars)
    let long_label = "a".repeat(64);
    assert!(validate_server_name(&long_label).is_err());
    let long_name = format!("{}.example.com", "a".repeat(250));
    assert!(validate_server_name(&long_name).is_err());
  }

  #[test]
  fn validate_server_name_rejects_wildcard_underscore_ipv6_idn() {
    for name in [
      "*.example.com",      // wildcard: unsupported
      "_dmarc.example.com", // underscore: not a valid TLS SNI hostname
      "::1",                // IPv6 literal
      "2001:db8::1",        // IPv6 literal
      "例え.example",       // raw Unicode IDN (supply punycode instead)
    ] {
      assert!(validate_server_name(name).is_err(), "expected reject: {name:?}");
    }
  }

  #[test]
  fn validate_server_name_error_message_quotes_offending_value() {
    let err = validate_server_name("../evil").unwrap_err();
    assert!(
      err.to_string().contains("Invalid server_name"),
      "error must be the validation error: {err}"
    );
  }

  /// Top-level `request_max_body_size` flows into `ProxyConfig.request_max_body_size`.
  #[test]
  fn request_max_body_size_top_level_populates_proxy_config() {
    let toml_str = r#"
      listen_port = 8080
      request_max_body_size = 100000
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.request_max_body_size, Some(100_000));
  }

  /// Unset top-level key falls back to the default (256 MiB applied by `ProxyConfig::default()`).
  #[test]
  fn request_max_body_size_default_when_unset() {
    let toml_str = r#"
      listen_port = 8080
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    // Default is 256 MiB matching DEFAULTS::REQUEST_MAX_BODY_SIZE; assert against
    // ProxyConfig::default() so the test does not have to be updated if the constant
    // (which lives in rpxy-lib) changes.
    assert_eq!(
      proxy_config.request_max_body_size,
      ProxyConfig::default().request_max_body_size
    );
  }

  #[test]
  fn request_max_body_size_h3_positive_value_is_rejected_as_removed() {
    let toml_str = r#"
      listen_port = 8080
      request_max_body_size = 100000
      [experimental.h3]
      request_max_body_size = 65536
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let result: Result<ProxyConfig, _> = (&config).try_into();
    let error = result.err().expect("removed key must be rejected").to_string();
    assert!(error.contains("experimental.h3.request_max_body_size"));
    assert!(error.contains("removed in 0.14.0"));
    assert!(error.contains("top-level `request_max_body_size`"));
  }

  // --- max_cache_total_size config tests ---

  /// `max_cache_total_size` accepts an integer (bytes) and flows into `ProxyConfig`.
  #[cfg(feature = "cache")]
  #[test]
  fn max_cache_total_size_integer_populates_proxy_config() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.cache]
      max_cache_total_size = 100000
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.cache_max_total_size, Some(100_000));
  }

  /// `max_cache_total_size` accepts binary-suffix strings via the shared body-size parser.
  #[cfg(feature = "cache")]
  #[test]
  fn max_cache_total_size_suffix_string_populates_proxy_config() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.cache]
      max_cache_total_size = "256m"
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.cache_max_total_size, Some(256 * 1024 * 1024));
  }

  /// `0` and `"unlimited"` both disable the ceiling (`None`).
  #[cfg(feature = "cache")]
  #[test]
  fn max_cache_total_size_zero_and_unlimited_disable_ceiling() {
    for value in ["max_cache_total_size = 0", r#"max_cache_total_size = "unlimited""#] {
      let toml_str = format!(
        r#"
        listen_port = 8080
        [experimental.cache]
        {value}
      "#
      );
      let config: ConfigToml = toml::from_str(&toml_str).unwrap();
      let proxy_config: ProxyConfig = (&config).try_into().unwrap();
      assert_eq!(proxy_config.cache_max_total_size, None, "for {value}");
    }
  }

  /// Unset key falls back to the bounded default supplied by `ProxyConfig::default()`.
  #[cfg(feature = "cache")]
  #[test]
  fn max_cache_total_size_default_when_unset() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.cache]
      max_cache_entry = 10
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    // Assert against ProxyConfig::default() so the test tracks the rpxy-lib constant.
    assert!(ProxyConfig::default().cache_max_total_size.is_some());
    assert_eq!(proxy_config.cache_max_total_size, ProxyConfig::default().cache_max_total_size);
  }

  /// The two different `0` semantics do not cross-contaminate: `max_cache_total_size = 0`
  /// means unlimited total, while `max_cache_each_size_on_memory = 0` means always-file.
  #[cfg(feature = "cache")]
  #[test]
  fn max_cache_total_size_zero_with_on_memory_zero_keeps_both_semantics() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.cache]
      max_cache_total_size = 0
      max_cache_each_size_on_memory = 0
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.cache_max_total_size, None);
    assert_eq!(proxy_config.cache_max_each_size_on_memory, 0);
  }

  // --- parse_body_size unit tests ---

  #[test]
  fn request_max_body_size_integer_backward_compat() {
    let r = parse_body_size(BodySizeValue::Integer(100_000), "test").unwrap();
    assert_eq!(r, Some(100_000));
  }

  #[test]
  fn request_max_body_size_zero_means_unlimited() {
    let r = parse_body_size(BodySizeValue::Integer(0), "test").unwrap();
    assert_eq!(r, None);
  }

  #[test]
  fn request_max_body_size_string_zero_means_unlimited() {
    let r = parse_body_size(BodySizeValue::String("0".to_string()), "test").unwrap();
    assert_eq!(r, None);
  }

  #[test]
  fn request_max_body_size_string_suffix_k() {
    let r = parse_body_size(BodySizeValue::String("256k".to_string()), "test").unwrap();
    assert_eq!(r, Some(262_144));
  }

  #[test]
  fn request_max_body_size_string_suffix_m() {
    let r = parse_body_size(BodySizeValue::String("10m".to_string()), "test").unwrap();
    assert_eq!(r, Some(10_485_760));
  }

  #[test]
  fn request_max_body_size_string_suffix_g() {
    let r = parse_body_size(BodySizeValue::String("1g".to_string()), "test").unwrap();
    assert_eq!(r, Some(1_073_741_824));
  }

  #[test]
  fn request_max_body_size_string_suffix_uppercase() {
    let r = parse_body_size(BodySizeValue::String("256M".to_string()), "test").unwrap();
    assert_eq!(r, Some(268_435_456));
  }

  #[test]
  fn request_max_body_size_string_unlimited() {
    let r = parse_body_size(BodySizeValue::String("unlimited".to_string()), "test").unwrap();
    assert_eq!(r, None);
  }

  #[test]
  fn request_max_body_size_string_unlimited_case() {
    let r = parse_body_size(BodySizeValue::String("UNLIMITED".to_string()), "test").unwrap();
    assert_eq!(r, None);
  }

  #[test]
  fn request_max_body_size_string_no_suffix() {
    let r = parse_body_size(BodySizeValue::String("65536".to_string()), "test").unwrap();
    assert_eq!(r, Some(65_536));
  }

  #[test]
  fn request_max_body_size_negative_rejected() {
    assert!(parse_body_size(BodySizeValue::Integer(-1), "test").is_err());
  }

  #[test]
  fn request_max_body_size_invalid_string_rejected() {
    assert!(parse_body_size(BodySizeValue::String("abc".to_string()), "test").is_err());
  }

  #[test]
  fn request_max_body_size_leading_plus_rejected() {
    assert!(parse_body_size(BodySizeValue::String("+1".to_string()), "test").is_err());
  }

  #[test]
  fn request_max_body_size_leading_plus_with_suffix_rejected() {
    assert!(parse_body_size(BodySizeValue::String("+1m".to_string()), "test").is_err());
  }

  #[test]
  fn request_max_body_size_empty_string_rejected() {
    assert!(parse_body_size(BodySizeValue::String("".to_string()), "test").is_err());
  }

  #[test]
  fn request_max_body_size_overflow_rejected() {
    assert!(parse_body_size(BodySizeValue::String("17179869184g".to_string()), "test").is_err());
  }

  #[test]
  fn request_max_body_size_zero_with_suffix_unlimited() {
    let r = parse_body_size(BodySizeValue::String("0m".to_string()), "test").unwrap();
    assert_eq!(r, None);
  }

  // --- end-to-end TOML -> ProxyConfig tests ---

  #[test]
  fn request_max_body_size_zero_end_to_end_unlimited() {
    let toml_str = r#"
      listen_port = 8080
      request_max_body_size = 0
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.request_max_body_size, None);
  }

  #[test]
  fn request_max_body_size_string_suffix_end_to_end() {
    let toml_str = r#"
      listen_port = 8080
      request_max_body_size = "10m"
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.request_max_body_size, Some(10_485_760));
  }

  // --- removed h3 key tombstone tests ---

  #[test]
  fn request_max_body_size_h3_zero_is_rejected_as_removed() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.h3]
      request_max_body_size = 0
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let result: Result<ProxyConfig, _> = (&config).try_into();
    let error = result.err().expect("removed key must be rejected").to_string();
    assert!(error.contains("experimental.h3.request_max_body_size"));
    assert!(error.contains("remove the key"));
  }

  #[test]
  fn request_max_body_size_h3_string_suffix_rejected() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.h3]
      request_max_body_size = "64k"
    "#;
    assert!(toml::from_str::<ConfigToml>(toml_str).is_err());
  }

  #[test]
  fn request_max_body_size_h3_unlimited_string_rejected() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.h3]
      request_max_body_size = "unlimited"
    "#;
    assert!(toml::from_str::<ConfigToml>(toml_str).is_err());
  }

  #[test]
  fn http3_schema_known_fields_are_type_checked_in_every_feature_build() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.h3]
      alt_svc_max_age = "3600"
    "#;
    assert!(toml::from_str::<ConfigToml>(toml_str).is_err());
  }

  #[cfg(not(any(feature = "http3-quinn", feature = "http3-s2n")))]
  #[test]
  fn http3_schema_is_parsed_but_inert_without_an_http3_feature() {
    let toml_str = r#"
      listen_port = 8080
      request_max_body_size = "10m"
      [experimental.h3]
      alt_svc_max_age = 3600
      max_concurrent_connections = 512
    "#;
    let config: ConfigToml = toml::from_str(toml_str).unwrap();
    let h3 = config.experimental.as_ref().and_then(|experimental| experimental.h3.as_ref());
    assert_eq!(h3.and_then(|options| options.alt_svc_max_age), Some(3600));
    let proxy_config: ProxyConfig = (&config).try_into().unwrap();
    assert_eq!(proxy_config.request_max_body_size, Some(10_485_760));
  }

  #[test]
  fn http3_schema_unknown_fields_remain_ignored() {
    let toml_str = r#"
      listen_port = 8080
      [experimental.h3]
      future_option = "ignored"
    "#;
    assert!(toml::from_str::<ConfigToml>(toml_str).is_ok());
  }
}
