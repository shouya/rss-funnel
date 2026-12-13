use std::{
  borrow::Cow,
  convert::Infallible,
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

use axum::{
  Extension, Form,
  extract::FromRequestParts,
  response::{IntoResponse, Redirect, Response},
};
use axum_extra::extract::{
  CookieJar,
  cookie::{Cookie, SameSite},
};
use http::{StatusCode, request::Parts};
use maud::{DOCTYPE, PreEscaped, html};

use super::session::{SESSION_TTL, SessionSigner};

use crate::{
  server::feed_service::FeedService,
  util::{app_base_from_env, relative_path},
};

const SESSION_COOKIE_NAME: &str = "session_id";
const MAX_FAILED_LOGINS: usize = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(5 * 60);

// Global because there is one account: the limit protects its password, not a client.
#[derive(Clone, Default)]
pub struct LoginRateLimiter {
  failures: Arc<Mutex<Vec<Instant>>>,
}

impl LoginRateLimiter {
  fn is_limited(&self, now: Instant) -> bool {
    let mut failures = self.failures.lock().unwrap();
    failures.retain(|t| now.saturating_duration_since(*t) < LOGIN_WINDOW);
    failures.len() >= MAX_FAILED_LOGINS
  }

  fn record_failure(&self, now: Instant) {
    self.failures.lock().unwrap().push(now);
  }

  fn reset(&self) {
    self.failures.lock().unwrap().clear();
  }
}

fn cookie_is_secure() -> bool {
  app_base_from_env()
    .as_ref()
    .is_some_and(|url| url.scheme() == "https")
}

// Put this in request context
pub struct Auth;

pub async fn handle_login_page() -> impl IntoResponse {
  html! {
    (DOCTYPE);
    head {
      title { "Login - RSS Funnel" }
      meta charset="utf-8";
      (super::favicon());
      (super::header_libs_fragment());
      style { (PreEscaped(inline_styles())) }
      script { (PreEscaped(inline_scripts())) }
    }

    body onload="setErrorMessage()" {
      p #message .hidden {}

      form method="post" {
        input type="text" name="username" placeholder="Username";
        input type="password" name="password" placeholder="Password";
        button type="submit" { "Login" }
      }
      footer {
        p {
          "Powered by ";
          a href="https://github.com/shouya/rss-funnel" { "RSS Funnel" }
        }
      }
    }
  }
}

impl<S: Send + Sync> FromRequestParts<S> for Auth {
  type Rejection = Response;

  async fn from_request_parts(
    parts: &mut Parts,
    state: &S,
  ) -> Result<Self, Self::Rejection> {
    let feed_service: Extension<FeedService> =
      Extension::from_request_parts(parts, state)
        .await
        .map_err(axum::response::IntoResponse::into_response)?;

    let Extension(signer): Extension<SessionSigner> =
      Extension::from_request_parts(parts, state)
        .await
        .map_err(axum::response::IntoResponse::into_response)?;

    let root_config = feed_service.root_config().await;
    let Some(auth) = &root_config.auth else {
      return Err(
        (StatusCode::NOT_FOUND, "Endpoint not found").into_response(),
      );
    };

    let cookie_jar = CookieJar::from_request_parts(parts, state)
      .await
      .map_err(axum::response::IntoResponse::into_response)?;

    let token = cookie_jar
      .get(SESSION_COOKIE_NAME)
      .ok_or_else(redir_login)?
      .value();

    if !signer.verify(auth, token) {
      return Err(redir_login());
    }

    Ok(Auth)
  }
}

impl<S: Send + Sync> axum::extract::OptionalFromRequestParts<S> for Auth {
  type Rejection = Infallible;

  async fn from_request_parts(
    parts: &mut Parts,
    state: &S,
  ) -> Result<Option<Self>, Self::Rejection> {
    let auth = <Auth as FromRequestParts<S>>::from_request_parts(parts, state);
    Ok(auth.await.ok())
  }
}

fn redir_login() -> Response {
  let login_path = relative_path("login?login_required=1");
  Redirect::to(&login_path).into_response()
}

fn session_cookie(token: String) -> Cookie<'static> {
  Cookie::build((SESSION_COOKIE_NAME, token))
    .path(relative_path(""))
    .http_only(true)
    .same_site(SameSite::Lax)
    .secure(cookie_is_secure())
    .max_age(cookie::time::Duration::seconds(SESSION_TTL.as_secs() as i64))
    .build()
}

fn session_cookie_removal() -> Cookie<'static> {
  let mut cookie = Cookie::build((SESSION_COOKIE_NAME, ""))
    .path(relative_path(""))
    .http_only(true)
    .same_site(SameSite::Lax)
    .secure(cookie_is_secure())
    .build();
  cookie.make_removal();
  cookie
}

pub async fn handle_logout(
  _: Auth,
  cookie_jar: CookieJar,
  Extension(signer): Extension<SessionSigner>,
) -> impl IntoResponse {
  signer.revoke_all();
  let cookie_jar = cookie_jar.add(session_cookie_removal());
  let login_path = relative_path("login?logged_out=1");
  (cookie_jar, Redirect::to(&login_path)).into_response()
}

#[derive(serde::Deserialize)]
pub struct HandleLoginParams {
  username: String,
  password: String,
}

pub async fn handle_login(
  cookie_jar: CookieJar,
  Extension(feed_service): Extension<FeedService>,
  Extension(signer): Extension<SessionSigner>,
  Extension(rate_limiter): Extension<LoginRateLimiter>,
  Form(params): Form<HandleLoginParams>,
) -> Response {
  let now = Instant::now();
  if rate_limiter.is_limited(now) {
    return (
      StatusCode::TOO_MANY_REQUESTS,
      "Too many login attempts. Please try again later.",
    )
      .into_response();
  }

  let root_config = feed_service.root_config().await;
  let valid_auth = root_config
    .auth
    .as_ref()
    .filter(|auth| auth.matches(&params.username, &params.password));

  if let Some(auth) = valid_auth {
    rate_limiter.reset();
    let cookie_jar = cookie_jar.add(session_cookie(signer.issue(auth)));
    let home_path = relative_path("endpoints");
    (cookie_jar, Redirect::to(&home_path)).into_response()
  } else {
    rate_limiter.record_failure(now);
    let cookie_jar = cookie_jar.add(session_cookie_removal());
    let login_path = relative_path("login?bad_auth=1");
    (cookie_jar, Redirect::to(&login_path)).into_response()
  }
}

fn inline_styles() -> Cow<'static, str> {
  super::Asset::get_content("login.css")
}

fn inline_scripts() -> Cow<'static, str> {
  super::Asset::get_content("login.js")
}
