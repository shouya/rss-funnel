use axum::body::Body;
use http::{HeaderMap, header::AUTHORIZATION, uri::PathAndQuery};
use serde::{Deserialize, Serialize};
use url::form_urlencoded;

use crate::secret::Secret;

type Request = http::Request<Body>;

const TOKEN_PARAM: &str = "token";

// Guards the HTTP edge only. In-process dispatch never consults it.
#[derive(
  Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize,
)]
#[serde(try_from = "AccessFields", into = "AccessFields")]
pub enum Access {
  #[default]
  Public,
  Token(Secret),
  Internal,
}

#[derive(Serialize, Deserialize, Default)]
struct AccessFields {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  token: Option<Secret>,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  internal: bool,
}

impl TryFrom<AccessFields> for Access {
  type Error = &'static str;

  fn try_from(fields: AccessFields) -> Result<Self, Self::Error> {
    match fields {
      AccessFields {
        token: Some(_),
        internal: true,
      } => {
        Err("an internal endpoint has no HTTP callers, so it takes no token")
      }
      AccessFields {
        token: Some(token),
        internal: false,
      } if token.expose().is_empty() => Err("token must not be empty"),
      AccessFields {
        token: Some(token),
        internal: false,
      } => Ok(Self::Token(token)),
      AccessFields {
        token: None,
        internal: true,
      } => Ok(Self::Internal),
      AccessFields {
        token: None,
        internal: false,
      } => Ok(Self::Public),
    }
  }
}

impl From<Access> for AccessFields {
  fn from(access: Access) -> Self {
    match access {
      Access::Public => Self::default(),
      Access::Token(token) => Self {
        token: Some(token),
        internal: false,
      },
      Access::Internal => Self {
        token: None,
        internal: true,
      },
    }
  }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
  NotFound,
  Unauthorized,
}

impl Access {
  // The token is a credential of the HTTP edge, so it never reaches the pipeline.
  pub fn admit(&self, req: Request, is_admin: bool) -> Result<Request, Denied> {
    let token = match self {
      Self::Public => return Ok(req),
      Self::Internal => return Err(Denied::NotFound),
      Self::Token(token) => token,
    };

    let (query_token, req) = take_query_token(req);
    if is_admin {
      return Ok(req);
    }

    let mut presented = header_tokens(req.headers());
    presented.extend(query_token);
    if !presented.iter().any(|p| token.matches(p)) {
      return Err(Denied::Unauthorized);
    }
    Ok(req)
  }
}

// Readers put the token in different Basic auth slots, so every slot counts.
fn header_tokens(headers: &HeaderMap) -> Vec<String> {
  let value = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
  let Some((scheme, credentials)) = value.and_then(|v| v.split_once(' '))
  else {
    return Vec::new();
  };
  let credentials = credentials.trim();
  if scheme.eq_ignore_ascii_case("bearer") {
    return vec![credentials.to_owned()];
  }
  if !scheme.eq_ignore_ascii_case("basic") {
    return Vec::new();
  }

  let Some(decoded) = decode_basic(credentials) else {
    return Vec::new();
  };
  let mut tokens = Vec::new();
  if let Some((user, pass)) = decoded.split_once(':') {
    tokens.push(user.to_owned());
    tokens.push(pass.to_owned());
  }
  tokens.push(decoded);
  tokens
}

fn decode_basic(credentials: &str) -> Option<String> {
  use base64::{Engine, engine::general_purpose::STANDARD};
  let bytes = STANDARD.decode(credentials).ok()?;
  String::from_utf8(bytes).ok()
}

// Keeps the other params verbatim, because on-the-fly filters read the raw query.
fn take_query_token(req: Request) -> (Option<String>, Request) {
  let Some(query) = req.uri().query() else {
    return (None, req);
  };

  let mut token = None;
  let mut kept = Vec::new();
  for param in query.split('&') {
    let Some((key, value)) = form_urlencoded::parse(param.as_bytes()).next()
    else {
      continue;
    };
    if key == TOKEN_PARAM {
      token = Some(value.into_owned());
      continue;
    }
    kept.push(param);
  }

  let path = req.uri().path();
  let path_and_query = if kept.is_empty() {
    path.to_owned()
  } else {
    format!("{path}?{}", kept.join("&"))
  };
  let (mut parts, body) = req.into_parts();
  let mut uri_parts = parts.uri.into_parts();
  uri_parts.path_and_query = PathAndQuery::try_from(path_and_query).ok();
  parts.uri = http::Uri::from_parts(uri_parts).expect("only the query changed");
  (token, Request::from_parts(parts, body))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn access(yaml: &str) -> Result<Access, serde_saphyr::Error> {
    serde_saphyr::from_str(yaml)
  }

  fn req(uri: &str) -> Request {
    http::Request::builder()
      .uri(uri)
      .body(Body::empty())
      .unwrap()
  }

  #[test]
  fn fields_map_to_one_access() {
    assert_eq!(access("{}").unwrap(), Access::Public);
    assert_eq!(access("internal: true").unwrap(), Access::Internal);
    assert_eq!(
      access("token: abc").unwrap(),
      Access::Token(Secret::literal("abc"))
    );
    assert!(access("token: abc\ninternal: true").is_err());
    assert!(access("token: ''").is_err());

    let yaml = serde_saphyr::to_string(&Access::Token(Secret::literal("abc")));
    assert_eq!(yaml.unwrap(), "token: <redacted>\n");
  }

  #[test]
  fn token_comes_from_query_or_bearer_and_leaves_the_query() {
    let access = Access::Token(Secret::literal("abc"));

    let admitted = access.admit(req("/a.xml?x=1&token=abc&y=%20"), false);
    assert_eq!(admitted.unwrap().uri(), "/a.xml?x=1&y=%20");

    let bearer = http::Request::builder()
      .uri("/a.xml")
      .header("authorization", "Bearer abc")
      .body(Body::empty())
      .unwrap();
    assert!(access.admit(bearer, false).is_ok());

    // base64 of "abc:", ":abc", "reader:abc", and "abc:x".
    for basic in [
      "Basic YWJjOg==",
      "Basic OmFiYw==",
      "Basic cmVhZGVyOmFiYw==",
      "basic YWJjOng=",
    ] {
      let req = http::Request::builder()
        .uri("/a.xml")
        .header("authorization", basic)
        .body(Body::empty())
        .unwrap();
      assert!(access.admit(req, false).is_ok(), "{basic}");
    }
    // "eDp5" is base64 of "x:y". A raw token is not Basic credentials.
    for basic in ["Basic eDp5", "Basic abc"] {
      let req = http::Request::builder()
        .uri("/a.xml")
        .header("authorization", basic)
        .body(Body::empty())
        .unwrap();
      let denied = access.admit(req, false).unwrap_err();
      assert_eq!(denied, Denied::Unauthorized, "{basic}");
    }

    for uri in ["/a.xml", "/a.xml?token=wrong", "/a.xml?token="] {
      let denied = access.admit(req(uri), false).unwrap_err();
      assert_eq!(denied, Denied::Unauthorized, "{uri}");
    }
  }

  #[test]
  fn admin_needs_no_token_and_internal_is_never_served() {
    let access = Access::Token(Secret::literal("abc"));
    let admitted = access.admit(req("/a.xml?token=wrong"), true).unwrap();
    assert_eq!(admitted.uri(), "/a.xml");

    let denied = Access::Internal.admit(req("/a.xml"), true).unwrap_err();
    assert_eq!(denied, Denied::NotFound);
  }
}
