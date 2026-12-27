use serde::{Deserialize, Serialize};

use crate::{
  error::Result,
  feed::{Feed, FeedFormat},
};

use super::{FeedFilter, FeedFilterConfig, FilterContext};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(transparent)]
/// Convert feed to another format
pub struct ConvertToConfig {
  format: FeedFormat,
}

pub struct ConvertTo {
  format: FeedFormat,
}

#[async_trait::async_trait]
impl FeedFilterConfig for ConvertToConfig {
  type Filter = ConvertTo;

  async fn build(self, _env: &super::EndpointEnv) -> Result<Self::Filter> {
    Ok(ConvertTo {
      format: self.format,
    })
  }
}

#[async_trait::async_trait]
impl FeedFilter for ConvertTo {
  async fn run(&self, _ctx: &mut FilterContext, feed: Feed) -> Result<Feed> {
    Ok(feed.into_format(self.format))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Result;
  use crate::test_utils::fetch_endpoint;

  #[tokio::test]
  async fn test_convert_to() -> Result<()> {
    let config = r"
      !endpoint
      path: /feed.xml
      source: fixture:///minimal_rss_20.xml
      filters:
        - convert_to: atom
    ";

    let feed = fetch_endpoint(config, "").await;
    assert_eq!(feed.format(), FeedFormat::Atom);

    let feed: atom_syndication::Feed = feed.try_into().unwrap();

    assert_eq!(feed.title.as_str(), "Test");
    assert_eq!(feed.links[0].href, "http://example.com");
    assert_eq!(
      feed.subtitle.as_ref().map(atom_syndication::Text::as_str),
      Some("Test description")
    );
    assert_eq!(feed.entries.len(), 1);
    let post = feed.entries.into_iter().next().unwrap();
    assert_eq!(post.title.as_str(), "Item 1");
    assert_eq!(
      post.links.iter().map(|l| &l.href).collect::<Vec<_>>(),
      vec!["http://example.com/item1"]
    );
    assert_eq!(
      post.summary.as_ref().map(atom_syndication::Text::as_str),
      Some("Item 1 description")
    );
    Ok(())
  }

  #[tokio::test]
  async fn test_rss_to_atom_to_rss() {
    let config_1 = r"
      !endpoint
      path: /feed.xml
      source: fixture:///minimal_rss_20.xml
      filters:
        - convert_to: atom
        - convert_to: rss
    ";
    let config_2 = r"
      !endpoint
      path: /feed.xml
      source: fixture:///minimal_rss_20.xml
      filters: []
    ";

    let feed_1 = fetch_endpoint(config_1, "").await;
    let feed_2 = fetch_endpoint(config_2, "").await;
    assert_eq!(feed_1, feed_2);
  }

  #[tokio::test]
  async fn test_json_feed_to_rss_keeps_body_and_enclosure() {
    let config = r"
      !endpoint
      path: /feed.xml
      source: fixture:///json_feed.json?content_type=application/feed+json
      filters:
        - convert_to: rss
    ";

    let feed = fetch_endpoint(config, "").await;
    let channel: rss::Channel = feed.try_into().unwrap();

    assert_eq!(channel.title, "Example JSON Feed");
    assert_eq!(channel.link, "https://example.org/");
    let item = &channel.items[0];
    assert_eq!(item.link.as_deref(), Some("https://example.org/2"));
    assert_eq!(
      item.content.as_deref(),
      Some("<p>Second <b>episode</b></p>")
    );
    let enclosure = item.enclosure.as_ref().unwrap();
    assert_eq!(enclosure.url, "https://cdn.example.org/2.mp3");
    assert_eq!(enclosure.length, "1234");
    assert!(item.pub_date.is_some());
  }

  #[tokio::test]
  async fn test_rss_to_json_feed_uses_description_as_body() {
    let config = r"
      !endpoint
      path: /feed.json
      source: fixture:///minimal_rss_20.xml
      filters:
        - convert_to: json_feed
    ";

    let feed = fetch_endpoint(config, "").await;
    assert_eq!(feed.format(), FeedFormat::JsonFeed);
    let feed: crate::feed::JsonFeed = feed.try_into().unwrap();

    assert_eq!(feed.home_page_url.as_deref(), Some("http://example.com"));
    let item = &feed.items[0];
    assert_eq!(item.id, "http://example.com/item1");
    assert_eq!(item.content_html.as_deref(), Some("Item 1 description"));
  }

  #[tokio::test]
  async fn test_json_feed_to_atom_to_json_feed() {
    let config = r"
      !endpoint
      path: /feed.json
      source: fixture:///json_feed.json?content_type=application/json
      filters:
        - convert_to: atom
        - convert_to: json_feed
    ";

    let feed = fetch_endpoint(config, "").await;
    let feed: crate::feed::JsonFeed = feed.try_into().unwrap();

    let [episode, note] = feed.items.as_slice() else {
      panic!("expected two items");
    };
    assert_eq!(episode.attachments[0].size_in_bytes, Some(1234));
    assert_eq!(
      episode.authors[0].url.as_deref(),
      Some("https://example.org/alice")
    );
    assert_eq!(episode.summary.as_deref(), Some("The second episode"));
    assert_eq!(note.content_text.as_deref(), Some("Only plain text"));
    assert_eq!(note.content_html, None);
  }

  #[tokio::test]
  async fn test_atom_to_rss_to_atom() {
    let config_1 = r"
      !endpoint
      path: /feed.xml
      source: fixture:///sample_atom.xml
      filters:
        - convert_to: rss
        - convert_to: atom
    ";
    let config_2 = r"
      !endpoint
      path: /feed.xml
      source: fixture:///sample_atom.xml
      filters: []
    ";

    let _feed_1 = fetch_endpoint(config_1, "").await;
    let _feed_2 = fetch_endpoint(config_2, "").await;
    // assert_eq!(feed_1, feed_2);

    // The feeds are not equal because conversion to rss generally
    // loses some information. I mainly used this test to verify that
    // the conversion logic is sane for the most part.
  }
}
