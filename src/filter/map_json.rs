use std::time::Duration;

use jsonpath_lib::{Compiled as CompiledJsonPath, JsonPathError};
use perfect_derive::perfect_derive;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use anyhow::Context;

use crate::client::{AutoGrant, ClientConfig};
use crate::error::Result;
use crate::feed::{Feed, FeedFormat, Post};
use crate::filter::{FeedFilter, FeedFilterConfig, FilterContext};
use crate::source::Location;
use crate::util;

const DEFAULT_CACHE_TTL_SECS: u64 = 5 * 60;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct MapJsonConfig {
  /// Optional explicit URL to fetch JSON from. Falls back to the endpoint source URL.
  #[serde(default)]
  pub url: Option<String>,
  /// JSONPath that selects the collection of items to turn into posts.
  pub items: String,
  /// Field mapping for each JSON item.
  #[serde(default)]
  pub map: ConfigFieldMap,
  /// Optional feed metadata mapping sourced from the same JSON document.
  #[serde(default)]
  pub feed: ConfigFeedMetaMap,
  /// Optional HTTP client configuration for fetching the JSON source.
  #[serde(default)]
  pub client: Option<ClientConfig>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(default)]
#[perfect_derive(Default)]
pub struct FieldMap<T> {
  pub title: Option<T>,
  pub link: Option<T>,
  pub guid: Option<T>,
  pub description: Option<T>,
  pub content_html: Option<T>,
  pub author: Option<T>,
  pub categories: Option<T>,
  pub pub_date: Option<T>,
  pub enclosure_url: Option<T>,
  pub enclosure_type: Option<T>,
  pub enclosure_length: Option<T>,
}

#[derive(Clone, Debug)]
enum ParsedField {
  Const(String),
  JsonPath(CompiledJsonPath),
}

#[derive(Clone, Debug)]
enum FieldValue<'a> {
  Const(String),
  Single(&'a serde_json::Value),
  Multi(Vec<&'a serde_json::Value>),
}

pub type ConfigFieldMap = FieldMap<String>;
type ParsedFieldMap = FieldMap<ParsedField>;
type FieldValues<'a> = FieldMap<FieldValue<'a>>;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(default)]
#[perfect_derive(Default)]
pub struct FeedMetaMap<T> {
  pub title: Option<T>,
  pub link: Option<T>,
  pub description: Option<T>,
}

type ConfigFeedMetaMap = FeedMetaMap<String>;
type ParsedFeedMetaMap = FeedMetaMap<ParsedField>;
type FeedMetaValues<'a> = FeedMetaMap<FieldValue<'a>>;

pub struct MapJsonFilter {
  source: Location,
  items_path: CompiledJsonPath,
  item_map: ParsedFieldMap,
  feed_meta_map: ParsedFeedMetaMap,
  client: Option<ClientConfig>,
}

#[async_trait::async_trait]
impl FeedFilterConfig for MapJsonConfig {
  type Filter = MapJsonFilter;

  fn auto_grants(&self) -> Vec<AutoGrant> {
    let Some(url) = self.url.as_deref().and_then(|raw| Url::parse(raw).ok())
    else {
      return Vec::new();
    };
    AutoGrant::from_url(&url).into_iter().collect()
  }

  async fn build(self, _env: &super::EndpointEnv) -> Result<Self::Filter> {
    let MapJsonConfig {
      url,
      items,
      map,
      feed,
      client,
    } = self;

    let source = match url.map(|u| Url::parse(&u)).transpose()? {
      Some(url) => Location::Url(url),
      None => Location::Dynamic,
    };
    if let Some(client) = &client {
      client.validate()?;
    }

    let items_path =
      CompiledJsonPath::compile(&items).map_err(|e| anyhow::anyhow!("{e}"))?;
    let item_map = map.parse()?;
    let feed_meta_map = feed.parse()?;

    Ok(MapJsonFilter {
      source,
      items_path,
      item_map,
      feed_meta_map,
      client,
    })
  }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct DeprecatedJsonToFeedConfig(MapJsonConfig);

#[async_trait::async_trait]
impl FeedFilterConfig for DeprecatedJsonToFeedConfig {
  type Filter = MapJsonFilter;

  fn auto_grants(&self) -> Vec<AutoGrant> {
    self.0.auto_grants()
  }

  async fn build(self, env: &super::EndpointEnv) -> Result<Self::Filter> {
    tracing::warn!("filter json_to_feed is deprecated, use map_json");
    self.0.build(env).await
  }
}

#[async_trait::async_trait]
impl FeedFilter for MapJsonFilter {
  async fn run(&self, ctx: &mut FilterContext, mut feed: Feed) -> Result<Feed> {
    let url = self.source.resolve(ctx)?;
    let client = match &self.client {
      Some(config) => ctx.custom_client(config)?,
      None => ctx.client(),
    };
    let default_ttl = Duration::from_secs(DEFAULT_CACHE_TTL_SECS);
    let response = client
      .cached_get(&url, default_ttl)
      .await?
      .error_for_status()?;
    let body = response.text()?;
    let root: Value = serde_json::from_str(&body)?;

    let feed_meta = self.feed_meta_map.select(&root)?;
    feed_meta.apply(&mut feed)?;

    let items = self.items_path.select(&root)?;
    let mut posts = Vec::with_capacity(items.len());

    for item in items {
      let fields = self.item_map.select(item)?;
      let post = match &feed {
        Feed::Rss(_) => fields.build_rss_post()?,
        Feed::Atom(_) => fields.build_post_as(FeedFormat::Atom)?,
        Feed::JsonFeed(_) => fields.build_post_as(FeedFormat::JsonFeed)?,
      };

      posts.push(post);
    }

    feed.set_posts(posts);
    Ok(feed)
  }
}

impl ConfigFieldMap {
  fn parse(self) -> Result<ParsedFieldMap> {
    let field_map = ParsedFieldMap {
      title: self
        .title
        .map(parse_field)
        .transpose()
        .context("error in map.title")?,
      link: self
        .link
        .map(parse_field)
        .transpose()
        .context("error in map.link")?,
      guid: self
        .guid
        .map(parse_field)
        .transpose()
        .context("error in map.guid")?,
      description: self
        .description
        .map(parse_field)
        .transpose()
        .context("error in map.description")?,
      content_html: self
        .content_html
        .map(parse_field)
        .transpose()
        .context("error in map.content_html")?,
      author: self
        .author
        .map(parse_field)
        .transpose()
        .context("error in map.author")?,
      categories: self
        .categories
        .map(parse_field)
        .transpose()
        .context("error in map.categories")?,
      pub_date: self
        .pub_date
        .map(parse_field)
        .transpose()
        .context("error in map.pub_date")?,
      enclosure_url: self
        .enclosure_url
        .map(parse_field)
        .transpose()
        .context("error in map.enclosure_url")?,
      enclosure_type: self
        .enclosure_type
        .map(parse_field)
        .transpose()
        .context("error in map.enclosure_type")?,
      enclosure_length: self
        .enclosure_length
        .map(parse_field)
        .transpose()
        .context("error in map.enclosure_length")?,
    };

    Ok(field_map)
  }
}

impl ParsedFieldMap {
  fn select<'a>(&'a self, root: &'a Value) -> Result<FieldValues<'a>> {
    let field_values = FieldValues {
      title: select_field(root, &self.title, false)
        .context("error in map.title")?,
      link: select_field(root, &self.link, false)
        .context("error in map.link")?,
      guid: select_field(root, &self.guid, true)
        .context("error in map.guid")?,
      description: select_field(root, &self.description, true)
        .context("error in map.description")?,
      content_html: select_field(root, &self.content_html, true)
        .context("error in map.content_html")?,
      author: select_field(root, &self.author, true)
        .context("error in map.author")?,
      categories: select_field(root, &self.categories, true)
        .context("error in map.categories")?,
      pub_date: select_field(root, &self.pub_date, true)
        .context("error in map.pub_date")?,
      enclosure_url: select_field(root, &self.enclosure_url, true)
        .context("error in map.enclosure_url")?,
      enclosure_type: select_field(root, &self.enclosure_type, true)
        .context("error in map.enclosure_type")?,
      enclosure_length: select_field(root, &self.enclosure_length, true)
        .context("error in map.enclosure_length")?,
    };

    Ok(field_values)
  }
}

impl FieldValue<'_> {
  fn to_string(&self) -> Result<String> {
    match self {
      FieldValue::Const(s) => Ok(s.clone()),

      FieldValue::Single(Value::String(s)) => Ok(s.trim().to_string()),
      FieldValue::Single(Value::Number(n)) => Ok(n.to_string()),
      FieldValue::Single(Value::Bool(b)) => Ok(b.to_string()),

      FieldValue::Single(other) => {
        anyhow::bail!("invalid field: {other}, expected string")
      }

      FieldValue::Multi(_) => {
        anyhow::bail!(
          "invalid field: (multiple values selected), expected single string"
        )
      }
    }
  }

  fn to_strings(&self) -> Result<Vec<String>> {
    match self {
      FieldValue::Const(s) => Ok(vec![s.clone()]),
      FieldValue::Multi(values) => Ok(
        values
          .iter()
          .map(|v| FieldValue::Single(v).to_string())
          .collect::<Result<Vec<_>>>()?,
      ),
      FieldValue::Single(Value::Array(arr)) => Ok(
        arr
          .iter()
          .map(|v| FieldValue::Single(v).to_string())
          .collect::<Result<Vec<_>>>()?,
      ),
      FieldValue::Single(other) => {
        Ok(FieldValue::Single(other).to_string().map(|s| vec![s])?)
      }
    }
  }
}

macro_rules! get_field {
  (required; $self:ident . $field:ident) => {
    // returns String
    $self
      .$field
      .as_ref()
      .map(|v| v.to_string())
      .unwrap_or_else(|| {
        anyhow::bail!(concat!("missing field: ", stringify!($field)))
      })?
  };
  (optional; $self:ident . $field:ident) => {
    // returns Option<String>
    $self.$field.as_ref().and_then(|v| v.to_string().ok())
  };
  (multi required; $self:ident . $field:ident) => {
    // returns Vec<String>
    $self
      .$field
      .as_ref()
      .map(|v| v.to_strings())
      .unwrap_or_else(|| {
        anyhow::bail!(concat!("missing field: ", stringify!($field)))
      })?
  };
  (multi optional; $self:ident . $field:ident) => {
    // returns Option<Vec<String>>
    $self.$field.as_ref().and_then(|v| v.to_strings().ok())
  };
}

impl FieldValues<'_> {
  fn build_rss_post(&self) -> Result<Post> {
    let mut item = rss::Item::default();

    let title = get_field!(required; self.title);
    item.set_title(Some(title));
    let link = get_field!(required; self.link);
    item.set_link(Some(link.clone()));
    let author = get_field!(optional; self.author);
    item.set_author(author);
    let description = get_field!(optional; self.description);
    item.set_description(description);
    let content = get_field!(optional; self.content_html);
    item.set_content(content);

    if let Some(pub_date) =
      get_field!(optional; self.pub_date).and_then(util::parse_date)
    {
      item.set_pub_date(pub_date.to_rfc2822());
    };

    let guid = if let Some(guid) = get_field!(optional; self.guid) {
      rss::Guid {
        permalink: guid == link,
        value: guid,
      }
    } else {
      rss::Guid {
        value: link,
        permalink: true,
      }
    };
    item.set_guid(Some(guid));

    if let Some(categories) = get_field!(multi optional; self.categories) {
      item.categories = categories
        .into_iter()
        .map(|name| rss::Category { name, domain: None })
        .collect();
    };

    if let Some(url) = get_field!(optional; self.enclosure_url) {
      let mime_type = get_field!(optional; self.enclosure_type)
        .unwrap_or_else(|| "application/octet-stream".to_owned());
      let length = get_field!(optional; self.enclosure_length)
        .unwrap_or_else(|| "0".into());
      item.enclosure = Some(rss::Enclosure {
        url,
        mime_type,
        length,
      });
    }

    Ok(Post::Rss(item))
  }

  fn build_post_as(&self, format: FeedFormat) -> Result<Post> {
    self.build_rss_post().map(|post| post.into_format(format))
  }
}

impl ConfigFeedMetaMap {
  fn parse(self) -> Result<ParsedFeedMetaMap> {
    let feed_map = ParsedFeedMetaMap {
      title: self
        .title
        .map(parse_field)
        .transpose()
        .context("error in feed.title")?,
      link: self
        .link
        .map(parse_field)
        .transpose()
        .context("error in feed.link")?,
      description: self
        .description
        .map(parse_field)
        .transpose()
        .context("error in feed.description")?,
    };

    Ok(feed_map)
  }
}

impl ParsedFeedMetaMap {
  fn select<'a>(&self, root: &'a Value) -> Result<FeedMetaValues<'a>> {
    let meta = FeedMetaMap {
      title: select_field(root, &self.title, false)
        .context("error in feed.title")?,
      link: select_field(root, &self.link, false)
        .context("error in feed.link")?,
      description: select_field(root, &self.description, true)
        .context("error in feed.description")?,
    };

    Ok(meta)
  }
}

impl FeedMetaValues<'_> {
  fn apply(&self, feed: &mut Feed) -> Result<()> {
    let title = get_field!(required; self.title);
    match feed {
      Feed::Rss(channel) => channel.title = title,
      Feed::Atom(atom) => atom.title = atom_syndication::Text::plain(title),
      Feed::JsonFeed(json) => json.title = title,
    }

    let link = get_field!(required; self.link);
    match feed {
      Feed::Rss(channel) => channel.link = link,
      Feed::Atom(atom) => {
        if let Some(first) = atom.links.first_mut() {
          first.href = link.clone();
        } else {
          atom.links.push(atom_syndication::Link {
            href: link,
            ..Default::default()
          });
        }
      }
      Feed::JsonFeed(json) => json.home_page_url = Some(link),
    }

    if let Some(description) = get_field!(optional; self.description) {
      match feed {
        Feed::Rss(channel) => {
          channel.description = description;
        }
        Feed::Atom(atom) => {
          atom.subtitle = Some(atom_syndication::Text::plain(description));
        }
        Feed::JsonFeed(json) => json.description = Some(description),
      }
    }

    Ok(())
  }
}

fn parse_field(mut str: String) -> Result<ParsedField> {
  if str.starts_with("\\$") {
    str.remove(0);
    Ok(ParsedField::Const(str))
  } else if str.starts_with('$') {
    CompiledJsonPath::compile(&str)
      .map(ParsedField::JsonPath)
      .map_err(|e| anyhow::anyhow!("{e}"))
  } else {
    Ok(ParsedField::Const(str))
  }
}

fn select_field<'a>(
  root: &'a Value,
  field: &Option<ParsedField>,
  optional: bool,
) -> Result<Option<FieldValue<'a>>> {
  let Some(field) = field else {
    return Ok(None);
  };

  match (field, optional) {
    (ParsedField::Const(s), _) => Ok(Some(FieldValue::Const(s.clone()))),
    (ParsedField::JsonPath(compiled), true) => match compiled.select(root) {
      Ok(vals) if vals.len() == 1 => Ok(Some(FieldValue::Single(vals[0]))),
      Ok(vals) if vals.len() > 1 => Ok(Some(FieldValue::Multi(vals))),
      Ok(_vals) => Ok(None), // empty vals
      Err(JsonPathError::EmptyPath | JsonPathError::EmptyValue) => Ok(None),
      Err(err) => Err(err)?,
    },
    (ParsedField::JsonPath(compiled), false) => match compiled.select(root) {
      Ok(vals) if vals.len() == 1 => Ok(Some(FieldValue::Single(vals[0]))),
      Ok(vals) if vals.len() > 1 => Ok(Some(FieldValue::Multi(vals))),
      Ok(_vals) => Err(JsonPathError::EmptyValue)?, // empty vals
      Err(err) => Err(err)?,
    },
  }
}

#[cfg(test)]
mod tests {
  use crate::test_utils::fetch_endpoint;

  #[tokio::test]
  async fn maps_fixture_into_feed() {
    let config = r#"
!endpoint
path: /feed.xml
source:
  format: rss
  title: "JSON feed"
  link: "https://example.com"
  description: "placeholder"
filters:
  - map_json:
      url: "fixture:///json/news.json?content_type=application/json"
      items: "$.items[*]"
      feed:
        title: "$.meta.title"
        link: "$.meta.home"
        description: "$.meta.description"
      map:
        title: "$.title"
        link: "$.url"
        guid: "$.id"
        description: "$.summary"
        content_html: "$.html"
        author: "$.author.name"
        categories: "$.tags[*]"
        pub_date: "$.published_at"
        enclosure_url: "$.enclosure.url"
        enclosure_type: "$.enclosure.type"
"#;

    let feed = fetch_endpoint(config, "").await;

    let channel: rss::Channel = feed.try_into().unwrap();

    assert_eq!(channel.title(), "Example News");
    assert_eq!(channel.link(), "https://example.com");
    assert_eq!(channel.items().len(), 2);

    let first = &channel.items()[0];
    assert_eq!(first.title(), Some("Hello World"));
    assert_eq!(first.link(), Some("https://example.com/hello"));
    assert_eq!(first.guid().map(|g| g.value()), Some("101"));
    assert_eq!(first.description(), Some("Short blurb"));
    assert_eq!(
      first.content.as_deref(),
      Some("<p>Full <b>HTML</b> content</p>")
    );
    assert_eq!(first.author(), Some("Alice"));
    assert_eq!(first.categories.len(), 2);
    assert_eq!(first.categories[0].name(), "intro");
    assert_eq!(first.categories[1].name(), "general");
    assert!(first.pub_date().is_some());
    assert_eq!(
      first.enclosure.as_ref().map(|e| e.mime_type()),
      Some("audio/mpeg")
    );
  }

  #[tokio::test]
  async fn maps_fixture_into_json_feed() {
    let config = r#"
!endpoint
path: /feed.json
source:
  format: json_feed
  title: "placeholder"
filters:
  - map_json:
      url: "fixture:///json/news.json?content_type=application/json"
      items: "$.items[*]"
      feed:
        title: "$.meta.title"
        link: "$.meta.home"
      map:
        title: "$.title"
        link: "$.url"
        content_html: "$.html"
        enclosure_url: "$.enclosure.url"
        enclosure_type: "$.enclosure.type"
"#;

    let feed = fetch_endpoint(config, "").await;
    let feed: crate::feed::JsonFeed = feed.try_into().unwrap();

    assert_eq!(feed.title, "Example News");
    assert_eq!(feed.home_page_url.as_deref(), Some("https://example.com"));
    let item = &feed.items[0];
    assert_eq!(item.url.as_deref(), Some("https://example.com/hello"));
    assert_eq!(item.attachments[0].mime_type, "audio/mpeg");
  }

  #[tokio::test]
  async fn deprecated_json_to_feed_name_still_works() {
    let config = r#"
!endpoint
path: /feed.json
source:
  format: json_feed
  title: "placeholder"
filters:
  - json_to_feed:
      url: "fixture:///json/news.json?content_type=application/json"
      items: "$.items[*]"
      feed:
        title: "$.meta.title"
        link: "$.meta.home"
      map:
        title: "$.title"
        link: "$.url"
"#;

    let feed = fetch_endpoint(config, "").await;
    assert_eq!(feed.title(), "Example News");
  }
}
