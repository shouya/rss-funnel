use chrono::{DateTime, FixedOffset};
use serde::Serialize;

#[derive(Debug, Clone, Serialize, Hash, PartialEq, Eq, Default)]
pub struct NormalizedFeed {
  pub title: String,
  pub link: String,
  pub description: Option<String>,
  pub posts: Vec<NormalizedPost>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Hash, Default)]
pub struct NormalizedPost {
  pub title: String,
  pub author: Option<String>,
  pub link: String,
  pub body: Option<String>,
  pub date: Option<DateTime<FixedOffset>>,
  pub categories: Vec<String>,
}

impl NormalizedPost {
  pub fn into_rss_item(self) -> rss::Item {
    let guid = rss::Guid {
      value: self.link.clone(),
      permalink: true,
    };

    rss::Item {
      title: Some(self.title),
      link: Some(self.link),
      description: self.body,
      pub_date: self.date.map(|d| d.to_rfc2822()),
      author: self.author,
      guid: Some(guid),
      ..Default::default()
    }
  }

  pub fn into_json_feed_item(self) -> super::json_feed::Item {
    super::json_feed::Item {
      id: self.link.clone(),
      url: Some(self.link),
      title: Some(self.title),
      content_html: self.body,
      date_published: self.date.map(|d| d.to_rfc3339()),
      authors: self
        .author
        .into_iter()
        .map(super::json_feed::Author::named)
        .collect(),
      tags: self.categories,
      ..Default::default()
    }
  }

  pub fn into_atom_entry(self) -> atom_syndication::Entry {
    atom_syndication::Entry {
      title: atom_syndication::Text::plain(self.title),
      id: self.link.clone(),
      links: vec![atom_syndication::Link {
        href: self.link,
        ..Default::default()
      }],
      authors: self
        .author
        .into_iter()
        .map(|a| atom_syndication::Person {
          name: a,
          ..Default::default()
        })
        .collect(),
      updated: self
        .date
        .unwrap_or_else(|| chrono::Utc::now().fixed_offset()),
      published: self.date,
      content: self.body.map(|b| atom_syndication::Content {
        value: Some(b),
        ..Default::default()
      }),
      ..Default::default()
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::feed::Post;

  #[test]
  fn rss_item_date_reads_back() {
    let date =
      DateTime::parse_from_rfc3339("2024-08-06T12:34:56+02:00").unwrap();
    let post = NormalizedPost {
      date: Some(date),
      ..Default::default()
    };

    let item = Post::Rss(post.into_rss_item());

    assert_eq!(item.pub_date(), Some(date));
  }
}
