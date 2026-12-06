use std::{
  borrow::Cow,
  collections::{BTreeMap, HashMap},
  time::Duration,
};

use either::Either;
use mime::Mime;
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
  client::{Client, Response},
  error::{
    DynamicSourceUnspecified, MissingSourceTemplatePlaceholder, Result,
    SourceTemplateValidation,
  },
  feed::{Feed, FeedFormat},
  filter::FilterContext,
  server::EndpointParam,
};

lazy_static::lazy_static! {
  static ref VAR_RE: Regex = Regex::new(r"\$\{(?<name>\w+)\}").unwrap();
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
/// # Feed source
pub enum SourceConfig {
  #[default]
  Dynamic,
  /// # Simple source
  ///
  /// A source that is a simple URL. A relative path (e.g. "/feed.xml")
  /// points to the current instance.
  Simple(String),
  /// # From scratch
  ///
  /// A source that is created from scratch
  FromScratch(FromScratch),
  /// # Templated source
  ///
  /// A source url that has placeholders that need to be filled in
  /// with values from the request.
  Templated(Templated),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SimpleSourceConfig(pub String);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Templated {
  /// The url of the source
  pub template: String,
  /// The placeholders. The key is the placeholder name and the value
  /// defines the value of the placeholder.
  // using BTreeMap instead of HashMap only because it implements Hash
  placeholders: BTreeMap<String, Placeholder>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Placeholder {
  /// The default value of the placeholder. If not set, the placeholder
  /// is required.
  pub default: Option<String>,

  /// The regular expression that the placeholder must match. If not
  /// set, the placeholder can be any value. The validation is checked
  /// against the url-decoded value.
  pub validation: Option<String>,
}

impl Templated {
  fn fill(&self, params: &HashMap<String, String>) -> Result<Url> {
    let mut url = self.template.clone();

    for (name, placeholder) in &self.placeholders {
      let value = params
        .get(name)
        .or(placeholder.default.as_ref())
        .ok_or_else(|| MissingSourceTemplatePlaceholder(name.clone()))?
        .clone();

      if let Some(validation) = &placeholder.validation {
        // already validated, so unwrap is safe
        let re = Regex::new(validation).unwrap();
        if !re.is_match(&value) {
          return Err(
            SourceTemplateValidation {
              placeholder: name.clone(),
              validation: validation.clone(),
              input: value,
            }
            .into(),
          );
        }
      }

      let encoded_value = urlencoding::encode(&value);
      url = url.replace(&format!("${{{name}}}"), &encoded_value);
    }

    Ok(Url::parse(&url)?)
  }

  // https://foo.bar/${name}/baz -> https://foo.bar
  pub fn base(&self) -> Option<Url> {
    let mut url = Url::parse(&self.template).ok()?;
    let host = url.host_str()?;
    if VAR_RE.is_match(host) {
      return None;
    }
    url.set_fragment(None);
    url.set_query(None);
    url.set_path("");
    Some(url)
  }

  // used for rendering control
  pub fn fragments(
    &self,
  ) -> impl Iterator<Item = Either<&str, (&str, Option<&Placeholder>)>> + '_ {
    split_with_delimiter(&self.template, &VAR_RE).map(|e| match e {
      Either::Left(s) => Either::Left(s),
      Either::Right(cap) => {
        // SAFETY: name is guaranteed to be Some because the regex is
        // static.
        let name = &cap.name("name").unwrap();
        let placeholder = self.placeholders.get(name.as_str());
        Either::Right((&self.template[name.range()], placeholder))
      }
    })
  }
}

// borrowing thiserror::Error's convenient macro to impl Display
#[derive(Clone, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum Source {
  #[error("{0}")]
  Remote(RemoteSource),
  #[error("{0}")]
  Relative(String),
  #[error("{0:?}")]
  FromScratch(FromScratch),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("{location}")]
pub struct RemoteSource {
  location: Location,
  assume_content_type: Option<Mime>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum Location {
  #[error("dynamic")]
  Dynamic,
  #[error("{0}")]
  Url(Url),
  #[error("{0:?}")]
  Templated(Templated),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FromScratch {
  /// The format of the feed
  pub format: FeedFormat,
  /// The title of the feed
  pub title: String,
  /// The url to the website
  pub link: Option<String>,
  /// A description of the feed
  pub description: Option<String>,
}

impl From<Location> for Source {
  fn from(location: Location) -> Self {
    Source::Remote(RemoteSource {
      location,
      assume_content_type: None,
    })
  }
}

impl TryFrom<SimpleSourceConfig> for Source {
  type Error = anyhow::Error;

  fn try_from(config: SimpleSourceConfig) -> Result<Self, Self::Error> {
    SourceConfig::Simple(config.0).try_into()
  }
}

impl TryFrom<SourceConfig> for Source {
  type Error = anyhow::Error;

  fn try_from(config: SourceConfig) -> Result<Self, Self::Error> {
    match config {
      SourceConfig::Simple(url) if url.starts_with('/') => {
        Ok(Source::Relative(url))
      }
      SourceConfig::Simple(url) => {
        let url = Url::parse(&url)?;
        Ok(Location::Url(url).into())
      }
      SourceConfig::FromScratch(config) => Ok(Source::FromScratch(config)),
      SourceConfig::Templated(config) => {
        validate_placeholders(&config)?;
        Ok(Location::Templated(config).into())
      }
      SourceConfig::Dynamic => Ok(Location::Dynamic.into()),
    }
  }
}

fn validate_placeholders(config: &Templated) -> Result<()> {
  // Validation: placeholders must not be empty
  if config.placeholders.is_empty() {
    anyhow::bail!("placeholders must not be empty for templated source");
  }

  // Validation: all placeholders must present in template
  for name in config.placeholders.keys() {
    if !config.template.contains(&format!("${{{name}}}")) {
      anyhow::bail!("placeholder ${{{name}}} is not present in template");
    }
  }

  // Validation: all placeholder patterns in template must be
  // defined in placeholders
  for cap in VAR_RE.captures_iter(&config.template) {
    let name = &cap["name"];
    if !config.placeholders.contains_key(name) {
      anyhow::bail!("placeholder ${{{name}}} is not defined");
    }
  }

  // Validation: all placeholder names must not be reserved words.
  const RESERVED_PARAMS: &[&str] = EndpointParam::all_fields();
  for name in config.placeholders.keys() {
    if RESERVED_PARAMS.contains(&name.as_str()) {
      anyhow::bail!("placeholder `{name}` is a reserved word");
    }
  }

  // Validation: all parameter's validation regex must be valid regex
  for (name, placeholder) in &config.placeholders {
    if let Some(validation) = &placeholder.validation {
      Regex::new(validation).map_err(|e| {
        anyhow::anyhow!("invalid regex for placeholder ${{{name}}}: {e}")
      })?;
    }
  }

  Ok(())
}

const DEFAULT_FEED_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const ACCEPTED_CONTENT_TYPES: &str = "application/xml, text/xml, \
  application/rss+xml, application/atom+xml, text/html, */*";

impl Source {
  // Has no effect on a source that is not fetched from a URL.
  pub fn assume_content_type(mut self, content_type: Option<Mime>) -> Self {
    if let Source::Remote(remote) = &mut self {
      remote.assume_content_type = content_type;
    }
    self
  }

  pub async fn fetch_feed(
    &self,
    context: &FilterContext,
    client: &Client,
  ) -> Result<Feed> {
    match self {
      Source::Remote(remote) => remote.fetch_feed(context, client).await,
      Source::Relative(raw_path) => {
        Box::pin(context.fetch_relative(raw_path)).await
      }
      Source::FromScratch(config) => Ok(Feed::from(config)),
    }
  }

  pub fn full_url(&self, ctx: &FilterContext) -> Option<Url> {
    match self {
      Source::Remote(remote) => match &remote.location {
        Location::Dynamic => ctx.source().cloned(),
        Location::Url(url) => Some(url.clone()),
        Location::Templated(_) => None,
      },
      Source::Relative(_) => None,
      Source::FromScratch(_) => None,
    }
  }

  pub fn static_egress_url(&self) -> Option<Url> {
    match self {
      Source::Remote(remote) => remote.location.static_egress_url(),
      Source::Relative(_) | Source::FromScratch(_) => None,
    }
  }
}

impl RemoteSource {
  pub fn location(&self) -> &Location {
    &self.location
  }

  async fn fetch_feed(
    &self,
    context: &FilterContext,
    client: &Client,
  ) -> Result<Feed> {
    let url = self.location.resolve(context)?;
    let assume_content_type = self.assume_content_type.as_ref();
    fetch_remote_feed(client, &url, assume_content_type).await
  }
}

impl Location {
  pub fn resolve<'a>(
    &'a self,
    context: &'a FilterContext,
  ) -> Result<Cow<'a, Url>> {
    match self {
      Location::Dynamic => {
        let url = context.source().ok_or(DynamicSourceUnspecified)?;
        Ok(Cow::Borrowed(url))
      }
      Location::Url(url) => Ok(Cow::Borrowed(url)),
      Location::Templated(template) => {
        let url = template.fill(context.extra_queries())?;
        Ok(Cow::Owned(url))
      }
    }
  }

  fn static_egress_url(&self) -> Option<Url> {
    match self {
      Location::Dynamic => None,
      Location::Url(url) => Some(url.clone()),
      Location::Templated(template) => template.base(),
    }
  }
}

async fn fetch_remote_feed(
  client: &Client,
  url: &Url,
  assume_content_type: Option<&Mime>,
) -> Result<Feed> {
  let mut req = reqwest::Request::new(reqwest::Method::GET, url.clone());
  let accept =
    reqwest::header::HeaderValue::from_static(ACCEPTED_CONTENT_TYPES);
  req.headers_mut().insert(reqwest::header::ACCEPT, accept);

  let resp = client
    .cached_request(req, DEFAULT_FEED_CACHE_TTL)
    .await?
    .error_for_status()?;
  let reported = resp.content_type();
  let content_type = assume_content_type.or(reported.as_ref());
  parse_feed(&resp, content_type, url)
}

fn parse_feed(
  resp: &Response,
  content_type: Option<&Mime>,
  url: &Url,
) -> Result<Feed> {
  let Some(content_type) = content_type else {
    return Feed::from_xml_content(resp.body());
  };

  match content_type.essence_str() {
    "text/html" => {
      let text = resp.text_as(Some(content_type));
      Feed::from_html_content(&text, url)
    }
    "application/rss+xml" => Feed::from_rss_content(resp.body()),
    "application/atom+xml" => Feed::from_atom_content(resp.body()),
    "application/xml" | "text/xml" => Feed::from_xml_content(resp.body()),
    format => anyhow::bail!("unsupported feed format: {format}"),
  }
}

fn split_with_delimiter<'a>(
  s: &'a str,
  re: &Regex,
) -> impl Iterator<Item = Either<&'a str, regex::Captures<'a>>> {
  let mut list = Vec::new();
  let mut last = 0;

  for cap in re.captures_iter(s) {
    // SAFETY: get(0) is guaranteed to be Some
    let full = cap.get(0).unwrap();
    let seg = &s[last..full.start()];
    if !seg.is_empty() {
      list.push(Either::Left(seg));
    }
    list.push(Either::Right(cap));
    last = full.end();
  }

  let tail = &s[last..];
  if !tail.is_empty() {
    list.push(Either::Left(tail));
  }
  list.into_iter()
}

#[cfg(test)]
mod test {
  use super::*;

  #[tokio::test]
  async fn assume_content_type_overrides_only_its_own_read() {
    let url = "fixture:///minimal_rss_20.xml?content_type=text/plain";
    let config = SourceConfig::Simple(url.to_string());
    let plain = Source::try_from(config).unwrap();
    let assumed = plain
      .clone()
      .assume_content_type(Some("application/rss+xml".parse().unwrap()));
    let ctx = FilterContext::for_test();
    let client = ctx.feed_client();

    let feed = assumed.fetch_feed(&ctx, &client).await.unwrap();
    assert_eq!(feed.format(), FeedFormat::Rss);

    let err = plain.fetch_feed(&ctx, &client).await.unwrap_err();
    assert!(
      err
        .to_string()
        .contains("unsupported feed format: text/plain")
    );
  }

  #[tokio::test]
  async fn test_fetch_feed_from_scratch_rss() {
    const YAML_CONFIG: &str = r#"
format: rss
title: "Test Feed"
link: "https://example.com"
description: "A test feed"
"#;

    let config: SourceConfig = serde_yaml::from_str(YAML_CONFIG).unwrap();
    let source = Source::try_from(config).unwrap();
    let ctx = FilterContext::for_test();
    let feed: Feed = source.fetch_feed(&ctx, &ctx.feed_client()).await.unwrap();
    assert_eq!(feed.title(), "Test Feed");
    assert_eq!(feed.format(), FeedFormat::Rss);
  }

  #[tokio::test]
  async fn test_fetch_feed_from_scratch_atom() {
    const YAML_CONFIG: &str = r#"
format: atom
title: "Test Feed"
link: "https://example.com"
description: "A test feed"
"#;

    let config: SourceConfig = serde_yaml::from_str(YAML_CONFIG).unwrap();
    let source = Source::try_from(config).unwrap();
    let ctx = FilterContext::for_test();
    let feed: Feed = source.fetch_feed(&ctx, &ctx.feed_client()).await.unwrap();
    assert_eq!(feed.title(), "Test Feed");
    assert_eq!(feed.format(), FeedFormat::Atom);
  }

  #[test]
  fn test_template_source_segmentation() {
    const YAML_CONFIG: &str = r#"
template: "https://example.com/${name1}/${name2}/feed.xml"
placeholders:
  name1:
    default: "default1"
  name2:
    default: "default2"
"#;

    let config: Templated = serde_yaml::from_str(YAML_CONFIG).unwrap();
    let fragments: Vec<_> = config.fragments().collect();
    assert_eq!(fragments.len(), 5);
    assert_eq!(fragments[0], Either::Left("https://example.com/"));
    assert_eq!(
      fragments[1],
      Either::Right((
        "name1",
        Some(&Placeholder {
          default: Some("default1".into()),
          validation: None,
        })
      ))
    );
    assert_eq!(fragments[2], Either::Left("/"));
    assert_eq!(
      fragments[3],
      Either::Right((
        "name2",
        Some(&Placeholder {
          default: Some("default2".into()),
          validation: None,
        })
      ))
    );
    assert_eq!(fragments[4], Either::Left("/feed.xml"));
  }
}

mod serialization {
  // this custom deserialize implementation allows us to parse the
  // special value "dynamic" as a SourceConfig::Dynamic.
  use super::{FromScratch, Result, SourceConfig, Templated};
  use serde::{Deserialize, Serialize, de::Deserializer, ser::Serializer};

  impl<'de> Deserialize<'de> for SourceConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
      D: Deserializer<'de>,
    {
      #[derive(Deserialize)]
      #[serde(untagged)]
      enum SourceConfigHelper {
        Null,
        Str(String),
        FromScratch(FromScratch),
        Templated(Templated),
      }

      let helper = SourceConfigHelper::deserialize(deserializer)?;

      match helper {
        SourceConfigHelper::Null => Ok(SourceConfig::Dynamic),
        SourceConfigHelper::Str(s) if s == "dynamic" => {
          Ok(SourceConfig::Dynamic)
        }
        SourceConfigHelper::Str(s) => Ok(SourceConfig::Simple(s.to_string())),
        SourceConfigHelper::FromScratch(fs) => {
          Ok(SourceConfig::FromScratch(fs))
        }
        SourceConfigHelper::Templated(t) => Ok(SourceConfig::Templated(t)),
      }
    }
  }

  impl Serialize for SourceConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
      S: Serializer,
    {
      match self {
        SourceConfig::Dynamic => serializer.serialize_str("dynamic"),
        SourceConfig::Simple(url) => serializer.serialize_str(url),
        SourceConfig::FromScratch(fs) => fs.serialize(serializer),
        SourceConfig::Templated(t) => t.serialize(serializer),
      }
    }
  }

  #[cfg(test)]
  mod tests {
    use super::*;

    #[test]
    fn test_deserialize_null() {
      let json = r"null";
      let config: SourceConfig = serde_json::from_str(json).unwrap();
      assert_eq!(config, SourceConfig::Dynamic);
    }

    #[test]
    fn test_deserialize_dynamic() {
      let json = r#""dynamic""#;
      let config: SourceConfig = serde_json::from_str(json).unwrap();
      assert_eq!(config, SourceConfig::Dynamic);
    }

    #[test]
    fn test_deserialize_simple() {
      let json = r#""https://example.com/feed.xml""#;
      let config: SourceConfig = serde_json::from_str(json).unwrap();
      assert_eq!(
        config,
        SourceConfig::Simple("https://example.com/feed.xml".into())
      );
    }

    #[test]
    fn test_serialize_dynamic() {
      let config = SourceConfig::Dynamic;
      let json = serde_json::to_string(&config).unwrap();
      assert_eq!(json, r#""dynamic""#);
    }

    #[test]
    fn test_serialize_simple() {
      let config = SourceConfig::Simple("https://example.com/feed.xml".into());
      let json = serde_json::to_string(&config).unwrap();
      assert_eq!(json, r#""https://example.com/feed.xml""#);
    }
  }
}
