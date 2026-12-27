use std::path::{Path, PathBuf};

use clap::Parser;
use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Url;

use crate::{
  error::Result,
  filter::FilterSkip,
  js::JsConfig,
  server::{self, EndpointConfig, EndpointPrefix, FeedService, ServerConfig},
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
  /// Test an endpoint
  // boxed because of the clippy::large_enum_variant warning
  Test(Box<TestConfig>),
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
struct TestConfig {
  /// Config file path
  #[clap(long, short, env = "RSS_FUNNEL_CONFIG")]
  config: Option<PathBuf>,
  /// The endpoint to test
  endpoint: String,
  /// The source URL to use for the endpoint
  #[clap(long, short)]
  source: Option<Url>,
  /// Limit the first N filter steps to run
  #[clap(long, short)]
  filter_skip: Option<usize>,
  /// Limit the number of items in the feed
  #[clap(long, short('n'))]
  limit_posts: Option<usize>,
  /// Don't print XML output (Useful for checking console.log in JS filters)
  #[clap(long, short)]
  quiet: bool,
}

impl TestConfig {
  fn to_endpoint_args(&self) -> server::EndpointArgs {
    server::EndpointArgs::from_source(self.source.clone())
  }

  fn to_debug_options(&self) -> server::DebugOptions {
    let filter_skip = self.filter_skip.map(FilterSkip::upto);
    server::DebugOptions::new(filter_skip.unwrap_or_default(), self.limit_posts)
  }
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
  #[serde(skip_serializing)]
  pub password: String,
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
    let root_config: Self = serde_yaml::from_reader(f)?;
    Ok(root_config)
  }

  fn get_endpoint(&self, endpoint: &str) -> Option<EndpointConfig> {
    let target = endpoint.trim_start_matches('/');
    self
      .endpoints
      .iter()
      .find(|e| e.path_sans_slash() == target)
      .cloned()
  }

  fn endpoints(&self) -> impl Iterator<Item = &EndpointConfig> {
    self.endpoints.iter()
  }
}

impl Cli {
  pub async fn run(self) -> Result<()> {
    match self.subcmd {
      SubCommand::Server(mut server_config) => {
        let config = resolve_config(server_config.take_config(), self.config)?;
        server_config.run(config.as_deref()).await
      }
      SubCommand::Test(test_config) => {
        let config = resolve_config(test_config.config.clone(), self.config)?
          .ok_or_else(|| {
          anyhow::anyhow!("config file is required for endpoint testing")
        })?;
        let feed_defn = RootConfig::load_from_file(&config)?;
        test_endpoint(feed_defn, &test_config).await;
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

async fn test_endpoint(feed_defn: RootConfig, test_config: &TestConfig) {
  let target = test_config.endpoint.trim_start_matches('/');
  if feed_defn.get_endpoint(target).is_none() {
    let endpoints: Vec<_> =
      feed_defn.endpoints().map(|e| e.path.clone()).collect();
    eprintln!(
      "endpoint {} not found (available endpoints: {:?})",
      test_config.endpoint, endpoints
    );
    return;
  }
  let feed_service = FeedService::from_config(feed_defn)
    .await
    .expect("failed to build feed service");
  let endpoint_service = feed_service
    .get_endpoint(target)
    .await
    .expect("endpoint disappeared after lookup");
  let args = test_config.to_endpoint_args();
  let debug = test_config.to_debug_options();
  let mut context = endpoint_service.filter_context(&args);
  let feed = endpoint_service
    .run_with_context(&mut context, args, &debug)
    .await
    .expect("failed to call endpoint service");

  if !test_config.quiet {
    println!("{}", feed.serialize(true).expect("failed serializing feed"));
  }
}

async fn health_check(health_check_config: HealthCheckConfig) -> Result<()> {
  let mut server = health_check_config.server;
  if !server.starts_with("http://") && !server.starts_with("https://") {
    server = format!("http://{server}");
  }

  let path = relative_path("health");
  let url = Url::parse(&server)?.join(&path)?;
  match reqwest::get(url.clone()).await {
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
  fn parse_test_config_both_positions() {
    let after = Cli::try_parse_from([
      "rss-funnel",
      "test",
      "-c",
      "funnel.yaml",
      "/hn.xml",
    ])
    .unwrap();
    assert!(after.config.is_none());
    let SubCommand::Test(test) = after.subcmd else {
      panic!("expected test subcommand");
    };
    assert_eq!(test.config, Some(PathBuf::from("funnel.yaml")));

    let before = Cli::try_parse_from([
      "rss-funnel",
      "-c",
      "funnel.yaml",
      "test",
      "/hn.xml",
    ])
    .unwrap();
    assert_eq!(before.config, Some(PathBuf::from("funnel.yaml")));
    let SubCommand::Test(test) = before.subcmd else {
      panic!("expected test subcommand");
    };
    assert!(test.config.is_none());
  }
}
