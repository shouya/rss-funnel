use std::{
  collections::HashMap,
  io,
  pin::Pin,
  sync::{Arc, LazyLock, Mutex, PoisonError, Weak},
};

use axum::{
  Router,
  body::{Body, Bytes},
  extract::Query,
  response::IntoResponse,
};
use futures::{Stream, StreamExt, future, stream};
use http::{
  HeaderMap, HeaderName, HeaderValue, StatusCode,
  header::{
    ACCEPT, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, EXPIRES, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, LAST_MODIFIED, REFERRER_POLICY, VARY,
    X_CONTENT_TYPE_OPTIONS,
  },
};
use mime::Mime;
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

const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const SNIFF_LEN: usize = 12;
// Used when the client sends no Accept, because some CDNs check it for hotlinking.
const IMAGE_ACCEPT: &str =
  "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8";
const IMAGE_TYPES: &[&str] = &[
  "image/apng",
  "image/avif",
  "image/bmp",
  "image/gif",
  "image/jpeg",
  "image/png",
  "image/svg+xml",
  "image/vnd.microsoft.icon",
  "image/webp",
  "image/x-icon",
];
const SVG: &str = "image/svg+xml";
const FORWARDED_HEADERS: &[HeaderName] =
  &[ACCEPT, IF_NONE_MATCH, IF_MODIFIED_SINCE];
const CACHE_HEADERS: &[HeaderName] =
  &[CACHE_CONTROL, ETAG, LAST_MODIFIED, EXPIRES, VARY];
const CROSS_ORIGIN_RESOURCE_POLICY: HeaderName =
  HeaderName::from_static("cross-origin-resource-policy");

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
  #[error("Image is larger than the limit: {0} bytes")]
  TooLarge(u64),
  #[error("Upstream response is not an image")]
  NotAnImage,
}

impl IntoResponse for Error {
  fn into_response(self) -> http::Response<Body> {
    use Error::{
      BadSignature, EgressDenied, MissingSignature, NotAnImage, TooLarge,
      UnknownProfile,
    };
    warn!("{:?}", &self);

    let mut res = match &self {
      MissingSignature => {
        (http::StatusCode::UNAUTHORIZED, self.to_string()).into_response()
      }
      BadSignature | EgressDenied(_) => {
        (http::StatusCode::FORBIDDEN, self.to_string()).into_response()
      }
      UnknownProfile => {
        (http::StatusCode::NOT_FOUND, self.to_string()).into_response()
      }
      TooLarge(_) | NotAnImage => {
        (http::StatusCode::BAD_GATEWAY, self.to_string()).into_response()
      }
      _ => (http::StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
        .into_response(),
    };
    // The message can carry upstream text, so it gets the same guard.
    guard_headers(res.headers_mut());
    res
  }
}

type Result<T> = std::result::Result<T, Error>;

async fn handler(
  Query(query): Query<ProxyQuery>,
  client_req: http::Request<Body>,
) -> Result<http::Response<Body>> {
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
  *proxy_req.headers_mut() = forwarded_headers(client_req.headers());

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

  let upstream = profile.client.request_streaming(proxy_req).await;
  let upstream = upstream.map_err(fetch_error)?;
  image_response(upstream).await
}

fn forwarded_headers(client: &HeaderMap) -> HeaderMap {
  let mut headers = HeaderMap::new();
  for name in FORWARDED_HEADERS {
    if let Some(value) = client.get(name) {
      headers.insert(name, value.clone());
    }
  }
  let default_accept = HeaderValue::from_static(IMAGE_ACCEPT);
  headers.entry(ACCEPT).or_insert(default_accept);
  headers
}

fn take_headers(from: &mut HeaderMap, names: &[HeaderName]) -> HeaderMap {
  let mut headers = HeaderMap::new();
  for name in names {
    if let Some(value) = from.remove(name) {
      headers.insert(name, value);
    }
  }
  headers
}

// Builds a new response from the upstream facts an image needs, and drops the rest.
async fn image_response(
  mut upstream: reqwest::Response,
) -> Result<http::Response<Body>> {
  let status = upstream.status();
  if status == StatusCode::NOT_MODIFIED {
    let headers = take_headers(upstream.headers_mut(), CACHE_HEADERS);
    return Ok(guarded_response(status, headers, Body::empty()));
  }
  if !status.is_success() {
    // An error page can be HTML, so its body never reaches the client.
    return Ok(guarded_response(status, HeaderMap::new(), Body::empty()));
  }
  if let Some(len) = upstream.content_length()
    && len > MAX_IMAGE_BYTES
  {
    return Err(Error::TooLarge(len));
  }

  let mut upstream_headers = std::mem::take(upstream.headers_mut());
  let mut stream: ByteStream = Box::pin(upstream.bytes_stream());
  let head = read_head(&mut stream).await?;
  let label = upstream_headers.get(CONTENT_TYPE);
  let content_type = served_type(label, &head).ok_or(Error::NotAnImage)?;

  let mut headers = take_headers(&mut upstream_headers, CACHE_HEADERS);
  if let Some(length) = upstream_headers.remove(CONTENT_LENGTH) {
    headers.insert(CONTENT_LENGTH, length);
  }
  headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
  if content_type == SVG {
    let attachment = HeaderValue::from_static("attachment");
    headers.insert(CONTENT_DISPOSITION, attachment);
  }

  let body = limited_body(head, stream);
  Ok(guarded_response(status, headers, body))
}

type ByteStream =
  Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send + 'static>>;

async fn read_head(stream: &mut ByteStream) -> Result<Bytes> {
  let mut head = Vec::new();
  while head.len() < SNIFF_LEN {
    let Some(chunk) = stream.next().await else {
      break;
    };
    let chunk = chunk.map_err(|e| Error::Client(e.into()))?;
    head.extend_from_slice(&chunk);
  }
  Ok(Bytes::from(head))
}

// The upstream label wins only when it names an image type, so the source never picks an active type.
fn served_type(
  label: Option<&HeaderValue>,
  head: &[u8],
) -> Option<&'static str> {
  let mime = label
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.parse::<Mime>().ok());
  let Some(mime) = mime else {
    return sniff(head);
  };
  let essence = mime.essence_str();
  for image_type in IMAGE_TYPES {
    if *image_type == essence {
      return Some(image_type);
    }
  }
  sniff(head)
}

fn sniff(head: &[u8]) -> Option<&'static str> {
  match head {
    [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
    [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
    [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
    [
      b'R',
      b'I',
      b'F',
      b'F',
      _,
      _,
      _,
      _,
      b'W',
      b'E',
      b'B',
      b'P',
      ..,
    ] => Some("image/webp"),
    [
      _,
      _,
      _,
      _,
      b'f',
      b't',
      b'y',
      b'p',
      b'a',
      b'v',
      b'i',
      b'f' | b's',
      ..,
    ] => Some("image/avif"),
    [b'B', b'M', ..] => Some("image/bmp"),
    [0, 0, 1, 0, ..] => Some("image/x-icon"),
    _ => None,
  }
}

fn limited_body(head: Bytes, rest: ByteStream) -> Body {
  let head = stream::once(future::ready(Ok::<_, io::Error>(head)));
  let rest = rest.map(|chunk| chunk.map_err(io::Error::other));
  let mut total: u64 = 0;
  let limited = head.chain(rest).map(move |chunk| {
    let chunk = chunk?;
    total += chunk.len() as u64;
    if total > MAX_IMAGE_BYTES {
      return Err(io::Error::other("image is larger than the limit"));
    }
    Ok(chunk)
  });
  Body::from_stream(limited)
}

fn guarded_response(
  status: StatusCode,
  headers: HeaderMap,
  body: Body,
) -> http::Response<Body> {
  let mut res = http::Response::new(body);
  *res.status_mut() = status;
  *res.headers_mut() = headers;
  guard_headers(res.headers_mut());
  res
}

// Keeps source bytes inert on the app origin, whatever their real format.
fn guard_headers(headers: &mut HeaderMap) {
  let csp = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
  headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
  headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(csp));
  headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
  let cross_origin = HeaderValue::from_static("cross-origin");
  headers.insert(CROSS_ORIGIN_RESOURCE_POLICY, cross_origin);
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

  const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

  fn upstream(
    status: u16,
    headers: &[(&str, &str)],
    body: reqwest::Body,
  ) -> reqwest::Response {
    let mut res = http::Response::builder().status(status);
    for (name, value) in headers {
      res = res.header(*name, *value);
    }
    reqwest::Response::from(res.body(body).unwrap())
  }

  async fn body_bytes(
    res: http::Response<Body>,
  ) -> std::result::Result<Bytes, axum::Error> {
    axum::body::to_bytes(res.into_body(), usize::MAX).await
  }

  #[test]
  fn sniff_known_formats() {
    assert_eq!(sniff(PNG), Some("image/png"));
    assert_eq!(sniff(b"\xFF\xD8\xFF\xE0"), Some("image/jpeg"));
    assert_eq!(sniff(b"GIF89a"), Some("image/gif"));
    assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
    assert_eq!(sniff(b"\0\0\0\x1cftypavif"), Some("image/avif"));
    assert_eq!(sniff(b"<html><script>"), None);
    assert_eq!(sniff(b"<svg onload=x>"), None);
  }

  #[test]
  fn served_type_prefers_image_label() {
    let label = |v: &'static str| Some(HeaderValue::from_static(v));
    let png = label("IMAGE/PNG; charset=x");
    assert_eq!(served_type(png.as_ref(), b""), Some("image/png"));
    let svg = label("image/svg+xml");
    assert_eq!(served_type(svg.as_ref(), b"<svg>"), Some(SVG));
    let octet = label("application/octet-stream");
    assert_eq!(served_type(octet.as_ref(), PNG), Some("image/png"));
    let html = label("text/html");
    assert_eq!(served_type(html.as_ref(), b"<html>"), None);
    assert_eq!(served_type(None, b"\xFF\xD8\xFF"), Some("image/jpeg"));
  }

  #[tokio::test]
  async fn response_keeps_only_image_headers() {
    let headers = [
      ("content-type", "image/png"),
      ("etag", "\"abc\""),
      ("set-cookie", "session_id=evil"),
      ("access-control-allow-credentials", "true"),
    ];
    let res = image_response(upstream(200, &headers, PNG.into()))
      .await
      .unwrap();
    let h = res.headers();
    assert_eq!(h[CONTENT_TYPE], "image/png");
    assert_eq!(h[ETAG], "\"abc\"");
    assert_eq!(h[X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(h[CROSS_ORIGIN_RESOURCE_POLICY], "cross-origin");
    assert!(h.get("set-cookie").is_none());
    assert!(h.get("access-control-allow-credentials").is_none());
    assert!(h.get(CONTENT_DISPOSITION).is_none());
    assert_eq!(body_bytes(res).await.unwrap(), PNG);
  }

  #[tokio::test]
  async fn not_modified_keeps_validators() {
    let headers = [
      ("etag", "\"abc\""),
      ("vary", "Accept"),
      ("set-cookie", "a=b"),
    ];
    let res = image_response(upstream(304, &headers, reqwest::Body::from("")))
      .await
      .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(res.headers()[ETAG], "\"abc\"");
    assert_eq!(res.headers()[VARY], "Accept");
    assert!(res.headers().get("set-cookie").is_none());
  }

  #[test]
  fn forwards_client_accept_and_validators() {
    let mut client = HeaderMap::new();
    client.insert(ACCEPT, HeaderValue::from_static("image/avif,*/*"));
    client.insert(IF_NONE_MATCH, HeaderValue::from_static("\"abc\""));
    client.insert("cookie", HeaderValue::from_static("session_id=x"));
    let headers = forwarded_headers(&client);
    assert_eq!(headers[ACCEPT], "image/avif,*/*");
    assert_eq!(headers[IF_NONE_MATCH], "\"abc\"");
    assert!(headers.get("cookie").is_none());
  }

  #[test]
  fn missing_accept_gets_image_default() {
    let headers = forwarded_headers(&HeaderMap::new());
    assert_eq!(headers[ACCEPT], IMAGE_ACCEPT);
  }

  #[tokio::test]
  async fn svg_is_an_attachment() {
    let headers = [("content-type", "image/svg+xml")];
    let body = reqwest::Body::from("<svg onload=alert(1)>");
    let res = image_response(upstream(200, &headers, body)).await.unwrap();
    assert_eq!(res.headers()[CONTENT_DISPOSITION], "attachment");
    assert!(
      res.headers()[CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .contains("sandbox")
    );
  }

  #[tokio::test]
  async fn html_is_not_an_image() {
    let headers = [("content-type", "text/html")];
    let body = reqwest::Body::from("<script>alert(1)</script>");
    let err = image_response(upstream(200, &headers, body))
      .await
      .unwrap_err();
    assert!(matches!(err, Error::NotAnImage));
  }

  #[tokio::test]
  async fn error_status_drops_body_and_headers() {
    let headers = [("content-type", "text/html"), ("set-cookie", "a=b")];
    let body = reqwest::Body::from("<script>alert(1)</script>");
    let res = image_response(upstream(404, &headers, body)).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert!(res.headers().get("set-cookie").is_none());
    assert!(res.headers().get(CONTENT_TYPE).is_none());
    assert!(body_bytes(res).await.unwrap().is_empty());
  }

  #[tokio::test]
  async fn declared_length_over_limit_is_rejected() {
    let big = vec![0u8; (MAX_IMAGE_BYTES + 1) as usize];
    let err = image_response(upstream(200, &[], big.into()))
      .await
      .unwrap_err();
    assert!(matches!(err, Error::TooLarge(_)));
  }

  #[tokio::test]
  async fn streamed_body_over_limit_is_cut() {
    let mut first = PNG.to_vec();
    first.resize(1024 * 1024, 0);
    let mib = Bytes::from(vec![0u8; 1024 * 1024]);
    let mut chunks = vec![Bytes::from(first)];
    chunks.extend(std::iter::repeat_n(mib, 20));
    let chunks = chunks.into_iter().map(Ok::<_, io::Error>);
    let body = reqwest::Body::wrap_stream(stream::iter(chunks));
    let res = image_response(upstream(200, &[], body)).await.unwrap();
    assert!(body_bytes(res).await.is_err());
  }
}
