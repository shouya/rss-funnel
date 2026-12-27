use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use axum::body::Body;
use axum::extract::Query;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tower::Service;
use url::Url;

use crate::client::{
  AutoGrant, Client, ClientConfig, EgressPolicy, EgressRules, EndpointClients,
};
use crate::error::{InEndpoint, InSource, Result, into_http};
use crate::feed::Feed;
use crate::filter::{FilterContext, FilterSkip};
use crate::filter_pipeline::{FilterPipeline, FilterPipelineConfig};
use crate::js::ResolvedJsConfig;
use crate::otf_filter::{OnTheFlyFilter, OnTheFlyFilterQuery, OtfAllowlist};
use crate::source::{Source, SourceConfig};

use super::access::Access;
use super::feed_service::LocalDispatcher;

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
        on_the_fly_filters: OtfAllowlist::Builtin,
        client: None,
        egress: Some(EgressPolicy::public_only()),
        access: Access::Public,
      },
    }
  }

  pub fn path_sans_slash(&self) -> &str {
    self.path.strip_prefix('/').unwrap_or(&self.path)
  }

  #[cfg(test)]
  pub fn parse_yaml(yaml: &str) -> Result<Self> {
    Ok(serde_saphyr::from_str(yaml)?)
  }

  pub(super) async fn build_with_dispatcher(
    self,
    dispatcher: LocalDispatcher,
    js: Arc<ResolvedJsConfig>,
  ) -> Result<EndpointService> {
    EndpointService::from_config(self.config, self.path.clone(), dispatcher, js)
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
  pub on_the_fly_filters: OtfAllowlist,
  #[serde(default)]
  pub client: Option<ClientConfig>,
  #[serde(default)]
  pub egress: Option<EgressPolicy>,
  #[serde(flatten)]
  pub access: Access,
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
  on_the_fly_filter: Option<Arc<OnTheFlyFilter>>,
  filter_pipeline: FilterPipeline,
}

const MAX_RELATIVE_DEPTH: usize = 16;

impl LocalDispatcher {
  pub(super) async fn fetch(
    &self,
    raw_path: &str,
    call_stack: &[Arc<str>],
  ) -> Result<Feed> {
    let (path, args) = parse_relative_target(raw_path)?;

    if call_stack.iter().any(|p| p.as_ref() == path) {
      anyhow::bail!("circular relative endpoint reference: /{path}");
    }
    if call_stack.len() >= MAX_RELATIVE_DEPTH {
      anyhow::bail!("relative endpoint nesting limit exceeded at /{path}");
    }

    let endpoint = self
      .get_endpoint(path)
      .await?
      .ok_or_else(|| anyhow::anyhow!("endpoint not defined: /{path}"))?;

    let mut next_stack = call_stack.to_vec();
    next_stack.push(Arc::from(path));

    endpoint.run_with_call_stack(args, next_stack).await
  }
}

fn parse_relative_target(raw: &str) -> Result<(&str, EndpointArgs)> {
  let without_fragment = raw.split('#').next().unwrap_or(raw);
  let (raw_path, query) = match without_fragment.split_once('?') {
    Some((path, query)) => (path, Some(query)),
    None => (without_fragment, None),
  };
  let path = raw_path.trim_start_matches('/');
  let args = EndpointArgs::from_query(query.unwrap_or_default())?;
  Ok((path, args))
}

#[derive(Clone)]
pub struct EndpointEnv {
  inner: Arc<EndpointEnvInner>,
}

struct EndpointEnvInner {
  clients: EndpointClients,
  dispatcher: LocalDispatcher,
  js: Arc<ResolvedJsConfig>,
}

impl EndpointEnv {
  pub(super) fn new(
    client_config: Option<&ClientConfig>,
    egress: EgressRules,
    dispatcher: LocalDispatcher,
    js: Arc<ResolvedJsConfig>,
  ) -> Result<Self> {
    let feed_config = client_config.cloned().unwrap_or_default();
    let clients = EndpointClients::new(feed_config, egress)?;
    let inner = Arc::new(EndpointEnvInner {
      clients,
      dispatcher,
      js,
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

  pub(crate) fn js_config(&self) -> &ResolvedJsConfig {
    &self.inner.js
  }

  pub async fn fetch_relative(
    &self,
    raw_path: &str,
    call_stack: &[Arc<str>],
  ) -> Result<Feed> {
    self.inner.dispatcher.fetch(raw_path, call_stack).await
  }
}

#[derive(Clone, Debug, Default)]
pub struct EndpointArgs {
  source: Option<Url>,
  extra_queries: HashMap<String, String>,
  otf: OnTheFlyFilterQuery,
}

#[derive(Deserialize)]
struct ArgsQuery {
  #[serde(default)]
  source: Option<Url>,
  #[serde(flatten)]
  extra_queries: HashMap<String, String>,
}

impl EndpointArgs {
  pub const FIELDS: &'static [&'static str] = &["source"];

  pub fn from_query(query: &str) -> Result<Self> {
    let ArgsQuery {
      source,
      extra_queries,
    } = parse_query(query)?;
    let otf = OnTheFlyFilterQuery::from_uri_query(query);
    Ok(Self {
      source,
      extra_queries,
      otf,
    })
  }

  pub fn source(&self) -> Option<&Url> {
    self.source.as_ref()
  }

  pub(crate) fn extra_queries(&self) -> &HashMap<String, String> {
    &self.extra_queries
  }
}

// Only the authenticated inspector builds these, never a public request.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DebugOptions {
  #[serde(default)]
  filter_skip: FilterSkip,
  #[serde(default)]
  limit_posts: Option<usize>,
}

impl DebugOptions {
  pub const FIELDS: &'static [&'static str] = &["filter_skip", "limit_posts"];

  pub fn from_query(query: &str) -> Result<Self> {
    parse_query(query)
  }

  pub(crate) fn filter_skip(&self) -> &FilterSkip {
    &self.filter_skip
  }
}

fn parse_query<T: DeserializeOwned>(query: &str) -> Result<T> {
  let uri: http::Uri = format!("/?{query}").parse()?;
  let Query(value) = Query::<T>::try_from_uri(&uri)?;
  Ok(value)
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

  pub(super) async fn handle(self, req: Request) -> Result<Response, Response> {
    let query = req.uri().query().unwrap_or_default();
    let args = EndpointArgs::from_query(query).unwrap_or_default();
    let path = self.path.clone();
    let feed = self
      .run(args)
      .await
      .context(InEndpoint(path))
      .map_err(|e| into_http(e).into_response())?;
    let resp = feed.into_response();
    Ok(resp)
  }

  pub(super) async fn from_config(
    config: EndpointServiceConfig,
    path: Arc<str>,
    dispatcher: LocalDispatcher,
    js: Arc<ResolvedJsConfig>,
  ) -> Result<Self> {
    let cloned_config = config.clone();
    let source = build_source(config.source, config.client.as_ref())?;
    let egress = build_egress_rules(&cloned_config, &source);
    let env = EndpointEnv::new(config.client.as_ref(), egress, dispatcher, js)?;
    let filter_pipeline =
      FilterPipeline::from_config(config.filters, &env).await?;

    let on_the_fly_filter = build_on_the_fly_filter(&cloned_config);

    Ok(Self {
      path,
      config: cloned_config,
      env,
      source,
      on_the_fly_filter,
      filter_pipeline,
    })
  }

  pub async fn run_with_context(
    self,
    context: &mut FilterContext,
    args: EndpointArgs,
    debug: &DebugOptions,
  ) -> Result<Feed> {
    use anyhow::Context;
    let feed_client = context.feed_client();
    let feed = self
      .source
      .fetch_feed(context, &feed_client)
      .await
      .context(InSource(self.source))?;
    let mut feed = self
      .filter_pipeline
      .run_skipping(context, feed, &debug.filter_skip)
      .await?;

    if let Some(on_the_fly_filter) = self.on_the_fly_filter {
      let allowlist = &self.config.on_the_fly_filters;
      feed = on_the_fly_filter
        .run(args.otf, allowlist, context, feed)
        .await
        .context("error running otf filters")?;
    }

    if let Some(limit) = debug.limit_posts {
      let mut posts = feed.take_posts();
      posts.truncate(limit);
      feed.set_posts(posts);
    }

    Ok(feed)
  }

  pub fn filter_context(&self, args: &EndpointArgs) -> FilterContext {
    let root = Arc::from(self.path.trim_start_matches('/'));
    FilterContext::new(self.env.clone(), args, vec![root])
  }

  pub async fn run(self, args: EndpointArgs) -> Result<Feed> {
    let mut context = self.filter_context(&args);
    let debug = DebugOptions::default();
    self.run_with_context(&mut context, args, &debug).await
  }

  pub(super) async fn run_with_call_stack(
    self,
    args: EndpointArgs,
    call_stack: Vec<Arc<str>>,
  ) -> Result<Feed> {
    let mut context = FilterContext::new(self.env.clone(), &args, call_stack);
    let debug = DebugOptions::default();
    self.run_with_context(&mut context, args, &debug).await
  }

  pub fn config_changed(&self, config: &EndpointServiceConfig) -> bool {
    self.config != *config
  }

  pub async fn update(mut self, config: EndpointServiceConfig) -> Result<Self> {
    let source_changed = self.config.source != config.source
      || self.config.client != config.client;
    let filter_changed = self.config.filters != config.filters;
    let old_grants = auto_grants(&self.config, &self.source);

    if source_changed {
      self.source =
        build_source(config.source.clone(), config.client.as_ref())?;
    }

    let grants_changed = old_grants != auto_grants(&config, &self.source);
    let env_changed =
      source_changed || grants_changed || self.config.egress != config.egress;

    if env_changed {
      let dispatcher = self.env.inner.dispatcher.clone();
      let js = self.env.inner.js.clone();
      let egress = build_egress_rules(&config, &self.source);
      self.env =
        EndpointEnv::new(config.client.as_ref(), egress, dispatcher, js)?;
      self.filter_pipeline =
        FilterPipeline::from_config(config.filters.clone(), &self.env).await?;
    } else if filter_changed {
      self.filter_pipeline = self
        .filter_pipeline
        .update(config.filters.clone(), &self.env)
        .await?;
    }

    self.on_the_fly_filter = build_on_the_fly_filter(&config);
    self.config = config;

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

// Cached pipelines hold the old env, so each config gets a new cache.
fn build_on_the_fly_filter(
  config: &EndpointServiceConfig,
) -> Option<Arc<OnTheFlyFilter>> {
  let enabled = !config.on_the_fly_filters.is_disabled();
  enabled.then(Arc::default)
}

fn auto_grants(
  config: &EndpointServiceConfig,
  source: &Source,
) -> Vec<AutoGrant> {
  let mut grants: Vec<AutoGrant> = source.auto_grant().into_iter().collect();
  grants.extend(config.filters.auto_grants());
  grants
}

fn build_egress_rules(
  config: &EndpointServiceConfig,
  source: &Source,
) -> EgressRules {
  let default_policy = EgressPolicy::default();
  let policy = config.egress.as_ref().unwrap_or(&default_policy);
  EgressRules::new(policy, &auto_grants(config, source))
}

#[cfg(test)]
mod test {
  use url::Url;

  use super::{EndpointConfig, build_egress_rules, build_source};

  #[test]
  fn feed_urls_grant_only_their_exact_origin() {
    let endpoint = EndpointConfig::parse_yaml(
      r"
      path: /local.xml
      source: http://127.0.0.1:1200/feed.xml
      filters:
        - merge: http://127.0.0.1:1300/other.xml
      ",
    )
    .unwrap();
    let config = endpoint.config;
    let source = build_source(config.source.clone(), None).unwrap();
    let rules = build_egress_rules(&config, &source);
    let check = |raw: &str| rules.check_url(&Url::parse(raw).unwrap());

    assert!(check("http://127.0.0.1:1200/post/1").is_ok());
    assert!(check("http://127.0.0.1:1300/post/2").is_ok());
    assert!(check("http://127.0.0.1:9090/").is_err());
  }
}
