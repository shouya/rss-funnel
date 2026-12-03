use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use axum::RequestExt;
use axum::body::Body;
use axum::extract::{FromRequestParts, Query};
use axum::response::IntoResponse;
use http::header::HOST;
use http::request::Parts;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tower::Service;
use url::Url;

use crate::client::{Client, ClientConfig, EndpointClients};
use crate::error::{InEndpoint, InSource, Result, into_http};
use crate::feed::Feed;
use crate::filter::{FilterContext, FilterSkip};
use crate::filter_pipeline::{FilterPipeline, FilterPipelineConfig};
use crate::otf_filter::{OnTheFlyFilter, OnTheFlyFilterQuery};
use crate::source::{Source, SourceConfig};

use super::feed_service::WeakFeedService;

type Request = http::Request<Body>;
type Response = http::Response<Body>;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct EndpointConfig {
  pub path: Arc<str>,
  pub note: Option<String>,
  #[serde(flatten)]
  pub config: EndpointServiceConfig,
}

impl EndpointConfig {
  pub fn default_on_the_fly(path: &str) -> Self {
    Self {
      path: Arc::from(path),
      note: Some("Default On-the-fly filter endpoint".to_string()),
      config: EndpointServiceConfig {
        source: SourceConfig::Dynamic,
        filters: FilterPipelineConfig::default(),
        on_the_fly_filters: true,
        client: None,
      },
    }
  }

  pub fn path_sans_slash(&self) -> &str {
    self.path.strip_prefix('/').unwrap_or(&self.path)
  }

  #[cfg(test)]
  pub fn parse_yaml(yaml: &str) -> Result<Self> {
    Ok(serde_yaml::from_str(yaml)?)
  }

  #[cfg_attr(not(test), allow(dead_code))]
  pub async fn build(self) -> Result<EndpointService> {
    EndpointService::from_config(self.config, self.path.clone(), None)
      .await
      .context(InEndpoint(self.path))
  }

  pub(super) async fn build_with_dispatcher(
    self,
    dispatcher: LocalDispatcher,
  ) -> Result<EndpointService> {
    EndpointService::from_config(
      self.config,
      self.path.clone(),
      Some(dispatcher),
    )
    .await
    .context(InEndpoint(self.path))
  }

  pub(crate) fn source(&self) -> &SourceConfig {
    &self.config.source
  }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct EndpointServiceConfig {
  #[serde(default)]
  pub source: SourceConfig,
  #[serde(default)]
  pub filters: FilterPipelineConfig,
  #[serde(default)]
  pub on_the_fly_filters: bool,
  #[serde(default)]
  pub client: Option<ClientConfig>,
}

// Ideally I would implement this endpoint service to include a
// RequestContext field, and make an separate type that implements
// MakeService<http::Request, Response=EndpointService>. But axum
// Router doesn't support nest_make_service yet, so I will just
// approximate it by making request_context part of the Service input.
//
// This type should be kept cheap to clone. It will be cloned for each
// request.
#[derive(Clone)]
pub struct EndpointService {
  path: Arc<str>,
  // used for detecting changes in the config for partial update
  config: EndpointServiceConfig,
  env: EndpointEnv,
  source: Source,
  on_the_fly_filter: Option<Arc<Mutex<OnTheFlyFilter>>>,
  filter_pipeline: Arc<FilterPipeline>,
}

const MAX_RELATIVE_DEPTH: usize = 16;

#[derive(Clone)]
pub(super) struct LocalDispatcher {
  service: WeakFeedService,
}

impl LocalDispatcher {
  pub(super) fn new(service: WeakFeedService) -> Self {
    Self { service }
  }

  pub(super) async fn fetch(
    &self,
    raw_path: &str,
    call_stack: &[Arc<str>],
  ) -> Result<Feed> {
    let (path, param) = parse_relative_target(raw_path)?;

    if call_stack.iter().any(|p| p.as_ref() == path) {
      anyhow::bail!("circular relative endpoint reference: /{path}");
    }
    if call_stack.len() >= MAX_RELATIVE_DEPTH {
      anyhow::bail!("relative endpoint nesting limit exceeded at /{path}");
    }

    let endpoint = self
      .service
      .get_endpoint(path)
      .await?
      .ok_or_else(|| anyhow::anyhow!("endpoint not defined: /{path}"))?;

    let mut next_stack = call_stack.to_vec();
    next_stack.push(Arc::from(path));

    endpoint.run_with_call_stack(param, next_stack).await
  }
}

fn parse_relative_target(raw: &str) -> Result<(&str, EndpointParam)> {
  let without_fragment = raw.split('#').next().unwrap_or(raw);
  let (raw_path, query) = match without_fragment.split_once('?') {
    Some((path, query)) => (path, Some(query)),
    None => (without_fragment, None),
  };
  let path = raw_path.trim_start_matches('/');
  let param = EndpointParam::from_query(query)?;
  Ok((path, param))
}

#[derive(Clone)]
pub struct EndpointEnv {
  inner: Arc<EndpointEnvInner>,
}

struct EndpointEnvInner {
  clients: EndpointClients,
  dispatcher: Option<LocalDispatcher>,
}

impl EndpointEnv {
  pub(super) fn new(
    client_config: Option<&ClientConfig>,
    dispatcher: Option<LocalDispatcher>,
  ) -> Result<Self> {
    let feed_config = client_config.cloned().unwrap_or_default();
    let clients = EndpointClients::new(feed_config)?;
    let inner = Arc::new(EndpointEnvInner {
      clients,
      dispatcher,
    });
    Ok(Self { inner })
  }

  pub fn feed_client(&self) -> Client {
    self.inner.clients.feed_client()
  }

  pub fn client(&self) -> Client {
    self.inner.clients.client()
  }

  pub fn custom_client(&self, config: &ClientConfig) -> Result<Client> {
    self.inner.clients.custom_client(config)
  }

  pub async fn fetch_relative(
    &self,
    raw_path: &str,
    call_stack: &[Arc<str>],
  ) -> Result<Feed> {
    let Some(dispatcher) = &self.inner.dispatcher else {
      anyhow::bail!("local endpoint dispatcher not available");
    };
    dispatcher.fetch(raw_path, call_stack).await
  }

  #[cfg(test)]
  pub fn for_test() -> Self {
    Self::new(None, None).unwrap()
  }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct EndpointParam {
  #[serde(default)]
  source: Option<Url>,
  /// Only process the initial N filter steps
  #[serde(default)]
  filter_skip: Option<FilterSkip>,
  /// Limit the number of items in the feed
  #[serde(default)]
  limit_posts: Option<usize>,
  /// The url base of the feed, used for resolving relative urls
  #[serde(skip)]
  base: Option<Url>,
  /// The full query string
  #[serde(skip)]
  query: Option<String>,
  /// Extra query parameters
  #[serde(flatten)]
  extra_queries: HashMap<String, String>,
}

impl EndpointParam {
  pub fn source(&self) -> Option<&Url> {
    self.source.as_ref()
  }

  pub const fn all_fields() -> &'static [&'static str] {
    &["source", "filter_skip", "limit_posts"]
  }

  pub(crate) fn base(&self) -> Option<&Url> {
    self.base.as_ref()
  }

  pub(crate) fn filter_skip(&self) -> Option<&FilterSkip> {
    self.filter_skip.as_ref()
  }

  pub(crate) fn extra_queries(&self) -> &HashMap<String, String> {
    &self.extra_queries
  }
}

impl<S> FromRequestParts<S> for EndpointParam
where
  S: Send + Sync,
{
  type Rejection = Infallible;

  async fn from_request_parts(
    parts: &mut Parts,
    state: &S,
  ) -> Result<Self, Self::Rejection> {
    let Query(mut param) = Query::<Self>::from_request_parts(parts, state)
      .await
      .unwrap_or_default();

    param.base = Self::get_base(parts);
    param.query = parts.uri.query().map(std::string::ToString::to_string);

    Ok(param)
  }
}

impl EndpointParam {
  pub fn new(
    source: Option<Url>,
    filter_skip: Option<usize>,
    limit_posts: Option<usize>,
    base: Option<Url>,
  ) -> Self {
    Self {
      source,
      filter_skip: filter_skip.map(FilterSkip::upto),
      limit_posts,
      base,
      query: None,
      extra_queries: HashMap::new(),
    }
  }

  pub(crate) fn from_query(query: Option<&str>) -> Result<Self> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
      return Ok(Self::default());
    };
    let uri: http::Uri = format!("/?{query}").parse()?;
    let Query(mut param) = Query::<Self>::try_from_uri(&uri)?;
    param.query = Some(query.to_owned());
    Ok(param)
  }

  fn get_base(req: &Parts) -> Option<Url> {
    if let Some(url) = crate::util::app_base_from_env().as_ref() {
      return Some(url.clone());
    }

    if let Some(url) = Self::base_from_reverse_proxy(req) {
      return Some(url);
    }

    Self::base_from_host(req)
  }

  fn base_from_reverse_proxy(req: &Parts) -> Option<Url> {
    let host = req
      .headers
      .get("X-Forwarded-Host")
      .and_then(|x| x.to_str().ok())?;

    let proto = req
      .headers
      .get("X-Forwarded-Proto")
      .and_then(|x| x.to_str().ok())
      .unwrap_or("http");

    let base = format!("{proto}://{host}/");
    let base = base.parse().ok()?;
    Some(base)
  }

  fn base_from_host(req: &Parts) -> Option<Url> {
    let host = req.headers.get(HOST)?.to_str().ok()?;
    let base = format!("http://{host}/");
    let base = base.parse().ok()?;
    Some(base)
  }
}

impl Service<Request> for EndpointService {
  type Response = Response;
  type Error = Infallible;
  // not Sync because the request's Body may not be sync
  type Future =
    Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

  fn poll_ready(
    &mut self,
    _cx: &mut std::task::Context<'_>,
  ) -> std::task::Poll<Result<(), Self::Error>> {
    std::task::Poll::Ready(Ok(()))
  }

  fn call(&mut self, req: Request) -> Self::Future {
    let this = self.clone();
    let fut = async move { Ok(this.handle(req).await.into_response()) };
    Box::pin(fut)
  }
}

impl EndpointService {
  pub fn source(&self) -> &Source {
    &self.source
  }

  pub fn config(&self) -> &EndpointServiceConfig {
    &self.config
  }

  pub(super) async fn handle(self, mut req: Request) -> Result<Response, Response> {
    // infallible
    let param: EndpointParam = req.extract_parts().await.unwrap();
    let path = self.path.clone();
    let feed = self
      .run(param)
      .await
      .context(InEndpoint(path))
      .map_err(|e| into_http(e).into_response())?;
    let resp = feed.into_response();
    Ok(resp)
  }

  pub(super) async fn from_config(
    config: EndpointServiceConfig,
    path: Arc<str>,
    dispatcher: Option<LocalDispatcher>,
  ) -> Result<Self> {
    let cloned_config = config.clone();
    let env = EndpointEnv::new(config.client.as_ref(), dispatcher)?;
    let filter_pipeline = FilterPipeline::from_config(config.filters).await?;

    let source = build_source(config.source, config.client.as_ref())?;
    let on_the_fly_filter = if config.on_the_fly_filters {
      Some(Default::default())
    } else {
      None
    };

    Ok(Self {
      path,
      config: cloned_config,
      env,
      source,
      on_the_fly_filter,
      filter_pipeline: Arc::new(filter_pipeline),
    })
  }

  pub async fn run_with_context(
    self,
    context: &mut FilterContext,
    param: EndpointParam,
  ) -> Result<Feed> {
    use anyhow::Context;
    let feed_client = context.feed_client();
    let feed = self
      .source
      .fetch_feed(context, &feed_client)
      .await
      .context(InSource(self.source))?;
    let mut feed = self.filter_pipeline.run(context, feed).await?;

    if let (Some(on_the_fly_filter), Some(query)) =
      (self.on_the_fly_filter, param.query)
    {
      let query = OnTheFlyFilterQuery::from_uri_query(&query);
      let mut lock = on_the_fly_filter.lock().await;
      feed = lock
        .run(query, context, feed)
        .await
        .context("error running otf filters")?;
    }

    if let Some(limit) = param.limit_posts {
      let mut posts = feed.take_posts();
      posts.truncate(limit);
      feed.set_posts(posts);
    }

    Ok(feed)
  }

  pub fn filter_context(&self, param: &EndpointParam) -> FilterContext {
    let root = Arc::from(self.path.trim_start_matches('/'));
    FilterContext::new(self.env.clone(), param, vec![root])
  }

  pub async fn run(self, param: EndpointParam) -> Result<Feed> {
    let mut context = self.filter_context(&param);
    let feed = self.run_with_context(&mut context, param).await?;
    Ok(feed)
  }

  pub(super) async fn run_with_call_stack(
    self,
    param: EndpointParam,
    call_stack: Vec<Arc<str>>,
  ) -> Result<Feed> {
    let mut context = FilterContext::new(self.env.clone(), &param, call_stack);
    let feed = self.run_with_context(&mut context, param).await?;
    Ok(feed)
  }

  pub fn config_changed(&self, config: &EndpointServiceConfig) -> bool {
    self.config != *config
  }

  pub async fn update(mut self, config: EndpointServiceConfig) -> Result<Self> {
    let cloned_config = config.clone();
    if self.config.client != config.client {
      let dispatcher = self.env.inner.dispatcher.clone();
      self.env = EndpointEnv::new(config.client.as_ref(), dispatcher)?;
    }

    let source_changed = self.config.source != config.source
      || self.config.client != config.client;
    if source_changed {
      self.source = build_source(config.source, config.client.as_ref())?;
    }

    if self.config.filters != config.filters {
      self.filter_pipeline.update(config.filters).await?;
    }

    self.config = cloned_config;

    Ok(self)
  }
}

fn build_source(
  config: SourceConfig,
  client: Option<&ClientConfig>,
) -> Result<Source> {
  let assume_content_type = client
    .map(ClientConfig::deprecated_assume_content_type)
    .transpose()?
    .flatten();
  let source = Source::try_from(config)?;
  Ok(source.assume_content_type(assume_content_type))
}
