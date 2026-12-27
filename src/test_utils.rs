use std::{any::Any, str::FromStr};

use http::Request;
use mime::Mime;
use serde::Serialize;
use tower::Service;

use crate::{
  cli::RootConfig,
  feed::Feed,
  filter::{FeedFilterConfig, FilterConfig},
  server::{EndpointConfig, FeedService},
};

pub fn assert_filter_parse<T>(config: &str, expected: T)
where
  T: FeedFilterConfig + Serialize + 'static,
{
  let parsed: Box<dyn Any> =
    FilterConfig::parse_yaml_variant(config).expect("failed to parse config");

  let actual: Box<T> = parsed
    .downcast()
    .expect("not a filter config of the expected type");

  let actual_serialized = serde_json::to_string(&actual).unwrap();
  let expected_serialized = serde_json::to_string(&expected).unwrap();

  // we must compare the serialized versions because FeedFilterConfig
  // may not be PartialEq. (e.g. Regex is not PartialEq)
  assert_eq!(actual_serialized, expected_serialized);
}

const VALID_CONTENT_TYPES: [&str; 5] = [
  "application/xml",
  "text/xml",
  "application/rss+xml",
  "application/atom+xml",
  "application/feed+json",
];

pub async fn fetch_endpoint(config: &str, query: &str) -> Feed {
  let endpoint_config =
    EndpointConfig::parse_yaml(config).expect("failed to parse config");
  let path = endpoint_config.path_sans_slash().to_owned();
  let root_config = RootConfig {
    endpoints: vec![endpoint_config],
    ..Default::default()
  };
  let feed_service = FeedService::from_config(root_config)
    .await
    .expect("failed to create service");
  let mut endpoint_service = feed_service
    .get_endpoint(&path)
    .await
    .expect("endpoint not found");

  let http_req = Request::get(format!("/endpoint?{query}"))
    .body(axum::body::Body::empty())
    .expect("failed to build request");

  let http_resp = endpoint_service
    .call(http_req)
    .await
    .expect("failed to call service");

  if !http_resp.status().is_success() {
    let status = http_resp.status();
    let body = axum::body::to_bytes(http_resp.into_body(), usize::MAX)
      .await
      .unwrap();
    println!(
      "failed to fetch endpoint: {}",
      std::str::from_utf8(&body).unwrap()
    );
    assert!(status.is_success());
    unreachable!();
  }

  assert!(http_resp.headers().get("content-type").is_some());
  let mime =
    Mime::from_str(http_resp.headers()["content-type"].to_str().unwrap())
      .expect("failed to parse content-type header");
  assert!(VALID_CONTENT_TYPES.contains(&mime.essence_str()));

  let body = axum::body::to_bytes(http_resp.into_body(), usize::MAX)
    .await
    .expect("failed to read body");

  Feed::from_unlabeled_content(&body).expect("failed to parse feed")
}
