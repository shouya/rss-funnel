mod access;
mod endpoint;
mod feed_service;
pub mod image_proxy;
mod watcher;
mod web;

use std::{
  path::{Path, PathBuf},
  sync::Arc,
};

use axum::{
  Extension, Router,
  response::{IntoResponse, Redirect, Response},
  routing::get,
};
use clap::Parser;
use http::StatusCode;
use serde::Deserialize;
use tower_http::compression::CompressionLayer;
use tracing::{info, warn};

use crate::{
  Result,
  util::{self, relative_path},
};

pub use endpoint::{DebugOptions, EndpointArgs, EndpointConfig, EndpointEnv};
pub use feed_service::FeedService;

use self::watcher::Watcher;

const DEFAULT_ENDPOINT_PREFIX: &str = "/feeds";
const RESERVED_TOP_LEVEL_SEGMENTS: &[&str] = &[
  "login",
  "logout",
  "endpoints",
  "endpoint",
  "sprite.svg",
  "health",
  "image",
];

// None means unset in config: serve at DEFAULT_ENDPOINT_PREFIX and / for compatibility.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default, serde::Serialize)]
pub struct EndpointPrefix(Option<Arc<str>>);

impl<'de> Deserialize<'de> for EndpointPrefix {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: serde::Deserializer<'de>,
  {
    let opt: Option<String> = Option::deserialize(deserializer)?;
    match opt {
      Some(s) => Self::parse(&s).map_err(serde::de::Error::custom),
      None => Ok(Self(None)),
    }
  }
}

impl EndpointPrefix {
  pub fn parse(raw: &str) -> Result<Self> {
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
      anyhow::bail!("endpoint prefix must not be the root path: {raw}");
    }
    if trimmed.contains('/') || trimmed == "." || trimmed == ".." {
      anyhow::bail!("invalid endpoint prefix: {raw}");
    }

    if is_reserved_top_level(trimmed) {
      anyhow::bail!("endpoint prefix {raw} collides with reserved route");
    }

    let normalized = format!("/{trimmed}");
    Ok(Self(Some(Arc::from(normalized))))
  }

  pub fn is_unset(&self) -> bool {
    self.0.is_none()
  }

  pub fn stem(&self) -> &str {
    self
      .0
      .as_deref()
      .unwrap_or(DEFAULT_ENDPOINT_PREFIX)
      .trim_start_matches('/')
  }

  pub fn endpoint_path(&self, endpoint_path: &str) -> String {
    let clean = endpoint_path.trim_start_matches('/');
    let full_path = format!("{prefix}/{clean}", prefix = self.stem());
    relative_path(full_path.trim_start_matches('/'))
  }

  pub fn router(&self, endpoints: Router) -> Router {
    match self.0.as_deref() {
      None => {
        warn!("Please consider setting endpoint_prefix in config.");
        warn!(
          "Serving endpoints on both / and /{prefix} (default).",
          prefix = self.stem()
        );
        warn!("Root prefix (/) will become unsupported in future versions.");

        Router::new()
          .nest(DEFAULT_ENDPOINT_PREFIX, endpoints.clone())
          .merge(endpoints)
      }
      Some(prefix) => Router::new().nest(prefix, endpoints),
    }
  }
}

pub(crate) fn is_reserved_top_level(first_segment: &str) -> bool {
  RESERVED_TOP_LEVEL_SEGMENTS.contains(&first_segment)
}

#[derive(Parser, Clone)]
pub struct ServerConfig {
  /// Config file path
  #[clap(long, short, env = "RSS_FUNNEL_CONFIG")]
  config: Option<PathBuf>,

  /// The address to bind to
  #[clap(
    long,
    short,
    default_value = "127.0.0.1:4080",
    env = "RSS_FUNNEL_BIND"
  )]
  bind: Arc<str>,

  /// Watch the config file for changes and restart the server
  #[clap(long, short, env = "RSS_FUNNEL_WATCH")]
  watch: bool,

  /// Serve the on-the-fly filter endpoint at /otf when no config file is given
  #[clap(long, env = "RSS_FUNNEL_OTF")]
  otf: bool,
}

impl ServerConfig {
  pub fn take_config(&mut self) -> Option<PathBuf> {
    self.config.take()
  }

  pub async fn run(self, config_path: Option<&Path>) -> Result<()> {
    if let Some(config_path) = config_path {
      info!("loading config from {:?}", config_path);
      self.run_with_config(config_path).await
    } else {
      info!("running without config file");
      self.run_without_config().await
    }
  }

  pub async fn run_without_config(self) -> Result<()> {
    if !self.otf {
      anyhow::bail!(
        "no config file given: pass --config, or --otf to serve the on-the-fly endpoint"
      );
    }
    let feed_service = FeedService::new_otf().await?;
    let rel_path = feed_service.endpoint_prefix().endpoint_path("otf");
    info!(
      "No config detected. Serving automatic on-the-fly endpoint on {rel_path}"
    );
    self.serve(feed_service).await
  }

  pub async fn run_with_config(self, config_path: &Path) -> Result<()> {
    if self.watch {
      info!("watching config file for changes");
      self.run_with_fs_watcher(config_path).await
    } else {
      self.run_without_fs_watcher(config_path).await
    }
  }

  pub async fn run_without_fs_watcher(self, config_path: &Path) -> Result<()> {
    let feed_service = FeedService::new(config_path).await?;
    self.serve(feed_service).await
  }

  pub async fn run_with_fs_watcher(self, config_path: &Path) -> Result<()> {
    let feed_service = FeedService::new(config_path).await?;

    // watcher must not be dropped until the end of the function
    let mut watcher = Watcher::new(config_path)?;
    let mut change_alert =
      watcher.take_change_alert().expect("change alert taken");

    tokio::task::spawn(watcher.run());

    // signal for reload on config update
    let feed_service_clone = feed_service.clone();
    tokio::task::spawn(async move {
      while change_alert.recv().await.is_some() {
        info!("config updated, reloading service");
        if !feed_service_clone.reload().await {
          feed_service_clone
            .with_error(|e| {
              warn!("failed to reload config: {}", e);
            })
            .await;
        }
      }
    });

    self.serve(feed_service).await
  }

  pub fn router(&self, feed_service: FeedService) -> Router {
    let err_404 = (StatusCode::NOT_FOUND, "Not found");
    let endpoints = Router::new()
      .route("/{*endpoint}", get(FeedService::handler))
      .layer(CompressionLayer::new().gzip(true));
    let endpoints_router = feed_service.endpoint_prefix().router(endpoints);

    Router::new()
      .route("/", get(handle_root))
      .route("/health", get(|| async { "ok" }))
      .merge(web::router())
      .merge(image_proxy::router())
      .merge(endpoints_router)
      .fallback(get(async move || err_404))
      .layer(Extension(feed_service))
      .layer(Extension(web::SessionSigner::new()))
  }

  pub async fn serve(self, feed_service: FeedService) -> Result<()> {
    if !feed_service.has_auth().await {
      info!("Web UI disabled (auth not configured)");
    }

    info!("Listening on {}", &self.bind);
    let listener = tokio::net::TcpListener::bind(&*self.bind).await?;

    let mut app = Router::new();

    let prefix = util::relative_path("");
    if prefix == "/" {
      app = self.router(feed_service);
    } else {
      info!("Path prefix set to {prefix}");
      app = app.nest(&prefix, self.router(feed_service));
    }

    info!("Starting server");
    let server = axum::serve(listener, app);

    Ok(server.await?)
  }
}

async fn handle_root(
  Extension(feed_service): Extension<FeedService>,
  auth: Option<web::Auth>,
) -> Response {
  if !feed_service.has_auth().await {
    return "rss-funnel is up and running!".into_response();
  }

  if auth.is_some() {
    Redirect::temporary(&relative_path("endpoints")).into_response()
  } else {
    Redirect::temporary(&relative_path("login")).into_response()
  }
}

#[cfg(test)]
mod tests {
  use axum::body::Body;
  use http::{Request, StatusCode};
  use tower::Service;

  use super::*;
  use crate::{
    cli::{AuthConfig, RootConfig},
    feed::FeedFormat,
    server::endpoint::EndpointServiceConfig,
    source::{FromScratch, SourceConfig},
  };

  fn scratch_endpoint(path: &str) -> EndpointConfig {
    EndpointConfig {
      path: Arc::from(path),
      note: None,
      config: EndpointServiceConfig {
        source: SourceConfig::FromScratch(FromScratch {
          format: FeedFormat::Rss,
          title: "Test".to_string(),
          link: None,
          description: None,
        }),
        filters: Default::default(),
        on_the_fly_filters: Default::default(),
        client: None,
        egress: None,
        access: Default::default(),
      },
    }
  }

  fn test_server() -> ServerConfig {
    ServerConfig {
      config: None,
      bind: Arc::from("127.0.0.1:0"),
      watch: false,
      otf: false,
    }
  }

  async fn get_status(router: &mut Router, uri: &str) -> StatusCode {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    router.call(req).await.unwrap().status()
  }

  async fn get_response(
    router: &mut Router,
    req: Request<Body>,
  ) -> (StatusCode, Vec<u8>) {
    let resp = router.call(req).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
      .await
      .unwrap()
      .to_vec();
    (status, body)
  }

  #[test]
  fn endpoint_prefix_parse_and_validation() {
    assert!(EndpointPrefix::parse("/").is_err());
    assert!(EndpointPrefix::parse("").is_err());
    assert_eq!(EndpointPrefix::parse("feeds").unwrap().stem(), "feeds");
    assert_eq!(EndpointPrefix::parse("feeds/").unwrap().stem(), "feeds");
    assert_eq!(EndpointPrefix::parse("/feeds").unwrap().stem(), "feeds");
    assert_eq!(EndpointPrefix::parse("/feeds/").unwrap().stem(), "feeds");

    assert!(EndpointPrefix::parse("/login").is_err());
    assert!(EndpointPrefix::parse("/image").is_err());
    assert!(EndpointPrefix::parse("/a/b/").is_err());

    let scoped = EndpointPrefix::parse("/feeds").unwrap();
    assert_eq!(scoped.endpoint_path("/tech/hn.xml"), "/feeds/tech/hn.xml");
    assert_eq!(
      EndpointPrefix::default().endpoint_path("/tech/hn.xml"),
      "/feeds/tech/hn.xml"
    );
    let cfg: RootConfig =
      serde_saphyr::from_str("endpoint_prefix: /rss/\nendpoints: []\n")
        .unwrap();
    assert_eq!(cfg.endpoint_prefix.stem(), "rss");
    assert!(!cfg.endpoint_prefix.is_unset());
    let unset_cfg: RootConfig =
      serde_saphyr::from_str("endpoints: []\n").unwrap();
    assert!(unset_cfg.endpoint_prefix.is_unset());
    assert!(
      serde_saphyr::from_str::<RootConfig>(
        "endpoint_prefix: /login\nendpoints: []\n"
      )
      .is_err()
    );
  }

  #[tokio::test]
  async fn relative_source_dispatches_in_process_ignoring_forwarded_headers() {
    let child = EndpointConfig::parse_yaml(
      r"
      path: /child.xml
      source: fixture:///youtube.xml
      ",
    )
    .unwrap();
    let parent = EndpointConfig::parse_yaml(
      r"
      path: /parent.xml
      source: /child.xml
      filters:
        - limit: 2
      ",
    )
    .unwrap();

    let server = test_server();
    let config = RootConfig {
      endpoint_prefix: EndpointPrefix::parse("/feeds").unwrap(),
      endpoints: vec![child, parent],
      ..Default::default()
    };
    let service = FeedService::from_config(config).await.unwrap();
    let mut router = server.router(service);

    let req = Request::builder()
      .uri("/feeds/parent.xml")
      .header("host", "evil.example")
      .header("x-forwarded-host", "169.254.169.254")
      .header("x-forwarded-proto", "https")
      .body(Body::empty())
      .unwrap();
    let (status, body) = get_response(&mut router, req).await;
    assert_eq!(status, StatusCode::OK);

    let mut feed = crate::feed::Feed::from_xml_content(&body).unwrap();
    assert_eq!(feed.take_posts().len(), 2);
  }

  #[tokio::test]
  async fn relative_source_diamond_merge_succeeds() {
    let shared = EndpointConfig::parse_yaml(
      r"
      path: /shared.xml
      source: fixture:///youtube.xml
      ",
    )
    .unwrap();
    let left = EndpointConfig::parse_yaml(
      r"
      path: /left.xml
      source: /shared.xml
      filters:
        - limit: 1
      ",
    )
    .unwrap();
    let right = EndpointConfig::parse_yaml(
      r"
      path: /right.xml
      source: /shared.xml
      filters:
        - limit: 1
      ",
    )
    .unwrap();
    let top = EndpointConfig::parse_yaml(
      r"
      path: /top.xml
      source:
        format: atom
        title: Top
      filters:
        - merge:
            - /left.xml
            - /right.xml
      ",
    )
    .unwrap();

    let server = test_server();
    let config = RootConfig {
      endpoint_prefix: EndpointPrefix::parse("/feeds").unwrap(),
      endpoints: vec![shared, left, right, top],
      ..Default::default()
    };
    let service = FeedService::from_config(config).await.unwrap();
    let mut router = server.router(service);

    let req = Request::builder()
      .uri("/feeds/top.xml")
      .body(Body::empty())
      .unwrap();
    let (status, body) = get_response(&mut router, req).await;
    assert_eq!(status, StatusCode::OK);

    let mut feed = crate::feed::Feed::from_xml_content(&body).unwrap();
    assert_eq!(feed.take_posts().len(), 2);
  }

  #[tokio::test]
  async fn relative_source_cycle_fails() {
    let a = EndpointConfig::parse_yaml(
      r"
      path: /a.xml
      source: /b.xml
      ",
    )
    .unwrap();
    let b = EndpointConfig::parse_yaml(
      r"
      path: /b.xml
      source: /a.xml
      ",
    )
    .unwrap();

    let server = test_server();
    let config = RootConfig {
      endpoint_prefix: EndpointPrefix::parse("/feeds").unwrap(),
      endpoints: vec![a, b],
      ..Default::default()
    };
    let service = FeedService::from_config(config).await.unwrap();
    let mut router = server.router(service);

    let req = Request::builder()
      .uri("/feeds/a.xml")
      .body(Body::empty())
      .unwrap();
    let (status, body) = get_response(&mut router, req).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("circular relative endpoint reference"));
  }

  #[tokio::test]
  async fn relative_source_missing_endpoint_fails() {
    let a = EndpointConfig::parse_yaml(
      r"
      path: /a.xml
      source: /missing.xml
      ",
    )
    .unwrap();

    let server = test_server();
    let config = RootConfig {
      endpoint_prefix: EndpointPrefix::parse("/feeds").unwrap(),
      endpoints: vec![a],
      ..Default::default()
    };
    let service = FeedService::from_config(config).await.unwrap();
    let mut router = server.router(service);

    let req = Request::builder()
      .uri("/feeds/a.xml")
      .body(Body::empty())
      .unwrap();
    let (status, body) = get_response(&mut router, req).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("endpoint not defined"));
  }

  #[tokio::test]
  async fn public_endpoint_ignores_debug_options() {
    let endpoint = EndpointConfig::parse_yaml(
      r"
      path: /a.xml
      source: fixture:///youtube.xml
      filters:
        - limit: 2
      ",
    )
    .unwrap();

    let server = test_server();
    let config = RootConfig {
      endpoint_prefix: EndpointPrefix::parse("/feeds").unwrap(),
      endpoints: vec![endpoint],
      ..Default::default()
    };
    let service = FeedService::from_config(config).await.unwrap();
    let mut router = server.router(service);

    let req = Request::builder()
      .uri("/feeds/a.xml?filter_skip=0&limit_posts=1")
      .body(Body::empty())
      .unwrap();
    let (status, body) = get_response(&mut router, req).await;
    assert_eq!(status, StatusCode::OK);

    let mut feed = crate::feed::Feed::from_xml_content(&body).unwrap();
    assert_eq!(feed.take_posts().len(), 2);
  }

  #[tokio::test]
  async fn debug_options_skip_top_level_filters_and_limit_posts() {
    let endpoint = EndpointConfig::parse_yaml(
      r"
      path: /a.xml
      source: fixture:///youtube.xml
      filters:
        - limit: 2
      ",
    )
    .unwrap();
    let config = RootConfig {
      endpoints: vec![endpoint],
      ..Default::default()
    };
    let service = FeedService::from_config(config).await.unwrap();
    let endpoint = service.get_endpoint("a.xml").await.unwrap();

    let args = EndpointArgs::default();
    let debug =
      DebugOptions::from_query("filter_skip=0&limit_posts=3").unwrap();
    let mut context = endpoint.filter_context(&args);
    let mut feed = endpoint
      .run_with_context(&mut context, args, &debug)
      .await
      .unwrap();
    assert_eq!(feed.take_posts().len(), 3);
  }

  fn auth_config() -> RootConfig {
    RootConfig {
      auth: Some(AuthConfig {
        username: "admin".to_string(),
        password: crate::secret::Secret::literal("secret"),
      }),
      endpoint_prefix: EndpointPrefix::parse("/feeds").unwrap(),
      endpoints: vec![scratch_endpoint("/tech/hn.xml")],
      ..Default::default()
    }
  }

  fn login_req(password: &str) -> Request<Body> {
    Request::builder()
      .method("POST")
      .uri("/login")
      .header("content-type", "application/x-www-form-urlencoded")
      .body(Body::from(format!("username=admin&password={password}")))
      .unwrap()
  }

  #[tokio::test]
  async fn login_and_logout_set_hardened_session_cookie() {
    let service = FeedService::from_config(auth_config()).await.unwrap();
    let mut router = test_server().router(service);

    let resp = router.call(login_req("secret")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let set_cookie = resp
      .headers()
      .get(http::header::SET_COOKIE)
      .unwrap()
      .to_str()
      .unwrap()
      .to_owned();
    assert!(set_cookie.contains("session_id="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("Max-Age=604800"));
    let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();

    // GET /logout is rejected; POST /logout without auth cannot revoke session.
    assert_eq!(
      get_status(&mut router, "/logout").await,
      StatusCode::METHOD_NOT_ALLOWED
    );
    let req = Request::builder()
      .method("POST")
      .uri("/logout")
      .body(Body::empty())
      .unwrap();
    let resp = router.call(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    // Session is still valid on /endpoints and POST /endpoints triggers reload.
    let req = Request::builder()
      .method("GET")
      .uri("/endpoints")
      .header("cookie", &cookie_pair)
      .body(Body::empty())
      .unwrap();
    assert_eq!(router.call(req).await.unwrap().status(), StatusCode::OK);

    let req = Request::builder()
      .method("POST")
      .uri("/endpoints")
      .header("cookie", &cookie_pair)
      .body(Body::empty())
      .unwrap();
    let (status, body) = get_response(&mut router, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
      String::from_utf8(body)
        .unwrap()
        .contains("Config reloaded.")
    );

    // Authenticated POST /logout clears both browser cookie and server session.
    let req = Request::builder()
      .method("POST")
      .uri("/logout")
      .header("cookie", &cookie_pair)
      .body(Body::empty())
      .unwrap();
    let resp = router.call(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let set_cookie = resp
      .headers()
      .get(http::header::SET_COOKIE)
      .unwrap()
      .to_str()
      .unwrap();
    assert!(set_cookie.contains("session_id="));
    assert!(set_cookie.contains("Max-Age=0"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));

    // Reusing the revoked session cookie redirects back to login.
    let req = Request::builder()
      .method("GET")
      .uri("/endpoints")
      .header("cookie", &cookie_pair)
      .body(Body::empty())
      .unwrap();
    assert_eq!(
      router.call(req).await.unwrap().status(),
      StatusCode::SEE_OTHER
    );
  }

  fn guarded_config() -> RootConfig {
    let yaml = |s: &str| EndpointConfig::parse_yaml(s).unwrap();
    let endpoints = vec![
      yaml("path: /private.xml\nsource: fixture:///youtube.xml\ntoken: abc\n"),
      yaml(
        "path: /hidden.xml\nsource: fixture:///youtube.xml\ninternal: true\n",
      ),
      yaml("path: /via-private.xml\nsource: /private.xml\n"),
      yaml("path: /via-hidden.xml\nsource: /hidden.xml\n"),
    ];
    RootConfig {
      endpoints,
      ..auth_config()
    }
  }

  #[tokio::test]
  async fn token_endpoint_admits_token_holders_and_admin() {
    let service = FeedService::from_config(guarded_config()).await.unwrap();
    let mut router = test_server().router(service);

    let denied = ["/feeds/private.xml", "/feeds/private.xml?token=wrong"];
    for uri in denied {
      let resp = router.call(Request::get(uri).body(Body::empty()).unwrap());
      let resp = resp.await.unwrap();
      assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri}");
      let challenges: Vec<_> =
        resp.headers().get_all("www-authenticate").iter().collect();
      assert_eq!(challenges, ["Bearer", "Basic realm=\"rss-funnel\""]);
    }

    let ok = get_status(&mut router, "/feeds/private.xml?token=abc").await;
    assert_eq!(ok, StatusCode::OK);
    let bearer = Request::get("/feeds/private.xml")
      .header("authorization", "Bearer abc")
      .body(Body::empty())
      .unwrap();
    assert_eq!(get_response(&mut router, bearer).await.0, StatusCode::OK);

    let resp = router.call(login_req("secret")).await.unwrap();
    let set_cookie = resp.headers()[http::header::SET_COOKIE].to_str().unwrap();
    let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();
    let admin = Request::get("/feeds/private.xml")
      .header("cookie", cookie_pair)
      .body(Body::empty())
      .unwrap();
    assert_eq!(get_response(&mut router, admin).await.0, StatusCode::OK);
  }

  #[tokio::test]
  async fn in_process_dispatch_ignores_access() {
    let service = FeedService::from_config(guarded_config()).await.unwrap();
    let mut router = test_server().router(service);

    let hidden = get_status(&mut router, "/feeds/hidden.xml").await;
    assert_eq!(hidden, StatusCode::NOT_FOUND);
    for uri in ["/feeds/via-private.xml", "/feeds/via-hidden.xml"] {
      assert_eq!(get_status(&mut router, uri).await, StatusCode::OK, "{uri}");
    }
  }

  #[tokio::test]
  async fn login_rate_limit_is_global() {
    let service = FeedService::from_config(auth_config()).await.unwrap();
    let mut router = test_server().router(service);

    for _ in 0..5 {
      let resp = router.call(login_req("wrong")).await.unwrap();
      assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    }

    let resp = router.call(login_req("secret")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
  }

  #[tokio::test]
  async fn failed_reload_keeps_previous_endpoints() {
    let dir = std::env::temp_dir().join(format!(
      "rss-funnel-failed-reload-{}-{}",
      std::process::id(),
      rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("funnel.yaml");
    let good = r"
endpoints:
  - path: /a.xml
    source: fixture:///minimal_rss_20.xml
  - path: /b.xml
    source: fixture:///minimal_rss_20.xml
";
    std::fs::write(&config_path, good).unwrap();
    let service = FeedService::new(&config_path).await.unwrap();

    let bad = r"
endpoints:
  - path: /a.xml
    source: fixture:///minimal_rss_20.xml
    filters:
      - limit: 1
  - path: /b.xml
    source: not a url
";
    std::fs::write(&config_path, bad).unwrap();
    assert!(!service.reload().await);

    for path in ["a.xml", "b.xml"] {
      let endpoint = service.get_endpoint(path).await;
      assert!(endpoint.is_some(), "lost endpoint {path}");
    }
    let endpoint = service.get_endpoint("a.xml").await.unwrap();
    assert!(endpoint.config().filters.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
  }

  #[tokio::test]
  async fn root_config_js_dir_loads_and_reloads() {
    let dir = std::env::temp_dir().join(format!(
      "rss-funnel-root-js-dir-{}-{}",
      std::process::id(),
      rand::random::<u64>()
    ));
    let js_a = dir.join("js_a");
    let js_b = dir.join("js_b");
    std::fs::create_dir_all(&js_a).unwrap();
    std::fs::create_dir_all(&js_b).unwrap();
    std::fs::write(js_a.join("helper.js"), "export const tag = 'from_a';")
      .unwrap();
    std::fs::write(js_b.join("helper.js"), "export const tag = 'from_b';")
      .unwrap();

    let config_path = dir.join("funnel.yaml");
    let make_yaml = |js_dir: &Path| {
      format!(
        r#"
js:
  module_dir: {}
endpoints:
  - path: /local.xml
    source: fixture:///minimal_rss_20.xml
    filters:
      - modify_post: |
          const mod = await import("./helper.js");
          post.description = mod.tag;
"#,
        js_dir.display()
      )
    };
    std::fs::write(&config_path, make_yaml(&js_a)).unwrap();

    let service = FeedService::new(&config_path).await.unwrap();
    let endpoint = service.get_endpoint("local.xml").await.unwrap();
    let mut feed = endpoint.run(EndpointArgs::default()).await.unwrap();
    assert_eq!(feed.take_posts()[0].first_body().unwrap_or(""), "from_a");

    std::fs::write(&config_path, make_yaml(&js_b)).unwrap();
    assert!(service.reload().await);
    let endpoint = service.get_endpoint("local.xml").await.unwrap();
    let mut feed = endpoint.run(EndpointArgs::default()).await.unwrap();
    assert_eq!(feed.take_posts()[0].first_body().unwrap_or(""), "from_b");

    let _ = std::fs::remove_dir_all(&dir);
  }

  fn otf_config_yaml(on_the_fly_filters: impl std::fmt::Display) -> String {
    format!(
      r"
endpoint_prefix: /feeds
endpoints:
  - path: /a.xml
    source: fixture:///youtube.xml
    on_the_fly_filters: {on_the_fly_filters}
"
    )
  }

  #[tokio::test]
  async fn otf_rejects_disallowed_filters_with_bad_request() {
    let config: RootConfig =
      serde_saphyr::from_str(&otf_config_yaml(true)).unwrap();
    let service = FeedService::from_config(config).await.unwrap();
    let mut router = test_server().router(service);

    let req = Request::builder()
      .uri("/feeds/a.xml?limit=1")
      .body(Body::empty())
      .unwrap();
    let (status, body) = get_response(&mut router, req).await;
    assert_eq!(status, StatusCode::OK);
    let mut feed = crate::feed::Feed::from_xml_content(&body).unwrap();
    assert_eq!(feed.take_posts().len(), 1);

    for bad in ["js=x", "limit=abc", "keep_element=%5B"] {
      let uri = format!("/feeds/a.xml?{bad}");
      let status = get_status(&mut router, &uri).await;
      assert_eq!(status, StatusCode::BAD_REQUEST, "query {bad}");
    }

    let over_cap = format!("/feeds/a.xml?{}", vec!["limit=1"; 17].join("&"));
    let over_cap = get_status(&mut router, &over_cap).await;
    assert_eq!(over_cap, StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  async fn reload_toggles_otf_filters() {
    let dir = std::env::temp_dir().join(format!(
      "rss-funnel-otf-reload-{}-{}",
      std::process::id(),
      rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("funnel.yaml");
    std::fs::write(&config_path, otf_config_yaml(false)).unwrap();

    let service = FeedService::new(&config_path).await.unwrap();
    let mut router = test_server().router(service.clone());
    let uri = "/feeds/a.xml?js=x";
    assert_eq!(get_status(&mut router, uri).await, StatusCode::OK);

    std::fs::write(&config_path, otf_config_yaml(true)).unwrap();
    assert!(service.reload().await);
    assert_eq!(get_status(&mut router, uri).await, StatusCode::BAD_REQUEST);

    std::fs::write(&config_path, otf_config_yaml("[js]")).unwrap();
    assert!(service.reload().await);
    assert_eq!(
      get_status(&mut router, "/feeds/a.xml?limit=1").await,
      StatusCode::BAD_REQUEST
    );

    std::fs::write(&config_path, otf_config_yaml(false)).unwrap();
    assert!(service.reload().await);
    assert_eq!(get_status(&mut router, uri).await, StatusCode::OK);

    let _ = std::fs::remove_dir_all(&dir);
  }
}
