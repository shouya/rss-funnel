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
pub(super) use session::SessionSigner;
use login::LoginRateLimiter;
use maud::{Markup, html};

use crate::util::relative_path;

use super::{DebugOptions, EndpointArgs, feed_service::FeedService};

#[derive(rust_embed::RustEmbed)]
#[folder = "static/"]
#[include = "*.js"]
#[include = "*.css"]
struct Asset;

impl Asset {
  fn get_content(name: &str) -> Cow<'static, str> {
    let file = <Asset as rust_embed::RustEmbed>::get(name).unwrap();
    match file.data {
      Cow::Borrowed(data) => String::from_utf8_lossy(data),
      Cow::Owned(data) => String::from_utf8_lossy(&data).into_owned().into(),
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
) -> Markup {
  let root_config = service.root_config().await;
  list::render_endpoint_list_page(&root_config, None)
}

async fn handle_endpoint_list_reload(
  _: Auth,
  Extension(service): Extension<FeedService>,
) -> Markup {
  let reload_message = reload_flash_message(&service).await;
  let root_config = service.root_config().await;
  list::render_endpoint_list_page(&root_config, reload_message)
}

async fn handle_endpoint(
  _: Auth,
  Path(path): Path<String>,
  Extension(service): Extension<FeedService>,
  RawQuery(query): RawQuery,
) -> Result<Markup, Response> {
  let query = query.unwrap_or_default();
  render_endpoint(&service, path, &query, None).await
}

async fn handle_endpoint_reload(
  _: Auth,
  Path(path): Path<String>,
  Extension(service): Extension<FeedService>,
  body: String,
) -> Result<Markup, Response> {
  let reload_message = reload_flash_message(&service).await;
  render_endpoint(&service, path, &body, reload_message).await
}

async fn render_endpoint(
  service: &FeedService,
  path: String,
  query: &str,
  reload_message: Option<(&str, String)>,
) -> Result<Markup, Response> {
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

fn header_libs_fragment() -> Markup {
  html! {
    script
      src="https://unpkg.com/htmx.org@2.0.1/dist/htmx.min.js"
      referrerpolicy="no-referrer" {}
  }
}

fn favicon() -> Markup {
  html! {
    link
      rel="icon"
      type="image/svg+xml"
      href="data:image/svg+xml,%3Csvg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"-45 -50 140 140\"%3E%3Ccircle cx=\"306.7\" cy=\"343.7\" r=\"11.4\" fill=\"%23ff7b00\" transform=\"translate(-282 -331)\"/%3E%3Cpath fill=\"none\" stroke=\"%23ff7b00\" stroke-width=\"15\" d=\"M-3 16a29 29 0 1 1 56 0\"/%3E%3Cpath fill=\"none\" stroke=\"%23ff7b00\" stroke-width=\"15\" d=\"M-23 18a49 49 0 1 1 96-1\"/%3E%3Cpath fill=\"%23ff7b00\" d=\"m-24 29 98-1-1 10-40 28 1 19H17l1-20-42-27z\"/%3E%3C/svg%3E%0A";
  }
}

fn sprite(icon: &str) -> Markup {
  let sprite_path = relative_path("sprite.svg");
  html! {
    svg class="icon" xmlns="http://www.w3.org/2000/svg" width="20" height="20" {
      use xlink:href=(format!("{sprite_path}#{icon}"));
    }
  }
}

fn common_styles() -> Cow<'static, str> {
  Asset::get_content("common.css")
}
