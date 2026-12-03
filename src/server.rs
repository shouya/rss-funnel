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

pub use endpoint::{EndpointConfig, EndpointEnv, EndpointParam};

use self::{feed_service::FeedService, watcher::Watcher};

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
        on_the_fly_filters: false,
        client: None,
      },
    }
  }

  fn test_server() -> ServerConfig {
    ServerConfig {
      config: None,
      bind: Arc::from("127.0.0.1:0"),
      watch: false,
    }
  }

  async fn get_status(router: &mut Router, uri: &str) -> StatusCode {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    router.call(req).await.unwrap().status()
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
      serde_yaml::from_str("endpoint_prefix: /rss/\nendpoints: []\n").unwrap();
    assert_eq!(cfg.endpoint_prefix.stem(), "rss");
    assert!(!cfg.endpoint_prefix.is_unset());
    let unset_cfg: RootConfig =
      serde_yaml::from_str("endpoints: []\n").unwrap();
    assert!(unset_cfg.endpoint_prefix.is_unset());
    assert!(
      serde_yaml::from_str::<RootConfig>(
        "endpoint_prefix: /login\nendpoints: []\n"
      )
      .is_err()
    );
  }
}
