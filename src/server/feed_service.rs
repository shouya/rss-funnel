use std::{
  collections::HashMap,
  ops::DerefMut,
  path::PathBuf,
  sync::{Arc, Weak},
  time::{Duration, Instant},
};

use axum::{
  Extension,
  extract::{Path, Request},
  response::{IntoResponse, Response},
};
use http::StatusCode;
use rand::{TryRng as _, rngs::SysRng};
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::cli::RootConfig;
use crate::error::{ConfigError, Result};

use super::{
  EndpointConfig, EndpointPrefix,
  endpoint::{EndpointService, LocalDispatcher},
};

pub(super) const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

// can be cheaply cloned.
#[derive(Clone)]
pub struct FeedService {
  endpoint_prefix: EndpointPrefix,
  inner: Arc<RwLock<Inner>>,
}

#[derive(Clone)]
pub(super) struct WeakFeedService(Weak<RwLock<Inner>>);

impl WeakFeedService {
  pub(super) async fn get_endpoint(
    &self,
    path: &str,
  ) -> Result<Option<EndpointService>> {
    let Some(inner) = self.0.upgrade() else {
      anyhow::bail!("local endpoint dispatcher not available");
    };
    let inner = inner.read().await;
    Ok(inner.endpoints.get(path).cloned())
  }
}

struct Session {
  id: String,
  expires_at: Instant,
}

struct Inner {
  config_path: Option<PathBuf>,
  config_error: Option<ConfigError>,
  root_config: Arc<RootConfig>,
  session: Option<Session>,
  // maps path to service
  endpoints: HashMap<String, EndpointService>,
}

impl FeedService {
  pub async fn new_otf() -> Result<Self> {
    let config = RootConfig::on_the_fly("/otf");
    Self::build(config, None).await
  }

  pub async fn new(path: &std::path::Path) -> Result<Self> {
    let config = RootConfig::load_from_file(path)?;
    Self::build(config, Some(path)).await
  }

  pub fn endpoint_prefix(&self) -> &EndpointPrefix {
    &self.endpoint_prefix
  }

  pub async fn from_config(root_config: RootConfig) -> Result<Self> {
    Self::build(root_config, None).await
  }
}

impl FeedService {
  async fn build(
    root_config: RootConfig,
    config_path: Option<&std::path::Path>,
  ) -> Result<Self> {
    let endpoint_prefix = root_config.endpoint_prefix.clone();
    let endpoint_configs = root_config.endpoints.clone();
    let inner = Arc::new(RwLock::new(Inner {
      config_path: config_path.map(PathBuf::from),
      config_error: None,
      session: None,
      root_config: Arc::new(root_config),
      endpoints: HashMap::new(),
    }));
    let dispatcher = LocalDispatcher::new(WeakFeedService(Arc::downgrade(&inner)));

    let mut endpoints = HashMap::new();
    for endpoint_config in endpoint_configs {
      let path = endpoint_config.path_sans_slash().to_owned();
      let endpoint_service = endpoint_config
        .build_with_dispatcher(dispatcher.clone())
        .await?;
      info!("loaded endpoint: {}", endpoint_prefix.endpoint_path(&path));
      if endpoints.contains_key(&path) {
        anyhow::bail!("duplicate endpoint: {path}");
      }

      endpoints.insert(path, endpoint_service);
    }

    inner.write().await.endpoints = endpoints;

    Ok(Self {
      endpoint_prefix,
      inner,
    })
  }

  pub async fn with_error<R>(
    &self,
    f: impl FnOnce(&ConfigError) -> R,
  ) -> Option<R> {
    let inner = self.inner.read().await;
    inner.config_error.as_ref().map(f)
  }

  pub async fn root_config(&self) -> Arc<RootConfig> {
    let inner = self.inner.read().await;
    inner.root_config.clone()
  }

  pub async fn has_auth(&self) -> bool {
    let inner = self.inner.read().await;
    inner.root_config.auth.is_some()
  }

  pub async fn validate_session_id(&self, session_id: &str) -> bool {
    let inner = self.inner.read().await;
    if inner.root_config.auth.is_none() {
      return false;
    }
    let Some(session) = &inner.session else {
      return false;
    };
    if Instant::now() >= session.expires_at {
      return false;
    }
    ct_eq(&session.id, session_id)
  }

  pub async fn login(&self, username: &str, password: &str) -> Option<String> {
    let inner = self.inner.read().await;
    let auth = inner.root_config.auth.as_ref()?;
    let user_ok = ct_eq(&auth.username, username);
    let pass_ok = ct_eq(&auth.password, password);
    if !(user_ok & pass_ok) {
      return None;
    }
    drop(inner);

    let mut buffer = [0u8; 32];
    SysRng
      .try_fill_bytes(&mut buffer)
      .expect("Failed to generate session id.");
    let mut session_id = String::with_capacity(32 * 2);
    for byte in &buffer {
      session_id.push_str(&format!("{byte:02x}"));
    }

    let mut inner = self.inner.write().await;
    inner.session = Some(Session {
      id: session_id.clone(),
      expires_at: Instant::now() + SESSION_TTL,
    });
    Some(session_id)
  }

  pub async fn logout(&self) {
    let mut inner = self.inner.write().await;
    inner.session = None;
  }

  // Update the feed definition and reconfigure the services. Return true if
  // the reload was successful, false if there was an error.
  pub async fn reload(&self) -> bool {
    let Some(path) = self.inner.read().await.config_path.clone() else {
      // no path specified, no reload needed
      return true;
    };

    let mut inner = self.inner.write().await;
    inner.config_error = None;
    let feed_defn = match RootConfig::load_from_file(&path) {
      Err(e) => {
        inner.config_error = Some(ConfigError(e));
        return false;
      }
      Ok(feed_defn) => feed_defn,
    };

    let dispatcher =
      LocalDispatcher::new(WeakFeedService(Arc::downgrade(&self.inner)));
    let mut endpoints = HashMap::new();
    for endpoint_config in feed_defn.endpoints.clone() {
      let path = endpoint_config.path_sans_slash().to_owned();
      if endpoints.contains_key(&path) {
        inner.config_error =
          Some(ConfigError(anyhow::anyhow!("duplicate endpoint: {path}")));
        return false;
      }

      let config = endpoint_config.clone();
      let endpoint = load_endpoint(&mut inner, &path, config, &dispatcher).await;

      match endpoint {
        Ok(endpoint) => {
          endpoints.insert(path, endpoint);
        }
        Err(e) => {
          inner.config_error = Some(ConfigError(e));
          return false;
        }
      }
    }

    if inner.root_config.endpoint_prefix != feed_defn.endpoint_prefix {
      warn!("endpoint_prefix updated, please restart to take effect");
    }

    if inner.root_config.auth != feed_defn.auth {
      inner.session = None;
    }
    inner.root_config = Arc::new(feed_defn);
    inner.endpoints = endpoints;
    true
  }

  pub async fn get_endpoint(&self, path: &str) -> Option<EndpointService> {
    let inner = self.inner.read().await;
    inner.endpoints.get(path).cloned()
  }

  pub async fn handler(
    Path(path): Path<String>,
    Extension(service): Extension<FeedService>,
    request: Request,
  ) -> Response {
    let path = path.trim_start_matches('/');
    match service.get_endpoint(path).await {
      Some(endpoint) => endpoint.handle(request).await.into_response(),
      None => (
        StatusCode::NOT_FOUND,
        format!("endpoint not defined: /{path}"),
      )
        .into_response(),
    }
  }
}

fn ct_eq(a: &str, b: &str) -> bool {
  blake3::hash(a.as_bytes()) == blake3::hash(b.as_bytes())
}
async fn load_endpoint(
  inner: &mut impl DerefMut<Target = Inner>,
  path: &str,
  config: EndpointConfig,
  dispatcher: &LocalDispatcher,
) -> Result<EndpointService> {
  match inner.endpoints.remove(path) {
    Some(endpoint) => {
      if endpoint.config_changed(&config.config) {
        info!("endpoint updated, reloading: {}", path);
        endpoint.update(config.config).await
      } else {
        Ok(endpoint)
      }
    }
    None => config.build_with_dispatcher(dispatcher.clone()).await,
  }
}
