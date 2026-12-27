use std::{
  fmt,
  hash::{Hash, Hasher},
};

use serde::{
  Deserialize, Deserializer, Serialize, Serializer,
  de::{self, MapAccess, Visitor},
  ser::SerializeMap,
};

const REDACTED: &str = "<redacted>";

/// A config value the server uses but never shows. Serialize and Debug
/// print where the value comes from, never the value.
#[derive(Clone)]
pub struct Secret {
  value: String,
  source: Source,
}

#[derive(Clone, Debug)]
enum Source {
  Literal,
  Env(String),
}

impl Secret {
  pub fn literal(value: impl Into<String>) -> Self {
    let value = value.into();
    Self {
      value,
      source: Source::Literal,
    }
  }

  fn from_env(name: String) -> Result<Self, String> {
    let Ok(value) = std::env::var(&name) else {
      return Err(format!("environment variable {name} is not set"));
    };
    let source = Source::Env(name);
    Ok(Self { value, source })
  }

  pub fn expose(&self) -> &str {
    &self.value
  }

  pub fn matches(&self, candidate: &str) -> bool {
    ct_eq(&self.value, candidate)
  }
}

pub fn ct_eq(a: &str, b: &str) -> bool {
  blake3::hash(a.as_bytes()) == blake3::hash(b.as_bytes())
}

// Identity is the value: two sources of one value build the same client.
impl PartialEq for Secret {
  fn eq(&self, other: &Self) -> bool {
    self.value == other.value
  }
}

impl Eq for Secret {}

impl Hash for Secret {
  fn hash<H: Hasher>(&self, state: &mut H) {
    self.value.hash(state);
  }
}

impl fmt::Debug for Secret {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.source {
      Source::Literal => write!(f, "Secret({REDACTED})"),
      Source::Env(name) => write!(f, "Secret(env {name})"),
    }
  }
}

impl Serialize for Secret {
  fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
    match &self.source {
      Source::Literal => s.serialize_str(REDACTED),
      Source::Env(name) => {
        let mut map = s.serialize_map(Some(1))?;
        map.serialize_entry("env", name)?;
        map.end()
      }
    }
  }
}

// Env is read only from a map, which on-the-fly query params cannot produce.
impl<'de> Deserialize<'de> for Secret {
  fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
    d.deserialize_any(SecretVisitor)
  }
}

struct SecretVisitor;

impl<'de> Visitor<'de> for SecretVisitor {
  type Value = Secret;

  fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("a string or {env: NAME}")
  }

  fn visit_str<E: de::Error>(self, value: &str) -> Result<Secret, E> {
    Ok(Secret::literal(value))
  }

  fn visit_string<E: de::Error>(self, value: String) -> Result<Secret, E> {
    Ok(Secret::literal(value))
  }

  fn visit_map<A: MapAccess<'de>>(
    self,
    mut map: A,
  ) -> Result<Secret, A::Error> {
    let Some(key) = map.next_key::<String>()? else {
      return Err(de::Error::invalid_length(0, &self));
    };
    if key != "env" {
      return Err(de::Error::unknown_field(&key, &["env"]));
    }
    let name = map.next_value::<String>()?;
    if map.next_key::<String>()?.is_some() {
      return Err(de::Error::invalid_length(2, &self));
    }
    Secret::from_env(name).map_err(de::Error::custom)
  }
}

#[cfg(test)]
mod test {
  use serde::Deserialize;

  use super::Secret;

  #[derive(Deserialize)]
  struct Flattened {
    #[serde(flatten)]
    inner: Inner,
  }

  #[derive(Deserialize)]
  struct Inner {
    secret: Secret,
  }

  fn parse(yaml: &str) -> Secret {
    serde_saphyr::from_str::<Inner>(yaml).unwrap().secret
  }

  fn parse_flattened(yaml: &str) -> Secret {
    serde_saphyr::from_str::<Flattened>(yaml)
      .unwrap()
      .inner
      .secret
  }

  #[test]
  fn literal_is_redacted() {
    let secret = parse("secret: hunter2");
    assert_eq!(secret.expose(), "hunter2");
    assert_eq!(
      serde_saphyr::to_string(&secret).unwrap().trim(),
      "<redacted>"
    );
    assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
  }

  #[test]
  fn env_shows_its_name() {
    let secret = parse("secret: {env: PATH}");
    assert_eq!(secret.expose(), std::env::var("PATH").unwrap());
    assert_eq!(
      serde_saphyr::to_string(&secret).unwrap().trim(),
      "env: PATH"
    );
    assert_eq!(format!("{secret:?}"), "Secret(env PATH)");
  }

  #[test]
  fn env_survives_flatten() {
    let secret = parse_flattened("secret: {env: PATH}");
    assert_eq!(secret.expose(), std::env::var("PATH").unwrap());
  }

  #[test]
  fn unset_env_is_an_error() {
    let yaml = "secret: {env: RSS_FUNNEL_TEST_UNSET_VAR}";
    assert!(serde_saphyr::from_str::<Inner>(yaml).is_err());
  }

  #[test]
  fn unknown_key_is_an_error() {
    assert!(serde_saphyr::from_str::<Inner>("secret: {file: x}").is_err());
    assert!(
      serde_saphyr::from_str::<Inner>("secret: {env: PATH, x: y}").is_err()
    );
  }
}
