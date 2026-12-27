use std::{
  hash::Hash,
  num::NonZeroUsize,
  sync::{Arc, Mutex, PoisonError},
};

use axum::{
  Extension, Router, body::Body, extract::Query, response::IntoResponse,
};
use http::HeaderValue;
use lru::LruCache;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tower_http::cors::CorsLayer;
use tracing::{info, warn};
use url::Url;

use crate::{
  client::{Client, ClientConfig, EgressDeniedError, EgressPolicy},
  secret::Secret,
  util::relative_path,
};

const IMAGE_CLIENT_CACHE_CAP: usize = 8;

lazy_static::lazy_static! {
  static ref SIGN_KEY: Box<[u8]> = init_sign_key();
}

pub fn router() -> Router {
  let image_proxy_path = relative_path("image");
  info!("handling image proxy: {image_proxy_path}");

  use tower_http::cors::AllowOrigin;
  let cors = CorsLayer::new()
    .allow_origin(AllowOrigin::any())
    .allow_methods(vec![http::Method::GET]);

  Router::new()
    .route("/image", axum::routing::get(handler))
    .layer(cors)
    .layer(Extension(CachedClient::new()))
}

#[derive(Clone)]
struct CachedClient {
  inner: Arc<Mutex<LruCache<Option<String>, Client>>>,
}

impl CachedClient {
  fn new() -> Self {
    let cap = NonZeroUsize::new(IMAGE_CLIENT_CACHE_CAP).unwrap();
    Self {
      inner: Arc::new(Mutex::new(LruCache::new(cap))),
    }
  }

  fn get(&self, proxy: Option<&str>) -> Result<Client> {
    let key = proxy.map(str::to_owned);
    let mut cache = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(client) = cache.get(&key) {
      return Ok(client.clone());
    }

    let client_config = ClientConfig {
      proxy: key.clone().map(Secret::literal),
      ..Default::default()
    };
    let client = client_config
      .build_standalone(EgressPolicy::public_only())
      .map_err(Error::Client)?;
    cache.put(key, client.clone());
    Ok(client)
  }
}

#[derive(Default, Debug, Deserialize, PartialEq, Eq)]
struct ProxyQuery {
  #[serde(rename = "url")]
  image_url: String,
  #[serde(default, flatten)]
  config: Config,
}

#[derive(Deserialize, PartialEq, Eq)]
struct SignatureQuery {
  #[serde(default)]
  sig: Option<String>,
}

#[derive(Error, Debug)]
pub enum Error {
  #[error("Invalid referer domain: {0}")]
  InvalidRefererDomain(Url),
  #[error("{0}")]
  EgressDenied(EgressDeniedError),
  #[error("HTTP error: {0}")]
  Client(anyhow::Error),
  #[error("User-Agent header contains invalid bytes: {0:?}")]
  UserAgentContainsInvalidBytes(HeaderValue),
  #[error("Invalid header value: {0}")]
  InvalidHeaderValue(#[from] reqwest::header::InvalidHeaderValue),
  #[error("URL parse error: {0}")]
  UrlParse(#[from] url::ParseError),
  #[error("Missing signature")]
  MissingSignature,
  #[error("Bad signature")]
  BadSignature,
}

impl IntoResponse for Error {
  fn into_response(self) -> http::Response<Body> {
    use Error::{BadSignature, EgressDenied, MissingSignature};
    warn!("{:?}", &self);

    match &self {
      MissingSignature => {
        (http::StatusCode::UNAUTHORIZED, self.to_string()).into_response()
      }
      BadSignature | EgressDenied(_) => {
        (http::StatusCode::FORBIDDEN, self.to_string()).into_response()
      }
      _ => (http::StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
        .into_response(),
    }
  }
}

type Result<T> = std::result::Result<T, Error>;

async fn handler(
  Extension(client): Extension<CachedClient>,
  Query(ProxyQuery { image_url, config }): Query<ProxyQuery>,
  Query(SignatureQuery { sig }): Query<SignatureQuery>,
  client_req: http::Request<Body>,
) -> Result<impl IntoResponse> {
  let sig = sig.ok_or(Error::MissingSignature)?;
  let expected_sig = signature(&config, &image_url, &SIGN_KEY);
  if sig != expected_sig {
    return Err(Error::BadSignature);
  }

  let client = client.get(config.proxy.as_deref())?;
  let url = Url::parse(&image_url)?;
  let mut proxy_req = reqwest::Request::new(reqwest::Method::GET, url);

  let user_agent = config.user_agent.unwrap_or_default();
  if let Some(user_agent) = user_agent.calc_value(&client_req)? {
    proxy_req
      .headers_mut()
      .insert(reqwest::header::USER_AGENT, user_agent.parse()?);
  }
  let referer = config.referer.unwrap_or_default();
  if let Some(referer) = referer.calc_value(&image_url)? {
    proxy_req
      .headers_mut()
      .insert(reqwest::header::REFERER, referer.parse()?);
  }

  let res = client.request_streaming(proxy_req).await.map_err(|err| {
    if let Some(denied) = err.downcast_ref::<EgressDeniedError>() {
      Error::EgressDenied(denied.clone())
    } else {
      Error::Client(err)
    }
  })?;
  let res: http::Response<_> = res.into();
  let (mut parts, mut body) = res.into_parts();

  if !parts.status.is_success() {
    // in case body is a http page that may attempt to load external resources.
    body = reqwest::Body::from("");
    parts.headers.insert("content-length", "0".parse().unwrap());
  }

  let res = http::Response::from_parts(parts, body);

  Ok(res)
}

/// Indicate what goes in the referer header when requesting the image url
#[derive(
  Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, Default,
)]
#[serde(rename_all = "snake_case")]
enum Referer {
  None,
  #[default]
  ImageUrl,
  ImageUrlDomain,
  #[serde(untagged)]
  Fixed(String),
}

impl Referer {
  fn calc_value(&self, url: &str) -> Result<Option<String>> {
    match self {
      Self::None => Ok(None),
      Self::ImageUrl => Ok(Some(url.to_string())),
      Self::ImageUrlDomain => {
        let url = url::Url::parse(url)?;
        let domain = url
          .domain()
          .ok_or_else(|| Error::InvalidRefererDomain(url.clone()))?;
        Ok(Some(format!("{}://{}", url.scheme(), domain)))
      }
      Self::Fixed(s) => Ok(Some(s.clone())),
    }
  }
}

/// Indicate what goes in the user-agent header when requesting the image url
#[derive(
  Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, Default,
)]
#[serde(rename_all = "snake_case")]
enum UserAgent {
  None,
  #[default]
  Transparent,
  #[serde(untagged)]
  Fixed(String),
}

impl UserAgent {
  fn calc_value<B>(&self, req: &http::Request<B>) -> Result<Option<String>> {
    match self {
      Self::None => Ok(None),
      Self::Transparent => {
        let Some(user_agent) = req.headers().get("user-agent") else {
          return Ok(None);
        };
        let user_agent = user_agent.to_str().map_err(|_| {
          Error::UserAgentContainsInvalidBytes(user_agent.clone())
        })?;
        Ok(Some(user_agent.to_string()))
      }
      Self::Fixed(s) => Ok(Some(s.clone())),
    }
  }
}

#[derive(
  Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, Default,
)]
pub struct Config {
  referer: Option<Referer>,
  user_agent: Option<UserAgent>,
  proxy: Option<String>,

  #[cfg(test)]
  #[serde(skip, default)]
  no_signature: bool,
}

impl Config {
  pub fn to_query(&self, image_url: &str) -> String {
    let sig = signature(self, image_url, &SIGN_KEY);

    let mut params = vec![];

    if let Some(referer) = &self.referer {
      let referer = match referer {
        Referer::None => "none",
        Referer::ImageUrl => "image_url",
        Referer::ImageUrlDomain => "image_url_domain",
        Referer::Fixed(s) => &urlencoding::encode(s),
      };
      params.push(format!("referer={referer}"));
    }

    if let Some(user_agent) = &self.user_agent {
      let user_agent = match user_agent {
        UserAgent::None => "none",
        UserAgent::Transparent => "transparent",
        UserAgent::Fixed(s) => &urlencoding::encode(s),
      };
      params.push(format!("user_agent={user_agent}"));
    }

    if let Some(proxy) = &self.proxy {
      let proxy = &urlencoding::encode(proxy);
      params.push(format!("proxy={proxy}"));
    }

    let image_url = &urlencoding::encode(image_url);
    params.push(format!("url={image_url}"));

    #[cfg(test)]
    if !self.no_signature {
      params.push(format!("sig={sig}"));
    }

    #[cfg(not(test))]
    params.push(format!("sig={sig}"));

    params.join("&")
  }

  #[cfg(test)]
  pub(crate) fn without_signature(mut self) -> Self {
    self.no_signature = true;
    self
  }
}

fn init_sign_key() -> Box<[u8]> {
  if let Ok(key) = std::env::var("RSS_FUNNEL_IMAGE_PROXY_SIGN_KEY") {
    return key.into_bytes().into_boxed_slice();
  }

  Box::new(rand::random::<[u8; 32]>())
}

fn signature(config: &Config, url: &str, key: &[u8]) -> String {
  let mut hasher = blake3::Hasher::new();
  hasher.update(b"=key=");
  hasher.update(key);
  hasher.update(b"=config=");
  let config_bytes =
    serde_json::to_vec(config).expect("failed to serialize config");
  hasher.update(&config_bytes);
  hasher.update(b"=url=");
  hasher.update(url.as_bytes());
  let hash = hasher.finalize();
  hash.to_hex().as_str()[..16].to_string()
}

#[cfg(test)]
mod test {
  use super::*;
  use serde_json::json;
  use tower::ServiceExt;

  #[test]
  fn test_parse_config() {
    let parsed: Config = serde_json::from_value(json!({})).unwrap();
    let expected = Config::default();
    assert_eq!(parsed, expected);

    let parsed: Config = serde_json::from_value(json!({
      "referer": "none"
    }))
    .unwrap();
    let expected = Config {
      referer: Some(Referer::None),
      ..Default::default()
    };
    assert_eq!(parsed, expected);

    let parsed: Config = serde_json::from_value(json!({
      "referer": "image_url_domain"
    }))
    .unwrap();
    let expected = Config {
      referer: Some(Referer::ImageUrlDomain),
      ..Default::default()
    };
    assert_eq!(parsed, expected);

    let parsed: Config = serde_json::from_value(json!({
      "referer": "http://example.com"
    }))
    .unwrap();
    let expected = Config {
      referer: Some(Referer::Fixed("http://example.com".to_string())),
      ..Default::default()
    };
    assert_eq!(parsed, expected);
  }

  #[tokio::test]
  async fn image_proxy_denies_local_ips() {
    let app = router();
    let query = Config::default().to_query("http://127.0.0.1:1/img.png");
    let req = http::Request::get(format!("/image?{query}"))
      .body(Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), http::StatusCode::FORBIDDEN);
  }
}
