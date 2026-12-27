#![allow(clippy::field_reassign_with_default)]

use super::json_feed;

// Utility wrapper type to get around orphan rules for implementing
// traits on foreign types.
pub(super) struct W<T>(pub T);

// The Extension struct and ExtensionMap type alias in the two
// libraries are defined identically. Therefore, we can convert
// between them by copying the fields.

impl From<W<rss::extension::Extension>>
  for atom_syndication::extension::Extension
{
  fn from(W(ext): W<rss::extension::Extension>) -> Self {
    let rss::extension::Extension {
      name,
      value,
      attrs,
      children,
    } = ext;

    let children = children
      .into_iter()
      .map(|(k, v)| (k, v.into_iter().map(|e| W(e).into()).collect()))
      .collect();

    Self {
      name,
      value,
      attrs,
      children,
    }
  }
}

impl From<W<atom_syndication::extension::Extension>>
  for rss::extension::Extension
{
  fn from(W(ext): W<atom_syndication::extension::Extension>) -> Self {
    let atom_syndication::extension::Extension {
      name,
      value,
      attrs,
      children,
    } = ext;

    let children = children
      .into_iter()
      .map(|(k, v)| (k, v.into_iter().map(W).map(Into::into).collect()))
      .collect();

    Self {
      name,
      value,
      attrs,
      children,
    }
  }
}

impl From<W<atom_syndication::extension::ExtensionMap>>
  for rss::extension::ExtensionMap
{
  fn from(W(ext): W<atom_syndication::extension::ExtensionMap>) -> Self {
    ext
      .into_iter()
      .map(|(k, v)| {
        let v = v
          .into_iter()
          .map(|(k, v)| (k, v.into_iter().map(W).map(Into::into).collect()))
          .collect();
        (k, v)
      })
      .collect()
  }
}

impl From<W<rss::extension::ExtensionMap>>
  for atom_syndication::extension::ExtensionMap
{
  fn from(W(ext): W<rss::extension::ExtensionMap>) -> Self {
    ext
      .into_iter()
      .map(|(k, v)| {
        let v = v
          .into_iter()
          .map(|(k, v)| (k, v.into_iter().map(W).map(Into::into).collect()))
          .collect();
        (k, v)
      })
      .collect()
  }
}

impl From<W<rss::Channel>> for atom_syndication::Feed {
  fn from(W(channel): W<rss::Channel>) -> Self {
    use atom_syndication::{
      Category, FixedDateTime, Generator, Link, Person, Text,
    };

    let parse_date = |s: &str| FixedDateTime::parse_from_rfc2822(s).ok();

    let mut feed = Self::default();

    feed.title = channel.title.into();
    feed.id.clone_from(&channel.link);

    // Updated - using last_build_date if available, otherwise pub_date
    feed.updated = channel
      .last_build_date
      .or(channel.pub_date)
      .as_deref()
      .and_then(parse_date)
      .unwrap_or_default();

    // Authors - Assuming managing_editor as the author if available
    if let Some(editor) = channel.managing_editor {
      let person = Person {
        name: editor,
        ..Default::default()
      };
      feed.authors.push(person);
    }

    // Links - Primary link to the channel's website
    let link = Link {
      href: channel.link,
      ..Default::default()
    };
    feed.links.push(link);

    // Categories
    feed.categories = channel
      .categories
      .into_iter()
      .map(|category| Category {
        term: category.name,
        ..Default::default()
      })
      .collect();

    // Generator - Assuming it's a simple string without version or uri
    feed.generator = channel.generator.map(|value| Generator {
      value,
      ..Default::default()
    });

    // Language as lang
    feed.lang = channel.language;

    // Subtitle as a description
    feed.subtitle = Some(channel.description.into());

    // Rights
    feed.rights = channel.copyright.as_deref().map(Text::from);

    // Image and logo
    if let Some(image) = channel.image {
      feed.icon = Some(image.url.clone());
      feed.logo = Some(image.url);
    }

    // Extensions
    feed.extensions = W(channel.extensions).into();

    // Entries
    feed.entries = channel.items.into_iter().map(W).map(Into::into).collect();

    feed
  }
}

impl From<W<atom_syndication::Feed>> for rss::Channel {
  fn from(W(feed): W<atom_syndication::Feed>) -> Self {
    let mut channel = Self::default();

    feed.title.as_str().clone_into(&mut channel.title);
    channel.link = feed
      .links
      .into_iter()
      .next()
      .map_or_else(String::default, |l| l.href);
    feed
      .subtitle
      .as_deref()
      .unwrap_or_default()
      .clone_into(&mut channel.description);

    if feed.updated.timestamp() != 0 {
      channel.last_build_date = Some(feed.updated.to_rfc2822());
    }
    channel.language = feed.lang;
    channel.generator = feed.generator.map(|g| g.value);
    channel.items = feed.entries.into_iter().map(W).map(Into::into).collect();
    channel.extensions = W(feed.extensions).into();
    channel.managing_editor = feed.authors.into_iter().next().map(|a| a.name);

    channel.categories = feed
      .categories
      .into_iter()
      .map(|c| rss::Category {
        name: c.term,
        ..Default::default()
      })
      .collect();

    channel
  }
}

impl From<W<rss::Item>> for atom_syndication::Entry {
  fn from(W(item): W<rss::Item>) -> Self {
    use atom_syndication::{Content, Entry, FixedDateTime, Link, Person, Text};

    let parse_date = |s: &str| FixedDateTime::parse_from_rfc2822(s).ok();

    let mut entry = Entry::default();

    entry.title = item
      .title
      .map_or_else(Text::default, std::convert::Into::into);
    entry.id = item
      .guid
      .map(|g| g.value)
      .or_else(|| item.link.clone())
      .unwrap_or_default();

    if let Some(pub_date) = item.pub_date.as_deref().and_then(parse_date) {
      entry.updated = pub_date;
      entry.published = Some(pub_date);
    } else {
      entry.updated = FixedDateTime::default();
    }

    if let Some(author_email) = item.author {
      let mut person = Person::default();
      person.name = author_email;
      entry.authors.push(person);
    }

    item.categories.into_iter().for_each(|cat| {
      let mut category = atom_syndication::Category::default();
      category.term = cat.name;
      entry.categories.push(category);
    });

    if let Some(link) = item.link {
      let mut atom_link = Link::default();
      atom_link.href = link;
      entry.links.push(atom_link);
    }
    entry.links.extend(item.enclosure.map(enclosure_link));

    entry.summary = item.description.map(std::convert::Into::into);

    if let Some(content) = item.content {
      let mut atom_content = Content::default();
      atom_content.value = Some(content);
      entry.content = Some(atom_content);
    }

    entry.extensions = W(item.extensions).into();

    entry
  }
}

impl From<W<atom_syndication::Entry>> for rss::Item {
  fn from(W(entry): W<atom_syndication::Entry>) -> Self {
    let mut item = rss::Item::default();

    item.title = Some(entry.title.value);
    let (enclosures, links): (Vec<_>, Vec<_>) =
      entry.links.into_iter().partition(is_enclosure);
    item.link = links.into_iter().next().map(|l| l.href);
    item.enclosure = enclosures.into_iter().next().map(link_enclosure);
    item.description = entry.summary.map(|s| s.value);
    item.author = entry.authors.into_iter().next().map(|a| a.name);
    item.pub_date = entry.published.map(|d| d.to_rfc2822());
    item.guid = Some(rss::Guid {
      value: entry.id,
      permalink: false,
    });
    item.content = entry.content.and_then(|c| c.value);

    item.extensions = W(entry.extensions).into();

    item.categories = entry
      .categories
      .into_iter()
      .map(|c| rss::Category {
        name: c.term,
        ..Default::default()
      })
      .collect();

    item
  }
}

const ENCLOSURE_REL: &str = "enclosure";

fn is_enclosure(link: &atom_syndication::Link) -> bool {
  link.rel == ENCLOSURE_REL
}

fn enclosure_link(enclosure: rss::Enclosure) -> atom_syndication::Link {
  let length = Some(enclosure.length).filter(|l| !l.is_empty());
  atom_syndication::Link {
    href: enclosure.url,
    rel: ENCLOSURE_REL.into(),
    mime_type: Some(enclosure.mime_type),
    length,
    ..Default::default()
  }
}

fn link_enclosure(link: atom_syndication::Link) -> rss::Enclosure {
  rss::Enclosure {
    url: link.href,
    mime_type: link.mime_type.unwrap_or_default(),
    length: link.length.unwrap_or_default(),
  }
}

impl From<W<json_feed::JsonFeed>> for atom_syndication::Feed {
  fn from(W(feed): W<json_feed::JsonFeed>) -> Self {
    use atom_syndication::{FixedDateTime, Link, Text};

    let updated = feed.items.iter().filter_map(json_feed::Item::date).max();

    let mut atom = Self::default();
    atom.title = Text::plain(feed.title);
    atom.id = feed
      .home_page_url
      .clone()
      .or(feed.feed_url)
      .unwrap_or_default();
    atom.updated = updated.unwrap_or_else(FixedDateTime::default);
    atom.links = feed
      .home_page_url
      .into_iter()
      .map(|href| Link {
        href,
        ..Default::default()
      })
      .collect();
    atom.subtitle = feed.description.map(Text::plain);
    atom.logo = feed.icon;
    atom.icon = feed.favicon;
    atom.authors = feed.authors.into_iter().map(W).map(Into::into).collect();
    atom.lang = feed.language;
    atom.entries = feed.items.into_iter().map(W).map(Into::into).collect();
    atom
  }
}

impl From<W<atom_syndication::Feed>> for json_feed::JsonFeed {
  fn from(W(atom): W<atom_syndication::Feed>) -> Self {
    let mut feed = Self::new(atom.title.value);
    feed.home_page_url = alternate_link(&atom.links);
    feed.description = atom.subtitle.map(|s| s.value);
    feed.icon = atom.logo;
    feed.favicon = atom.icon;
    feed.authors = atom.authors.into_iter().map(W).map(Into::into).collect();
    feed.language = atom.lang;
    feed.items = atom.entries.into_iter().map(W).map(Into::into).collect();
    feed
  }
}

impl From<W<json_feed::Item>> for atom_syndication::Entry {
  fn from(W(item): W<json_feed::Item>) -> Self {
    use atom_syndication::{Content, FixedDateTime, Link, Text};

    let parse_date =
      |s: Option<&String>| FixedDateTime::parse_from_rfc3339(s?).ok();
    let published = parse_date(item.date_published.as_ref());
    let modified = parse_date(item.date_modified.as_ref());

    let mut entry = Self::default();
    entry.id = item.id;
    entry.title = Text::plain(item.title.unwrap_or_default());
    entry.published = published;
    entry.updated = modified.or(published).unwrap_or_default();

    let alternate = item.url.map(|href| Link {
      href,
      ..Default::default()
    });
    let related = item.external_url.map(|href| Link {
      href,
      rel: "related".into(),
      ..Default::default()
    });
    let enclosures = item.attachments.into_iter().map(|a| Link {
      href: a.url,
      rel: ENCLOSURE_REL.into(),
      mime_type: Some(a.mime_type),
      title: a.title,
      length: a.size_in_bytes.map(|n| n.to_string()),
      ..Default::default()
    });
    entry.links = alternate
      .into_iter()
      .chain(related)
      .chain(enclosures)
      .collect();

    let html = item.content_html.map(|value| ("html", value));
    let text = item.content_text.map(|value| ("text", value));
    entry.content = html.or(text).map(|(content_type, value)| Content {
      value: Some(value),
      content_type: Some(content_type.into()),
      ..Default::default()
    });
    entry.summary = item.summary.map(Text::plain);
    entry.authors = item.authors.into_iter().map(W).map(Into::into).collect();
    entry.categories = item
      .tags
      .into_iter()
      .map(|term| atom_syndication::Category {
        term,
        ..Default::default()
      })
      .collect();
    entry
  }
}

impl From<W<atom_syndication::Entry>> for json_feed::Item {
  fn from(W(entry): W<atom_syndication::Entry>) -> Self {
    let mut item = Self::default();
    item.url = alternate_link(&entry.links);
    item.id = entry.id;
    item.title = Some(entry.title.value).filter(|t| !t.is_empty());

    let updated = Some(entry.updated).filter(|d| d.timestamp() != 0);
    item.date_published = entry.published.or(updated).map(|d| d.to_rfc3339());
    item.date_modified = updated.map(|d| d.to_rfc3339());

    let summary = entry.summary.map(|s| s.value);
    let content = entry.content.and_then(|c| {
      let is_text = c.content_type.as_deref() == Some("text");
      c.value.map(|value| (is_text, value))
    });
    match (content, summary) {
      (Some((true, text)), summary) => {
        item.content_text = Some(text);
        item.summary = summary;
      }
      (Some((false, html)), summary) => {
        item.content_html = Some(html);
        item.summary = summary;
      }
      // An RSS description without content:encoded is the item body.
      (None, summary) => item.content_html = summary,
    }

    item.attachments = entry
      .links
      .into_iter()
      .filter(is_enclosure)
      .map(|link| json_feed::Attachment {
        size_in_bytes: link.length.as_deref().and_then(|l| l.parse().ok()),
        title: link.title,
        ..json_feed::Attachment::new(
          link.href,
          link.mime_type.unwrap_or_default(),
        )
      })
      .collect();
    item.authors = entry.authors.into_iter().map(W).map(Into::into).collect();
    item.tags = entry.categories.into_iter().map(|c| c.term).collect();
    item
  }
}

impl From<W<json_feed::Author>> for atom_syndication::Person {
  fn from(W(author): W<json_feed::Author>) -> Self {
    Self {
      name: author.name.unwrap_or_default(),
      uri: author.url,
      ..Default::default()
    }
  }
}

impl From<W<atom_syndication::Person>> for json_feed::Author {
  fn from(W(person): W<atom_syndication::Person>) -> Self {
    Self {
      name: Some(person.name),
      url: person.uri,
      ..Default::default()
    }
  }
}

fn alternate_link(links: &[atom_syndication::Link]) -> Option<String> {
  let mut candidates = links.iter().filter(|l| !is_enclosure(l));
  let first = candidates.clone().next();
  let alternate = candidates.find(|l| l.rel == "alternate");
  alternate.or(first).map(|l| l.href.clone())
}
