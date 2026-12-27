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

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
enum NetworkPolicy {
  Deny,
  Allow,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EgressRule {
  Domain(String),
  Net(IpNet),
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

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(default)]
pub struct EgressPolicy {
  local: NetworkPolicy,
  public: NetworkPolicy,
  #[serde(skip_serializing_if = "Vec::is_empty")]
  allow_list: Vec<EgressRule>,
}

impl Default for EgressPolicy {
  fn default() -> Self {
    Self::public_only()
  }
}

impl EgressPolicy {
  pub fn to_yaml(&self) -> Result<String> {
    Ok(serde_saphyr::to_string(self)?)
  }

  pub fn public_only() -> Self {
    Self {
      local: NetworkPolicy::Deny,
      public: NetworkPolicy::Allow,
      allow_list: Vec::new(),
    }
  }

  #[cfg(test)]
  pub fn deny_all() -> Self {
    Self {
      local: NetworkPolicy::Deny,
      public: NetworkPolicy::Deny,
      allow_list: Vec::new(),
    }
  }

  #[cfg(test)]
  pub fn allow(mut self, rule: EgressRule) -> Self {
    self.allow_list.push(rule);
    self
  }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AutoGrant {
  Host(String),
  IpOrigin {
    scheme: String,
    ip: IpAddr,
    port: u16,
  },
}

impl AutoGrant {
  pub fn from_url(url: &Url) -> Option<Self> {
    if !matches!(url.scheme(), "http" | "https") {
      return None;
    }
    let ip = match url.host()? {
      Host::Domain(domain) => {
        let host = normalize_domain(domain);
        return (!host.is_empty()).then_some(Self::Host(host));
      }
      Host::Ipv4(ip) => IpAddr::V4(ip),
      Host::Ipv6(ip) => IpAddr::V6(ip),
    };
    let scheme = url.scheme().to_owned();
    let port = url.port_or_known_default()?;
    Some(Self::IpOrigin { scheme, ip, port })
  }

  fn rule(&self) -> Rule {
    match self {
      Self::Host(host) => Rule {
        names: NameMatcher::Host(host.clone()),
        addrs: AddrSet::Public,
      },
      Self::IpOrigin { scheme, ip, port } => Rule {
        names: NameMatcher::IpOrigin {
          scheme: scheme.clone(),
          ip: *ip,
          port: *port,
        },
        addrs: AddrSet::Any,
      },
    }
  }
}

#[derive(Debug, Clone)]
enum NameMatcher {
  Any,
  // Matches the domain and its subdomains.
  Domain(String),
  Host(String),
  IpOrigin {
    scheme: String,
    ip: IpAddr,
    port: u16,
  },
}

impl NameMatcher {
  fn matches_host(&self, host: &str) -> bool {
    match self {
      Self::Any => true,
      Self::Domain(domain) => domain_matches(domain, host),
      Self::Host(exact) => normalize_domain(host) == *exact,
      Self::IpOrigin { .. } => false,
    }
  }

  fn matches_ip_url(&self, url: &Url, url_ip: IpAddr) -> bool {
    match self {
      Self::Any => true,
      Self::Domain(_) | Self::Host(_) => false,
      Self::IpOrigin { scheme, ip, port } => {
        url.scheme() == scheme
          && *ip == url_ip
          && url.port_or_known_default() == Some(*port)
      }
    }
  }
}

#[derive(Debug, Clone)]
enum AddrSet {
  Local,
  Public,
  Net(IpNet),
  Any,
}

impl AddrSet {
  fn contains(&self, ip: IpAddr) -> bool {
    match self {
      Self::Local => is_local_ip(ip),
      Self::Public => !is_local_ip(ip),
      Self::Net(net) => net.contains(&ip),
      Self::Any => true,
    }
  }
}

#[derive(Debug, Clone)]
struct Rule {
  names: NameMatcher,
  addrs: AddrSet,
}

// A request passes if one rule matches both its name and its IP.
#[derive(Debug, Clone)]
pub struct EgressRules {
  rules: Vec<Rule>,
}

impl From<&EgressPolicy> for EgressRules {
  fn from(policy: &EgressPolicy) -> Self {
    Self::new(policy, &[])
  }
}

impl EgressRules {
  pub fn new(policy: &EgressPolicy, grants: &[AutoGrant]) -> Self {
    let mut rules = Vec::new();
    if policy.local == NetworkPolicy::Allow {
      rules.push(Rule {
        names: NameMatcher::Any,
        addrs: AddrSet::Local,
      });
    }
    if policy.public == NetworkPolicy::Allow {
      rules.push(Rule {
        names: NameMatcher::Any,
        addrs: AddrSet::Public,
      });
    }
    for rule in &policy.allow_list {
      rules.push(match rule {
        EgressRule::Domain(domain) => Rule {
          names: NameMatcher::Domain(domain.clone()),
          addrs: AddrSet::Public,
        },
        EgressRule::Net(net) => Rule {
          names: NameMatcher::Any,
          addrs: AddrSet::Net(*net),
        },
      });
    }
    for grant in grants {
      rules.push(grant.rule());
    }
    Self { rules }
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

    let target = || sanitize_url(url);
    let ip = match url.host() {
      None => {
        return Err(EgressDeniedError::HostNotAllowed { target: target() });
      }
      Some(Host::Domain(domain)) => {
        let named = self.rules.iter().any(|r| r.names.matches_host(domain));
        if !named {
          return Err(EgressDeniedError::HostNotAllowed { target: target() });
        }
        // The resolver checks the addresses of a name.
        return Ok(());
      }
      Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
      Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
    };

    let allowed = self
      .rules
      .iter()
      .any(|r| r.names.matches_ip_url(url, ip) && r.addrs.contains(ip));
    if allowed {
      return Ok(());
    }
    Err(denial(target(), ip))
  }

  pub(crate) fn check_resolved(
    &self,
    host: &str,
    ip: IpAddr,
  ) -> std::result::Result<(), EgressDeniedError> {
    let allowed = self
      .rules
      .iter()
      .any(|r| r.names.matches_host(host) && r.addrs.contains(ip));
    if allowed {
      return Ok(());
    }
    Err(denial(host.to_owned(), ip))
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
      rules: Arc::clone(self),
      proxy_host,
    })
  }

  pub(crate) fn redirect_policy(self: &Arc<Self>) -> reqwest::redirect::Policy {
    let rules = Arc::clone(self);
    reqwest::redirect::Policy::custom(move |attempt| {
      if attempt.previous().len() >= MAX_REDIRECTS {
        let url = sanitize_url(attempt.url());
        return attempt.error(EgressDeniedError::RedirectLimit { url });
      }
      if let Err(denied) = rules.check_url(attempt.url()) {
        return attempt.error(denied);
      }
      attempt.follow()
    })
  }
}

fn denial(target: String, ip: IpAddr) -> EgressDeniedError {
  if is_local_ip(ip) {
    return EgressDeniedError::LocalIp { target, ip };
  }
  EgressDeniedError::HostNotAllowed { target }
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
  rules: Arc<EgressRules>,
  proxy_host: Option<String>,
}

impl Resolve for EgressResolver {
  fn resolve(&self, name: Name) -> Resolving {
    let rules = Arc::clone(&self.rules);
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
        match rules.check_resolved(&host, addr.ip()) {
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

  fn url(raw: &str) -> Url {
    Url::parse(raw).unwrap()
  }

  fn ip(raw: &str) -> IpAddr {
    raw.parse().unwrap()
  }

  fn policy(yaml: &str) -> EgressPolicy {
    serde_saphyr::from_str(yaml).unwrap()
  }

  #[test]
  fn default_policy_allows_public_and_denies_local() {
    let rules = EgressRules::from(&EgressPolicy::default());
    assert_eq!(policy("{}"), EgressPolicy::default());

    assert!(rules.check_url(&url("http://93.184.216.34/")).is_ok());
    assert!(
      rules
        .check_resolved("example.com", ip("93.184.216.34"))
        .is_ok()
    );
    assert!(matches!(
      rules.check_url(&url("http://127.0.0.1:1200/")),
      Err(EgressDeniedError::LocalIp { .. })
    ));
    assert!(matches!(
      rules.check_resolved("example.com", ip("169.254.169.254")),
      Err(EgressDeniedError::LocalIp { .. })
    ));
  }

  #[test]
  fn ip_origin_grant_is_exact() {
    let source = url("http://127.0.0.1:1200/feed.xml");
    let grant = AutoGrant::from_url(&source).unwrap();
    let rules = EgressRules::new(&EgressPolicy::default(), &[grant]);

    assert!(rules.check_url(&url("http://127.0.0.1:1200/other")).is_ok());
    for denied in [
      "http://127.0.0.1:9090/",
      "https://127.0.0.1:1200/",
      "http://127.0.0.2:1200/",
    ] {
      assert!(rules.check_url(&url(denied)).is_err(), "{denied}");
    }
    // A name that resolves to the granted IP does not get the grant.
    assert!(matches!(
      rules.check_resolved("evil.example", ip("127.0.0.1")),
      Err(EgressDeniedError::LocalIp { .. })
    ));
  }

  #[test]
  fn host_grant_allows_public_addresses_only() {
    let source = url("https://blog.example.com/feed.xml");
    let grant = AutoGrant::from_url(&source).unwrap();
    let rules = EgressRules::new(&EgressPolicy::deny_all(), &[grant]);

    assert!(rules.check_url(&source).is_ok());
    let public = ip("93.184.216.34");
    assert!(rules.check_resolved("blog.example.com", public).is_ok());
    assert!(matches!(
      rules.check_resolved("blog.example.com", ip("127.0.0.1")),
      Err(EgressDeniedError::LocalIp { .. })
    ));
    assert!(matches!(
      rules.check_url(&url("https://cdn.blog.example.com/a.png")),
      Err(EgressDeniedError::HostNotAllowed { .. })
    ));
  }

  #[test]
  fn private_network_plus_listed_public_domains() {
    let yaml = "local: allow\npublic: deny\nallow_list:\n  - site.com\n";
    let rules = EgressRules::from(&policy(yaml));
    let public = ip("93.184.216.34");

    assert!(rules.check_resolved("www.site.com", public).is_ok());
    assert!(
      rules
        .check_resolved("rsshub.lan", ip("192.168.1.5"))
        .is_ok()
    );
    assert!(rules.check_url(&url("http://192.168.1.5:1200/")).is_ok());
    assert!(matches!(
      rules.check_resolved("other.com", public),
      Err(EgressDeniedError::HostNotAllowed { .. })
    ));
  }

  #[test]
  fn explicit_ip_in_allow_list_overrides_local_deny_but_blocks_public() {
    let policy = EgressRules::from(&policy(
      "local: deny\npublic: deny\nallow_list:\n  - 192.168.1.50\n",
    ));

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
