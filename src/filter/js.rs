use either::Either;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::feed::{Feed, Post};
use crate::js::{AsJson, Runtime};

use super::{FeedFilter, FeedFilterConfig, FilterContext};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(transparent)]
/// Either define a function `modify_feed` or `modify_post` to modify the feed or posts respectively.
/// <br><br>
/// See <a href="https://github.com/shouya/rss-funnel/wiki/JavaScript-API" target="_blank">JavaScript API</a>.
pub struct JsConfig {
  pub code: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(transparent)]
/// JavaScript code for for editing post. Modify `post` variable to update the post or set it to null to delete it.
/// <br><br>
/// See <a href="https://github.com/shouya/rss-funnel/wiki/JavaScript-API" target="_blank">JavaScript API</a>.
/// <br><br>
/// Example: <code>modify_post: post.title += " (modified)";</code>
pub struct ModifyPostConfig {
  pub code: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(transparent)]
/// JavaScript code for for editing feed. Modify `feed` variable to update the feed.
/// <br><br>
/// See <a href="https://github.com/shouya/rss-funnel/wiki/JavaScript-API" target="_blank">JavaScript API</a>.
/// <br><br>
/// Example: <code>modify_feed: feed.title.value = "Modified Feed";</code>
pub struct ModifyFeedConfig {
  pub code: String,
}

pub struct JsFilter {
  runtime: Runtime,
}

const MODIFY_POSTS_CODE: &str = r"
  async function modify_posts(feed) {
    const posts = feed.items || feed.entries || [];
    if (modify_post[Symbol.toStringTag] === 'AsyncFunction') {
      const modify_post_with_exception_handled = async function(post) {
        try {
          return await modify_post(feed, post);
        } catch (e) {
          console.error(e);
          return post;
        }
      };
      return await Promise.all(posts.map(modify_post_with_exception_handled));
    } else {
      const modify_post_with_exception_handled = function(post) {
        try {
          return modify_post(feed, post);
        } catch (e) {
          console.error(e);
          return post;
        }
      };
      return posts.map(modify_post_with_exception_handled);
    }
  }
";

#[async_trait::async_trait]
impl FeedFilterConfig for JsConfig {
  type Filter = JsFilter;

  async fn build(self, env: &super::EndpointEnv) -> Result<Self::Filter> {
    let runtime = Runtime::from_config(env.js_config()).await?;
    runtime.set_http_client(env.client()).await?;
    let () = runtime.eval(&self.code).await?;
    let () = runtime.eval(MODIFY_POSTS_CODE).await?;
    Ok(Self::Filter { runtime })
  }
}

#[async_trait::async_trait]
impl FeedFilterConfig for ModifyPostConfig {
  type Filter = JsFilter;

  async fn build(self, env: &super::EndpointEnv) -> Result<Self::Filter> {
    let code = format!(
      "async function modify_post(feed, post) {{
        const retval = await (async function(){{ {} }})();
        if (retval === null) return null;
        return post;
      }}",
      self.code
    );
    JsConfig { code }.build(env).await
  }
}

#[async_trait::async_trait]
impl FeedFilterConfig for ModifyFeedConfig {
  type Filter = JsFilter;

  async fn build(self, env: &super::EndpointEnv) -> Result<Self::Filter> {
    let code = format!(
      "async function modify_feed(feed) {{
         await (async function(){{ {}; }})();
         return feed;
       }}",
      self.code
    );
    JsConfig { code }.build(env).await
  }
}

impl JsFilter {
  async fn modify_feed(&self, feed: &mut Feed) -> Result<()> {
    use either::Either::{Left, Right};
    use rquickjs::Undefined;

    if !self.runtime.fn_exists("modify_feed").await {
      return Ok(());
    }

    let args = (AsJson(&*feed),);

    match self.runtime.call_fn("modify_feed", args).await? {
      Left(Undefined) => {
        anyhow::bail!("modify_feed must return the modified feed");
      }
      Right(AsJson(updated_feed)) => {
        *feed = updated_feed;
      }
    }

    Ok(())
  }

  async fn modify_posts(&self, feed: &mut Feed) -> Result<()> {
    use either::Either::{Left, Right};
    use rquickjs::{Null, Undefined};

    if !self.runtime.fn_exists("modify_post").await {
      return Ok(());
    }

    let mut posts: Vec<Either<AsJson<serde_json::Value>, Null>> = Vec::new();

    let args = (AsJson(&*feed),);

    match self.runtime.call_fn("modify_posts", args).await? {
      Left(Left(Null)) => {
        // returning null means the post should be removed
      }
      Left(Right(Undefined)) => {
        anyhow::bail!("modify_post must return the modified post or null");
      }
      Right(returned_posts) => {
        posts = returned_posts;
      }
    }

    // A post has the format of its feed, so JS posts carry no format tag.
    let format = feed.format();
    let mut decoded = Vec::with_capacity(posts.len());
    for post in posts {
      let Left(AsJson(value)) = post else {
        continue;
      };
      decoded.push(Post::from_json(format, value)?);
    }

    feed.set_posts(decoded);
    Ok(())
  }
}

#[async_trait::async_trait]
impl FeedFilter for JsFilter {
  async fn run(&self, ctx: &mut FilterContext, mut feed: Feed) -> Result<Feed> {
    self.modify_feed(&mut feed).await?;
    self.modify_posts(&mut feed).await?;

    for log in self.runtime.extract_console_logs().await {
      ctx.log(log);
    }

    Ok(feed)
  }
}

#[cfg(test)]
mod tests {
  use crate::test_utils::fetch_endpoint;

  #[tokio::test]
  async fn test_parse_js_config() {
    let config = r#"
      !endpoint
      path: /feed.xml
      source: fixture:///youtube.xml
      filters:
        - js: |
            function modify_feed(feed) {
              feed.title.value = "Modified Feed";
              return feed;
            }

            function modify_post(feed, post) {
              post.title.value += " (modified)";
              return post;
            }
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    assert_eq!(feed.title(), "Modified Feed");

    let posts = feed.take_posts();
    assert!(!posts.is_empty());
    for post in posts {
      assert!(post.title().unwrap().ends_with(" (modified)"));
    }
  }

  #[tokio::test]
  async fn test_modify_post_filter() {
    let config = r#"
      !endpoint
      path: /feed.xml
      source: fixture:///youtube.xml
      filters:
        - modify_post: post.title.value += " (modified)";
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    let posts = feed.take_posts();
    assert!(!posts.is_empty());
    for post in posts {
      assert!(post.title().unwrap().ends_with(" (modified)"));
    }
  }

  #[tokio::test]
  async fn test_modify_feed_filter() {
    let config = r#"
      !endpoint
      path: /feed.xml
      source: fixture:///youtube.xml
      filters:
        - modify_feed: feed.title.value = "Modified Feed";
    "#;

    let feed = fetch_endpoint(config, "").await;
    assert_eq!(feed.title(), "Modified Feed");
  }

  #[tokio::test]
  async fn test_modify_post_with_ext() {
    let config = r#"
      !endpoint
      path: /feed.xml
      source: fixture:///atareao.xml
      filters:
        - modify_post: post.author = post.dublin_core_ext.creators[0] + ' (modified)';
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    let posts = feed.take_posts();
    assert!(!posts.is_empty());
    for post in posts {
      let author = post.author().unwrap();
      assert!(author.ends_with(" (modified)"));
      assert!(author.starts_with("atareao"));
    }
  }

  #[tokio::test]
  async fn test_json_feed_in_js() {
    let config = r#"
      !endpoint
      path: /feed.json
      source: fixture:///json_feed.json?content_type=application/feed+json
      filters:
        - modify_feed: feed.title = feed.format + " " + feed.version;
        - modify_post: post.title += " (modified)";
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    assert_eq!(feed.title(), "json_feed https://jsonfeed.org/version/1.1");

    let posts = feed.take_posts();
    assert_eq!(posts.len(), 2);
    for post in posts {
      assert!(post.title().unwrap().ends_with(" (modified)"));
    }
  }

  #[tokio::test]
  #[should_panic(expected = "status.is_success()")]
  async fn test_js_feed_without_format_tag_fails() {
    let config = r#"
      !endpoint
      path: /feed.json
      source: fixture:///json_feed.json?content_type=application/feed+json
      filters:
        - js: |
            function modify_feed(feed) {
              return { title: "untagged", version: "x", items: [] };
            }
    "#;

    fetch_endpoint(config, "").await;
  }
}
