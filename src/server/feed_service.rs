use std::{
  collections::HashMap,
  ops::DerefMut,
  path::PathBuf,
  sync::{Arc, Weak},
};

use axum::{
  Extension,
  extract::{Path, Request},
  response::{IntoResponse, Response},
};
use http::StatusCode;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::cli::RootConfig;
use crate::error::{ConfigError, Result};
use crate::js::{JsConfig, ResolvedJsConfig};

use super::{
  EndpointConfig, EndpointPrefix,
  endpoint::{EndpointService, LocalDispatcher},
};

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

struct Inner {
  config_path: Option<PathBuf>,
  config_error: Option<ConfigError>,
  root_config: Arc<RootConfig>,
  js: Arc<ResolvedJsConfig>,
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
    let js = Arc::new(
      root_config
        .js
        .as_ref()
        .map(JsConfig::resolve)
        .transpose()?
        .unwrap_or_default(),
    );
    let endpoint_configs = root_config.endpoints.clone();
    let inner = Arc::new(RwLock::new(Inner {
      config_path: config_path.map(PathBuf::from),
      config_error: None,
      root_config: Arc::new(root_config),
      js: js.clone(),
      endpoints: HashMap::new(),
    }));
    let dispatcher = LocalDispatcher::new(WeakFeedService(Arc::downgrade(&inner)));

    let mut endpoints = HashMap::new();
    for endpoint_config in endpoint_configs {
      let path = endpoint_config.path_sans_slash().to_owned();
      let endpoint_service = endpoint_config
        .build_with_dispatcher(dispatcher.clone(), js.clone())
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
    let js_changed = inner.root_config.js != feed_defn.js;
    let new_js_config = if js_changed {
      match feed_defn.js.as_ref().map(JsConfig::resolve).transpose() {
        Err(e) => {
          inner.config_error = Some(ConfigError(e));
          return false;
        }
        Ok(config) => Some(Arc::new(config.unwrap_or_default())),
      }
    } else {
      None
    };

    let js = new_js_config.clone().unwrap_or_else(|| inner.js.clone());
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
      let endpoint = if js_changed {
        config.build_with_dispatcher(dispatcher.clone(), js.clone()).await
      } else {
        load_endpoint(&mut inner, &path, config, &dispatcher, &js).await
      };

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

    if let Some(new_js_config) = new_js_config {
      inner.js = new_js_config;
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

async fn load_endpoint(
  inner: &mut impl DerefMut<Target = Inner>,
  path: &str,
  config: EndpointConfig,
  dispatcher: &LocalDispatcher,
  js: &Arc<ResolvedJsConfig>,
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
    None => {
      config
        .build_with_dispatcher(dispatcher.clone(), js.clone())
        .await
    }
  }
}
