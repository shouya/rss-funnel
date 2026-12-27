use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::client::{AutoGrant, ClientConfig};
use crate::error::Result;
use crate::feed::{Feed, NormalizedPost};
use crate::filter_pipeline::{FilterPipeline, FilterPipelineConfig};
use crate::source::{SimpleSourceConfig, Source};
use crate::util::SingleOrVec;

use super::{FeedFilter, FeedFilterConfig, FilterContext};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub enum MergeConfig {
  /// Simple merge with default client and no filters
  Simple(MergeSimpleConfig),
  /// Fully customized merge
  Full(MergeFullConfig),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct MergeSimpleConfig {
  pub source: SingleOrVec<SimpleSourceConfig>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct MergeFullConfig {
  /// Source configuration
  pub source: SingleOrVec<SimpleSourceConfig>,
  /// Number of concurrent requests to make for fetching multiple sources (default: 20)
  #[serde(default)]
  pub parallelism: Option<usize>,
  /// Client configuration
  #[serde(default)]
  pub client: Option<ClientConfig>,
  /// Filters to apply to the merged feed
  #[serde(default)]
  pub filters: Option<FilterPipelineConfig>,
}

impl From<MergeSimpleConfig> for MergeFullConfig {
  fn from(config: MergeSimpleConfig) -> Self {
    Self {
      source: config.source,
      client: Default::default(),
      filters: Default::default(),
      parallelism: None,
    }
  }
}

impl From<MergeConfig> for MergeFullConfig {
  fn from(config: MergeConfig) -> Self {
    match config {
      MergeConfig::Simple(config) => config.into(),
      MergeConfig::Full(config) => config,
    }
  }
}

#[async_trait::async_trait]
impl FeedFilterConfig for MergeConfig {
  type Filter = Merge;

  fn auto_grants(&self) -> Vec<AutoGrant> {
    let (sources, filters) = match self {
      MergeConfig::Simple(simple) => (&simple.source, None),
      MergeConfig::Full(full) => (&full.source, full.filters.as_ref()),
    };
    let mut grants = Vec::new();
    for source in sources {
      grants.extend(source.auto_grant());
    }
    if let Some(filters) = filters {
      grants.extend(filters.auto_grants());
    }
    grants
  }

  async fn build(self, env: &super::EndpointEnv) -> Result<Self::Filter> {
    let MergeFullConfig {
      client,
      filters,
      source,
      parallelism,
    } = self.into();
    let assume_content_type = client
      .as_ref()
      .map(ClientConfig::deprecated_assume_content_type)
      .transpose()?
      .flatten();
    if let Some(client) = &client {
      client.validate()?;
    }
    let filter_pipeline =
      FilterPipeline::from_config(filters.clone().unwrap_or_default(), env)
        .await?;
    let mut sources = Vec::new();
    for config in source.into_vec() {
      let source = Source::try_from(config)?;
      sources.push(source.assume_content_type(assume_content_type.clone()));
    }
    let parallelism = parallelism.unwrap_or(20);

    Ok(Merge {
      client,
      parallelism,
      sources,
      filter_pipeline,
    })
  }
}

pub struct Merge {
  client: Option<ClientConfig>,
  parallelism: usize,
  sources: Vec<Source>,
  filter_pipeline: FilterPipeline,
}

impl Merge {
  async fn fetch_sources(
    &self,
    ctx: &FilterContext,
  ) -> Result<(Vec<Feed>, Vec<(Source, anyhow::Error)>)> {
    let client = match &self.client {
      Some(config) => ctx.custom_client(config)?,
      None => ctx.client(),
    };
    let iter = stream::iter(self.sources.clone())
      .map(|source: Source| {
        let client = &client;
        async move {
          let fetch_res = source.fetch_feed(ctx, client).await;
          (source, fetch_res)
        }
      })
      .buffered(self.parallelism)
      .collect::<Vec<_>>()
      .await
      .into_iter();

    collect_partial_oks(iter)
  }
}

#[async_trait::async_trait]
impl FeedFilter for Merge {
  async fn run(&self, ctx: &mut FilterContext, mut feed: Feed) -> Result<Feed> {
    let (new_feeds, errors) = self.fetch_sources(ctx).await?;

    for new_feed in new_feeds {
      let new_feed = self.filter_pipeline.run(ctx, new_feed).await?;
      feed.merge(new_feed);
    }

    for (source, error) in errors {
      let post = post_from_error(source, error, ctx);
      feed.add_post(post);
    }

    feed.reorder();
    Ok(feed)
  }
}

fn post_from_error(
  source: Source,
  error: anyhow::Error,
  ctx: &FilterContext,
) -> NormalizedPost {
  let source_url = source.full_url(ctx).map(|u| u.to_string());
  let title = match source_url.as_ref() {
    Some(url) => format!("Error fetching source: {url}"),
    None => "Error: Failed fetching source".to_owned(),
  };
  let source_desc = source_url.clone().unwrap_or_else(|| format!("{source:?}"));

  let body = format!(
    "<p><b>Source:</b><br>{source_desc}</p><p><b>Error:</b><br>{error}</p>"
  );

  NormalizedPost {
    title,
    link: source_url.unwrap_or_default(),
    author: Some("rss-funnel".to_owned()),
    body: Some(body),
    date: Some(chrono::Utc::now().fixed_offset()),
    categories: Vec::new(),
  }
}

// Return Err only if all results are Err. Otherwise return both
// succeeded results (Vec<T>) and failed results (Vec<(S, E)>).
#[allow(clippy::type_complexity)]
fn collect_partial_oks<S, T, E>(
  iter: impl Iterator<Item = (S, Result<T, E>)>,
) -> Result<(Vec<T>, Vec<(S, E)>), E> {
  let mut oks = Vec::new();
  let mut errs = Vec::new();
  for (source, res) in iter {
    match res {
      Ok(ok) => oks.push(ok),
      Err(err) => errs.push((source, err)),
    }
  }

  if oks.is_empty() && !errs.is_empty() {
    Err(errs.pop().map(|(_, e)| e).unwrap())
  } else {
    Ok((oks, errs))
  }
}

#[cfg(test)]
mod test {
  use crate::test_utils::fetch_endpoint;
  use std::collections::HashMap;

  #[tokio::test]
  async fn test_merge_filter() {
    let config = r#"
      !endpoint
      path: /feed.xml
      source: fixture:///youtube.xml
      filters:
        - merge:
            source: fixture:///youtube.xml
            filters:
              - js: |
                  function modify_post(feed, post) {
                    post.title.value += " (modified)";
                    return post;
                  }
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    let posts = feed.take_posts();

    // First group posts by url. Then assert, in each group, one title
    // is "modified" of another
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for post in posts {
      let link = post.link().unwrap().into();
      let title = post.title().unwrap().into();
      groups.entry(link).or_default().push(title);
    }

    for (_, titles) in groups {
      assert_eq!(titles.len(), 2);
      assert!(
        titles[0] == format!("{} (modified)", titles[1])
          || titles[1] == format!("{} (modified)", titles[0])
      );
    }
  }

  #[tokio::test]
  async fn test_merge_converts_to_main_format() {
    let config = r#"
      !endpoint
      path: /feed.xml
      source: fixture:///minimal_rss_20.xml
      filters:
        - merge:
            - fixture:///sample_atom.xml
            - fixture:///json_feed.json?content_type=application/feed+json
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    assert_eq!(feed.format(), crate::feed::FeedFormat::Rss);

    let titles: Vec<String> = feed
      .take_posts()
      .iter()
      .filter_map(|post| post.title().map(String::from))
      .collect();
    assert!(titles.contains(&"Item 1".to_string()));
    assert!(titles.contains(&"Episode 2".to_string()));
    assert!(titles.len() > 3);
  }

  #[tokio::test]
  async fn test_parallelism() {
    let config = r"
      !endpoint
      path: /feed.xml
      source: fixture:///youtube.xml
      filters:
      - merge:
        - fixture:///youtube.xml
        - fixture:///youtube.xml
    ";

    let mut feed = fetch_endpoint(config, "").await;
    let posts = feed.take_posts();

    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for post in posts {
      let link = post.link().unwrap().into();
      let title = post.title().unwrap().into();
      groups.entry(link).or_default().push(title);
    }

    for (_, titles) in groups {
      assert_eq!(titles.len(), 3);
    }
  }

  #[test]
  fn test_partial_collect() {
    let results = vec![
      (1, Ok(1)),
      (2, Err("error2")),
      (3, Ok(3)),
      (4, Err("error4")),
    ];
    let (oks, errs) = super::collect_partial_oks(results.into_iter()).unwrap();
    assert_eq!(oks, vec![1, 3]);
    assert_eq!(errs, vec![(2, "error2"), (4, "error4")]);

    let results = vec![(1, Err::<(), _>("error1")), (2, Err("error2"))];
    let err = super::collect_partial_oks(results.into_iter()).unwrap_err();
    assert_eq!(err, "error2");
  }
}
