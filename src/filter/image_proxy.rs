use std::{borrow::Cow, sync::Arc};

use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Url;

use super::{FeedFilter, FeedFilterConfig, FilterContext};
use crate::{
  error::{AppBaseNotSet, Result},
  feed::Feed,
  server::image_proxy::Profile,
  util::normalize_app_base,
};

const IMAGE_PROXY_ROUTE: &str = "image";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Config {
  /// Only rewrite images whose url matches one of the given
  /// domains. Globbing is supported: "*.example.com" matches
  /// "foo.example.com" but not "example.com".
  domains: Option<Vec<String>>,
  /// Only rewrite urls of <img> tags matching the following CSS
  /// selector.
  selector: Option<String>,
  #[serde(flatten)]
  settings: ProxySettings,
}

impl Config {
  fn build_with_base(self, app_base: Option<Url>) -> Result<ImageProxy> {
    let selector = self.selector.unwrap_or_else(|| "img".to_string());
    let settings = match self.settings {
      ProxySettings::External(settings) => {
        ResolvedProxySettings::External(settings)
      }
      ProxySettings::Internal(config) => {
        let app_base = app_base.map(normalize_app_base).ok_or(AppBaseNotSet)?;
        let profile = Profile::register(config)?;
        ResolvedProxySettings::Internal { profile, app_base }
      }
    };

    Ok(ImageProxy {
      domains: self.domains,
      selector,
      settings,
    })
  }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
enum ProxySettings {
  External(ExternalProxySettings),
  #[serde(untagged)]
  Internal(crate::server::image_proxy::Config),
}

enum ResolvedProxySettings {
  External(ExternalProxySettings),
  Internal {
    profile: Arc<Profile>,
    app_base: Url,
  },
}

impl ResolvedProxySettings {
  fn rewrite_image_url(&self, image_url: Url) -> String {
    match self {
      ResolvedProxySettings::External(settings) => {
        let urlencode = settings
          .urlencode
          .unwrap_or_else(|| settings.base.as_str().ends_with('='));
        let image_url = if urlencode {
          urlencoding::encode(image_url.as_str())
        } else {
          Cow::Borrowed(image_url.as_str())
        };
        let base = settings.base.as_str();

        format!("{base}{image_url}")
      }
      ResolvedProxySettings::Internal { profile, app_base } => {
        let query = profile.to_query(image_url.as_str());
        match app_base.join(&format!("{IMAGE_PROXY_ROUTE}?{query}")) {
          Ok(url) => url.to_string(),
          Err(e) => {
            warn!("Failed to rewrite html for image proxy: {e}");
            image_url.to_string()
          }
        }
      }
    }
  }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
struct ExternalProxySettings {
  /// The base URL to append the images to.
  base: Url,
  /// Whether to urlencode the images urls before appending them to
  /// the base. If base ends with a "=", this option defaults to true,
  /// otherwise it defaults to false.
  urlencode: Option<bool>,
}

#[async_trait::async_trait]
impl FeedFilterConfig for Config {
  type Filter = ImageProxy;

  async fn build(
    self,
    _env: &super::EndpointEnv,
  ) -> Result<Self::Filter> {
    let app_base = crate::util::app_base_from_env().clone();
    self.build_with_base(app_base)
  }
}

pub struct ImageProxy {
  domains: Option<Vec<String>>,
  selector: String,
  settings: ResolvedProxySettings,
}

#[async_trait::async_trait]
impl FeedFilter for ImageProxy {
  async fn run(
    &self,
    _ctx: &mut FilterContext,
    mut feed: Feed,
  ) -> Result<Feed> {
    let mut posts = feed.take_posts();

    for post in &mut posts {
      for body in post.bodies_mut() {
        if let Some(new_body) = self.rewrite_html(body) {
          *body = new_body;
        }
      }
    }

    feed.set_posts(posts);
    Ok(feed)
  }

  fn cache_granularity(&self) -> super::CacheGranularity {
    super::CacheGranularity::FeedAndPost
  }
}

impl ImageProxy {
  fn rewrite_html(&self, html: &str) -> Option<String> {
    use glob_match::glob_match;
    use lol_html::{RewriteStrSettings, element};

    let matches_domain = |url: &Url| match (&self.domains, url.domain()) {
      (None, _) => true,
      (_, None) => false,
      (Some(domains), Some(domain)) => {
        domains.iter().any(|pat| glob_match(pat, domain))
      }
    };

    let rewrite = element!(&self.selector, |el| {
      rewrite_img_elem(&self.settings, &matches_domain, el);
      Ok(())
    });

    let settings =
      RewriteStrSettings::new().append_element_content_handler(rewrite);
    let res = lol_html::rewrite_str(html, settings);

    match res {
      Ok(html) => Some(html),
      Err(e) => {
        warn!("Failed to rewrite html: {e}");
        None
      }
    }
  }
}

fn rewrite_img_elem(
  settings: &ResolvedProxySettings,
  matches_domain: &impl Fn(&Url) -> bool,
  el: &mut lol_html::html_content::Element<'_, '_>,
) {
  let new_src = el
    .get_attribute("src")
    .iter()
    .filter_map(|src| Url::parse(src).ok())
    .filter(matches_domain)
    .map(|url| settings.rewrite_image_url(url))
    .next();

  if let Some(new_src) = new_src {
    // safe to unwrap because we know the attribute name is valid
    el.set_attribute("src", &new_src).unwrap();
  }

  let new_srcset = el.get_attribute("srcset").map(|srcset| {
    let sources: Vec<&str> = srcset.trim().split(',').map(str::trim).collect();
    let mut new_sources: Vec<String> = Vec::new();
    for source in sources {
      let source = source.trim();
      let split = source.split_once(' ');
      let url = split.map_or(source, |(a, _b)| a);
      let url = Url::parse(url).ok().filter(matches_domain);
      let remaining = split.map(|(_a, b)| b);

      let new_url = url
        .map(|url| settings.rewrite_image_url(url))
        .map(|url| {
          if let Some(remaining) = remaining {
            format!("{url} {remaining}")
          } else {
            url
          }
        })
        .unwrap_or_else(|| source.to_string());

      new_sources.push(new_url);
    }

    new_sources.join(", ")
  });

  if let Some(new_srcset) = new_srcset {
    // safe to unwrap because we know the attribute name is valid
    el.set_attribute("srcset", &new_srcset).unwrap();
  }
}

#[cfg(test)]
mod test {
  use super::*;

  #[test]
  fn test_src_rewrite() {
    let filter = filter_fixture("http://app.com");

    let html = r#"
      <p><img src="http://a1.com/a.jpg"></p>
      <img class="proxy" src="http://a2.com/a.jpg">
      <img class="proxy" src="http://a3.com/a.jpg">
    "#;

    let expected = r#"
      <p><img src="http://a1.com/a.jpg"></p>
      <img class="proxy" src="http://app.com/image?url=http%3A%2F%2Fa2.com%2Fa.jpg">
      <img class="proxy" src="http://a3.com/a.jpg">
    "#;

    let actual = rewrite_unsigned(&filter, html);
    assert_eq!(actual, expected);
  }

  #[test]
  fn test_srcset_rewrite() {
    let filter = filter_fixture("http://app.com");

    let html = r#"
      <img class="proxy"
           src="http://a1.com/a.jpg"
           srcset="http://a1.com/a.jpg 1x,
                   http://a2.com/a.jpg 2x,
                   http://a3.com/a.jpg 3x">
      <img class="proxy"
           src="http://a1.com/a.jpg"
           srcset="http://a1.com/a.jpg,
                   http://a2.com/a.jpg,
                   http://a3.com/a.jpg">
    "#;
    let expected = r#"
      <img class="proxy"
           src="http://app.com/image?url=http%3A%2F%2Fa1.com%2Fa.jpg"
           srcset="http://app.com/image?url=http%3A%2F%2Fa1.com%2Fa.jpg 1x,
                   http://app.com/image?url=http%3A%2F%2Fa2.com%2Fa.jpg 2x,
                   http://a3.com/a.jpg 3x">
      <img class="proxy"
           src="http://app.com/image?url=http%3A%2F%2Fa1.com%2Fa.jpg"
           srcset="http://app.com/image?url=http%3A%2F%2Fa1.com%2Fa.jpg,
                   http://app.com/image?url=http%3A%2F%2Fa2.com%2Fa.jpg,
                   http://a3.com/a.jpg">
    "#;

    let actual = rewrite_unsigned(&filter, html);
    assert_eq!(squeeze_spaces(&actual), squeeze_spaces(expected));
  }

  #[test]
  fn test_internal_proxy_requires_app_base() {
    let err = config_fixture().build_with_base(None).err().unwrap();
    assert!(err.downcast_ref::<AppBaseNotSet>().is_some());
  }

  #[test]
  fn test_internal_proxy_normalizes_trailing_slash() {
    let filter = filter_fixture("https://app.com/rss");
    let html = r#"<img class="proxy" src="http://a1.com/a.jpg">"#;
    let actual = rewrite_unsigned(&filter, html);
    assert_eq!(
      actual,
      r#"<img class="proxy" src="https://app.com/rss/image?url=http%3A%2F%2Fa1.com%2Fa.jpg">"#
    );
  }

  #[test]
  fn test_external_proxy_builds_without_app_base() {
    let config = Config {
      domains: None,
      selector: None,
      settings: ProxySettings::External(ExternalProxySettings {
        base: Url::parse("https://proxy.example.com/?url=").unwrap(),
        urlencode: None,
      }),
    };
    let filter = config.build_with_base(None).unwrap();
    let html = r#"<img src="http://a1.com/a.jpg">"#;
    let actual = filter.rewrite_html(html).unwrap();
    assert_eq!(
      actual,
      r#"<img src="https://proxy.example.com/?url=http%3A%2F%2Fa1.com%2Fa.jpg">"#
    );
  }

  fn filter_fixture(base: &str) -> ImageProxy {
    config_fixture()
      .build_with_base(Some(Url::parse(base).unwrap()))
      .unwrap()
  }

  fn config_fixture() -> Config {
    let proxy_conf = crate::server::image_proxy::Config::default();

    Config {
      domains: Some(vec!["a1.com".to_string(), "a2.com".to_string()]),
      selector: Some("img.proxy".to_string()),
      settings: ProxySettings::Internal(proxy_conf),
    }
  }

  // The profile id and signature depend on a random key.
  fn rewrite_unsigned(filter: &ImageProxy, html: &str) -> String {
    let rewritten = filter.rewrite_html(html).unwrap();
    let signed =
      regex::Regex::new("p=[0-9a-f]{32}&|&sig=[0-9a-f]{64}").unwrap();
    signed.replace_all(&rewritten, "").into_owned()
  }

  fn squeeze_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<&str>>().join(" ")
  }
}
