use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, stream};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::client::{self, Client};
use crate::error::Result;
use crate::feed::{Feed, Post};
use crate::util::convert_relative_url;

use super::html::{KeepElement, KeepElementConfig};
use super::{FeedFilter, FeedFilterConfig, FilterContext};

const DEFAULT_PARALLELISM: usize = 20;
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(
  JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash,
)]
pub struct FullTextConfig {
  /// The maximum number of concurrent requests
  parallelism: Option<usize>,
  /// Whether to simplify the HTML before saving it
  simplify: Option<bool>,
  /// Whether to append the full text to the body or replace it
  append_mode: Option<bool>,
  /// Keep only content inside an element of the full text
  keep_element: Option<KeepElementConfig>,
  /// Whether to keep the GUID of the original post
  keep_guid: Option<bool>,
  /// The client configuration
  client: Option<client::ClientConfig>,
}

pub struct FullTextFilter {
  client: Option<client::ClientConfig>,
  parallelism: usize,
  append_mode: bool,
  keep_element: Option<KeepElement>,
  simplify: bool,
  keep_guid: bool,
}

#[async_trait::async_trait]
impl FeedFilterConfig for FullTextConfig {
  type Filter = FullTextFilter;

  async fn build(self) -> Result<Self::Filter> {
    if let Some(client) = &self.client {
      client.validate()?;
    }
    let parallelism = self.parallelism.unwrap_or(DEFAULT_PARALLELISM);
    let append_mode = self.append_mode.unwrap_or(false);
    let simplify = self.simplify.unwrap_or(false);
    let keep_guid = self.keep_guid.unwrap_or(false);
    let keep_element = match self.keep_element {
      None => None,
      Some(c) => Some(c.build().await?),
    };

    Ok(FullTextFilter {
      client: self.client,
      parallelism,
      append_mode,
      keep_element,
      simplify,
      keep_guid,
    })
  }
}

impl FullTextFilter {
  async fn fetch_html(&self, client: &Client, url: &str) -> Result<String> {
    let url = Url::parse(url)?;
    let resp = client.cached_get(&url, DEFAULT_CACHE_TTL).await?;
    let content_type = resp.content_type().unwrap_or(mime::TEXT_HTML);

    if content_type.essence_str() != "text/html" {
      anyhow::bail!("unexpected content type: {content_type}");
    }

    let resp = resp.error_for_status()?;
    let text = resp.text()?;

    Ok(text)
  }

  async fn try_fetch_full_post(
    &self,
    client: &Client,
    post: &mut Post,
  ) -> Result<()> {
    let link = post.link_or_err()?.to_owned();
    let text = self.fetch_html(client, &link).await?;

    // Optimization: the strip_post_content can be CPU intensive. Spawn the blocking
    // task on a different CPU to improve parallelism.
    let simplify = self.simplify;
    let keep_element = Arc::new(self.keep_element.clone());
    let text = tokio::task::spawn_blocking(move || {
      strip_post_content(text, &link, simplify, keep_element)
    })
    .await?;

    post.ensure_body();
    post.modify_bodies(|body| {
      if self.append_mode {
        body.push_str("\n<br><hr><br>\n");
        body.push_str(&text);
      } else {
        body.replace_range(.., &text);
      }
    });

    if !self.keep_guid
      && let Some(mut guid) = post.guid().map(std::string::ToString::to_string)
    {
      guid.push_str("-full");
      post.set_guid(guid);
    }

    Ok(())
  }

  async fn fetch_full_post(
    &self,
    client: &Client,
    mut post: Post,
  ) -> Result<Post> {
    // if anything went wrong when fetching the full text, we simply
    // append the error message to the body instead of failing
    // completely.
    match self.try_fetch_full_post(client, &mut post).await {
      Ok(()) => Ok(post),
      Err(e) => {
        let message = format!("\n<br>\n<br>\nerror fetching full text: {e}");
        post.modify_bodies(|body| {
          body.push_str(&message);
        });
        Ok(post)
      }
    }
  }

  async fn fetch_all_posts(
    &self,
    client: &Client,
    posts: Vec<Post>,
  ) -> Result<Vec<Post>> {
    stream::iter(posts)
      .map(|post| self.fetch_full_post(client, post))
      .buffered(self.parallelism)
      .collect::<Vec<_>>()
      .await
      .into_iter()
      .collect()
  }
}

#[async_trait::async_trait]
impl FeedFilter for FullTextFilter {
  async fn run(
    &self,
    ctx: &mut FilterContext,
    mut feed: Feed,
  ) -> Result<Feed> {
    let client = match &self.client {
      Some(config) => ctx.custom_client(config)?,
      None => ctx.client(),
    };
    let posts = feed.take_posts();
    let posts = self.fetch_all_posts(&client, posts).await?;
    feed.set_posts(posts);
    Ok(feed)
  }

  fn cache_granularity(&self) -> super::CacheGranularity {
    super::CacheGranularity::FeedAndPost
  }
}

fn strip_post_content(
  html: String,
  link: &str,
  simplify: bool,
  keep_element: Arc<Option<KeepElement>>,
) -> String {
  let mut html = scraper::Html::parse_document(&html);
  convert_relative_url(&mut html, link);
  let mut text = html.html();

  if simplify {
    text = super::simplify_html::simplify(&text, link).unwrap_or(text);
  } else {
    text = crate::util::html_body(&text);
  }

  if let Some(k) = keep_element.as_ref() {
    k.filter_body(&mut text);
  }

  text
}
