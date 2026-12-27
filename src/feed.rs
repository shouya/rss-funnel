mod conversion;
mod extension;
pub mod json_feed;
mod norm;

use std::hash::Hash;

use chrono::DateTime;
use pastey::paste;
use serde::Deserialize;
use serde::Serialize;
use url::Url;

use anyhow::Context;

use crate::error::Result;
use crate::source::FromScratch;
use crate::util::{convert_relative_url, html_body, html_title};

use extension::ExtensionExt;

pub use self::json_feed::JsonFeed;
pub use self::norm::{NormalizedFeed, NormalizedPost};

#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "format", rename_all = "snake_case")]
pub enum Feed {
  Rss(rss::Channel),
  Atom(atom_syndication::Feed),
  JsonFeed(JsonFeed),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, Copy)]
#[serde(rename_all = "snake_case")]
pub enum FeedFormat {
  /// RSS 2.0
  Rss,
  /// Atom 1.0
  Atom,
  /// JSON Feed 1.1
  JsonFeed,
}

impl FeedFormat {
  pub fn as_str(&self) -> &'static str {
    match self {
      FeedFormat::Rss => "rss",
      FeedFormat::Atom => "atom",
      FeedFormat::JsonFeed => "json_feed",
    }
  }
}

impl Feed {
  pub fn format(&self) -> FeedFormat {
    match self {
      Feed::Rss(_) => FeedFormat::Rss,
      Feed::Atom(_) => FeedFormat::Atom,
      Feed::JsonFeed(_) => FeedFormat::JsonFeed,
    }
  }

  pub fn into_format(self, format: FeedFormat) -> Self {
    use conversion::W;

    if self.format() == format {
      return self;
    }

    match (self, format) {
      (Feed::Rss(channel), FeedFormat::Atom) => {
        let feed: atom_syndication::Feed = W(channel).into();
        Feed::Atom(feed)
      }
      (Feed::Atom(feed), FeedFormat::Rss) => {
        let channel: rss::Channel = W(feed).into();
        Feed::Rss(channel)
      }
      (Feed::Atom(feed), FeedFormat::JsonFeed) => {
        Feed::JsonFeed(W(feed).into())
      }
      (Feed::JsonFeed(feed), FeedFormat::Atom) => Feed::Atom(W(feed).into()),
      // Atom is the hub between RSS and JSON Feed.
      (feed @ (Feed::Rss(_) | Feed::JsonFeed(_)), _) => {
        feed.into_format(FeedFormat::Atom).into_format(format)
      }
      (original_self, _) => original_self,
    }
  }

  pub fn normalize(&self) -> NormalizedFeed {
    let title = self.title().to_string();
    let link = self.link().to_string();
    let description = self.description().map(String::from);

    // TODO: inefficient clone, consider using references
    let posts = match self {
      Feed::Rss(channel) => channel
        .items
        .iter()
        .map(|item| Post::Rss(item.clone()).normalize())
        .collect(),
      Feed::Atom(feed) => feed
        .entries
        .iter()
        .map(|entry| Post::Atom(entry.clone()).normalize())
        .collect(),
      Feed::JsonFeed(feed) => feed
        .items
        .iter()
        .map(|item| Post::JsonFeed(item.clone()).normalize())
        .collect(),
    };

    NormalizedFeed {
      title,
      link,
      description,
      posts,
    }
  }

  pub fn from_rss_content(content: &[u8]) -> Result<Self> {
    let cursor = std::io::Cursor::new(content);
    let channel = rss::Channel::read_from(cursor)?;
    Ok(Feed::Rss(channel))
  }

  pub fn from_atom_content(content: &[u8]) -> Result<Self> {
    let cursor = std::io::Cursor::new(content);
    let feed = atom_syndication::Feed::read_from(cursor)?;
    Ok(Feed::Atom(feed))
  }

  pub fn from_xml_content(content: &[u8]) -> Result<Self> {
    Feed::from_rss_content(content)
      .or_else(|_| Feed::from_atom_content(content))
  }

  pub fn from_json_feed_content(content: &[u8]) -> Result<Self> {
    let feed = JsonFeed::parse(content).context(
      "not a JSON Feed. To build a feed from other JSON, use json_to_feed",
    )?;
    Ok(Feed::JsonFeed(feed))
  }

  pub fn from_unlabeled_content(content: &[u8]) -> Result<Self> {
    let looks_like_json = content.trim_ascii_start().starts_with(b"{");
    if looks_like_json {
      Feed::from_json_feed_content(content)
    } else {
      Feed::from_xml_content(content)
    }
  }

  pub fn content_type(&self) -> &'static str {
    match self {
      Feed::Rss(_) => "application/rss+xml",
      Feed::Atom(_) => "application/atom+xml",
      Feed::JsonFeed(_) => "application/feed+json",
    }
  }

  pub fn serialize(&self, pretty: bool) -> Result<String> {
    let mut buffer = vec![];

    match self {
      Feed::Rss(channel) => {
        if pretty {
          channel.pretty_write_to(&mut buffer, b' ', 2)?;
        } else {
          channel.write_to(&mut buffer)?;
        }
      }
      Feed::Atom(feed) => {
        let mut feed = feed.clone();
        fix_escaping_in_extension_attr(&mut feed);
        let mut conf = atom_syndication::WriteConfig {
          indent_size: None,
          write_document_declaration: true,
        };

        if pretty {
          conf.indent_size = Some(2);
        }

        feed.write_with_config(&mut buffer, conf)?;
      }
      Feed::JsonFeed(feed) if pretty => {
        serde_json::to_writer_pretty(&mut buffer, feed)?;
      }
      Feed::JsonFeed(feed) => serde_json::to_writer(&mut buffer, feed)?,
    }

    let s = String::from_utf8_lossy(&buffer).into_owned();
    Ok(s)
  }

  #[allow(clippy::field_reassign_with_default)]
  pub fn from_html_content(content: &str, url: &Url) -> Result<Self> {
    let item = Post::from_html_content(content, url)?;

    let mut channel = rss::Channel::default();
    channel.title = item.title().expect("title should present").to_string();
    channel.link = url.to_string();

    let mut feed = Feed::Rss(channel);
    feed.set_posts(vec![item]);

    Ok(feed)
  }

  pub fn take_posts(&mut self) -> Vec<Post> {
    match self {
      Feed::Rss(channel) => {
        let posts = channel.items.split_off(0);
        posts.into_iter().map(Post::Rss).collect()
      }
      Feed::Atom(feed) => {
        let posts = feed.entries.split_off(0);
        posts.into_iter().map(Post::Atom).collect()
      }
      Feed::JsonFeed(feed) => {
        let posts = feed.items.split_off(0);
        posts.into_iter().map(Post::JsonFeed).collect()
      }
    }
  }

  pub fn set_posts(&mut self, posts: Vec<Post>) {
    #[allow(clippy::unnecessary_filter_map)]
    match self {
      Feed::Rss(channel) => {
        channel.items = posts
          .into_iter()
          .filter_map(|post| match post {
            Post::Rss(item) => Some(item),
            _ => None,
          })
          .collect();
      }
      Feed::Atom(feed) => {
        feed.entries = posts
          .into_iter()
          .filter_map(|post| match post {
            Post::Atom(item) => Some(item),
            _ => None,
          })
          .collect();
      }
      Feed::JsonFeed(feed) => {
        feed.items = posts
          .into_iter()
          .filter_map(|post| match post {
            Post::JsonFeed(item) => Some(item),
            _ => None,
          })
          .collect();
      }
    }
  }

  pub fn merge(&mut self, other: Feed) -> Result<()> {
    match (self, other) {
      (Feed::Rss(channel), Feed::Rss(other)) => {
        channel.namespaces.extend(other.namespaces);
        channel.items.extend(other.items);
      }
      (Feed::Atom(feed), Feed::Atom(other)) => {
        feed.namespaces.extend(other.namespaces);
        feed.entries.extend(other.entries);
      }
      (Feed::JsonFeed(feed), Feed::JsonFeed(other)) => {
        feed.items.extend(other.items);
      }
      (this, other) => {
        let (this, other) = (this.format().as_str(), other.format().as_str());
        anyhow::bail!("cannot merge {other} into {this}");
      }
    }

    Ok(())
  }

  // reorder the entries in a feed so that the newest ones come first
  pub fn reorder(&mut self) {
    use std::cmp::Reverse;

    match self {
      Feed::Rss(channel) => {
        channel
          .items
          .sort_unstable_by_key(|item| Reverse(rss_item_timestamp(item)));
      }
      Feed::Atom(feed) => {
        feed
          .entries
          .sort_unstable_by_key(|entry| Reverse(entry.updated));
      }
      Feed::JsonFeed(feed) => {
        feed.items.sort_by_key(|item| Reverse(item.date()));
      }
    }
  }

  #[allow(clippy::field_reassign_with_default)]
  pub fn add_post(&mut self, post_preview: NormalizedPost) {
    match self {
      Feed::Rss(channel) => {
        channel.items.push(post_preview.into_rss_item());
      }
      Feed::Atom(feed) => {
        feed.entries.push(post_preview.into_atom_entry());
      }
      Feed::JsonFeed(feed) => {
        feed.items.push(post_preview.into_json_feed_item());
      }
    }
  }
}

#[cfg(test)]
impl TryFrom<Feed> for rss::Channel {
  type Error = ();

  fn try_from(feed: Feed) -> Result<Self, Self::Error> {
    match feed {
      Feed::Rss(channel) => Ok(channel),
      _ => Err(()),
    }
  }
}

#[cfg(test)]
impl TryFrom<Feed> for JsonFeed {
  type Error = ();

  fn try_from(feed: Feed) -> Result<Self, Self::Error> {
    match feed {
      Feed::JsonFeed(feed) => Ok(feed),
      _ => Err(()),
    }
  }
}

#[cfg(test)]
impl TryFrom<Feed> for atom_syndication::Feed {
  type Error = ();

  fn try_from(feed: Feed) -> Result<Self, Self::Error> {
    match feed {
      Feed::Atom(feed) => Ok(feed),
      _ => Err(()),
    }
  }
}

impl From<&FromScratch> for Feed {
  fn from(config: &FromScratch) -> Self {
    use FeedFormat::{Atom, JsonFeed, Rss};
    match config.format {
      Rss => {
        let mut channel = rss::Channel {
          title: config.title.clone(),
          ..Default::default()
        };

        if let Some(link) = &config.link {
          channel.link.clone_from(link);
        }
        if let Some(description) = &config.description {
          channel.description.clone_from(description);
        }

        Feed::Rss(channel)
      }
      Atom => {
        let mut feed = atom_syndication::Feed {
          title: atom_syndication::Text::plain(config.title.clone()),
          ..Default::default()
        };
        if let Some(link) = &config.link {
          feed.links.push(atom_syndication::Link {
            href: link.clone(),
            ..Default::default()
          });
        }
        if let Some(description) = &config.description {
          feed.subtitle =
            Some(atom_syndication::Text::plain(description.clone()));
        }

        Feed::Atom(feed)
      }
      JsonFeed => {
        let mut feed = self::JsonFeed::new(config.title.clone());
        feed.home_page_url.clone_from(&config.link);
        feed.description.clone_from(&config.description);
        Feed::JsonFeed(feed)
      }
    }
  }
}

// Generic field accessors
impl Feed {
  pub fn title(&self) -> &str {
    match self {
      Feed::Rss(channel) => &channel.title,
      Feed::Atom(feed) => feed.title.as_str(),
      Feed::JsonFeed(feed) => &feed.title,
    }
  }

  fn link(&self) -> &str {
    match self {
      Feed::Rss(channel) => &channel.link,
      Feed::Atom(feed) => feed
        .links
        .first()
        .map(|link| link.href.as_str())
        .unwrap_or_default(),
      Feed::JsonFeed(feed) => feed.home_page_url.as_deref().unwrap_or_default(),
    }
  }

  fn description(&self) -> Option<&str> {
    match self {
      Feed::Rss(channel) => Some(channel.description.as_str()),
      Feed::Atom(feed) => feed.subtitle.as_ref().map(|s| s.value.as_str()),
      Feed::JsonFeed(feed) => feed.description.as_deref(),
    }
  }
}

#[derive(Serialize, Clone, Debug)]
#[serde(untagged)]
pub enum Post {
  Rss(rss::Item),
  Atom(atom_syndication::Entry),
  JsonFeed(json_feed::Item),
}

enum PostField {
  Title,
  Link,
  Author,
  Guid,
}

impl Post {
  pub fn from_json(
    format: FeedFormat,
    value: serde_json::Value,
  ) -> Result<Self> {
    let post = match format {
      FeedFormat::Rss => Post::Rss(serde_json::from_value(value)?),
      FeedFormat::Atom => Post::Atom(serde_json::from_value(value)?),
      FeedFormat::JsonFeed => Post::JsonFeed(serde_json::from_value(value)?),
    };
    Ok(post)
  }

  pub fn normalize(&self) -> NormalizedPost {
    let title = self.title().map(String::from).unwrap_or_default();
    let author = self.author().map(String::from);
    let link = self.link().map(String::from).unwrap_or_default();
    let body = self.first_body().map(String::from);
    let published = self.pub_date();
    let categories = self
      .categories()
      .into_iter()
      .map(String::from)
      .collect::<Vec<_>>();

    NormalizedPost {
      title,
      author,
      link,
      body,
      date: published,
      categories,
    }
  }
  pub fn set_pub_date(&mut self, date: DateTime<chrono::FixedOffset>) {
    match self {
      Post::Rss(item) => {
        item.pub_date = Some(date.to_rfc2822());
      }
      Post::Atom(item) => {
        item.updated = date;
      }
      Post::JsonFeed(item) => {
        item.date_published = Some(date.to_rfc3339());
      }
    }
  }

  #[allow(unused)]
  pub fn pub_date(&self) -> Option<DateTime<chrono::FixedOffset>> {
    match self {
      Post::Rss(item) => item
        .pub_date
        .as_ref()
        .and_then(|s| DateTime::parse_from_rfc2822(s).ok()),
      Post::Atom(item) => Some(item.updated),
      Post::JsonFeed(item) => item.date(),
    }
  }

  pub fn categories(&self) -> Vec<&str> {
    match self {
      Post::Rss(item) => item
        .categories
        .iter()
        .map(|x| x.name.as_ref())
        .collect::<Vec<_>>(),
      Post::Atom(item) => item
        .categories
        .iter()
        .map(|x| x.term.as_ref())
        .collect::<Vec<_>>(),
      Post::JsonFeed(item) => item.tags.iter().map(String::as_str).collect(),
    }
  }

  // the order should match the actual display order in rss
  // readers. This allows ensure_body to return the body field that is
  // most likely to affect the actual appearance.
  #[allow(clippy::option_map_unit_fn)]
  pub fn bodies_mut(&mut self) -> Vec<&mut String> {
    let mut bodies = Vec::new();
    match self {
      Post::Rss(item) => {
        item.content.as_mut().map(|v| bodies.push(v));
        item.description.as_mut().map(|v| bodies.push(v));
        item
          .extensions
          .tags_mut_with_names(&["media:description"])
          .into_iter()
          .filter_map(|tag| tag.value.as_mut())
          .for_each(|v| bodies.push(v));
        item
          .itunes_ext
          .as_mut()
          .and_then(|ext| ext.summary.as_mut())
          .map(|v| bodies.push(v));
      }
      Post::Atom(item) => {
        item
          .content
          .as_mut()
          .and_then(|c| c.value.as_mut())
          .map(|v| bodies.push(v));
        item.summary.as_mut().map(|s| bodies.push(&mut s.value));
        item
          .extensions
          .tags_mut_with_names(&["media:description"])
          .into_iter()
          .filter_map(|tag| tag.value.as_mut())
          .for_each(|v| bodies.push(v));
      }
      // content_text and summary are plain text, so HTML filters skip them.
      Post::JsonFeed(item) => {
        item.content_html.as_mut().map(|v| bodies.push(v));
      }
    }
    bodies
  }

  // Please make sure this function matches the order of bodies_mut
  #[allow(clippy::option_map_unit_fn)]
  pub fn bodies(&self) -> Vec<&str> {
    let mut bodies = Vec::new();
    match self {
      Post::Rss(item) => {
        item.content.as_deref().map(|v| bodies.push(v));
        item.description.as_deref().map(|v| bodies.push(v));
        item
          .extensions
          .tags_with_names(&["media:description"])
          .into_iter()
          .filter_map(|tag| tag.value.as_deref())
          .for_each(|v| bodies.push(v));
        item
          .itunes_ext
          .as_ref()
          .and_then(|ext| ext.summary.as_deref())
          .map(|v| bodies.push(v));
      }
      Post::Atom(item) => {
        item
          .content
          .as_ref()
          .and_then(|c| c.value.as_deref())
          .map(|v| bodies.push(v));
        item.summary.as_ref().map(|s| bodies.push(&s.value));
        item
          .extensions
          .tags_with_names(&["media:description"])
          .into_iter()
          .filter_map(|tag| tag.value.as_deref())
          .for_each(|v| bodies.push(v));
      }
      Post::JsonFeed(item) => {
        item.content_html.as_deref().map(|v| bodies.push(v));
      }
    }
    bodies
  }

  pub fn modify_bodies(&mut self, mut f: impl FnMut(&mut String)) {
    for body in self.bodies_mut() {
      f(body);
    }
  }

  pub fn first_body(&self) -> Option<&str> {
    self.bodies().into_iter().next()
  }

  pub fn first_body_mut(&mut self) -> Option<&mut String> {
    self.bodies_mut().into_iter().next()
  }

  pub fn create_body(&mut self) -> &mut String {
    match self {
      Post::Rss(item) => {
        item.description = Some(String::new());
        item.description.as_mut().unwrap()
      }
      Post::Atom(item) => {
        item.summary = Some(atom_syndication::Text::html(String::new()));
        &mut item.summary.as_mut().unwrap().value
      }
      Post::JsonFeed(item) => {
        let html = item.content_text.as_deref().map(json_feed::text_to_html);
        item.content_html.insert(html.unwrap_or_default())
      }
    }
  }

  pub fn ensure_body(&mut self) -> &mut String {
    let needs_body = self.first_body_mut().is_none();

    if needs_body {
      self.create_body()
    } else {
      self.first_body_mut().unwrap()
    }
  }

  pub fn into_format(self, format: FeedFormat) -> Self {
    use conversion::W;

    match (self, format) {
      (Post::Rss(item), FeedFormat::Atom) => {
        let entry: atom_syndication::Entry = W(item).into();
        Post::Atom(entry)
      }
      (Post::Atom(item), FeedFormat::Rss) => {
        let rss_item: rss::Item = W(item).into();
        Post::Rss(rss_item)
      }
      (Post::Atom(item), FeedFormat::JsonFeed) => {
        Post::JsonFeed(W(item).into())
      }
      (Post::JsonFeed(item), FeedFormat::Atom) => Post::Atom(W(item).into()),
      (post @ (Post::Rss(_) | Post::JsonFeed(_)), _)
        if post.format() != format =>
      {
        post.into_format(FeedFormat::Atom).into_format(format)
      }
      (original_self, _) => original_self,
    }
  }
}

impl Post {
  pub fn format(&self) -> FeedFormat {
    match self {
      Post::Rss(_) => FeedFormat::Rss,
      Post::Atom(_) => FeedFormat::Atom,
      Post::JsonFeed(_) => FeedFormat::JsonFeed,
    }
  }

  fn get_field(&self, field: PostField) -> Option<&str> {
    match (self, field) {
      (Post::Rss(item), PostField::Title) => item.title.as_deref(),
      (Post::Rss(item), PostField::Link) => item.link.as_deref(),
      (Post::Rss(item), PostField::Author) => item.author.as_deref(),
      (Post::Rss(item), PostField::Guid) => {
        item.guid.as_ref().map(|v| v.value.as_str())
      }
      (Post::Atom(item), PostField::Title) => Some(&item.title.value),
      (Post::Atom(item), PostField::Link) => {
        item.links.first().map(|v| v.href.as_str())
      }
      (Post::Atom(item), PostField::Author) => {
        item.authors.first().map(|v| v.name.as_str())
      }
      (Post::Atom(item), PostField::Guid) => Some(&item.id),
      (Post::JsonFeed(item), PostField::Title) => item.title.as_deref(),
      (Post::JsonFeed(item), PostField::Link) => item.url.as_deref(),
      (Post::JsonFeed(item), PostField::Author) => {
        item.authors.first().and_then(|a| a.name.as_deref())
      }
      (Post::JsonFeed(item), PostField::Guid) => Some(&item.id),
    }
  }

  fn set_field(&mut self, field: PostField, value: impl Into<String>) {
    match (self, field) {
      (Post::Rss(item), PostField::Title) => item.title = Some(value.into()),
      (Post::Rss(item), PostField::Link) => item.link = Some(value.into()),
      (Post::Rss(item), PostField::Author) => item.author = Some(value.into()),
      (Post::Rss(item), PostField::Guid) => {
        item.guid = Some(rss::Guid {
          value: value.into(),
          ..Default::default()
        });
      }
      (Post::Atom(item), PostField::Title) => item.title.value = value.into(),
      (Post::Atom(item), PostField::Link) => match item.links.get_mut(0) {
        Some(link) => link.href = value.into(),
        None => {
          item.links.push(atom_syndication::Link {
            href: value.into(),
            ..Default::default()
          });
        }
      },
      (Post::Atom(item), PostField::Author) => match item.authors.get_mut(0) {
        Some(author) => author.name = value.into(),
        None => {
          item.authors.push(atom_syndication::Person {
            name: value.into(),
            ..Default::default()
          });
        }
      },
      (Post::Atom(item), PostField::Guid) => item.id = value.into(),
      (post @ Post::JsonFeed(_), field) => {
        *post.get_field_mut_or_insert(field) = value.into();
      }
    }
  }

  fn get_field_mut(&mut self, field: PostField) -> Option<&mut String> {
    match (self, field) {
      (Post::Rss(item), PostField::Title) => item.title.as_mut(),
      (Post::Rss(item), PostField::Link) => item.link.as_mut(),
      (Post::Rss(item), PostField::Author) => item.author.as_mut(),
      (Post::Rss(item), PostField::Guid) => {
        item.guid.as_mut().map(|v| &mut v.value)
      }
      (Post::Atom(item), PostField::Title) => Some(&mut item.title.value),
      (Post::Atom(item), PostField::Link) => {
        item.links.get_mut(0).map(|v| &mut v.href)
      }
      (Post::Atom(item), PostField::Author) => {
        item.authors.get_mut(0).map(|v| &mut v.name)
      }
      (Post::Atom(item), PostField::Guid) => Some(&mut item.id),
      (Post::JsonFeed(item), PostField::Title) => item.title.as_mut(),
      (Post::JsonFeed(item), PostField::Link) => item.url.as_mut(),
      (Post::JsonFeed(item), PostField::Author) => {
        item.authors.get_mut(0).and_then(|a| a.name.as_mut())
      }
      (Post::JsonFeed(item), PostField::Guid) => Some(&mut item.id),
    }
  }

  fn get_field_mut_or_insert(&mut self, field: PostField) -> &mut String {
    match (self, field) {
      (Post::Rss(item), PostField::Title) => {
        item.title.get_or_insert_with(String::new)
      }
      (Post::Rss(item), PostField::Link) => {
        item.link.get_or_insert_with(String::new)
      }
      (Post::Rss(item), PostField::Author) => {
        item.author.get_or_insert_with(String::new)
      }
      (Post::Rss(item), PostField::Guid) => {
        &mut item
          .guid
          .get_or_insert_with(|| rss::Guid {
            value: String::new(),
            ..Default::default()
          })
          .value
      }
      (Post::Atom(item), PostField::Title) => &mut item.title.value,
      (Post::Atom(item), PostField::Link) => {
        &mut vec_first_or_insert(
          &mut item.links,
          atom_syndication::Link {
            href: String::new(),
            ..Default::default()
          },
        )
        .href
      }
      (Post::Atom(item), PostField::Author) => {
        &mut vec_first_or_insert(
          &mut item.authors,
          atom_syndication::Person {
            name: String::new(),
            ..Default::default()
          },
        )
        .name
      }
      (Post::Atom(item), PostField::Guid) => &mut item.id,
      (Post::JsonFeed(item), PostField::Title) => {
        item.title.get_or_insert_with(String::new)
      }
      (Post::JsonFeed(item), PostField::Link) => {
        item.url.get_or_insert_with(String::new)
      }
      (Post::JsonFeed(item), PostField::Author) => {
        vec_first_or_insert(&mut item.authors, json_feed::Author::default())
          .name
          .get_or_insert_with(String::new)
      }
      (Post::JsonFeed(item), PostField::Guid) => &mut item.id,
    }
  }
}

macro_rules! impl_post_accessors {
  ($($key:ident => $field:ident);*) => {
    paste! {
      impl Post {
        $(
        #[allow(unused)]
        pub fn $key(&self) -> Option<&str> {
          self.get_field(PostField::$field)
        }

        #[allow(unused)]
        pub fn [<set_ $key>](&mut self, value: impl Into<String>) {
          self.set_field(PostField::$field, value);
        }

        #[allow(unused)]
        pub fn [<$key _mut>](&mut self) -> Option<&mut String> {
          self.get_field_mut(PostField::$field)
        }

        #[allow(unused)]
        pub fn [<$key _or_err>](&self) -> Result<&str> {
          match self.$key() {
            Some(value) => Ok(value),
            None => anyhow::bail!(concat!("missing ", stringify!($key))),
          }
        }

        #[allow(unused)]
        pub fn [<$key _or_insert>](&mut self) -> &mut String {
          self.get_field_mut_or_insert(PostField::$field)
        }
        )*
      }
    }
  };
}

impl_post_accessors! {
  title => Title;
  link => Link;
  author => Author;
  guid => Guid
}

impl Post {
  #[allow(clippy::field_reassign_with_default)]
  fn from_html_content(content: &str, url: &Url) -> Result<Self> {
    // convert any relative urls to absolute urls
    let mut html = scraper::Html::parse_document(content);
    convert_relative_url(&mut html, url.as_str());
    let title = html_title(&html);
    let content_body = html_body(&html.html());
    let mut item = rss::Item::default();
    item.title = Some(title);
    item.description = Some(content_body);
    item.link = Some(url.to_string());
    item.guid = Some(rss::Guid {
      value: url.to_string(),
      ..Default::default()
    });
    Ok(Post::Rss(item))
  }
}

fn vec_first_or_insert<T>(v: &mut Vec<T>, def: T) -> &mut T {
  if !v.is_empty() {
    return v.first_mut().unwrap();
  }

  v.push(def);
  v.first_mut().unwrap()
}

fn fix_escaping_in_extension_attr(feed: &mut atom_syndication::Feed) {
  // atom_syndication unescapes the html entities in the extension attributes, but it doesn't
  // escape them back when serializing the feed, so we need to do it ourselves
  for entry in &mut feed.entries {
    for elems in entry.extensions.values_mut() {
      for exts in elems.values_mut() {
        for ext in exts {
          if let Some(url) = ext.attrs.get_mut("url") {
            *url = url.replace('&', "&amp;");
          }
        }
      }
    }
  }
}

fn rss_item_timestamp(item: &rss::Item) -> Option<i64> {
  use chrono::FixedOffset;

  let pub_date = item.pub_date.as_ref()?;

  let Ok(date) = DateTime::<FixedOffset>::parse_from_rfc2822(pub_date) else {
    return None;
  };

  Some(date.timestamp())
}

impl axum::response::IntoResponse for Feed {
  fn into_response(self) -> axum::response::Response {
    let content = self.serialize(true).expect("failed serializing feed");
    let content_type = self.content_type();
    let headers = [("content-type", content_type)];

    (http::StatusCode::OK, headers, content).into_response()
  }
}
