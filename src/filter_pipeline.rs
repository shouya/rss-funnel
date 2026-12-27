use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{debug, info};

use crate::{
  client::AutoGrant,
  error::{InFilter, InFilterConfig, Result},
  feed::Feed,
  filter::{BoxedFilter, FeedFilter, FilterConfig, FilterContext, FilterSkip},
  filter_cache::FilterCache,
  server::EndpointEnv,
};

#[derive(
  Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, Hash,
)]
#[serde(transparent)]
pub struct FilterPipelineConfig {
  pub filter_configs: Vec<FilterConfig>,
}

impl From<Vec<FilterConfig>> for FilterPipelineConfig {
  fn from(filter_configs: Vec<FilterConfig>) -> Self {
    Self { filter_configs }
  }
}

impl FilterPipelineConfig {
  pub fn auto_grants(&self) -> Vec<AutoGrant> {
    let mut grants = Vec::new();
    for config in &self.filter_configs {
      grants.extend(config.auto_grants());
    }
    grants
  }

  pub fn is_empty(&self) -> bool {
    self.filter_configs.is_empty()
  }

  pub fn iter(&self) -> impl Iterator<Item = &FilterConfig> {
    self.filter_configs.iter()
  }
}

#[derive(Clone)]
pub struct FilterPipeline {
  filters: Arc<[Arc<CachedFilter>]>,
}

struct CachedFilter {
  position: usize,
  filter: BoxedFilter,
  config: FilterConfig,
  cache: FilterCache,
}

impl CachedFilter {
  async fn from_config(
    config: FilterConfig,
    position: usize,
    env: &EndpointEnv,
  ) -> Result<Self> {
    let filter = config
      .clone()
      .build(env)
      .await
      .with_context(|| InFilterConfig(position, config.name().to_string()))?;
    let cache = FilterCache::new();

    Ok(Self {
      position,
      filter,
      config,
      cache,
    })
  }

  async fn run(&self, context: &mut FilterContext, feed: Feed) -> Result<Feed> {
    self
      .cache
      .run(feed, self.filter.cache_granularity(), |feed| {
        self.filter.run(context, feed)
      })
      .await
      .context(InFilter(self.position))
  }
}

impl FilterPipeline {
  pub async fn from_config(
    config: FilterPipelineConfig,
    env: &EndpointEnv,
  ) -> Result<Self> {
    Self::empty().update(config, env).await
  }

  fn empty() -> Self {
    Self {
      filters: Arc::new([]),
    }
  }

  // Keeps filter caches across config reloads.
  pub async fn update(
    &self,
    config: FilterPipelineConfig,
    env: &EndpointEnv,
  ) -> Result<Self> {
    let mut filters = Vec::with_capacity(config.filter_configs.len());

    for (i, filter_config) in config.filter_configs.into_iter().enumerate() {
      let unchanged = self.filters.get(i).filter(|f| f.config == filter_config);
      if let Some(filter) = unchanged {
        debug!("using cached filter: {}", filter_config.name());
        filters.push(filter.clone());
        continue;
      }

      info!("building filter: {}", filter_config.name());
      let filter = CachedFilter::from_config(filter_config, i, env).await?;
      filters.push(Arc::new(filter));
    }

    Ok(Self {
      filters: filters.into(),
    })
  }

  pub async fn run(
    &self,
    context: &mut FilterContext,
    feed: Feed,
  ) -> Result<Feed> {
    self
      .run_skipping(context, feed, &FilterSkip::default())
      .await
  }

  pub async fn run_skipping(
    &self,
    context: &mut FilterContext,
    mut feed: Feed,
    skip: &FilterSkip,
  ) -> Result<Feed> {
    for filter in self.filters.iter() {
      if !skip.allows_filter(filter.position) {
        continue;
      }

      feed = filter.run(context, feed).await?;
    }

    Ok(feed)
  }
}
