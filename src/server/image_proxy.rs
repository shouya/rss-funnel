use std::{
  collections::HashMap,
  sync::{Arc, LazyLock, Mutex, PoisonError, Weak},
};

use axum::{Router, body::Body, extract::Query, response::IntoResponse};
use http::HeaderValue;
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

static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);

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
}

/// The server-side settings an image URL names by id, so the URL never
/// carries the settings themselves.
pub struct Profile {
  id: String,
  config: Config,
  client: Client,
}

impl Profile {
  pub fn register(config: Config) -> Result<Arc<Self>> {
    REGISTRY.register(config)
  }

  pub fn to_query(&self, image_url: &str) -> String {
    let sig = REGISTRY.signature(&self.id, image_url);
    let id = &self.id;
    let image_url = urlencoding::encode(image_url);
    format!("p={id}&url={image_url}&sig={}", sig.to_hex())
  }
}

// Holds only weak entries, so a profile dies with the last filter that uses it.
struct Registry {
  id_key: [u8; 32],
  sig_key: [u8; 32],
  live: Mutex<HashMap<String, Weak<Profile>>>,
}

impl Registry {
  fn new() -> Self {
    let raw_key = init_sign_key();
    Self {
      id_key: blake3::derive_key("rss-funnel image proxy profile id", &raw_key),
      sig_key: blake3::derive_key("rss-funnel image proxy signature", &raw_key),
      live: Mutex::default(),
    }
  }

  fn register(&self, config: Config) -> Result<Arc<Profile>> {
    let id = self.profile_id(&config);
    let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(profile) = live.get(&id).and_then(Weak::upgrade) {
      return Ok(profile);
    }

    live.retain(|_, profile| profile.strong_count() > 0);
    let client = config.build_client()?;
    let profile = Arc::new(Profile {
      id: id.clone(),
      config,
      client,
    });
    live.insert(id, Arc::downgrade(&profile));
    Ok(profile)
  }

  fn lookup(&self, id: &str) -> Option<Arc<Profile>> {
    let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
    live.get(id).and_then(Weak::upgrade)
  }

  // Keyed, so the id reveals nothing about the proxy credentials.
  fn profile_id(&self, config: &Config) -> String {
    let proxy = config.proxy.as_ref().map(Secret::expose);
    let identity = (&config.referer, &config.user_agent, proxy);
    let bytes = serde_json::to_vec(&identity).expect("identity serializes");
    let hash = blake3::keyed_hash(&self.id_key, &bytes);
    hash.to_hex()[..32].to_string()
  }

  fn signature(&self, profile_id: &str, image_url: &str) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new_keyed(&self.sig_key);
    for field in [profile_id, image_url] {
      hasher.update(&(field.len() as u64).to_le_bytes());
      hasher.update(field.as_bytes());
    }
    hasher.finalize()
  }

  fn verify(&self, profile_id: &str, image_url: &str, sig: &str) -> bool {
    let Ok(sig) = blake3::Hash::from_hex(sig) else {
      return false;
    };
    // blake3::Hash compares in constant time.
    sig == self.signature(profile_id, image_url)
  }
}

fn init_sign_key() -> Vec<u8> {
  if let Ok(key) = std::env::var("RSS_FUNNEL_IMAGE_PROXY_SIGN_KEY") {
    return key.into_bytes();
  }

  rand::random::<[u8; 32]>().to_vec()
}

#[derive(Deserialize)]
struct ProxyQuery {
  #[serde(rename = "p")]
  profile_id: String,
  #[serde(rename = "url")]
  image_url: String,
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
  #[error("Unknown image proxy profile")]
  UnknownProfile,
}

impl IntoResponse for Error {
  fn into_response(self) -> http::Response<Body> {
    use Error::{BadSignature, EgressDenied, MissingSignature, UnknownProfile};
    warn!("{:?}", &self);

    match &self {
      MissingSignature => {
        (http::StatusCode::UNAUTHORIZED, self.to_string()).into_response()
      }
      BadSignature | EgressDenied(_) => {
        (http::StatusCode::FORBIDDEN, self.to_string()).into_response()
      }
      UnknownProfile => {
        (http::StatusCode::NOT_FOUND, self.to_string()).into_response()
      }
      _ => (http::StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
        .into_response(),
    }
  }
}

type Result<T> = std::result::Result<T, Error>;

async fn handler(
  Query(query): Query<ProxyQuery>,
  client_req: http::Request<Body>,
) -> Result<impl IntoResponse> {
  let ProxyQuery {
    profile_id,
    image_url,
    sig,
  } = query;
  let sig = sig.ok_or(Error::MissingSignature)?;
  if !REGISTRY.verify(&profile_id, &image_url, &sig) {
    return Err(Error::BadSignature);
  }
  let profile = REGISTRY.lookup(&profile_id).ok_or(Error::UnknownProfile)?;

  let url = Url::parse(&image_url)?;
  let mut proxy_req = reqwest::Request::new(reqwest::Method::GET, url);

  let config = &profile.config;
  if let Some(user_agent) = config.user_agent.calc_value(&client_req)? {
    proxy_req
      .headers_mut()
      .insert(reqwest::header::USER_AGENT, user_agent.parse()?);
  }
  if let Some(referer) = config.referer.calc_value(&image_url)? {
    proxy_req
      .headers_mut()
      .insert(reqwest::header::REFERER, referer.parse()?);
  }

  let res = profile.client.request_streaming(proxy_req).await;
  let res = res.map_err(fetch_error)?;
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

fn fetch_error(err: anyhow::Error) -> Error {
  let Some(denied) = err.downcast_ref::<EgressDeniedError>() else {
    return Error::Client(err);
  };
  Error::EgressDenied(denied.clone())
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
  #[serde(default)]
  referer: Referer,
  #[serde(default)]
  user_agent: UserAgent,
  proxy: Option<Secret>,
}

impl Config {
  fn build_client(&self) -> Result<Client> {
    let client_config = ClientConfig {
      proxy: self.proxy.clone(),
      ..Default::default()
    };
    client_config
      .build_standalone(EgressPolicy::public_only())
      .map_err(Error::Client)
  }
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
      referer: Referer::None,
      ..Default::default()
    };
    assert_eq!(parsed, expected);

    let parsed: Config = serde_json::from_value(json!({
      "referer": "image_url_domain"
    }))
    .unwrap();
    let expected = Config {
      referer: Referer::ImageUrlDomain,
      ..Default::default()
    };
    assert_eq!(parsed, expected);

    let parsed: Config = serde_json::from_value(json!({
      "referer": "http://example.com"
    }))
    .unwrap();
    let expected = Config {
      referer: Referer::Fixed("http://example.com".to_string()),
      ..Default::default()
    };
    assert_eq!(parsed, expected);
  }

  fn get(query: &str) -> http::Request<Body> {
    http::Request::get(format!("/image?{query}"))
      .body(Body::empty())
      .unwrap()
  }

  #[tokio::test]
  async fn image_proxy_denies_local_ips() {
    let profile = Profile::register(Config::default()).unwrap();
    let query = profile.to_query("http://127.0.0.1:1/img.png");
    let resp = router().oneshot(get(&query)).await.unwrap();
    assert_eq!(resp.status(), http::StatusCode::FORBIDDEN);
  }

  #[tokio::test]
  async fn image_proxy_rejects_bad_signature() {
    let profile = Profile::register(Config::default()).unwrap();
    let query = profile.to_query("http://example.com/a.png");
    let query = query.replace("a.png", "b.png");
    let resp = router().oneshot(get(&query)).await.unwrap();
    assert_eq!(resp.status(), http::StatusCode::FORBIDDEN);
  }

  #[tokio::test]
  async fn dropped_profile_is_unknown() {
    let config = Config {
      referer: Referer::Fixed("http://dropped.example".to_string()),
      ..Default::default()
    };
    let profile = Profile::register(config).unwrap();
    let query = profile.to_query("http://example.com/a.png");
    drop(profile);
    let resp = router().oneshot(get(&query)).await.unwrap();
    assert_eq!(resp.status(), http::StatusCode::NOT_FOUND);
  }

  #[test]
  fn query_hides_proxy() {
    let config = Config {
      proxy: Some(Secret::literal("http://user:hunter2@127.0.0.1:3128")),
      ..Default::default()
    };
    let profile = Profile::register(config).unwrap();
    let query = profile.to_query("http://example.com/a.png");
    assert!(!query.contains("hunter2"));
    assert!(!query.contains("3128"));
  }

  #[test]
  fn explicit_default_shares_profile() {
    let explicit: Config = serde_json::from_value(json!({
      "referer": "image_url",
      "user_agent": "transparent"
    }))
    .unwrap();
    let a = Profile::register(explicit).unwrap();
    let b = Profile::register(Config::default()).unwrap();
    assert!(Arc::ptr_eq(&a, &b));
  }

  #[test]
  fn same_config_shares_profile() {
    let a = Profile::register(Config::default()).unwrap();
    let b = Profile::register(Config::default()).unwrap();
    assert!(Arc::ptr_eq(&a, &b));
  }
}
