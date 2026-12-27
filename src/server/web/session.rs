use std::{
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::cli::AuthConfig;

pub const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

// A session is a signed claim, so the server keeps no session list. The
// claim covers the credentials, so a credential change revokes it.
#[derive(Clone)]
pub struct SessionSigner {
  inner: Arc<SignerInner>,
}

struct SignerInner {
  key: [u8; 32],
  // Bumped on logout to revoke every claim signed before it.
  epoch: AtomicU64,
}

impl SessionSigner {
  pub fn new() -> Self {
    Self {
      inner: Arc::new(SignerInner {
        key: rand::random(),
        epoch: AtomicU64::new(0),
      }),
    }
  }

  pub fn issue(&self, auth: &AuthConfig) -> String {
    let expires_at = unix_now() + SESSION_TTL.as_secs();
    let mac = self.mac(auth, expires_at);
    format!("{expires_at}.{}", mac.to_hex())
  }

  pub fn verify(&self, auth: &AuthConfig, token: &str) -> bool {
    let Some((expires_at, mac)) = token.split_once('.') else {
      return false;
    };
    let Ok(expires_at) = expires_at.parse::<u64>() else {
      return false;
    };
    if unix_now() >= expires_at {
      return false;
    }
    let Ok(mac) = blake3::Hash::from_hex(mac) else {
      return false;
    };
    // blake3::Hash compares in constant time.
    mac == self.mac(auth, expires_at)
  }

  pub fn revoke_all(&self) {
    self.inner.epoch.fetch_add(1, Ordering::Relaxed);
  }

  fn mac(&self, auth: &AuthConfig, expires_at: u64) -> blake3::Hash {
    let epoch = self.inner.epoch.load(Ordering::Relaxed);
    let mut hasher = blake3::Hasher::new_keyed(&self.inner.key);
    hasher.update(&epoch.to_le_bytes());
    hasher.update(&expires_at.to_le_bytes());
    for field in [auth.username.as_str(), auth.password.expose()] {
      hasher.update(&(field.len() as u64).to_le_bytes());
      hasher.update(field.as_bytes());
    }
    hasher.finalize()
  }
}

impl AuthConfig {
  pub fn matches(&self, username: &str, password: &str) -> bool {
    let user_ok = ct_eq(&self.username, username);
    let pass_ok = ct_eq(self.password.expose(), password);
    user_ok & pass_ok
  }
}

fn ct_eq(a: &str, b: &str) -> bool {
  blake3::hash(a.as_bytes()) == blake3::hash(b.as_bytes())
}

fn unix_now() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn auth(password: &str) -> AuthConfig {
    AuthConfig {
      username: "admin".to_string(),
      password: crate::secret::Secret::literal(password),
    }
  }

  #[test]
  fn token_verifies_until_credentials_change_or_revoke() {
    let signer = SessionSigner::new();
    let token = signer.issue(&auth("secret"));

    assert!(signer.verify(&auth("secret"), &token));
    assert!(!signer.verify(&auth("changed"), &token));
    assert!(!SessionSigner::new().verify(&auth("secret"), &token));

    let (expires_at, _) = token.split_once('.').unwrap();
    let forged = format!("{expires_at}.{}", "0".repeat(64));
    assert!(!signer.verify(&auth("secret"), &forged));
    assert!(!signer.verify(&auth("secret"), "garbage"));

    signer.revoke_all();
    assert!(!signer.verify(&auth("secret"), &token));
  }
}
