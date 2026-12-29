//! The data lake: `DuckLake` on a Postgres catalog, its rows in Parquet files,
//! and the service over it (`docs/lake.md`).
//!
//! - `POST /append {table, rows}` with a source's own key: rows into that
//!   source's own tables, as given, all or none.
//! - `POST /mcp` with the tools' key: `tables` and `query`, run on a reader
//!   that can't write, and any [`LakeTool`] the deployment adds.
//! - `GET /search` and `GET /item` with the search key: the documents.
//! - `GET /health`: the catalog answers and the data directory takes a file.

#![deny(clippy::string_slice, clippy::indexing_slicing)]

pub mod engine;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

pub use engine::{Lake, Run, Section, Settings, Step, TransformMap};

/// The header every call but `/health` carries its key in.
pub const KEY_HEADER: &str = "x-lake-key";
const MIN_KEY_CHARS: usize = 24;
const PROTOCOL: &str = "2025-06-18";
/// The most rows one append may carry.
pub const MAX_APPEND_ROWS: usize = 1_000;
/// The most bytes one append may be.
pub const MAX_APPEND_BYTES: usize = 4 * 1024 * 1024;

/// What the service reads from its environment.
#[derive(Clone)]
pub struct Config {
    /// The key for the tools (`LAKE_KEY`).
    pub key: String,
    /// The key for `/search` and `/item` (`LAKE_SEARCH_KEY`): it opens only
    /// the documents, never `/mcp`, so whatever only searches needn't hold
    /// the tools' key. None: the routes refuse everyone.
    pub search_key: Option<String>,
    /// Each source: its key, and the tables it may append to.
    pub sources: BTreeMap<String, (String, Vec<String>)>,
    /// The lake.
    pub settings: Settings,
    /// How often the transforms run, from the start; never if `None`.
    pub transform_every: Option<Duration>,
    /// After an append, how long nothing more must arrive before what it
    /// made stale runs (`LAKE_QUIET_SECONDS`, 30); and the longest a table
    /// waits from its first new rows (`LAKE_QUIET_CAP_SECONDS`, 120). On only
    /// while the transforms run at all.
    pub quiet: Duration,
    /// See `quiet`.
    pub quiet_cap: Duration,
    /// How often housekeeping runs, from the start; never if `None`.
    pub housekeep_every: Option<Duration>,
    /// How many days of snapshots housekeeping keeps (time travel's reach).
    pub keep_days: u32,
    /// The embedder (`LAKE_EMBED_URL`, an OpenAI-style `/v1/embeddings`, and
    /// `LAKE_EMBED_MODEL`, `bge-m3`): with it, `/search` finds sections by
    /// meaning as well as words. Unset, by words alone.
    pub embed: Option<(String, String)>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sources: BTreeMap<&String, &Vec<String>> = self
            .sources
            .iter()
            .map(|(name, (_, tables))| (name, tables))
            .collect();
        f.debug_struct("Config")
            .field("key", &"<set>")
            .field("search_key", &self.search_key.as_ref().map(|_| "<set>"))
            .field("sources", &sources)
            .field("settings", &self.settings)
            .field("transform_every", &self.transform_every)
            .field("quiet", &self.quiet)
            .field("quiet_cap", &self.quiet_cap)
            .field("housekeep_every", &self.housekeep_every)
            .field("embed", &self.embed)
            .field("keep_days", &self.keep_days)
            .finish()
    }
}

/// The environment as [`Config::from`] reads it: each name after the
/// product's prefix, which its errors give too.
struct Env<'a> {
    prefix: &'a str,
    get: &'a dyn Fn(&str) -> Option<String>,
}

impl Env<'_> {
    fn called(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    /// The variable, trimmed; none if it's unset or empty.
    fn var(&self, name: &str) -> Option<String> {
        (self.get)(&self.called(name))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    fn need(&self, name: &str) -> Result<String, String> {
        self.var(name)
            .ok_or_else(|| format!("{} is not set", self.called(name)))
    }

    fn path(&self, name: &str, fallback: &str) -> PathBuf {
        PathBuf::from(self.var(name).unwrap_or_else(|| fallback.to_owned()))
    }

    /// A key, long enough not to be guessed.
    fn key(&self, name: &str) -> Result<String, String> {
        self.var(name)
            .filter(|key| key.len() >= MIN_KEY_CHARS)
            .ok_or_else(|| {
                format!(
                    "{} must be at least {MIN_KEY_CHARS} characters",
                    self.called(name)
                )
            })
    }

    /// A whole number, at least 1 (`fallback` if unset).
    fn number(&self, name: &str, fallback: u32) -> Result<u32, String> {
        self.var(name)
            .map_or(Ok(fallback), |value| value.parse())
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{} must be a whole number, at least 1", self.called(name)))
    }

    /// A size as `DuckDB` takes it (`fallback` if unset): a whole number with a
    /// unit (`2560MB`, `20GB`).
    fn byte_size(&self, name: &str, fallback: &str) -> Result<String, String> {
        let value = self.var(name).unwrap_or_else(|| fallback.to_owned());
        let unit = value.trim_start_matches(|c: char| c.is_ascii_digit());
        let size = value.strip_suffix(unit).unwrap_or_default().parse::<u64>();
        let known = matches!(
            unit.trim().to_uppercase().as_str(),
            "B" | "KB" | "MB" | "GB" | "TB" | "KIB" | "MIB" | "GIB" | "TIB"
        );
        match size {
            Ok(0) => Err(format!("{} must be more than 0", self.called(name))),
            Ok(_) if known => Ok(value),
            _ => Err(format!(
                "{} must be a size DuckDB takes, like {fallback:?} (number and unit)",
                self.called(name)
            )),
        }
    }

    /// A whole number of units (`fallback` if unset), as a period of `unit`
    /// seconds each; `None` for 0, never.
    fn every(&self, name: &str, fallback: u64, unit: u64) -> Result<Option<Duration>, String> {
        self.var(name)
            .map_or(Ok(fallback), |value| value.parse::<u64>())
            .ok()
            .and_then(|n| n.checked_mul(unit))
            .map(|seconds| (seconds > 0).then(|| Duration::from_secs(seconds)))
            .ok_or_else(|| format!("{} must be a whole number", self.called(name)))
    }
}

impl Config {
    /// From the environment, as `get` gives it: each variable below with
    /// `prefix` before it. `docs/lake.md` lists them with their defaults.
    ///
    /// - `LAKE_KEY`: the tools' key. `LAKE_SEARCH_KEY`: the documents'.
    /// - `LAKE_SOURCES`: `name=schema.table|schema.table,name=…`, each source's
    ///   key in `LAKE_KEY_<NAME>` (upper case, `-` as `_`).
    /// - `LAKE_CATALOG`, `LAKE_READER_CATALOG`: the catalog for the writer and
    ///   the reader, without passwords (`PGPASSFILE` holds them).
    /// - `LAKE_DATA`, `LAKE_TABLES`, `LAKE_TRANSFORMS`, `EXTENSION_DIR`: the
    ///   directories.
    /// - `LAKE_TRANSFORM_MINUTES`, `LAKE_QUIET_SECONDS`,
    ///   `LAKE_QUIET_CAP_SECONDS`, `LAKE_HOUSEKEEP_HOURS`, `LAKE_KEEP_DAYS`:
    ///   what runs when.
    /// - `LAKE_MEMORY_LIMIT`, `LAKE_THREADS`, `LAKE_ASYNC_THREADS`,
    ///   `LAKE_TEMP_DIR_SIZE`: `DuckDB`'s resource limits.
    /// - `LAKE_EMBED_URL`, `LAKE_EMBED_MODEL`: the embedder, for search by
    ///   meaning.
    ///
    /// # Errors
    ///
    /// Naming what's missing or wrong.
    pub fn from(prefix: &str, get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let env = Env { prefix, get: &get };
        let key = env.key("LAKE_KEY")?;
        let search_key = match env.var("LAKE_SEARCH_KEY") {
            None => None,
            Some(_) => Some(env.key("LAKE_SEARCH_KEY")?),
        };
        if search_key.as_ref() == Some(&key) {
            return Err(format!(
                "{} must be a key of its own",
                env.called("LAKE_SEARCH_KEY")
            ));
        }
        let sources = sources(&env, &key)?;
        let writer_catalog = env.need("LAKE_CATALOG")?;
        let reader_catalog = env.need("LAKE_READER_CATALOG")?;
        if [&writer_catalog, &reader_catalog]
            .iter()
            .any(|catalog| catalog.contains("password"))
        {
            return Err("a catalog address holds no password: put it in PGPASSFILE".to_owned());
        }
        let positive = |name: &str, fallback| {
            env.every(name, fallback, 1)?
                .ok_or_else(|| format!("{} must be at least 1", env.called(name)))
        };
        Ok(Self {
            key,
            search_key,
            sources,
            settings: Settings {
                extensions: env.path("EXTENSION_DIR", ".cache/duckdb-extensions"),
                writer_catalog,
                reader_catalog,
                data: env.path("LAKE_DATA", "data/lake"),
                tables: env.path("LAKE_TABLES", "lake/tables"),
                transforms: env.path("LAKE_TRANSFORMS", "lake/transforms"),
                memory_limit: env.byte_size("LAKE_MEMORY_LIMIT", "2560MB")?,
                threads: env.number("LAKE_THREADS", 4)?,
                async_threads: env.number("LAKE_ASYNC_THREADS", 8)?,
                temp_directory_size: env.byte_size("LAKE_TEMP_DIR_SIZE", "20GB")?,
            },
            transform_every: env.every("LAKE_TRANSFORM_MINUTES", 60, 60)?,
            quiet: positive("LAKE_QUIET_SECONDS", 30)?,
            quiet_cap: positive("LAKE_QUIET_CAP_SECONDS", 120)?,
            housekeep_every: env.every("LAKE_HOUSEKEEP_HOURS", 24, 3_600)?,
            keep_days: env.number("LAKE_KEEP_DAYS", 30)?,
            embed: env.var("LAKE_EMBED_URL").map(|url| {
                (
                    url,
                    env.var("LAKE_EMBED_MODEL")
                        .unwrap_or_else(|| "bge-m3".to_owned()),
                )
            }),
        })
    }
}

/// `LAKE_SOURCES`: each source's key, unlike any other, and its tables.
fn sources(
    env: &Env<'_>,
    tools_key: &str,
) -> Result<BTreeMap<String, (String, Vec<String>)>, String> {
    let list = env.called("LAKE_SOURCES");
    let mut sources: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    for entry in env
        .var("LAKE_SOURCES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        let (name, tables) = entry
            .split_once('=')
            .ok_or_else(|| format!("{list} entry {entry:?} isn't name=table|table"))?;
        let tables: Vec<String> = tables.split('|').map(|t| t.trim().to_owned()).collect();
        if let Some(bad) = tables.iter().find(|t| engine::split(t).is_none()) {
            return Err(format!("{list}: {bad:?} isn't schema.table"));
        }
        let variable = format!("LAKE_KEY_{}", name.to_uppercase().replace('-', "_"));
        let key = env.key(&variable)?;
        if key == tools_key || sources.values().any(|(other, _)| *other == key) {
            return Err(format!(
                "{} must be a key of its own",
                env.called(&variable)
            ));
        }
        sources.insert(name.to_owned(), (key, tables));
    }
    Ok(sources)
}

/// A tool a deployment adds to the lake's own `tables` and `query`: a question
/// it's asked often, over tables it knows, for a caller that shouldn't write
/// SQL. It reads through [`Lake::query`], as `query` does.
pub trait LakeTool: std::fmt::Debug + Send + Sync {
    /// Its name. `tables` and `query` are taken: the lake's own answer.
    fn name(&self) -> &str;
    /// What it's for, as `tools/list` gives it.
    fn description(&self) -> &str;
    /// Its arguments' JSON Schema.
    fn input_schema(&self) -> Value;
    /// The answer. Runs on a blocking thread.
    ///
    /// # Errors
    ///
    /// Arguments that don't fit, or the lake's own refusal, in words for the
    /// caller.
    fn call(&self, lake: &Lake, arguments: Value) -> Result<Value, String>;
}

struct App {
    config: Config,
    lake: Lake,
    client: reqwest::Client,
    tools: Vec<Arc<dyn LakeTool>>,
    stale: std::sync::Mutex<Stale>,
}

/// The tables appended to since their transforms last ran on append, and
/// when the first and the last of those appends came.
#[derive(Debug, Default)]
pub struct Stale {
    tables: BTreeSet<String>,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Stale {
    /// `table` got new rows at `now`.
    pub fn mark(&mut self, table: &str, now: Instant) {
        self.tables.insert(table.to_owned());
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    /// Whether its tables are due at `now`: nothing new for `quiet`, or
    /// `cap` since the first. Never when there are none.
    #[must_use]
    pub fn due(&self, now: Instant, quiet: Duration, cap: Duration) -> bool {
        match (self.first, self.last) {
            (Some(first), Some(last)) => {
                now.duration_since(last) >= quiet || now.duration_since(first) >= cap
            }
            _ => false,
        }
    }

    /// The tables, now no longer stale.
    pub fn take(&mut self) -> BTreeSet<String> {
        self.first = None;
        self.last = None;
        std::mem::take(&mut self.tables)
    }
}

/// An embedder's number as the vectors keep it: they're single precision,
/// and a cosine doesn't need more.
#[allow(clippy::cast_possible_truncation)]
fn single(x: f64) -> f32 {
    x as f32
}

/// Sections embedded a request.
const EMBED_BATCH: usize = 32;

impl App {
    /// Each text's vector, in order, from the embedder.
    async fn embed(&self, texts: &[String], seconds: u64) -> Result<Vec<Vec<f32>>, String> {
        let (url, model) = self.config.embed.as_ref().ok_or("no embedder")?;
        let response = self
            .client
            .post(url)
            .timeout(Duration::from_secs(seconds))
            .json(&json!({"model": model, "input": texts}))
            .send()
            .await
            .map_err(|e| format!("the embedder: {}", e.without_url()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("the embedder answered {status}"));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| format!("the embedder: {}", e.without_url()))?;
        let mut data: Vec<&Value> = body
            .get("data")
            .and_then(Value::as_array)
            .ok_or("the embedder gave no data")?
            .iter()
            .collect();
        data.sort_by_key(|d| d.get("index").and_then(Value::as_u64).unwrap_or(0));
        let vectors: Vec<Vec<f32>> = data
            .iter()
            .map(|d| {
                d.get("embedding")
                    .and_then(Value::as_array)
                    .map(|v| v.iter().filter_map(Value::as_f64).map(single).collect())
                    .unwrap_or_default()
            })
            .collect();
        if vectors.len() != texts.len() {
            return Err(format!(
                "the embedder gave {} vectors for {} texts",
                vectors.len(),
                texts.len()
            ));
        }
        Ok(vectors)
    }

    /// Embeds the sections waiting for a vector, a batch at a time, until
    /// none wait or the embedder fails (the next round tries again). How many it embedded.
    async fn embed_waiting(&self) -> Result<usize, String> {
        let mut done = 0;
        loop {
            let lake = &self.lake;
            let waiting = lake.unembedded(EMBED_BATCH)?;
            if waiting.is_empty() {
                return Ok(done);
            }
            let texts: Vec<String> = waiting.iter().map(|(_, t)| t.clone()).collect();
            let vectors = self.embed(&texts, 120).await?;
            done += waiting.len();
            let got = waiting.into_iter().map(|(h, _)| h).zip(vectors).collect();
            let (_, left) = lake.embedded(got)?;
            if left == 0 {
                return Ok(done);
            }
        }
    }
}

/// Opens the lake and serves it at `bind` until the process ends, saying on
/// stderr what it does and what fails.
///
/// # Errors
///
/// When the lake doesn't open, or the address can't be served.
pub async fn serve(
    config: Config,
    bind: &str,
    tools: Vec<Arc<dyn LakeTool>>,
) -> Result<(), String> {
    let settings = config.settings.clone();
    let lake = tokio::task::spawn_blocking(move || Lake::open(&settings))
        .await
        .map_err(|e| e.to_string())??;
    for (transform, reads) in &lake.map().reads {
        let reads: Vec<&str> = reads.iter().map(String::as_str).collect();
        eprintln!("lake: {transform} reads {}", reads.join(", "));
    }
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| format!("{bind}: {e}"))?;
    eprintln!("lake: listening on {bind}");
    axum::serve(listener, router(config, lake, tools))
        .await
        .map_err(|e| e.to_string())
}

/// The routes, over a lake that's open, with the deployment's own tools.
pub fn router(config: Config, lake: Lake, tools: Vec<Arc<dyn LakeTool>>) -> Router {
    let (transform_every, housekeep_every) = (config.transform_every, config.housekeep_every);
    let app = Arc::new(App {
        config,
        lake,
        client: reqwest::Client::new(),
        tools,
        stale: std::sync::Mutex::new(Stale::default()),
    });
    if app.config.embed.is_some() {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut failing = false;
            loop {
                tick.tick().await;
                match app.embed_waiting().await {
                    Ok(n) => {
                        if n > 0 {
                            eprintln!("lake: {n} sections embedded");
                        }
                        failing = false;
                    }
                    // Said once, not every minute, while it lasts.
                    Err(why) if !failing => {
                        eprintln!("lake: sections not embedded: {why} (tried again each minute)");
                        failing = true;
                    }
                    Err(_) => {}
                }
            }
        });
    }
    if transform_every.is_some() {
        on_append(&app);
    }
    if let Some(period) = transform_every {
        repeat(&app, period, "the transforms", |app| {
            app.lake.transform().map(|runs| {
                let mut failures: Vec<String> = runs
                    .into_iter()
                    .filter_map(|run| {
                        run.error
                            .map(|why| format!("transform {} failed: {why}", run.name))
                    })
                    .collect();
                // The documents' sections may have changed: search what's new.
                if let Err(why) = app.lake.index() {
                    failures.push(why);
                }
                failures
            })
        });
    }
    if let Some(period) = housekeep_every {
        repeat(&app, period, "housekeeping", |app| {
            app.lake.housekeep(app.config.keep_days).map(|steps| {
                steps
                    .into_iter()
                    .filter_map(|step| {
                        step.error
                            .map(|why| format!("housekeeping's {} failed: {why}", step.name))
                    })
                    .collect()
            })
        });
    }
    let mcp_routes = Router::new()
        .route("/mcp", post(mcp))
        .layer(DefaultBodyLimit::max(64 * 1024));
    let append_routes = Router::new()
        .route("/append", post(append))
        .layer(DefaultBodyLimit::max(MAX_APPEND_BYTES));
    Router::new()
        .route("/health", get(health))
        .route("/openapi.json", get(openapi))
        .route("/search", get(search))
        .route("/item", get(item))
        .merge(mcp_routes)
        .merge(append_routes)
        .with_state(app)
}

/// Each second, if the tables appended to are due, runs what they made
/// stale, and the search's index if a document table ran.
fn on_append(app: &Arc<App>) {
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let stale = match app.stale.lock() {
                Ok(mut stale)
                    if stale.due(Instant::now(), app.config.quiet, app.config.quiet_cap) =>
                {
                    stale.take()
                }
                Ok(_) => continue,
                Err(why) => {
                    eprintln!("lake: the stale tables can't be read: {why}");
                    continue;
                }
            };
            let runner = Arc::clone(&app);
            let ran = tokio::task::spawn_blocking(move || {
                let runs = runner.lake.transform_after(&stale)?;
                let mut failures: Vec<String> = runs
                    .iter()
                    .filter_map(|run| {
                        run.error
                            .as_ref()
                            .map(|why| format!("transform {} failed: {why}", run.name))
                    })
                    .collect();
                if runs
                    .iter()
                    .any(|run| run.name.starts_with("clean.document"))
                    && let Err(why) = runner.lake.index()
                {
                    failures.push(why);
                }
                Ok::<_, String>(failures)
            })
            .await;
            match ran {
                Ok(Ok(failures)) => {
                    for failure in failures {
                        eprintln!("lake: {failure}");
                    }
                }
                // The hourly run is the backstop.
                Ok(Err(why)) => eprintln!("lake: the transforms after an append didn't run: {why}"),
                Err(why) => eprintln!("lake: the transforms after an append stopped: {why}"),
            }
        }
    });
}

/// Runs `job` on a blocking thread every `period`, from now, saying on stderr
/// what failed (each run keeps its own record in the lake's `ops` tables).
fn repeat(
    app: &Arc<App>,
    period: Duration,
    what: &'static str,
    job: fn(&App) -> Result<Vec<String>, String>,
) {
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let runner = Arc::clone(&app);
            match tokio::task::spawn_blocking(move || job(&runner)).await {
                Ok(Ok(failures)) => {
                    for failure in failures {
                        eprintln!("lake: {failure}");
                    }
                }
                Ok(Err(why)) => eprintln!("lake: {what} didn't run: {why}"),
                Err(why) => eprintln!("lake: {what} stopped: {why}"),
            }
        }
    });
}

fn same(a: &str, b: &str) -> bool {
    subtle::ConstantTimeEq::ct_eq(a.as_bytes(), b.as_bytes()).into()
}

fn given(headers: &HeaderMap) -> &str {
    headers
        .get(KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

async fn health(State(app): State<Arc<App>>) -> (StatusCode, String) {
    let checked = tokio::task::spawn_blocking(move || app.lake.health()).await;
    match checked {
        Ok(Ok(())) => (StatusCode::OK, "ok".to_owned()),
        Ok(Err(why)) => (StatusCode::SERVICE_UNAVAILABLE, why),
        Err(why) => (StatusCode::SERVICE_UNAVAILABLE, why.to_string()),
    }
}

/// Whether the request carries the search key.
fn searcher(app: &App, headers: &HeaderMap) -> bool {
    app.config
        .search_key
        .as_deref()
        .is_some_and(|key| same(given(headers), key))
}

/// The API's `OpenAPI` document (`GET /openapi.json`, no key), for a
/// contract check.
pub const OPENAPI: &str = include_str!("openapi.json");

/// The routes, as `METHOD /path`: [`router`] makes exactly these, and a test
/// holds [`OPENAPI`] to them.
pub const ROUTES: &[&str] = &[
    "GET /health",
    "GET /openapi.json",
    "GET /search",
    "GET /item",
    "POST /append",
    "POST /mcp",
];

/// A refusal in the lake's own shape, `{"error": ...}`.
fn refused(status: StatusCode, why: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": why.into()})))
}

/// A query axum couldn't read, as the lake's 400.
fn bad_query(rejection: &QueryRejection) -> (StatusCode, Json<Value>) {
    refused(StatusCode::BAD_REQUEST, rejection.body_text())
}

/// A body axum couldn't read: 415 when it isn't JSON, 413 past the route's
/// body limit, else 400.
fn bad_body(rejection: &JsonRejection) -> (StatusCode, Json<Value>) {
    let status = match rejection.status() {
        status @ (StatusCode::UNSUPPORTED_MEDIA_TYPE | StatusCode::PAYLOAD_TOO_LARGE) => status,
        _ => StatusCode::BAD_REQUEST,
    };
    refused(status, rejection.body_text())
}

async fn openapi() -> ([(axum::http::HeaderName, &'static str); 1], &'static str) {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        OPENAPI,
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    q: String,
    #[serde(default = "ten")]
    limit: usize,
}

const fn ten() -> usize {
    10
}

/// `GET /search?q=&limit=`: the document sections best matching the words,
/// for a memory source. The search key; it only reads.
async fn search(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    args: Result<Query<SearchArgs>, QueryRejection>,
) -> (StatusCode, Json<Value>) {
    if !searcher(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "no key, or not this one"})),
        );
    }
    let args = match args {
        Ok(Query(args)) => args,
        Err(rejection) => return bad_query(&rejection),
    };
    if !(1..=engine::MAX_HITS).contains(&args.limit) {
        return refused(
            StatusCode::BAD_REQUEST,
            format!("limit must be 1 to {}", engine::MAX_HITS),
        );
    }
    if args.q.chars().count() > 2_000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "q is over 2,000 characters"})),
        );
    }
    // The query's meaning, if the embedder answers quickly; else words alone,
    // and the answer says so.
    let (meaning, by) = match &app.config.embed {
        None => (None, "words".to_owned()),
        Some(_) => match app.embed(std::slice::from_ref(&args.q), 10).await {
            Ok(mut v) => (v.pop(), "words and meaning".to_owned()),
            Err(why) => (None, format!("words only: {why}")),
        },
    };
    let found = tokio::task::spawn_blocking(move || {
        app.lake.search_by(&args.q, args.limit, meaning.as_deref())
    })
    .await;
    match found {
        Ok(Ok(hits)) => (StatusCode::OK, Json(json!({"hits": hits, "by": by}))),
        Ok(Err(why)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": why})),
        ),
        Err(why) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": why.to_string()})),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemArgs {
    id: String,
}

/// `GET /item?id=`: one section whole, or `{"item": null}`.
async fn item(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    args: Result<Query<ItemArgs>, QueryRejection>,
) -> (StatusCode, Json<Value>) {
    if !searcher(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "no key, or not this one"})),
        );
    }
    let args = match args {
        Ok(Query(args)) => args,
        Err(rejection) => return bad_query(&rejection),
    };
    if args.id.chars().count() > 2_000 {
        return refused(StatusCode::BAD_REQUEST, "id is over 2,000 characters");
    }
    let found = tokio::task::spawn_blocking(move || app.lake.section(&args.id)).await;
    match found {
        Ok(Ok(section)) => (StatusCode::OK, Json(json!({"item": section}))),
        Ok(Err(why)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": why})),
        ),
        Err(why) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": why.to_string()})),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendArgs {
    table: String,
    rows: Vec<Value>,
}

async fn append(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    args: Result<Json<AppendArgs>, JsonRejection>,
) -> (StatusCode, Json<Value>) {
    let key = given(&headers);
    let Some((source, tables)) = app
        .config
        .sources
        .iter()
        .find(|(_, (source_key, _))| same(key, source_key))
        .map(|(name, (_, tables))| (name.clone(), tables.clone()))
    else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "no key, or not a source's"})),
        );
    };
    let args = match args {
        Ok(Json(args)) => args,
        Err(rejection) => return bad_body(&rejection),
    };
    if !tables.contains(&args.table) {
        return (
            StatusCode::FORBIDDEN,
            Json(
                json!({"error": format!("{source} may append to {}, not {}", tables.join(", "), args.table)}),
            ),
        );
    }
    if args.rows.is_empty() || args.rows.len() > MAX_APPEND_ROWS {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error": format!("1 to {MAX_APPEND_ROWS} rows a call, not {}", args.rows.len())}),
            ),
        );
    }
    let table = args.table.clone();
    let marker = Arc::clone(&app);
    let stored =
        tokio::task::spawn_blocking(move || app.lake.append(&args.table, &source, &args.rows))
            .await;
    if matches!(stored, Ok(Ok(_)))
        && let Ok(mut stale) = marker.stale.lock()
    {
        stale.mark(&table, Instant::now());
    }
    match stored {
        Ok(Ok(count)) => (
            StatusCode::OK,
            Json(json!({"appended": count, "table": table})),
        ),
        Ok(Err(why)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("nothing appended: {why}")})),
        ),
        Err(why) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": why.to_string()})),
        ),
    }
}

/// Whether a body is a JSON-RPC 2.0 message the lake can answer: an object
/// with `jsonrpc: "2.0"`, a `method`, an `id` that is a number, text or
/// absent (a notification), and `params` an object if any.
fn jsonrpc(message: &Value) -> Result<(), String> {
    let Some(fields) = message.as_object() else {
        return Err("a JSON-RPC message is an object".to_owned());
    };
    if fields.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err("jsonrpc must be \"2.0\"".to_owned());
    }
    match fields.get("method").and_then(Value::as_str) {
        None => return Err("method must be text".to_owned()),
        Some(method) if method.chars().count() > 200 => {
            return Err("method is over 200 characters".to_owned());
        }
        Some(_) => {}
    }
    if fields
        .get("id")
        .is_some_and(|id| !(id.is_string() || id.is_i64() || id.is_u64()))
    {
        return Err("id must be a whole number or text".to_owned());
    }
    if fields
        .get("params")
        .is_some_and(|params| !params.is_object())
    {
        return Err("params must be an object".to_owned());
    }
    Ok(())
}

fn tool_list(added: &[Arc<dyn LakeTool>]) -> Value {
    let mut tools = vec![
        json!({
            "name": "tables",
            "description": "The data lake's tables: each with its row count, its newest received_at, and its columns. Start here before query.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {}}
        }),
        json!({
            "name": "query",
            "description": "One read-only SQL query (DuckDB) on the data lake; tables are schema.name, as `tables` lists them. At most 1,000 rows and 20 s: a result cut short says so in `cut`, and is never the whole answer. Raw tables hold each row as `body` JSON: read fields with body->>'$.field'. Time travel: FROM t AT (VERSION => n).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["sql"],
                "properties": {"sql": {"type": "string", "minLength": 1, "maxLength": engine::MAX_SQL}}
            }
        }),
    ];
    tools.extend(added.iter().map(|tool| {
        json!({
            "name": tool.name(),
            "description": tool.description(),
            "inputSchema": tool.input_schema(),
        })
    }));
    json!({"tools": tools})
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    sql: String,
}

async fn mcp(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    message: Result<Json<Value>, JsonRejection>,
) -> (StatusCode, Json<Value>) {
    if !same(given(&headers), &app.config.key) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "no key, or not this one"})),
        );
    }
    let message = match message {
        Ok(Json(message)) => message,
        Err(rejection) => return bad_body(&rejection),
    };
    if let Err(why) = jsonrpc(&message) {
        return refused(StatusCode::BAD_REQUEST, why);
    }
    let Some(id) = message.get("id").cloned() else {
        return (StatusCode::ACCEPTED, Json(json!({})));
    };
    let answer = |body: Value| {
        let mut reply = json!({"jsonrpc": "2.0", "id": id});
        if let (Some(reply), Some(body)) = (reply.as_object_mut(), body.as_object()) {
            reply.extend(body.clone());
        }
        (StatusCode::OK, Json(reply))
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => answer(json!({"result": {
            "protocolVersion": PROTOCOL,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "lake", "version": env!("CARGO_PKG_VERSION")}
        }})),
        Some("ping") => answer(json!({"result": {}})),
        Some("tools/list") => answer(json!({"result": tool_list(&app.tools)})),
        Some("tools/call") => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let done: Result<Value, String> = match name.as_str() {
                "tables" => tokio::task::spawn_blocking(move || {
                    app.lake
                        .tables()
                        .map(|tables| json!({"tables": tables, "text": engine::describe(&tables)}))
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string())),
                "query" => match serde_json::from_value::<QueryArgs>(arguments) {
                    Ok(args) => tokio::task::spawn_blocking(move || {
                        app.lake.query(&args.sql).map(|found| json!(found))
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string())),
                    Err(e) => Err(e.to_string()),
                },
                other => {
                    let Some(tool) = app.tools.iter().find(|t| t.name() == other).cloned() else {
                        let names: Vec<&str> = ["tables", "query"]
                            .into_iter()
                            .chain(app.tools.iter().map(|t| t.name()))
                            .collect();
                        return answer(json!({"error": {
                            "code": -32602,
                            "message": format!("the tools are {}", names.join(", ")),
                        }}));
                    };
                    tokio::task::spawn_blocking(move || tool.call(&app.lake, arguments))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                }
            };
            let result = match done {
                Ok(found) => {
                    json!({"content": [{"type": "text", "text": found.to_string()}], "structuredContent": found, "isError": false})
                }
                Err(why) => json!({"content": [{"type": "text", "text": why}], "isError": true}),
            };
            answer(json!({"result": result}))
        }
        _ => answer(json!({"error": {"code": -32601, "message": "no such method"}})),
    }
}
