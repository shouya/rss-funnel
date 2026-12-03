use dom_smoothie::Readability;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::Result;
use crate::feed::Feed;

use super::{FeedFilter, FeedFilterConfig, FilterContext};

#[derive(
  JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash,
)]
/// The `simplify_html` filter simplifies the HTML content of
/// posts. There is no configuration.
pub struct SimplifyHtmlConfig {}

pub struct SimplifyHtmlFilter;

#[async_trait::async_trait]
impl FeedFilterConfig for SimplifyHtmlConfig {
  type Filter = SimplifyHtmlFilter;

  async fn build(self) -> Result<Self::Filter> {
    Ok(SimplifyHtmlFilter)
  }
}

#[async_trait::async_trait]
impl FeedFilter for SimplifyHtmlFilter {
  async fn run(
    &self,
    _ctx: &mut FilterContext,
    mut feed: Feed,
  ) -> Result<Feed> {
    let mut posts = feed.take_posts();

    for post in &mut posts {
      let link = post.link().unwrap_or("").to_string();
      post.modify_bodies(|body| {
        if let Some(simplified) = simplify(body, &link) {
          *body = simplified;
        }
      });
    }

    feed.set_posts(posts);
    Ok(feed)
  }

  fn cache_granularity(&self) -> super::CacheGranularity {
    super::CacheGranularity::FeedAndPost
  }
}

pub(super) fn simplify(text: &str, url: &str) -> Option<String> {
  let document_url = Url::parse(url).ok();
  let document_url = document_url.as_ref().map(Url::as_str);
  let mut readability = Readability::new(text, document_url, None).ok()?;
  let article = readability.parse().ok()?;
  Some(article.content.to_string())
}
