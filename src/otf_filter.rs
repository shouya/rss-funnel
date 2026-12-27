use std::collections::BTreeSet;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::warn;

use crate::{
  error::{OnTheFlyRejected, Result},
  feed::Feed,
  filter::{FilterConfig, FilterContext},
  filter_pipeline::{FilterPipeline, FilterPipelineConfig},
  server::EndpointEnv,
  util::TimedLruCache,
};

const MAX_FILTERS: usize = 16;
const MAX_CACHED_PIPELINES: usize = 16;
const PIPELINE_TTL: Duration = Duration::from_secs(12 * 3600);

// Filters that neither fetch nor run code.
const BUILTIN: &[&str] = &[
  "keep_only",
  "discard",
  "limit",
  "simplify_html",
  "convert_to",
  "keep_element",
];

/// Filters a client may run through the query string. YAML `true` is the
/// builtin set, `false` or `[]` disables, and a list names the filters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum OtfAllowlist {
  #[default]
  Disabled,
  Builtin,
  Only(BTreeSet<String>),
}

impl OtfAllowlist {
  pub fn is_disabled(&self) -> bool {
    matches!(self, Self::Disabled)
  }

  fn allows(&self, config: &FilterConfig) -> bool {
    match self {
      Self::Disabled => false,
      Self::Builtin => BUILTIN.contains(&config.name()),
      Self::Only(names) => names.contains(config.name()),
    }
  }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OtfAllowlistYaml {
  Enabled(bool),
  Only(BTreeSet<String>),
}

impl Serialize for OtfAllowlist {
  fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
    match self {
      Self::Disabled => s.serialize_bool(false),
      Self::Builtin => s.serialize_bool(true),
      Self::Only(names) => names.serialize(s),
    }
  }
}

impl<'de> Deserialize<'de> for OtfAllowlist {
  fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
    let names = match OtfAllowlistYaml::deserialize(d)? {
      OtfAllowlistYaml::Enabled(true) => return Ok(Self::Builtin),
      OtfAllowlistYaml::Enabled(false) => return Ok(Self::Disabled),
      OtfAllowlistYaml::Only(names) if names.is_empty() => {
        return Ok(Self::Disabled);
      }
      OtfAllowlistYaml::Only(names) => names,
    };
    if let Some(unknown) = names.iter().find(|n| !FilterConfig::is_valid_key(n))
    {
      let message = format!("unknown filter in on_the_fly_filters: {unknown}");
      return Err(serde::de::Error::custom(message));
    }
    Ok(Self::Only(names))
  }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct OnTheFlyFilterQuery {
  query: Vec<String>,
}

impl OnTheFlyFilterQuery {
  pub fn from_uri_query(uri_query: &str) -> Self {
    let mut query = Vec::new();
    for param in uri_query.split('&') {
      let filter_name;
      if let Some((key, _)) = param.split_once('=') {
        filter_name = key;
      } else {
        filter_name = param;
      }

      if FilterConfig::is_valid_key(filter_name) {
        query.push(param.to_string());
      }
    }

    Self { query }
  }
}

pub struct OnTheFlyFilter {
  pipelines: TimedLruCache<OnTheFlyFilterQuery, FilterPipeline>,
}

impl Default for OnTheFlyFilter {
  fn default() -> Self {
    Self {
      pipelines: TimedLruCache::new(MAX_CACHED_PIPELINES, PIPELINE_TTL),
    }
  }
}

impl OnTheFlyFilter {
  async fn pipeline(
    &self,
    query: OnTheFlyFilterQuery,
    allowlist: &OtfAllowlist,
    env: &EndpointEnv,
  ) -> Result<FilterPipeline> {
    if let Some(pipeline) = self.pipelines.get_cached(&query) {
      return Ok(pipeline);
    }

    let pipeline_config = parse_pipeline_config(&query, allowlist)?;
    let pipeline = FilterPipeline::from_config(pipeline_config, env)
      .await
      .map_err(OnTheFlyRejected::InvalidPipeline)?;
    self.pipelines.insert(query, pipeline.clone());
    Ok(pipeline)
  }

  // Callers pass the allowlist this cache was built under.
  pub async fn run(
    &self,
    query: OnTheFlyFilterQuery,
    allowlist: &OtfAllowlist,
    context: &mut FilterContext,
    feed: Feed,
  ) -> Result<Feed> {
    let pipeline = self.pipeline(query, allowlist, context.env()).await?;
    pipeline.run(context, feed).await
  }
}

fn parse_pipeline_config(
  query: &OnTheFlyFilterQuery,
  allowlist: &OtfAllowlist,
) -> Result<FilterPipelineConfig> {
  let count = query.query.len();
  if count > MAX_FILTERS {
    return Err(OnTheFlyRejected::TooManyFilters(count, MAX_FILTERS).into());
  }

  let mut configs = Vec::with_capacity(count);
  for param in &query.query {
    let config = parse_single(param).map_err(|source| {
      let param = param.clone();
      OnTheFlyRejected::InvalidParam { param, source }
    })?;
    if !allowlist.allows(&config) {
      return Err(OnTheFlyRejected::FilterNotAllowed(config.name()).into());
    }
    configs.push(config);
  }
  Ok(FilterPipelineConfig::from(configs))
}

fn parse_single(param: &str) -> Result<FilterConfig> {
  use serde_json::{Map, Number, Value};
  if !param.contains('=') || param.ends_with('=') {
    let param = param.strip_suffix('=').unwrap_or(param);
    let value = Value::Object(Map::new());
    return FilterConfig::parse_json_value(param, value);
  }

  let Some((name, value)) = param.split_once('=') else {
    let message = format!("invalid on-the-fly param: {param}");
    warn!("{}", message);
    anyhow::bail!("{message}");
  };

  let Ok(value) = urlencoding::decode(value) else {
    let message =
      format!("invalid url decoding from on-the-fly param: {param}");
    warn!("{}", message);
    anyhow::bail!("{message}");
  };

  // try parse value as number if possible
  if let Ok(num) = Number::from_str(&value) {
    let value = Value::Number(num);
    if let Ok(config) = FilterConfig::parse_json_value(name, value) {
      return Ok(config);
    }
  }

  // try parse value as string
  let value = Value::String(value.to_string());
  FilterConfig::parse_json_value(name, value)
}

#[cfg(test)]
mod test {
  use super::{
    BUILTIN, OnTheFlyFilterQuery, OtfAllowlist, parse_pipeline_config,
    parse_single,
  };
  use crate::error::OnTheFlyRejected;
  use crate::filter::FilterConfig;

  fn filter_count(uri_query: &str, allowlist: &OtfAllowlist) -> usize {
    let query = OnTheFlyFilterQuery::from_uri_query(uri_query);
    parse_pipeline_config(&query, allowlist)
      .unwrap()
      .iter()
      .count()
  }

  fn rejection_by(
    uri_query: &str,
    allowlist: &OtfAllowlist,
  ) -> OnTheFlyRejected {
    let query = OnTheFlyFilterQuery::from_uri_query(uri_query);
    let error = parse_pipeline_config(&query, allowlist).unwrap_err();
    error.downcast().unwrap()
  }

  fn rejection(uri_query: &str) -> OnTheFlyRejected {
    rejection_by(uri_query, &OtfAllowlist::Builtin)
  }

  fn allowlist(yaml: &str) -> OtfAllowlist {
    serde_saphyr::from_str(yaml).unwrap()
  }

  #[test]
  fn allowlist_yaml_forms() {
    assert_eq!(allowlist("true"), OtfAllowlist::Builtin);
    assert_eq!(allowlist("false"), OtfAllowlist::Disabled);
    assert_eq!(allowlist("[]"), OtfAllowlist::Disabled);
    assert!(!allowlist("[full_text]").is_disabled());
    assert!(
      serde_saphyr::from_str::<OtfAllowlist>("[no_such_filter]").is_err()
    );

    for yaml in ["true", "false", "- full_text\n- limit"] {
      let written = serde_saphyr::to_string(&allowlist(yaml)).unwrap();
      assert_eq!(written.trim(), yaml);
    }
  }

  #[test]
  fn listed_allowlist_replaces_builtin() {
    let listed = allowlist("[full_text, limit]");
    assert_eq!(filter_count("limit=1", &listed), 1);

    let rejected = rejection_by("keep_only=a", &listed);
    assert!(matches!(
      rejected,
      OnTheFlyRejected::FilterNotAllowed("keep_only")
    ));

    let rejected = rejection_by("limit=1", &OtfAllowlist::Disabled);
    assert!(matches!(
      rejected,
      OnTheFlyRejected::FilterNotAllowed("limit")
    ));
  }

  #[test]
  fn builtin_names_are_filters() {
    for name in BUILTIN {
      assert!(FilterConfig::is_valid_key(name), "unknown filter: {name}");
    }
  }

  #[test]
  fn allows_only_feed_transforms() {
    let allowed = "keep_only=a&discard=b&limit=1&simplify_html\
      &convert_to=atom&keep_element=p";
    assert_eq!(filter_count(allowed, &OtfAllowlist::Builtin), 6);

    for denied in ["js=x", "full_text", "merge=/a.xml", "image_proxy"] {
      let rejected = rejection(&format!("limit=1&{denied}"));
      assert!(matches!(rejected, OnTheFlyRejected::FilterNotAllowed(_)));
    }
  }

  #[test]
  fn caps_filter_count() {
    let at_cap = vec!["limit=1"; 16].join("&");
    assert_eq!(filter_count(&at_cap, &OtfAllowlist::Builtin), 16);

    let over_cap = vec!["limit=1"; 17].join("&");
    let rejected = rejection(&over_cap);
    assert!(matches!(rejected, OnTheFlyRejected::TooManyFilters(17, 16)));
  }

  fn assert_parse(otf: &str, full: &str) {
    let otf = parse_single(otf).unwrap();
    let full = FilterConfig::parse_yaml(full).unwrap();
    assert_eq!(otf, full);
  }

  #[test]
  fn test_parsing() {
    assert_parse("discard=foo", "discard: foo");
    assert_parse("keep_only=bar", "keep_only: bar");
    // numbers are parsed as expected
    assert_parse("limit=1", "limit: 1");
    assert_parse("limit=1h", "limit: '1h'");
    assert_parse("discard=a%20b", "discard: 'a b'");
    // empty value are supported
    assert_parse("simplify_html", "simplify_html: {}");
    assert_parse("simplify_html=", "simplify_html: {}");
  }
}
