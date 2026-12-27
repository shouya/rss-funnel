use std::{
  collections::HashMap,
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
  EndpointConfig, EndpointPrefix, access::Denied, endpoint::EndpointService,
  web::Auth,
};

// can be cheaply cloned.
#[derive(Clone)]
pub struct FeedService {
  endpoint_prefix: EndpointPrefix,
  inner: Arc<RwLock<Inner>>,
}

#[derive(Clone)]
pub(crate) struct LocalDispatcher(Weak<RwLock<Inner>>);

impl LocalDispatcher {
  pub(super) async fn get_endpoint(
    &self,
    path: &str,
  ) -> Result<Option<EndpointService>> {
    let Some(inner) = self.0.upgrade() else {
      anyhow::bail!("local endpoint dispatcher not available");
    };
    let inner = inner.read().await;
    Ok(inner.loaded.endpoints.get(path).cloned())
  }
}

struct Inner {
  config_path: Option<PathBuf>,
  config_error: Option<ConfigError>,
  loaded: Arc<Loaded>,
}

#[derive(Default)]
struct Loaded {
  root_config: Arc<RootConfig>,
  js: Arc<ResolvedJsConfig>,
  // maps path to service
  endpoints: HashMap<String, EndpointService>,
}

impl Loaded {
  async fn build(
    root_config: RootConfig,
    previous: Option<&Loaded>,
    dispatcher: &LocalDispatcher,
  ) -> Result<Self> {
    let reusable = previous.filter(|p| p.root_config.js == root_config.js);
    let js = match reusable {
      Some(previous) => previous.js.clone(),
      None => Arc::new(resolve_js(&root_config)?),
    };

    let mut endpoints = HashMap::new();
    for endpoint_config in &root_config.endpoints {
      let path = endpoint_config.path_sans_slash().to_owned();
      if endpoints.contains_key(&path) {
        anyhow::bail!("duplicate endpoint: {path}");
      }

      let old = reusable.and_then(|p| p.endpoints.get(&path));
      if old.is_none() {
        let full_path = root_config.endpoint_prefix.endpoint_path(&path);
        info!("loaded endpoint: {full_path}");
      }
      let endpoint =
        build_endpoint(endpoint_config, old, dispatcher, &js).await?;
      endpoints.insert(path, endpoint);
    }

    Ok(Self {
      root_config: Arc::new(root_config),
      js,
      endpoints,
    })
  }
}

fn resolve_js(root_config: &RootConfig) -> Result<ResolvedJsConfig> {
  let resolved = root_config.js.as_ref().map(JsConfig::resolve).transpose()?;
  Ok(resolved.unwrap_or_default())
}

async fn build_endpoint(
  config: &EndpointConfig,
  old: Option<&EndpointService>,
  dispatcher: &LocalDispatcher,
  js: &Arc<ResolvedJsConfig>,
) -> Result<EndpointService> {
  let Some(old) = old else {
    return config
      .clone()
      .build_with_dispatcher(dispatcher.clone(), js.clone())
      .await;
  };

  if !old.config_changed(&config.config) {
    return Ok(old.clone());
  }

  info!("endpoint updated, reloading: {}", config.path);
  old.clone().update(config.config.clone()).await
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

  #[cfg(test)]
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
    let inner = Arc::new(RwLock::new(Inner {
      config_path: config_path.map(PathBuf::from),
      config_error: None,
      loaded: Arc::default(),
    }));
    let service = Self {
      endpoint_prefix,
      inner,
    };

    let loaded =
      Loaded::build(root_config, None, &service.dispatcher()).await?;
    service.inner.write().await.loaded = Arc::new(loaded);
    Ok(service)
  }

  fn dispatcher(&self) -> LocalDispatcher {
    LocalDispatcher(Arc::downgrade(&self.inner))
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
    inner.loaded.root_config.clone()
  }

  pub async fn has_auth(&self) -> bool {
    let inner = self.inner.read().await;
    inner.loaded.root_config.auth.is_some()
  }

  // Update the feed definition and reconfigure the services. Return true if
  // the reload was successful, false if there was an error.
  pub async fn reload(&self) -> bool {
    let (config_path, previous) = {
      let inner = self.inner.read().await;
      (inner.config_path.clone(), inner.loaded.clone())
    };
    let Some(config_path) = config_path else {
      return true;
    };

    let loaded = self.load(&config_path, &previous).await;

    let mut inner = self.inner.write().await;
    let loaded = match loaded {
      Ok(loaded) => loaded,
      Err(e) => {
        inner.config_error = Some(ConfigError(e));
        return false;
      }
    };

    let old_config = &previous.root_config;
    let new_config = &loaded.root_config;
    if old_config.endpoint_prefix != new_config.endpoint_prefix {
      warn!("endpoint_prefix updated, please restart to take effect");
    }
    inner.config_error = None;
    inner.loaded = Arc::new(loaded);
    true
  }

  async fn load(
    &self,
    config_path: &std::path::Path,
    previous: &Loaded,
  ) -> Result<Loaded> {
    let root_config = RootConfig::load_from_file(config_path)?;
    Loaded::build(root_config, Some(previous), &self.dispatcher()).await
  }

  pub async fn get_endpoint(&self, path: &str) -> Option<EndpointService> {
    let inner = self.inner.read().await;
    inner.loaded.endpoints.get(path).cloned()
  }

  pub async fn handler(
    Path(path): Path<String>,
    Extension(service): Extension<FeedService>,
    admin: Option<Auth>,
    request: Request,
  ) -> Response {
    let path = path.trim_start_matches('/');
    let not_found = (
      StatusCode::NOT_FOUND,
      format!("endpoint not defined: /{path}"),
    );
    let Some(endpoint) = service.get_endpoint(path).await else {
      return not_found.into_response();
    };

    let access = &endpoint.config().access;
    let request = match access.admit(request, admin.is_some()) {
      Ok(request) => request,
      Err(Denied::NotFound) => return not_found.into_response(),
      Err(Denied::Unauthorized) => {
        let mut resp =
          (StatusCode::UNAUTHORIZED, "token required").into_response();
        let headers = resp.headers_mut();
        for challenge in ["Bearer", "Basic realm=\"rss-funnel\""] {
          let value = http::HeaderValue::from_static(challenge);
          headers.append(http::header::WWW_AUTHENTICATE, value);
        }
        return resp;
      }
    };
    endpoint.handle(request).await.into_response()
  }
}
