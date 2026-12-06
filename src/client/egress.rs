use std::{
  fmt,
  net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
  str::FromStr,
  sync::Arc,
};

use ipnet::IpNet;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::{Host, Url};

use crate::error::Result;

const MAX_REDIRECTS: usize = 10;

#[derive(
  Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash,
)]
#[serde(rename_all = "snake_case")]
enum NetworkPolicy {
  #[default]
  Deny,
  Allow,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EgressRule {
  Domain(String),
  Net(IpNet),
}

impl EgressRule {
  pub fn from_url(url: &Url) -> Option<Self> {
    if !matches!(url.scheme(), "http" | "https") {
      return None;
    }

    match url.host()? {
      Host::Domain(domain) => {
        let host = normalize_domain(domain);
        (!host.is_empty()).then_some(Self::Domain(host))
      }
      Host::Ipv4(ip) => Some(Self::Net(IpNet::from(IpAddr::V4(ip)))),
      Host::Ipv6(ip) => Some(Self::Net(IpNet::from(IpAddr::V6(ip)))),
    }
  }
}

impl FromStr for EgressRule {
  type Err = String;

  fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
    let s = raw.trim();
    if s.is_empty() {
      return Err("egress rule must not be empty".to_string());
    }

    if let Ok(net) = s.parse::<IpNet>() {
      return Ok(Self::Net(net));
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
      return Ok(Self::Net(IpNet::from(ip)));
    }

    parse_domain_rule(s)
  }
}

impl fmt::Display for EgressRule {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Domain(host) => write!(f, "{host}"),
      Self::Net(net) => {
        if net.prefix_len() == net.max_prefix_len() {
          write!(f, "{}", net.addr())
        } else {
          write!(f, "{net}")
        }
      }
    }
  }
}

impl Serialize for EgressRule {
  fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
  where
    S: Serializer,
  {
    serializer.serialize_str(&self.to_string())
  }
}

impl<'de> Deserialize<'de> for EgressRule {
  fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    let raw = String::deserialize(deserializer)?;
    raw.parse().map_err(serde::de::Error::custom)
  }
}

#[derive(
  Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, Hash,
)]
pub struct EgressPolicy {
  #[serde(default)]
  local: NetworkPolicy,
  #[serde(default)]
  public: NetworkPolicy,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  allow_list: Vec<EgressRule>,
}

impl EgressPolicy {
  pub fn to_yaml(&self) -> Result<String> {
    Ok(serde_yaml::to_string(self)?)
  }

  pub fn public_only() -> Self {
    Self {
      local: NetworkPolicy::Deny,
      public: NetworkPolicy::Allow,
      allow_list: Vec::new(),
    }
  }

  pub fn allow(mut self, rule: EgressRule) -> Self {
    self.allow_list.push(rule);
    self
  }

  pub fn allow_url(self, url: &Url) -> Self {
    match EgressRule::from_url(url) {
      Some(rule) => self.allow(rule),
      None => self,
    }
  }

  pub fn check_url(
    &self,
    url: &Url,
  ) -> std::result::Result<(), EgressDeniedError> {
    if !matches!(url.scheme(), "http" | "https") {
      return Err(EgressDeniedError::UnsupportedScheme {
        url: sanitize_url(url),
      });
    }

    let Some(host) = url.host() else {
      return Err(EgressDeniedError::HostNotAllowed {
        target: sanitize_url(url),
      });
    };

    match host {
      Host::Ipv4(ip) => {
        self.check_ip(None, || sanitize_url(url), IpAddr::V4(ip))
      }
      Host::Ipv6(ip) => {
        self.check_ip(None, || sanitize_url(url), IpAddr::V6(ip))
      }
      Host::Domain(domain) => {
        let could_allow = self.public == NetworkPolicy::Allow
          || self.local == NetworkPolicy::Allow
          || self.has_nets()
          || self.allows_domain(domain);
        if !could_allow {
          return Err(EgressDeniedError::HostNotAllowed {
            target: sanitize_url(url),
          });
        }
        Ok(())
      }
    }
  }

  pub(crate) fn check_resolved(
    &self,
    host: &str,
    ip: IpAddr,
  ) -> std::result::Result<(), EgressDeniedError> {
    self.check_ip(Some(host), || host.to_owned(), ip)
  }

  pub(crate) fn dns_resolver(
    self: &Arc<Self>,
    proxy: Option<&str>,
  ) -> Arc<EgressResolver> {
    let proxy_host = proxy.and_then(|raw| {
      let url = Url::parse(raw).ok()?;
      let host = normalize_domain(url.domain()?);
      (!host.is_empty()).then_some(host)
    });
    Arc::new(EgressResolver {
      policy: Arc::clone(self),
      proxy_host,
    })
  }

  pub(crate) fn redirect_policy(self: &Arc<Self>) -> reqwest::redirect::Policy {
    let policy = Arc::clone(self);
    reqwest::redirect::Policy::custom(move |attempt| {
      if attempt.previous().len() >= MAX_REDIRECTS {
        let url = sanitize_url(attempt.url());
        return attempt.error(EgressDeniedError::RedirectLimit { url });
      }
      if let Err(denied) = policy.check_url(attempt.url()) {
        return attempt.error(denied);
      }
      attempt.follow()
    })
  }

  fn allows_domain(&self, host: &str) -> bool {
    self.allow_list.iter().any(|rule| match rule {
      EgressRule::Domain(domain) => domain_matches(domain, host),
      EgressRule::Net(_) => false,
    })
  }

  fn allows_net(&self, ip: IpAddr) -> bool {
    self.allow_list.iter().any(|rule| match rule {
      EgressRule::Net(net) => net.contains(&ip),
      EgressRule::Domain(_) => false,
    })
  }

  fn has_nets(&self) -> bool {
    self
      .allow_list
      .iter()
      .any(|rule| matches!(rule, EgressRule::Net(_)))
  }

  fn check_ip(
    &self,
    host: Option<&str>,
    target: impl FnOnce() -> String,
    ip: IpAddr,
  ) -> std::result::Result<(), EgressDeniedError> {
    if self.allows_net(ip) {
      return Ok(());
    }
    if is_local_ip(ip) {
      if self.local == NetworkPolicy::Allow {
        return Ok(());
      }
      return Err(EgressDeniedError::LocalIp {
        target: target(),
        ip,
      });
    }
    let public_ok = self.public == NetworkPolicy::Allow
      || host.is_some_and(|h| self.allows_domain(h));
    if public_ok {
      return Ok(());
    }
    Err(EgressDeniedError::HostNotAllowed { target: target() })
  }
}

#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum EgressDeniedError {
  #[error("egress denied for {url}: unsupported URL scheme")]
  UnsupportedScheme { url: String },
  #[error("egress denied for {target} ({ip}): local IP access is denied")]
  LocalIp { target: String, ip: IpAddr },
  #[error("egress denied for {target}: host is not in egress allow_list")]
  HostNotAllowed { target: String },
  #[error("egress denied for {url}: redirect limit exceeded")]
  RedirectLimit { url: String },
}

pub(crate) struct EgressResolver {
  policy: Arc<EgressPolicy>,
  proxy_host: Option<String>,
}

impl Resolve for EgressResolver {
  fn resolve(&self, name: Name) -> Resolving {
    let policy = Arc::clone(&self.policy);
    let host = name.as_str().to_owned();
    let is_proxy = self
      .proxy_host
      .as_deref()
      .is_some_and(|p| normalize_domain(&host) == p);

    Box::pin(async move {
      let addrs: Vec<SocketAddr> =
        tokio::net::lookup_host((host.as_str(), 0)).await?.collect();

      // The user trusts the configured proxy
      if is_proxy {
        return Ok(Box::new(addrs.into_iter()) as Addrs);
      }

      let mut allowed = Vec::with_capacity(addrs.len());
      let mut first_denial = None;

      for addr in addrs {
        match policy.check_resolved(&host, addr.ip()) {
          Ok(()) => allowed.push(addr),
          Err(err) if first_denial.is_none() => first_denial = Some(err),
          Err(_) => {}
        }
      }

      if !allowed.is_empty() {
        return Ok(Box::new(allowed.into_iter()) as Addrs);
      }

      let Some(denied) = first_denial else {
        let err = std::io::Error::new(
          std::io::ErrorKind::NotFound,
          format!("no addresses resolved for {host}"),
        );
        return Err(Box::new(err) as Box<dyn std::error::Error + Send + Sync>);
      };

      Err(Box::new(denied) as Box<dyn std::error::Error + Send + Sync>)
    })
  }
}

pub fn is_local_ip(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(v4) => is_local_v4(v4),
    IpAddr::V6(v6) => is_local_v6(v6),
  }
}

fn is_local_v4(v4: Ipv4Addr) -> bool {
  let [a, b, c, _] = v4.octets();
  v4.is_private()
    || v4.is_loopback()
    || v4.is_link_local()
    || v4.is_broadcast()
    || v4.is_documentation()
    || v4.is_unspecified()
    || v4.is_multicast()
    || a == 0
    || (a == 100 && (64..=127).contains(&b))
    || (a == 192 && b == 0 && c == 0)
    || (a == 198 && (b == 18 || b == 19))
    || a >= 240
}

fn is_local_v6(v6: Ipv6Addr) -> bool {
  if let Some(v4) = v6.to_ipv4_mapped() {
    return is_local_v4(v4);
  }

  let seg = v6.segments();
  // RFC 6052 well-known NAT64 prefix 64:ff9b::/96 embeds an IPv4 address.
  if seg[0] == 0x0064
    && seg[1] == 0xff9b
    && seg[2] == 0
    && seg[3] == 0
    && seg[4] == 0
    && seg[5] == 0
  {
    let [a, b] = seg[6].to_be_bytes();
    let [c, d] = seg[7].to_be_bytes();
    return is_local_v4(Ipv4Addr::new(a, b, c, d));
  }

  v6.is_loopback()
    || v6.is_unspecified()
    || v6.is_multicast()
    || v6.is_unique_local()
    || v6.is_unicast_link_local()
    || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
    || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
    || (seg[0] == 0x2001 && seg[1] == 0x0db8)
    || (seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0)
    || (seg[0] == 0x2001 && (seg[1] & 0xfff0) == 0x0010)
    || (seg[0] & 0xffc0) == 0xfec0
}

fn parse_domain_rule(s: &str) -> std::result::Result<EgressRule, String> {
  if s.contains('*') {
    return Err(format!(
      "wildcards are not needed in egress rules (subdomains are matched automatically): '{s}'"
    ));
  }

  let normalized = normalize_domain(s);
  if normalized.is_empty() {
    return Err(format!("invalid egress domain rule: '{s}'"));
  }

  match Host::parse(&normalized) {
    Ok(Host::Domain(domain)) => Ok(EgressRule::Domain(domain)),
    _ => Err(format!(
      "invalid egress rule '{s}' (expected domain, IP, or CIDR)"
    )),
  }
}

fn normalize_domain(host: &str) -> String {
  host.trim_end_matches('.').to_ascii_lowercase()
}

fn domain_matches(rule_host: &str, candidate: &str) -> bool {
  let candidate = candidate.trim_end_matches('.');
  if candidate.eq_ignore_ascii_case(rule_host) {
    return true;
  }
  if candidate.len() <= rule_host.len() {
    return false;
  }
  let boundary = candidate.len() - rule_host.len() - 1;
  candidate.as_bytes()[boundary] == b'.'
    && candidate[boundary + 1..].eq_ignore_ascii_case(rule_host)
}

fn sanitize_url(url: &Url) -> String {
  let mut sanitized = url.clone();
  sanitized.set_query(None);
  sanitized.set_fragment(None);
  let _ = sanitized.set_username("");
  let _ = sanitized.set_password(None);
  sanitized.to_string()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn local_ip_detection_covers_private_metadata_mapped_and_nat64() {
    let local_ips = [
      "127.0.0.1",
      "10.0.0.1",
      "172.16.0.1",
      "192.168.1.1",
      "169.254.169.254",
      "100.64.0.1",
      "0.0.0.0",
      "224.0.0.1",
      "::1",
      "::",
      "fc00::1",
      "fe80::1",
      "ff02::1",
      "::ffff:127.0.0.1",
      "::ffff:169.254.169.254",
      "64:ff9b::127.0.0.1",
      "64:ff9b::169.254.169.254",
      "64:ff9b:1::1",
    ];
    for ip in local_ips {
      assert!(is_local_ip(ip.parse().unwrap()), "expected local: {ip}");
    }

    for ip in [
      "1.1.1.1",
      "93.184.216.34",
      "2606:4700:4700::1111",
      "64:ff9b::1.1.1.1",
    ] {
      assert!(!is_local_ip(ip.parse().unwrap()), "expected public: {ip}");
    }
  }

  #[test]
  fn default_policy_allows_source_and_subdomains_on_public_only() {
    let source = Url::parse("https://blog.example.com/feed.xml").unwrap();
    let policy = EgressPolicy::default().allow_url(&source);

    assert!(
      policy
        .check_url(&Url::parse("https://blog.example.com/post/1").unwrap())
        .is_ok()
    );
    assert!(
      policy
        .check_url(&Url::parse("https://cdn.blog.example.com/a.png").unwrap())
        .is_ok()
    );
    assert!(
      policy
        .check_url(&Url::parse("https://evil.example.com/feed.xml").unwrap())
        .is_err()
    );
    assert!(
      policy
        .check_url(&Url::parse("https://notblog.example.com/feed.xml").unwrap())
        .is_err()
    );

    assert!(
      policy
        .check_resolved(
          "cdn.blog.example.com",
          "93.184.216.34".parse().unwrap()
        )
        .is_ok()
    );
    assert!(matches!(
      policy.check_resolved("blog.example.com", "127.0.0.1".parse().unwrap()),
      Err(EgressDeniedError::LocalIp { .. })
    ));
    assert!(matches!(
      policy
        .check_resolved("blog.example.com", "169.254.169.254".parse().unwrap()),
      Err(EgressDeniedError::LocalIp { .. })
    ));
  }

  #[test]
  fn explicit_ip_in_allow_list_overrides_local_deny_but_blocks_public() {
    let policy: EgressPolicy = serde_yaml::from_str(
      "local: deny\npublic: deny\nallow_list:\n  - 192.168.1.50\n",
    )
    .unwrap();

    assert!(
      policy
        .check_url(&Url::parse("http://192.168.1.50:1200/feed").unwrap())
        .is_ok()
    );
    assert!(
      policy
        .check_url(&Url::parse("http://169.254.169.254/latest").unwrap())
        .is_err()
    );
    assert!(
      policy
        .check_resolved("rsshub.lan", "192.168.1.50".parse().unwrap())
        .is_ok()
    );
    assert!(matches!(
      policy.check_resolved("rsshub.lan", "127.0.0.1".parse().unwrap()),
      Err(EgressDeniedError::LocalIp { .. })
    ));
    assert!(matches!(
      policy.check_resolved("rsshub.lan", "93.184.216.34".parse().unwrap()),
      Err(EgressDeniedError::HostNotAllowed { .. })
    ));
  }
}
