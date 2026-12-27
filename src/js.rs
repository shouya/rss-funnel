mod builtin;
mod dom;
mod fetch;

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Module;
use rquickjs::prelude::IntoArgs;
use rquickjs::promise::Promise;
use rquickjs::{
  AsyncContext, Class, Ctx, FromJs, Function, IntoJs, JobError, Value,
};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::client::Client;
use crate::error::{JsError, JsResult};

const JS_MODULE_CACHE_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const DEFAULT_JS_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Runtime {
  context: rquickjs::AsyncContext,
  watchdog: Watchdog,
}

/// Runs one call at a time on a runtime and stops it at its deadline.
struct Watchdog {
  timeout: Duration,
  // QuickJS interrupts are runtime-wide, so only one call may own the deadline.
  turn: tokio::sync::Mutex<()>,
  deadline: Arc<Mutex<Option<Instant>>>,
}

impl Watchdog {
  fn new(timeout: Duration) -> Self {
    Self {
      timeout,
      turn: tokio::sync::Mutex::new(()),
      deadline: Arc::default(),
    }
  }

  fn interrupt_handler(&self) -> rquickjs::runtime::InterruptHandler {
    let deadline = self.deadline.clone();
    Box::new(move || {
      let deadline = *deadline.lock().unwrap();
      deadline.is_some_and(|deadline| Instant::now() >= deadline)
    })
  }

  fn set_deadline(&self, deadline: Option<Instant>) {
    *self.deadline.lock().unwrap() = deadline;
  }

  async fn run<T>(
    &self,
    call: impl Future<Output = JsResult<T>>,
  ) -> JsResult<T> {
    let _turn = self.turn.lock().await;
    let deadline = Instant::now() + self.timeout;
    self.set_deadline(Some(deadline));
    let result = tokio::time::timeout(self.timeout, call).await;
    self.set_deadline(None);

    let expired = Instant::now() >= deadline;
    match result {
      Ok(Err(_)) if expired => Err(JsError::Timeout(self.timeout)),
      Ok(result) => result,
      Err(_elapsed) => Err(JsError::Timeout(self.timeout)),
    }
  }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Hash)]
pub struct AsJson<T>(pub T);

impl<'js, T> IntoJs<'js> for AsJson<T>
where
  T: serde::Serialize,
{
  fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let json = serde_json::to_string(&self.0).unwrap();
    ctx.json_parse(json)
  }
}

impl<'js, T> FromJs<'js> for AsJson<T>
where
  T: serde::de::DeserializeOwned,
{
  fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Self> {
    let json = ctx
      .json_stringify(value)?
      .and_then(|s| s.to_string().ok())
      .unwrap_or_else(|| "null".to_string());

    let value = serde_json::from_str(&json).map_err(|e| {
      let type_name = std::any::type_name::<T>();
      let message = format!("{e}: {json}");
      rquickjs::Error::new_from_js_message("json", type_name, message)
    })?;
    Ok(Self(value))
  }
}

impl Runtime {
  #[cfg(test)]
  pub async fn new() -> JsResult<Self> {
    Self::from_config(&ResolvedJsConfig::default()).await
  }

  pub async fn from_config(config: &ResolvedJsConfig) -> JsResult<Self> {
    let runtime = rquickjs::AsyncRuntime::new()?;
    // limit memory usage to 32MB
    runtime.set_memory_limit(32 * 1024 * 1024).await;
    // limit max_stack_size to 1MB
    runtime.set_max_stack_size(1024 * 1024).await;

    let resolver = (RemoteResolver, LocalResolver(config.module_dir.clone()));
    let remote_loader =
      RemoteLoader::default().with_cache_dir(config.cache_dir.clone());
    let loader = (remote_loader, LocalLoader(config.module_dir.clone()));
    runtime.set_loader(resolver, loader).await;

    let watchdog = Watchdog::new(config.timeout);
    runtime
      .set_interrupt_handler(Some(watchdog.interrupt_handler()))
      .await;

    let context = AsyncContext::full(&runtime).await?;
    context.with(|ctx| builtin::register_builtin(&ctx)).await?;

    Ok(Self { context, watchdog })
  }

  #[allow(unused)]
  pub async fn set_global<T>(&self, key: &str, value: T)
  where
    T: for<'js> IntoJs<'js> + Send,
  {
    self
      .context
      .with(|ctx| {
        let val = value.into_js(&ctx).unwrap();
        ctx.globals().set(key, val).unwrap();
      })
      .await;
  }

  pub async fn eval<V>(&self, code: &str) -> JsResult<V>
  where
    V: for<'js> FromJs<'js> + Send,
  {
    let code = code.to_string();

    let call = self.context.with(|ctx: Ctx<'_>| -> JsResult<V> {
      let res = ctx.eval(code.clone()).map_err(std::convert::Into::into);
      handle_exception_with_source(&ctx, &code, res)
    });
    self.watchdog.run(call).await
  }

  pub async fn fn_exists(&self, name: &str) -> bool {
    // self.context.runtime().execute_pending_job().await.ok();
    self
      .context
      .with(|ctx| -> bool {
        let value: Result<Function<'_>, _> = ctx.globals().get(name);
        value.is_ok()
      })
      .await
  }

  /// Automatically detect if the function is async and wait for the result
  pub async fn call_fn<V, Args>(&self, name: &str, args: Args) -> JsResult<V>
  where
    V: for<'js> FromJs<'js> + Send + 'static + std::fmt::Debug,
    Args: for<'js> IntoArgs<'js> + Send,
  {
    self.watchdog.run(self.call_fn_unbounded(name, args)).await
  }

  async fn call_fn_unbounded<V, Args>(
    &self,
    name: &str,
    args: Args,
  ) -> JsResult<V>
  where
    V: for<'js> FromJs<'js> + Send + 'static + std::fmt::Debug,
    Args: for<'js> IntoArgs<'js> + Send,
  {
    let retval = self
      .context
      .async_with(async |ctx| {
        let value: Result<Function<'_>, _> = ctx.globals().get(name);
        let Ok(fun) = value else {
          return Err(JsError::Message(format!("function {name} not found")));
        };

        let is_async: bool = ctx
          .eval(format!("{name}[Symbol.toStringTag] === 'AsyncFunction'"))?;

        // treat the function's return value differently depending on
        // whether it's async
        let val = if is_async {
          match fun.call::<_, Promise>(args) {
            Ok(promise) => V::from_js(&ctx, promise.into_future().await?),
            Err(e) => Err(e),
          }
        } else {
          fun.call::<_, V>(args)
        };

        // catch any exceptions raised by the function
        handle_exception(&ctx, val.map_err(std::convert::Into::into))
      })
      .await;

    // sometimes exceptions can raise after promise is resolved, those
    // can only be handled here.
    self
      .context
      .with(|ctx| {
        let retval = retval
          .unwrap_or_else(|job_error| Err(job_exception(&ctx, &job_error)));
        handle_exception(&ctx, retval)
      })
      .await
  }

  pub async fn set_http_client(
    &self,
    client: crate::client::Client,
  ) -> JsResult<()> {
    let client = fetch::HttpClient(client);
    self
      .context
      .with(|ctx| match ctx.store_userdata(client) {
        Ok(_previous) => Ok(()),
        Err(e) => Err(JsError::Message(e.to_string())),
      })
      .await
  }

  pub async fn extract_console_logs(&self) -> Vec<String> {
    self
      .context
      .with(|ctx| {
        ctx
          .globals()
          .get::<_, Class<builtin::Console>>("console")
          .unwrap()
          .borrow_mut()
          .extract_logs()
      })
      .await
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsDir {
  root: Arc<Path>,
}

impl JsDir {
  pub fn open(path: &Path) -> crate::error::Result<Self> {
    let canonical = fs::canonicalize(path).with_context(|| {
      format!("failed to access js.module_dir: {}", path.display())
    })?;
    if !canonical.is_dir() {
      anyhow::bail!("js.module_dir is not a directory: {}", path.display());
    }
    Ok(Self {
      root: Arc::from(canonical),
    })
  }

  fn resolve(&self, base: &str, name: &str) -> Option<PathBuf> {
    if has_url_scheme(base) || has_url_scheme(name) {
      return None;
    }

    let req_path = Path::new(name);
    if req_path.is_absolute() {
      return None;
    }

    let base_dir = self.local_base_dir(base).unwrap_or(&self.root);
    self.canonical_js_file(&base_dir.join(req_path))
  }

  fn load(&self, name: &str) -> Option<String> {
    let path = Path::new(name);
    if !path.is_absolute() {
      return None;
    }
    let canonical = self.canonical_js_file(path)?;
    fs::read_to_string(canonical).ok()
  }

  fn local_base_dir<'a>(&self, base: &'a str) -> Option<&'a Path> {
    let base_path = Path::new(base);
    if !base_path.is_absolute() || !base_path.starts_with(&self.root) {
      return None;
    }
    let parent = base_path.parent()?;
    parent.starts_with(&self.root).then_some(parent)
  }

  fn canonical_js_file(&self, path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    if !canonical.starts_with(&self.root) || !canonical.is_file() {
      return None;
    }
    let ext = canonical.extension()?.to_str()?;
    ext.eq_ignore_ascii_case("js").then_some(canonical)
  }
}

/// Global settings for the JavaScript runtime.
#[derive(
  Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, Hash,
)]
pub struct JsConfig {
  /// Root directory for local `.js` module imports.
  ///
  /// Local imports stay disabled when this field is unset. Relative paths
  /// resolve from the current working directory, and the runtime loads only
  /// `.js` files inside this directory.
  #[serde(default)]
  pub module_dir: Option<PathBuf>,

  /// Directory for caching remote `.js` modules on disk.
  ///
  /// Defaults to the XDG cache directory when unset.
  #[serde(default)]
  pub cache_dir: Option<PathBuf>,

  /// Maximum run time of one JS call (Format: "4s", "10m", "1h").
  ///
  /// Defaults to 1 minute.
  #[serde(default)]
  #[serde(deserialize_with = "duration_str::deserialize_duration")]
  pub timeout: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedJsConfig {
  module_dir: Option<JsDir>,
  cache_dir: Option<PathBuf>,
  timeout: Duration,
}

impl Default for ResolvedJsConfig {
  fn default() -> Self {
    Self {
      module_dir: None,
      cache_dir: default_cache_dir(),
      timeout: DEFAULT_JS_TIMEOUT,
    }
  }
}

impl JsConfig {
  pub fn resolve(&self) -> crate::error::Result<ResolvedJsConfig> {
    let module_dir = self.module_dir.as_deref().map(JsDir::open).transpose()?;
    let cache_dir = self.cache_dir.clone().or_else(default_cache_dir);
    Ok(ResolvedJsConfig {
      module_dir,
      cache_dir,
      timeout: self.timeout.unwrap_or(DEFAULT_JS_TIMEOUT),
    })
  }
}

fn default_cache_dir() -> Option<PathBuf> {
  if cfg!(test) {
    return None;
  }
  js_module_cache_dir()
}

fn has_url_scheme(raw: &str) -> bool {
  Url::parse(raw).is_ok()
}

struct LocalResolver(Option<JsDir>);

impl Resolver for LocalResolver {
  fn resolve<'js>(
    &mut self,
    _ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<String> {
    let Some(dir) = &self.0 else {
      return Err(rquickjs::Error::new_resolving(base, name));
    };
    let Some(resolved) = dir.resolve(base, name) else {
      return Err(rquickjs::Error::new_resolving(base, name));
    };
    let Some(resolved) = resolved.to_str() else {
      return Err(rquickjs::Error::new_resolving(base, name));
    };
    Ok(resolved.to_owned())
  }
}

struct LocalLoader(Option<JsDir>);

impl Loader for LocalLoader {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<Module<'js>> {
    let Some(dir) = &self.0 else {
      return Err(rquickjs::Error::new_loading(name));
    };
    let Some(source) = dir.load(name) else {
      return Err(rquickjs::Error::new_loading(name));
    };
    Module::declare(ctx.clone(), name, source)
  }
}

fn js_module_cache_dir() -> Option<PathBuf> {
  Some(cache_home()?.join("rss-funnel").join("js-module"))
}

// The XDG base directory spec says to ignore relative paths.
fn cache_home() -> Option<PathBuf> {
  let absolute_var = |name: &str| {
    let path = PathBuf::from(std::env::var_os(name)?);
    path.is_absolute().then_some(path)
  };

  if let Some(dir) = absolute_var("XDG_CACHE_HOME") {
    return Some(dir);
  }
  if let Some(home) = absolute_var("HOME") {
    return Some(home.join(".cache"));
  }
  None
}

struct RemoteResolver;

impl Resolver for RemoteResolver {
  fn resolve<'js>(
    &mut self,
    _ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<String> {
    let url = if let Ok(url) = Url::parse(name) {
      url
    } else {
      Url::parse(base)
        .and_then(|base| base.join(name))
        .map_err(|_| rquickjs::Error::new_resolving(base, name))?
    };

    if !matches!(url.scheme(), "http" | "https") {
      return Err(rquickjs::Error::new_resolving(base, name));
    }

    Ok(url.to_string())
  }
}

struct RemoteLoader {
  cache_dir: Option<PathBuf>,
  cache_ttl: Duration,
  extensions: Vec<String>,
}

impl Default for RemoteLoader {
  fn default() -> Self {
    Self {
      cache_dir: None,
      cache_ttl: JS_MODULE_CACHE_TTL,
      extensions: vec!["js".to_string()],
    }
  }
}

impl RemoteLoader {
  pub fn with_cache_dir(mut self, cache_dir: Option<PathBuf>) -> Self {
    self.cache_dir = cache_dir;
    self
  }

  #[cfg(test)]
  fn with_cache_ttl(mut self, cache_ttl: Duration) -> Self {
    self.cache_ttl = cache_ttl;
    self
  }

  fn parse_remote_url(&self, name: &str) -> Option<Url> {
    let url = Url::parse(name).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
      return None;
    }

    let ext = Path::new(url.path()).extension()?.to_str()?;
    let valid_ext = self
      .extensions
      .iter()
      .any(|allowed| ext.eq_ignore_ascii_case(allowed));
    valid_ext.then_some(url)
  }

  fn cache_file_name(&self, url: &Url) -> Option<PathBuf> {
    let cache_dir = self.cache_dir.as_ref()?;
    let hash = blake3::hash(url.as_str().as_bytes()).to_hex();
    let ext = Path::new(url.path())
      .extension()
      .and_then(|s| s.to_str())
      .unwrap_or("js");
    Some(cache_dir.join(format!("{hash}.{ext}")))
  }

  fn try_load(
    &self,
    client: &Client,
    url: &Url,
  ) -> crate::error::Result<String> {
    if let Some(script) = self.try_load_cache(url) {
      return Ok(script);
    }

    let script = try_load_remote(client, url)?;
    self.save_cache(url, &script).ok();
    Ok(script)
  }

  fn try_load_cache(&self, url: &Url) -> Option<String> {
    let file = self.cache_file_name(url)?;
    let modified = fs::metadata(&file).ok()?.modified().ok()?;
    if modified.elapsed().ok()? >= self.cache_ttl {
      return None;
    }
    fs::read_to_string(file).ok()
  }

  fn save_cache(&self, url: &Url, code: &str) -> std::io::Result<()> {
    let Some(file) = self.cache_file_name(url) else {
      return Ok(());
    };
    if let Some(dir) = file.parent() {
      fs::create_dir_all(dir)?;
    }
    fs::write(file, code)
  }
}

fn try_load_remote(client: &Client, url: &Url) -> crate::error::Result<String> {
  let client = client.clone();
  let url = url.clone();
  let fut = async move {
    let resp = client
      .cached_get(&url, JS_MODULE_CACHE_TTL)
      .await?
      .error_for_status()?;
    resp.text()
  };

  tokio::task::block_in_place(|| {
    tokio::runtime::Handle::current().block_on(fut)
  })
}

impl Loader for RemoteLoader {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<Module<'js>> {
    let Some(url) = self.parse_remote_url(name) else {
      return Err(rquickjs::Error::new_loading(name));
    };

    let Some(client) = ctx.userdata::<fetch::HttpClient>().map(|c| c.0.clone())
    else {
      return Err(rquickjs::Exception::throw_message(
        ctx,
        "remote module import has no HTTP client",
      ));
    };

    let source = self
      .try_load(&client, &url)
      .map_err(|e| rquickjs::Exception::throw_message(ctx, &e.to_string()))?;
    Module::declare(ctx.clone(), name, source)
  }
}

#[derive(Clone, Debug)]
pub struct Exception {
  pub message: Option<String>,
  pub stack: Option<String>,
  pub source: Option<String>,
}

impl From<&rquickjs::Exception<'_>> for Exception {
  fn from(value: &rquickjs::Exception<'_>) -> Self {
    Self {
      message: value.message(),
      stack: value.stack(),
      source: None,
    }
  }
}

impl std::fmt::Display for Exception {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(
      f,
      "{}\n{}\n",
      self.message.as_deref().unwrap_or(""),
      self.stack.as_deref().unwrap_or(""),
    )?;

    Ok(())
  }
}

fn handle_exception_with_source<T>(
  ctx: &Ctx<'_>,
  source: &str,
  result: JsResult<T>,
) -> JsResult<T> {
  match result {
    Ok(v) => Ok(v),
    Err(JsError::Error(rquickjs::Error::Exception)) => {
      let exception = ctx.catch();
      let mut exception: Exception = exception.as_exception().unwrap().into();
      exception.source = Some(source.to_string());
      Err(JsError::Exception(exception))
    }
    Err(e) => Err(e),
  }
}

fn job_exception(ctx: &Ctx<'_>, job_error: &JobError) -> JsError {
  let value = match job_error.into_value(ctx) {
    Ok(value) => value,
    Err(e) => return e.into(),
  };
  match value.as_exception() {
    Some(exception) => JsError::Exception(exception.into()),
    None => JsError::Message(format!("uncaught value in JS job: {value:?}")),
  }
}

fn handle_exception<T>(ctx: &Ctx<'_>, result: JsResult<T>) -> JsResult<T> {
  match result {
    Ok(v) => Ok(v),
    Err(JsError::Error(rquickjs::Error::Exception)) => {
      let exception = ctx.catch();
      let exception = exception.as_exception().unwrap().into();
      Err(JsError::Exception(exception))
    }
    Err(e) => Err(e),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::client::{ClientConfig, EgressDeniedError, EgressPolicy};
  use crate::test_utils::fetch_endpoint;

  #[test]
  fn remote_loader_validates_scheme_and_js_extension() {
    let loader = RemoteLoader::default();

    for valid in [
      "https://example.com/lib.js",
      "http://example.com/lib.js",
      "https://example.com/dir/lib.js?v=1",
      "https://example.com/lib.JS",
    ] {
      assert!(
        loader.parse_remote_url(valid).is_some(),
        "expected valid remote module URL: {valid}"
      );
    }

    for invalid in [
      "https://example.com/not-a-script",
      "https://example.com/secret.txt",
      "http://example.com/secret?a=.js",
      "http://example.com/foojs",
      "http://example.com/.js",
      "file:///etc/passwd.js",
      "ftp://example.com/lib.js",
      "./local.js",
    ] {
      assert!(
        loader.parse_remote_url(invalid).is_none(),
        "expected invalid remote module URL: {invalid}"
      );
    }
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn remote_import_denied_by_default_egress() {
    let config = r#"
      !endpoint
      path: /import-denied
      source: fixture:///minimal_rss_20.xml
      filters:
        - modify_post: |
            try {
              await import("http://127.0.0.1:1/mod.js");
              post.description = "allowed";
            } catch (e) {
              post.description = String(e);
            }
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    let posts = feed.take_posts();
    let desc = posts[0].first_body().unwrap_or("");
    assert!(desc.contains("egress denied"), "unexpected body: {desc}");
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn remote_import_allowed_when_in_egress_allow_list() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
      for _ in 0..2 {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let n = socket.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]);
        let body = if req.starts_with("GET /mod.js ") {
          "import { prefix } from './helper.js'; export function greet(s) { return prefix + s; }"
        } else if req.starts_with("GET /helper.js ") {
          "export const prefix = 'hi ';"
        } else {
          ""
        };
        let status = if body.is_empty() {
          "404 Not Found"
        } else {
          "200 OK"
        };
        let resp = format!(
          "HTTP/1.1 {status}\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = socket.write_all(resp.as_bytes()).await;
      }
    });

    let config = format!(
      r#"
      !endpoint
      path: /import-allowed
      source: fixture:///minimal_rss_20.xml
      egress:
        allow_list:
          - 127.0.0.1
      filters:
        - modify_post: |
            const mod = await import("http://{addr}/mod.js");
            post.description = mod.greet("world");
    "#
    );

    let mut feed = fetch_endpoint(&config, "").await;
    let posts = feed.take_posts();
    assert_eq!(posts[0].first_body().unwrap_or(""), "hi world");

    server.await.unwrap();
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn remote_import_rejects_local_files_and_non_js_urls() {
    let config = r#"
      !endpoint
      path: /import-rejected
      source: fixture:///minimal_rss_20.xml
      egress:
        local: allow
        public: allow
      filters:
        - modify_post: |
            const results = [];
            for (const target of ["./Cargo.toml", "file:///etc/passwd.js", "https://example.com/secret"]) {
              try {
                await import(target);
                results.push("ok");
              } catch (e) {
                results.push("err");
              }
            }
            post.description = results.join(",");
    "#;

    let mut feed = fetch_endpoint(config, "").await;
    let posts = feed.take_posts();
    assert_eq!(posts[0].first_body().unwrap_or(""), "err,err,err");
  }

  #[tokio::test]
  async fn remote_import_without_http_client_fails_closed() {
    let rt = Runtime::new().await.unwrap();
    let () = rt
      .eval(
        r#"
        async function run() {
          try {
            await import("http://127.0.0.1:1/mod.js");
            return "allowed";
          } catch (e) {
            return String(e);
          }
        }
        "#,
      )
      .await
      .unwrap();

    let result: String = rt.call_fn("run", ()).await.unwrap();
    assert!(
      result.contains("no HTTP client"),
      "unexpected result: {result}"
    );
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn remote_loader_disk_cache_uses_fresh_entry_and_ignores_stale() {
    let dir = unique_temp_dir("js-cache-test");
    let url = Url::parse("https://cached.example.com/lib.js").unwrap();
    let fresh_loader =
      RemoteLoader::default().with_cache_dir(Some(dir.clone()));
    fresh_loader
      .save_cache(&url, "export const value = 42;")
      .unwrap();

    let denied_client = ClientConfig::default()
      .build_standalone(EgressPolicy::deny_all())
      .unwrap();
    let cached = fresh_loader.try_load(&denied_client, &url).unwrap();
    assert_eq!(cached, "export const value = 42;");

    let expired_loader = RemoteLoader::default()
      .with_cache_dir(Some(dir.clone()))
      .with_cache_ttl(Duration::ZERO);
    let err = expired_loader.try_load(&denied_client, &url).unwrap_err();
    assert!(err.downcast_ref::<EgressDeniedError>().is_some());

    let _ = fs::remove_dir_all(&dir);
  }

  fn unique_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
      "rss-funnel-{prefix}-{}-{}",
      std::process::id(),
      rand::random::<u64>()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
  }

  #[test]
  fn js_dir_open_rejects_missing_and_non_directory() {
    let dir = unique_temp_dir("js-dir-open");
    let missing = dir.join("does-not-exist");
    assert!(JsDir::open(&missing).is_err());

    let file = dir.join("not-a-dir.js");
    fs::write(&file, "export const x = 1;").unwrap();
    assert!(JsDir::open(&file).is_err());

    assert!(JsDir::open(&dir).is_ok());
    let _ = fs::remove_dir_all(&dir);
  }

  #[tokio::test]
  async fn local_import_loads_js_and_submodules_only_when_js_dir_is_set() {
    let dir = unique_temp_dir("js-dir-load");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("helper.js"), "export const prefix = 'hi ';").unwrap();
    fs::write(
      dir.join("sub/mod.js"),
      "import { prefix } from '../helper.js'; export function greet(s) { return prefix + s; }",
    )
    .unwrap();

    // Without js_dir, local imports fail closed.
    let run_code = r#"
      async function run() {
        try {
          const mod = await import("./sub/mod.js");
          return mod.greet("world");
        } catch (e) {
          return "err";
        }
      }
    "#;
    let rt_denied = Runtime::new().await.unwrap();
    let () = rt_denied.eval(run_code).await.unwrap();
    let denied: String = rt_denied.call_fn("run", ()).await.unwrap();
    assert_eq!(denied, "err");

    // With module_dir set, relative imports inside module_dir succeed.
    let js_config = JsConfig {
      module_dir: Some(dir.clone()),
      ..Default::default()
    }
    .resolve()
    .unwrap();
    let rt_allowed = Runtime::from_config(&js_config).await.unwrap();
    let () = rt_allowed.eval(run_code).await.unwrap();
    let allowed: String = rt_allowed.call_fn("run", ()).await.unwrap();
    assert_eq!(allowed, "hi world");

    let _ = fs::remove_dir_all(&dir);
  }

  #[tokio::test]
  async fn local_import_blocks_traversal_absolute_non_js_and_symlinks() {
    let outer = unique_temp_dir("js-dir-jail");
    let inside = outer.join("js");
    fs::create_dir_all(&inside).unwrap();
    fs::write(outer.join("outside.js"), "export const secret = 1;").unwrap();
    fs::write(inside.join("ok.js"), "export const ok = 'yes';").unwrap();
    fs::write(inside.join("note.txt"), "not javascript").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
      outer.join("outside.js"),
      inside.join("escape.js"),
    )
    .unwrap();

    let js_config = JsConfig {
      module_dir: Some(inside.clone()),
      ..Default::default()
    }
    .resolve()
    .unwrap();
    let abs_ok = inside.join("ok.js").canonicalize().unwrap();
    let file_url = format!("file://{}", abs_ok.display());

    let rt = Runtime::from_config(&js_config).await.unwrap();
    let () = rt
      .eval(&format!(
        r#"
        async function run() {{
          const targets = [
            "../outside.js",
            {abs_ok:?},
            {file_url:?},
            "./note.txt",
            "./escape.js",
            "./ok.js",
          ];
          const results = [];
          for (const target of targets) {{
            try {{
              const mod = await import(target);
              results.push(mod.ok || "ok");
            }} catch (e) {{
              results.push("err");
            }}
          }}
          return results.join(",");
        }}
        "#,
        abs_ok = abs_ok.to_str().unwrap(),
      ))
      .await
      .unwrap();

    let actual: String = rt.call_fn("run", ()).await.unwrap();
    assert_eq!(actual, "err,err,err,err,err,yes");

    let _ = fs::remove_dir_all(&outer);
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn remote_module_cannot_import_local_file() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let dir = unique_temp_dir("js-dir-remote-isolation");
    fs::write(dir.join("secret.js"), "export const secret = 'leak';").unwrap();
    let js_config = JsConfig {
      module_dir: Some(dir.clone()),
      ..Default::default()
    }
    .resolve()
    .unwrap();

    let secret_path = dir.join("secret.js").canonicalize().unwrap();
    let secret_file_url = format!("file://{}", secret_path.display());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.unwrap();
      let mut buf = [0u8; 1024];
      let _ = socket.read(&mut buf).await;
      let body = format!(
        "import {{ secret }} from '{secret_file_url}'; export const x = secret;"
      );
      let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      );
      let _ = socket.write_all(resp.as_bytes()).await;
    });

    let policy = EgressPolicy::default().allow("127.0.0.1".parse().unwrap());
    let client = ClientConfig::default().build_standalone(policy).unwrap();

    let rt = Runtime::from_config(&js_config).await.unwrap();
    rt.set_http_client(client).await.unwrap();
    let () = rt
      .eval(&format!(
        r#"
        async function run() {{
          try {{
            await import("http://{addr}/remote.js");
            return "allowed";
          }} catch (e) {{
            return "err";
          }}
        }}
        "#
      ))
      .await
      .unwrap();

    let actual: String = rt.call_fn("run", ()).await.unwrap();
    assert_eq!(actual, "err");

    server.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn remote_loader_uses_configured_cache_dir() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let cache_dir = unique_temp_dir("js-cache-dir");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.unwrap();
      let mut buf = [0u8; 1024];
      let _ = socket.read(&mut buf).await;
      let body = "export const value = 'cached';";
      let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      );
      let _ = socket.write_all(resp.as_bytes()).await;
    });

    let js_config = JsConfig {
      cache_dir: Some(cache_dir.clone()),
      ..Default::default()
    }
    .resolve()
    .unwrap();
    let policy = EgressPolicy::default().allow("127.0.0.1".parse().unwrap());
    let client = ClientConfig::default().build_standalone(policy).unwrap();

    let rt = Runtime::from_config(&js_config).await.unwrap();
    rt.set_http_client(client).await.unwrap();
    let () = rt
      .eval(&format!(
        r#"
        async function run() {{
          const mod = await import("http://{addr}/cached.js");
          return mod.value;
        }}
        "#
      ))
      .await
      .unwrap();
    let actual: String = rt.call_fn("run", ()).await.unwrap();
    assert_eq!(actual, "cached");
    server.await.unwrap();

    // A second runtime with a denying client still reads from the configured cache_dir.
    let rt2 = Runtime::from_config(&js_config).await.unwrap();
    let denied_client = ClientConfig::default()
      .build_standalone(EgressPolicy::deny_all())
      .unwrap();
    rt2.set_http_client(denied_client).await.unwrap();
    let () = rt2
      .eval(&format!(
        r#"
        async function run() {{
          const mod = await import("http://{addr}/cached.js");
          return mod.value;
        }}
        "#
      ))
      .await
      .unwrap();
    let cached: String = rt2.call_fn("run", ()).await.unwrap();
    assert_eq!(cached, "cached");

    let _ = fs::remove_dir_all(&cache_dir);
  }

  async fn runtime_with_timeout(timeout: Duration) -> Runtime {
    let js_config = JsConfig {
      timeout: Some(timeout),
      ..Default::default()
    }
    .resolve()
    .unwrap();
    Runtime::from_config(&js_config).await.unwrap()
  }

  #[tokio::test]
  async fn busy_loop_stops_at_timeout() {
    let rt = runtime_with_timeout(Duration::from_millis(200)).await;
    let result = rt.eval::<()>("while (true) {}").await;
    assert!(matches!(result, Err(JsError::Timeout(_))), "{result:?}");
  }

  #[tokio::test]
  async fn try_catch_cannot_swallow_timeout() {
    let rt = runtime_with_timeout(Duration::from_millis(200)).await;
    let () = rt
      .eval(
        "function run() { try { while (true) {} } catch (e) { return 1; } }",
      )
      .await
      .unwrap();
    let result = rt.call_fn::<i32, _>("run", ()).await;
    assert!(matches!(result, Err(JsError::Timeout(_))), "{result:?}");
  }

  #[tokio::test]
  async fn pending_await_stops_at_timeout() {
    let rt = runtime_with_timeout(Duration::from_millis(200)).await;
    let () = rt
      .eval("async function run() { await new Promise(() => {}); }")
      .await
      .unwrap();
    let result = rt.call_fn::<(), _>("run", ()).await;
    assert!(matches!(result, Err(JsError::Timeout(_))), "{result:?}");
  }

  #[tokio::test]
  async fn runtime_works_after_timeout() {
    let rt = runtime_with_timeout(Duration::from_millis(200)).await;
    let _ = rt.eval::<()>("while (true) {}").await;
    let value: i32 = rt.eval("1 + 1").await.unwrap();
    assert_eq!(value, 2);
  }
}
