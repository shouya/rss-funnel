mod cache;
mod egress;

use std::{
  num::NonZeroUsize,
  sync::{Arc, Mutex, OnceLock, PoisonError},
  time::Duration,
};

use lru::LruCache;
use mime::Mime;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Url;

use crate::{error::Result, secret::Secret};

pub use self::cache::Response;
use self::cache::ResponseCache;

pub use self::egress::{
  AutoGrant, EgressDeniedError, EgressPolicy, EgressRules,
};

const RESPONSE_CACHE_SIZE: usize = 200;
const CUSTOM_CLIENT_CACHE_CAP: usize = 8;

fn http_client_builder() -> reqwest::ClientBuilder {
  reqwest::Client::builder().tls_certs_only(bundled_root_certs())
}

fn bundled_root_certs() -> impl Iterator<Item = reqwest::Certificate> {
  webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().map(|der| {
    reqwest::Certificate::from_der(der).expect("bundled root is valid DER")
  })
}

#[serde_with::skip_serializing_none]
#[derive(
  Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, Hash,
)]
pub struct ClientConfig {
  /// The "user-agent" header to send with requests
  #[serde(default)]
  pub user_agent: Option<String>,
  /// The "accept" header to send with requests
  #[serde(default)]
  pub accept: Option<String>,
  /// The "accept-language" header to send with requests
  #[serde(default)]
  pub accept_language: Option<String>,
  /// The "cookie" header to send with requests (Deprecated, specify "cookie" field instead)
  #[serde(default)]
  pub set_cookie: Option<Secret>,
  /// The "cookie" header to send with requests
  #[serde(default)]
  pub cookie: Option<Secret>,
  /// The "referer" header to send with requests
  #[serde(default)]
  pub referer: Option<String>,
  /// Ignore tls error
  #[serde(default)]
  pub accept_invalid_certs: bool,
  /// Deprecated: has no effect, and will be removed in a future version.
  #[serde(default)]
  pub cache_size: Option<usize>,
  /// The maximum time a response is kept in the cache (Format: "4s",
  /// 10m", "1h", "1d")
  #[serde(default)]
  #[serde(deserialize_with = "duration_str::deserialize_duration")]
  pub cache_ttl: Option<Duration>,
  /// Request timeout (Format: "4s", "10m", "1h", "1d")
  #[serde(default)]
  #[serde(deserialize_with = "duration_str::deserialize_duration")]
  pub timeout: Option<Duration>,
  /// Deprecated: applies only to the feed sources fetched with this
  /// client, and will be removed in a future version.
  #[serde(default)]
  pub assume_content_type: Option<String>,
  /// The proxy to use for requests
  /// (Format: "http://user:pass@host:port", "socks5://user:pass@host:port")
  #[serde(default)]
  pub proxy: Option<Secret>,
}

impl ClientConfig {
  fn to_builder(&self) -> Result<reqwest::ClientBuilder> {
    let mut builder = http_client_builder();

    if let Some(user_agent) = &self.user_agent {
      builder = builder.user_agent(user_agent);
    } else {
      builder = builder.user_agent(crate::util::USER_AGENT);
    }

    let mut header_map = HeaderMap::new();
    if let Some(accept) = &self.accept {
      header_map.append("Accept", accept.try_into()?);
    }
    if let Some(accept_language) = &self.accept_language {
      header_map.append("Accept-Language", accept_language.try_into()?);
    }

    if let Some(cookie) = &self.cookie {
      header_map.append("Cookie", cookie.expose().try_into()?);
    } else if let Some(set_cookie) = &self.set_cookie {
      header_map.append("Cookie", set_cookie.expose().try_into()?);
    }

    if let Some(referer) = &self.referer {
      header_map.append("Referer", referer.try_into()?);
    }

    if !header_map.is_empty() {
      builder = builder.default_headers(header_map);
    }

    if self.accept_invalid_certs {
      builder = builder.danger_accept_invalid_certs(true);
    }

    let default_timeout = Duration::from_secs(10);
    builder = builder.timeout(self.timeout.unwrap_or(default_timeout));

    if let Some(proxy) = &self.proxy {
      builder = builder.proxy(reqwest::Proxy::all(proxy.expose())?);
    } else {
      builder = builder.no_proxy();
    }

    Ok(builder)
  }

  pub fn validate(&self) -> Result<()> {
    let _ = self.to_builder()?;
    if let Some(raw) = &self.assume_content_type {
      raw.parse::<Mime>()?;
    }
    if self.cache_size.is_some() {
      warn!("client.cache_size is deprecated and has no effect");
    }
    Ok(())
  }

  fn build(
    &self,
    cache: Arc<ResponseCache>,
    rules: Arc<EgressRules>,
  ) -> Result<Client> {
    let client = self
      .to_builder()?
      .dns_resolver(rules.dns_resolver(self.proxy.as_ref().map(Secret::expose)))
      .redirect(rules.redirect_policy())
      .build()?;
    let inner = Arc::new(ClientInner {
      client,
      cache,
      rules,
      cache_ttl: self.cache_ttl,
    });
    Ok(Client { inner })
  }

  pub fn build_standalone(&self, policy: EgressPolicy) -> Result<Client> {
    let cache = ResponseCache::new(1, Duration::ZERO);
    self.build(Arc::new(cache), Arc::new(EgressRules::from(&policy)))
  }

  pub fn deprecated_assume_content_type(&self) -> Result<Option<Mime>> {
    let Some(raw) = &self.assume_content_type else {
      return Ok(None);
    };
    warn!(
      "client.assume_content_type is deprecated and will be removed in a future version"
    );
    Ok(Some(raw.parse()?))
  }

  pub fn to_yaml(&self) -> Result<String> {
    Ok(serde_saphyr::to_string(self)?)
  }
}

// All clients of one endpoint share one response cache.
pub struct EndpointClients {
  cache: Arc<ResponseCache>,
  rules: Arc<EgressRules>,
  feed_config: ClientConfig,
  feed: OnceLock<Client>,
  master: OnceLock<Client>,
  custom: Mutex<LruCache<ClientConfig, Client>>,
}

impl EndpointClients {
  pub fn new(feed_config: ClientConfig, rules: EgressRules) -> Result<Self> {
    feed_config.validate()?;
    let cache = ResponseCache::new(RESPONSE_CACHE_SIZE, Duration::ZERO);
    let custom_cap = NonZeroUsize::new(CUSTOM_CLIENT_CACHE_CAP).unwrap();
    Ok(Self {
      cache: Arc::new(cache),
      rules: Arc::new(rules),
      feed_config,
      feed: OnceLock::new(),
      master: OnceLock::new(),
      custom: Mutex::new(LruCache::sparse(custom_cap)),
    })
  }

  pub fn client(&self) -> Client {
    let master = self.master.get_or_init(|| {
      ClientConfig::default()
        .build(self.cache.clone(), self.rules.clone())
        .expect("default client config is valid")
    });
    master.clone()
  }

  pub fn feed_client(&self) -> Client {
    let feed = self.feed.get_or_init(|| {
      self
        .feed_config
        .build(self.cache.clone(), self.rules.clone())
        .expect("feed client config is validated in EndpointClients::new")
    });
    feed.clone()
  }

  pub fn custom_client(&self, config: &ClientConfig) -> Result<Client> {
    let mut clients =
      self.custom.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(client) = clients.get(config) {
      return Ok(client.clone());
    }

    let client = config.build(self.cache.clone(), self.rules.clone())?;
    clients.put(config.clone(), client.clone());
    Ok(client)
  }
}

// Cheap to clone because HTTP and cache state live behind an Arc.
#[derive(Clone)]
pub struct Client {
  inner: Arc<ClientInner>,
}

struct ClientInner {
  client: reqwest::Client,
  cache: Arc<ResponseCache>,
  rules: Arc<EgressRules>,
  cache_ttl: Option<Duration>,
}

impl Client {
  pub async fn cached_get(
    &self,
    url: &Url,
    default_ttl: Duration,
  ) -> Result<Response> {
    let req = reqwest::Request::new(reqwest::Method::GET, url.clone());
    self.cached_request(req, default_ttl).await
  }

  // The cache key is the URL alone, so request headers do not split entries.
  pub async fn cached_request(
    &self,
    req: reqwest::Request,
    default_ttl: Duration,
  ) -> Result<Response> {
    #[cfg(test)]
    if req.url().scheme() == "fixture" {
      return Ok(Response::from_fixture(req.url()));
    }

    if let Some(resp) = self.inner.cache.get_cached(req.url()) {
      return Ok(resp);
    }

    let url = req.url().clone();
    let resp = self.request(req).await?;
    let ttl = self.inner.cache_ttl.unwrap_or(default_ttl);
    self.inner.cache.insert_with_ttl(url, resp.clone(), ttl);
    Ok(resp)
  }

  pub async fn request(&self, req: reqwest::Request) -> Result<Response> {
    let resp = self.request_streaming(req).await?;
    Response::from_reqwest_resp(resp).await
  }

  pub async fn request_streaming(
    &self,
    req: reqwest::Request,
  ) -> Result<reqwest::Response> {
    if let Err(denied) = self.inner.rules.check_url(req.url()) {
      warn!("{denied}");
      return Err(denied.into());
    }

    match self.inner.client.execute(req).await {
      Ok(resp) => Ok(resp),
      Err(err) if let Some(denied) = extract_egress_error(&err) => {
        warn!("{denied}");
        Err(denied.into())
      }
      Err(err) => Err(err.into()),
    }
  }

  #[cfg(test)]
  pub fn insert(&self, url: Url, resp: Response, ttl: Duration) {
    self.inner.cache.insert_with_ttl(url, resp, ttl);
  }
}

fn extract_egress_error(
  err: &(dyn std::error::Error + 'static),
) -> Option<EgressDeniedError> {
  let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
  while let Some(cause) = current {
    if let Some(denied) = cause.downcast_ref::<EgressDeniedError>() {
      return Some(denied.clone());
    }
    current = cause.source();
  }
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  fn response(url: &Url, body: &str) -> Response {
    Response::new(
      url.clone(),
      reqwest::StatusCode::OK,
      HeaderMap::new(),
      body.as_bytes().into(),
    )
  }

  #[tokio::test]
  async fn test_client_cache() {
    let config = ClientConfig {
      cache_ttl: Some(Duration::from_secs(1)),
      ..Default::default()
    };
    let policy = EgressPolicy::public_only();
    let client = EndpointClients::new(config, EgressRules::from(&policy))
      .unwrap()
      .feed_client();
    let url = Url::parse("http://example.com").unwrap();
    let expected = response(&url, "foo");

    client.insert(url.clone(), expected.clone(), Duration::from_secs(1));
    let actual = client
      .cached_get(&url, Duration::from_secs(1))
      .await
      .unwrap();

    assert_eq!(actual.url(), expected.url());
    assert_eq!(actual.status(), expected.status());
    assert_eq!(actual.headers(), expected.headers());
    assert_eq!(actual.body(), expected.body());
  }

  #[tokio::test]
  async fn test_endpoint_clients_share_one_cache() {
    let feed_config = ClientConfig {
      cache_ttl: Some(Duration::from_secs(60)),
      ..Default::default()
    };
    let policy = EgressPolicy::public_only();
    let clients =
      EndpointClients::new(feed_config, EgressRules::from(&policy)).unwrap();
    let feed_client = clients.feed_client();
    let master = clients.client();
    let custom = clients
      .custom_client(&ClientConfig {
        user_agent: Some("custom".to_string()),
        ..Default::default()
      })
      .unwrap();

    assert_eq!(feed_client.inner.cache_ttl, Some(Duration::from_secs(60)));
    assert!(master.inner.cache_ttl.is_none());

    let url = Url::parse("http://example.com").unwrap();
    feed_client.insert(
      url.clone(),
      response(&url, "feed"),
      Duration::from_secs(60),
    );
    for client in [&master, &custom] {
      let resp = client
        .cached_get(&url, Duration::from_secs(1))
        .await
        .unwrap();
      assert_eq!(resp.body(), b"feed");
    }
  }

  #[test]
  fn test_endpoint_clients_reject_invalid_feed_config() {
    let config = ClientConfig {
      assume_content_type: Some("not a mime".to_string()),
      ..Default::default()
    };
    let policy = EgressPolicy::public_only();
    assert!(EndpointClients::new(config, EgressRules::from(&policy)).is_err());
  }

  #[tokio::test]
  async fn test_client_blocks_redirect_to_disallowed_target() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
      for location in [
        "http://93.184.216.34/x",
        "http://169.254.169.254/latest/meta-data/",
      ] {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        let resp = format!(
          "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
        );
        let _ = socket.write_all(resp.as_bytes()).await;
      }
    });

    let policy = EgressPolicy::deny_all().allow("127.0.0.1".parse().unwrap());
    let client = ClientConfig::default().build_standalone(policy).unwrap();

    let url = Url::parse(&format!("http://{addr}/start")).unwrap();
    let err = client
      .cached_get(&url, Duration::from_secs(1))
      .await
      .err()
      .unwrap();
    assert!(matches!(
      err.downcast_ref::<EgressDeniedError>(),
      Some(EgressDeniedError::HostNotAllowed { .. })
    ));

    let err = client
      .cached_get(&url, Duration::from_secs(1))
      .await
      .err()
      .unwrap();
    assert!(matches!(
      err.downcast_ref::<EgressDeniedError>(),
      Some(EgressDeniedError::LocalIp { .. })
    ));

    server.await.unwrap();
  }

  #[tokio::test]
  async fn test_client_blocks_dns_resolution_to_local_ip() {
    let policy = EgressPolicy::default().allow("localhost".parse().unwrap());
    let client = ClientConfig::default().build_standalone(policy).unwrap();

    let url = Url::parse("http://localhost:1/secret").unwrap();
    let err = client
      .cached_get(&url, Duration::from_secs(1))
      .await
      .err()
      .unwrap();
    assert!(matches!(
      err.downcast_ref::<EgressDeniedError>(),
      Some(EgressDeniedError::LocalIp { .. })
    ));
  }

  #[cfg(not(feature = "_test-offline"))]
  const YT_SCISHOW_FEED_URL: &str = "https://www.youtube.com/feeds/videos.xml?channel_id=UCZYTClx2T1of7BRZ86-8fow";

  #[cfg(not(feature = "_test-offline"))]
  #[tokio::test]
  async fn test_client() {
    let url = Url::parse(YT_SCISHOW_FEED_URL).unwrap();
    let rules = EgressRules::from(&EgressPolicy::default());
    let client = EndpointClients::new(ClientConfig::default(), rules)
      .unwrap()
      .client();
    let resp = client
      .cached_get(&url, Duration::from_secs(1))
      .await
      .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
      resp.content_type().unwrap().to_string(),
      "text/xml; charset=utf-8"
    );
    assert!(resp.text().unwrap().contains("<title>SciShow</title>"));
  }
}
