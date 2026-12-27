mod endpoint;
mod list;
mod login;
mod session;

use std::borrow::Cow;

use axum::{
  Extension, Router,
  extract::{Path, RawQuery, Request},
  middleware::{self, Next},
  response::{IntoResponse, Response},
  routing,
};
use http::StatusCode;
pub(super) use login::Auth;
use login::LoginRateLimiter;
use maud::{Html, html};
pub(super) use session::SessionSigner;

use crate::util::relative_path;

use super::{DebugOptions, EndpointArgs, feed_service::FeedService};

#[derive(rust_embed::RustEmbed)]
#[folder = "static/"]
#[include = "*.js"]
#[include = "*.css"]
#[exclude = "vendor/*"]
struct Asset;

impl Asset {
  // XSS-SAFETY: embedded assets come from this repo, never from user input.
  fn get_html(name: &str) -> Html {
    let file = <Asset as rust_embed::RustEmbed>::get(name).unwrap();
    let Cow::Borrowed(data) = file.data else {
      return Html::from_already_escaped(
        String::from_utf8_lossy(&file.data).into_owned(),
      );
    };
    match String::from_utf8_lossy(data) {
      Cow::Borrowed(text) => Html::from_already_escaped_const(text),
      Cow::Owned(text) => Html::from_already_escaped(text),
    }
  }
}

pub fn router() -> Router {
  Router::new()
    .route(
      "/login",
      routing::get(login::handle_login_page).post(login::handle_login),
    )
    .route("/logout", routing::post(login::handle_logout))
    // requires login
    .route(
      "/endpoints",
      routing::get(handle_endpoint_list).post(handle_endpoint_list_reload),
    )
    .route(
      "/endpoint/{*path}",
      routing::get(handle_endpoint).post(handle_endpoint_reload),
    )
    .route("/sprite.svg", routing::get(handle_sprite))
    .route("/vendor/{name}", routing::get(handle_vendor))
    .layer(Extension(LoginRateLimiter::default()))
    .layer(middleware::from_fn(require_auth_configured))
}

async fn require_auth_configured(
  Extension(service): Extension<FeedService>,
  request: Request,
  next: Next,
) -> Response {
  if !service.has_auth().await {
    return (StatusCode::NOT_FOUND, "Endpoint not found").into_response();
  }

  next.run(request).await
}

async fn handle_sprite() -> impl IntoResponse {
  let svg = include_str!("../../static/sprite.svg");
  (StatusCode::OK, [("Content-Type", "image/svg+xml")], svg)
}

macro_rules! vendor_files {
  ($($name:literal => $content_type:expr),* $(,)?) => {
    &[$(($name, $content_type, include_str!(concat!("../../static/vendor/", $name)))),*]
  };
}

// Version-named, so a client may cache them for good.
const VENDOR_FILES: &[(&str, &str, &str)] = vendor_files![
  "htmx-2.0.11.min.js" => "text/javascript",
  "prism-1.30.0-core.min.js" => "text/javascript",
  "prism-1.30.0-markup.min.js" => "text/javascript",
  "prism-1.30.0-yaml.min.js" => "text/javascript",
  "prism-1.30.0-json.min.js" => "text/javascript",
  "prism-1.30.0.min.css" => "text/css",
];

async fn handle_vendor(Path(name): Path<String>) -> Response {
  for (file, content_type, body) in VENDOR_FILES {
    if *file != name {
      continue;
    }
    let headers = [
      ("Content-Type", *content_type),
      ("Cache-Control", "public, max-age=31536000, immutable"),
      ("X-Content-Type-Options", "nosniff"),
    ];
    return (StatusCode::OK, headers, *body).into_response();
  }
  StatusCode::NOT_FOUND.into_response()
}

fn vendor_script(name: &str) -> Html {
  html! {
    script src=(relative_path(&format!("vendor/{name}"))) {}
  }
}

async fn reload_flash_message(
  service: &FeedService,
) -> Option<(&'static str, String)> {
  if service.reload().await {
    Some(("success", "Config reloaded.".to_owned()))
  } else {
    service.with_error(|e| ("error", e.to_string())).await
  }
}

async fn handle_endpoint_list(
  _: Auth,
  Extension(service): Extension<FeedService>,
) -> Html {
  let root_config = service.root_config().await;
  list::render_endpoint_list_page(&root_config, None)
}

async fn handle_endpoint_list_reload(
  _: Auth,
  Extension(service): Extension<FeedService>,
) -> Html {
  let reload_message = reload_flash_message(&service).await;
  let root_config = service.root_config().await;
  list::render_endpoint_list_page(&root_config, reload_message)
}

async fn handle_endpoint(
  _: Auth,
  Path(path): Path<String>,
  Extension(service): Extension<FeedService>,
  RawQuery(query): RawQuery,
) -> Result<Html, Response> {
  let query = query.unwrap_or_default();
  render_endpoint(&service, path, &query, None).await
}

async fn handle_endpoint_reload(
  _: Auth,
  Path(path): Path<String>,
  Extension(service): Extension<FeedService>,
  body: String,
) -> Result<Html, Response> {
  let reload_message = reload_flash_message(&service).await;
  render_endpoint(&service, path, &body, reload_message).await
}

async fn render_endpoint(
  service: &FeedService,
  path: String,
  query: &str,
  reload_message: Option<(&str, String)>,
) -> Result<Html, Response> {
  let args = EndpointArgs::from_query(query).unwrap_or_default();
  let debug = DebugOptions::from_query(query).unwrap_or_default();
  let path = path.trim_start_matches('/').to_owned();
  let endpoint = service.get_endpoint(&path).await.ok_or_else(|| {
    (StatusCode::NOT_FOUND, format!("Endpoint {path} not found"))
      .into_response()
  })?;

  let page = endpoint::render_endpoint_page(
    endpoint,
    path,
    service.endpoint_prefix(),
    args,
    &debug,
    reload_message,
  )
  .await;

  Ok(page)
}

fn header_libs_fragment() -> Html {
  vendor_script("htmx-2.0.11.min.js")
}

fn favicon() -> Html {
  html! {
    link
      rel="icon"
      type="image/svg+xml"
      href="data:image/svg+xml,%3Csvg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"-45 -50 140 140\"%3E%3Ccircle cx=\"306.7\" cy=\"343.7\" r=\"11.4\" fill=\"%23ff7b00\" transform=\"translate(-282 -331)\"/%3E%3Cpath fill=\"none\" stroke=\"%23ff7b00\" stroke-width=\"15\" d=\"M-3 16a29 29 0 1 1 56 0\"/%3E%3Cpath fill=\"none\" stroke=\"%23ff7b00\" stroke-width=\"15\" d=\"M-23 18a49 49 0 1 1 96-1\"/%3E%3Cpath fill=\"%23ff7b00\" d=\"m-24 29 98-1-1 10-40 28 1 19H17l1-20-42-27z\"/%3E%3C/svg%3E%0A";
  }
}

fn sprite(icon: &str) -> Html {
  let sprite_path = relative_path("sprite.svg");
  html! {
    svg class="icon" xmlns="http://www.w3.org/2000/svg" width="20" height="20" {
      use xlink:href=(format!("{sprite_path}#{icon}"));
    }
  }
}

fn common_styles() -> Html {
  Asset::get_html("common.css")
}

#[cfg(test)]
mod test {
  use axum::{extract::Path, http::StatusCode};

  use super::handle_vendor;

  #[tokio::test]
  async fn vendor_serves_listed_files_only() {
    let ok = handle_vendor(Path("htmx-2.0.11.min.js".to_string())).await;
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(ok.headers()["content-type"], "text/javascript");
    for name in ["../Cargo.toml", "common.js", "htmx.min.js"] {
      let res = handle_vendor(Path(name.to_string())).await;
      assert_eq!(res.status(), StatusCode::NOT_FOUND, "{name}");
    }
  }
}
