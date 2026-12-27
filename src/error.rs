use http::StatusCode;

pub use anyhow::Result;

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct ConfigError(#[from] pub anyhow::Error);

#[derive(Debug, thiserror::Error)]
pub enum JsError {
  #[error("{0}")]
  Message(String),

  #[error("JS exception: {0}")]
  Exception(crate::js::Exception),

  #[error("JS execution exceeded the timeout of {0:?}")]
  Timeout(std::time::Duration),

  #[error(transparent)]
  Error(#[from] rquickjs::Error),
}

pub type JsResult<T> = std::result::Result<T, JsError>;

#[derive(Debug, thiserror::Error)]
#[error("Error in endpoint {0}")]
pub struct InEndpoint<T: AsRef<str>>(pub T);

#[derive(Debug, thiserror::Error)]
#[error("error in filter config for {1} ({0}th place)")]
pub struct InFilterConfig<T: AsRef<str>>(pub usize, pub T);

#[derive(Debug, thiserror::Error)]
#[error("error running {}th filter", self.0 + 1)]
pub struct InFilter(pub usize);

#[derive(Debug, thiserror::Error)]
#[error("error fetching source: {0}")]
pub struct InSource<T>(pub T);

// Marker types for HTTP status code mapping
#[derive(Debug, thiserror::Error)]
#[error("HTTP status error {0} (url: {1})")]
pub struct HttpStatusError(pub reqwest::StatusCode, pub url::Url);

#[derive(Debug, thiserror::Error)]
#[error(
  "source parameter {placeholder} failed to match validation: {validation} (input: {input})"
)]
pub struct SourceTemplateValidation {
  pub placeholder: String,
  pub validation: String,
  pub input: String,
}

#[derive(Debug, thiserror::Error)]
#[error("source template placeholder unspecified: {0}")]
pub struct MissingSourceTemplatePlaceholder(pub String);

#[derive(Debug, thiserror::Error)]
pub enum OnTheFlyRejected {
  #[error("filter not allowed on the fly: {0}")]
  FilterNotAllowed(&'static str),
  #[error("too many on-the-fly filters: {0} (max {1})")]
  TooManyFilters(usize, usize),
  #[error("invalid on-the-fly filter: {param}")]
  InvalidParam {
    param: String,
    #[source]
    source: anyhow::Error,
  },
  #[error("failed to build on-the-fly filters")]
  InvalidPipeline(#[source] anyhow::Error),
}

#[derive(Debug, thiserror::Error)]
#[error("source URL unspecified for dynamic source")]
pub struct DynamicSourceUnspecified;

#[derive(Debug, thiserror::Error)]
#[error(
  "RSS_FUNNEL_APP_BASE must be set when using internal image_proxy (see https://github.com/shouya/rss-funnel/wiki/App-base)"
)]
pub struct AppBaseNotSet;

pub fn into_http(e: anyhow::Error) -> (StatusCode, String) {
  for cause in e.chain() {
    if cause.downcast_ref::<SourceTemplateValidation>().is_some()
      || cause
        .downcast_ref::<MissingSourceTemplatePlaceholder>()
        .is_some()
      || cause.downcast_ref::<OnTheFlyRejected>().is_some()
    {
      return (StatusCode::BAD_REQUEST, format!("{e:?}"));
    }
  }

  (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:?}"))
}
