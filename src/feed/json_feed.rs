use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::error::Result;

pub const VERSION_1_1: &str = "https://jsonfeed.org/version/1.1";

#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct JsonFeed {
  pub version: String,
  pub title: String,
  pub home_page_url: Option<String>,
  pub feed_url: Option<String>,
  pub description: Option<String>,
  pub icon: Option<String>,
  pub favicon: Option<String>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub authors: Vec<Author>,
  pub language: Option<String>,
  #[serde(default)]
  pub items: Vec<Item>,
  // Holds the fields this model does not name, such as `_` extensions.
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Item {
  #[serde(deserialize_with = "string_or_number")]
  pub id: String,
  pub url: Option<String>,
  pub external_url: Option<String>,
  pub title: Option<String>,
  pub content_html: Option<String>,
  pub content_text: Option<String>,
  pub summary: Option<String>,
  pub image: Option<String>,
  pub banner_image: Option<String>,
  pub date_published: Option<String>,
  pub date_modified: Option<String>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub authors: Vec<Author>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub tags: Vec<String>,
  pub language: Option<String>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub attachments: Vec<Attachment>,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Author {
  pub name: Option<String>,
  pub url: Option<String>,
  pub avatar: Option<String>,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Attachment {
  pub url: String,
  pub mime_type: String,
  pub title: Option<String>,
  pub size_in_bytes: Option<u64>,
  pub duration_in_seconds: Option<f64>,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

impl JsonFeed {
  pub fn new(title: String) -> Self {
    Self {
      version: VERSION_1_1.to_string(),
      title,
      ..Default::default()
    }
  }

  pub fn parse(content: &[u8]) -> Result<Self> {
    let mut feed: JsonFeed = serde_json::from_slice(content)?;
    feed.upgrade_to_1_1();
    Ok(feed)
  }

  fn upgrade_to_1_1(&mut self) {
    self.version = VERSION_1_1.to_string();
    upgrade_author(&mut self.authors, &mut self.extra);
    for item in &mut self.items {
      upgrade_author(&mut item.authors, &mut item.extra);
    }
  }
}

impl Item {
  pub fn date(&self) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let date = self
      .date_published
      .as_ref()
      .or(self.date_modified.as_ref())?;
    chrono::DateTime::parse_from_rfc3339(date).ok()
  }
}

impl Attachment {
  pub fn new(url: String, mime_type: String) -> Self {
    Self {
      url,
      mime_type,
      ..Default::default()
    }
  }
}

impl Author {
  pub fn named(name: String) -> Self {
    Self {
      name: Some(name),
      ..Default::default()
    }
  }
}

// Readers prefer content_html, so a new HTML body must keep the text visible.
pub fn text_to_html(text: &str) -> String {
  htmlescape::encode_minimal(text).replace('\n', "<br>\n")
}

// JSON Feed 1.0 has a single `author` object, which 1.1 replaces by `authors`.
fn upgrade_author(authors: &mut Vec<Author>, extra: &mut Map<String, Value>) {
  let Some(author) = extra.remove("author") else {
    return;
  };
  if !authors.is_empty() {
    return;
  }
  if let Ok(author) = serde_json::from_value(author) {
    authors.push(author);
  }
}

// Many 1.0 feeds use a number for the item id, which the spec says is a string.
fn string_or_number<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> std::result::Result<String, D::Error> {
  match Value::deserialize(deserializer)? {
    Value::String(s) => Ok(s),
    Value::Number(n) => Ok(n.to_string()),
    other => Err(serde::de::Error::custom(format!(
      "invalid item id: {other}, expected string"
    ))),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reads_1_0_author_and_numeric_id() {
    let content = br#"{
      "version": "https://jsonfeed.org/version/1",
      "title": "T",
      "author": {"name": "A"},
      "_ext": {"k": 1},
      "items": [{"id": 7, "author": {"name": "B"}}]
    }"#;

    let feed = JsonFeed::parse(content).unwrap();

    assert_eq!(feed.version, VERSION_1_1);
    assert_eq!(feed.authors[0].name.as_deref(), Some("A"));
    assert_eq!(feed.items[0].id, "7");
    assert_eq!(feed.items[0].authors[0].name.as_deref(), Some("B"));
    assert!(feed.extra.contains_key("_ext"));
    assert!(!feed.extra.contains_key("author"));
  }

  #[test]
  fn new_html_body_keeps_plain_text() {
    let mut post = crate::feed::Post::JsonFeed(Item {
      content_text: Some("a < b\nc".into()),
      ..Default::default()
    });

    post.ensure_body().push_str("<hr>");

    assert_eq!(post.first_body(), Some("a &lt; b<br>\nc<hr>"));
  }
}
