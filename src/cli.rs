use std::path::{Path, PathBuf};

use clap::Parser;
use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Url;

use crate::{
  client::http_client_builder,
  error::Result,
  js::JsConfig,
  secret::Secret,
  server::{EndpointConfig, EndpointPrefix, ServerConfig},
  util::relative_path,
};

#[derive(Parser)]
pub struct Cli {
  #[clap(subcommand)]
  subcmd: SubCommand,

  /// [Deprecated] Config file path (pass after the subcommand instead)
  #[clap(long, short)]
  config: Option<PathBuf>,
}

#[derive(Parser)]
enum SubCommand {
  /// Start the server
  Server(ServerConfig),
  HealthCheck(HealthCheckConfig),
  /// Check that the config file parses
  Check(CheckConfig),
}

#[derive(Parser)]
struct HealthCheckConfig {
  /// The endpoint to test
  #[clap(
    long,
    short,
    default_value = "127.0.0.1:4080",
    env = "RSS_FUNNEL_HEALTH_CHECK_SERVER"
  )]
  server: String,
}

#[derive(Parser)]
struct CheckConfig {
  /// Config file path
  #[clap(long, short, env = "RSS_FUNNEL_CONFIG")]
  config: Option<PathBuf>,
}

#[derive(
  Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, Hash,
)]
pub struct RootConfig {
  #[serde(default)]
  pub auth: Option<AuthConfig>,
  #[serde(default, skip_serializing_if = "EndpointPrefix::is_unset")]
  pub endpoint_prefix: EndpointPrefix,
  #[serde(default)]
  pub js: Option<JsConfig>,
  pub endpoints: Vec<EndpointConfig>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct AuthConfig {
  pub username: String,
  pub password: Secret,
}

impl RootConfig {
  pub fn on_the_fly(path: &str) -> Self {
    let endpoint = EndpointConfig::default_on_the_fly(path);
    Self {
      endpoints: vec![endpoint],
      ..Default::default()
    }
  }

  pub fn load_from_file(path: &Path) -> Result<Self> {
    let f = std::fs::File::open(path)?;
    let root_config: Self = serde_saphyr::from_reader(f)?;
    Ok(root_config)
  }
}

impl Cli {
  pub async fn run(self) -> Result<()> {
    match self.subcmd {
      SubCommand::Server(mut server_config) => {
        let config = resolve_config(server_config.take_config(), self.config)?;
        server_config.run(config.as_deref()).await
      }
      SubCommand::Check(check_config) => {
        let config = resolve_config(check_config.config, self.config)?
          .ok_or_else(|| anyhow::anyhow!("config file is required"))?;
        RootConfig::load_from_file(&config)?;
        eprintln!("{} is valid", config.display());
        Ok(())
      }
      SubCommand::HealthCheck(health_check_config) => {
        if self.config.is_some() {
          warn!(
            "passing -c/--config before the subcommand is deprecated and will be removed in a future release"
          );
        }
        health_check(health_check_config).await
      }
    }
  }
}

fn resolve_config(
  subcmd_config: Option<PathBuf>,
  legacy_config: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
  match (subcmd_config, legacy_config) {
    (Some(_), Some(_)) if std::env::var_os("RSS_FUNNEL_CONFIG").is_none() => {
      anyhow::bail!(
        "cannot specify -c/--config both before and after the subcommand"
      );
    }
    (_, Some(path)) => {
      warn!(
        "passing -c/--config before the subcommand is deprecated and will be removed in a future release; pass it after the subcommand instead"
      );
      Ok(Some(path))
    }
    (Some(path), None) => Ok(Some(path)),
    (None, None) => Ok(None),
  }
}

async fn health_check(health_check_config: HealthCheckConfig) -> Result<()> {
  let mut server = health_check_config.server;
  if !server.starts_with("http://") && !server.starts_with("https://") {
    server = format!("http://{server}");
  }

  let path = relative_path("health");
  let url = Url::parse(&server)?.join(&path)?;
  let client = http_client_builder().build()?;
  match client.get(url.clone()).send().await {
    Ok(res) if res.status().is_success() => {
      eprintln!("{server} is healthy");
      Ok(())
    }
    Err(e) => {
      eprintln!("failed to check health: {e}");
      std::process::exit(1);
    }
    Ok(res) => {
      let status = res.status();
      eprintln!("{url} returned {status}");
      std::process::exit(1);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parse_config_after_subcommand() {
    let cli =
      Cli::try_parse_from(["rss-funnel", "server", "-c", "funnel.yaml"])
        .unwrap();
    assert!(cli.config.is_none());
    let SubCommand::Server(mut server) = cli.subcmd else {
      panic!("expected server subcommand");
    };
    assert_eq!(server.take_config(), Some(PathBuf::from("funnel.yaml")));
  }

  #[test]
  fn parse_deprecated_global_config_before_subcommand() {
    let cli =
      Cli::try_parse_from(["rss-funnel", "-c", "funnel.yaml", "server"])
        .unwrap();
    assert_eq!(cli.config, Some(PathBuf::from("funnel.yaml")));
    let SubCommand::Server(mut server) = cli.subcmd else {
      panic!("expected server subcommand");
    };
    assert!(server.take_config().is_none());
  }

  #[test]
  fn parse_check_config_both_positions() {
    let after =
      Cli::try_parse_from(["rss-funnel", "check", "-c", "funnel.yaml"])
        .unwrap();
    assert!(after.config.is_none());
    let SubCommand::Check(check) = after.subcmd else {
      panic!("expected check subcommand");
    };
    assert_eq!(check.config, Some(PathBuf::from("funnel.yaml")));

    let before =
      Cli::try_parse_from(["rss-funnel", "-c", "funnel.yaml", "check"])
        .unwrap();
    assert_eq!(before.config, Some(PathBuf::from("funnel.yaml")));
    let SubCommand::Check(check) = before.subcmd else {
      panic!("expected check subcommand");
    };
    assert!(check.config.is_none());
  }
}
