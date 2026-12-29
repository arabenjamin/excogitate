//! Starting up from the environment. Only MCP goes to stdout; everything
//! else goes to stderr.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use events::EventSink;
use model::Catalog;
use plugin_api::Plugin;
use plugin_host::PluginsConfig;
use store::Store;
use store_duckdb::{DuckDbConfig, DuckDbSink, DuckDbStore};
use tokio::sync::watch;
use work::{
    DefinitionError, JobTransport, Scheduler, StoreTransport, Worker, WorkerError, WorkerOptions,
};

use crate::assemble::embedding_dimension;
use crate::http::check_owner_key;
use crate::{Config, ConfigError, Plugins, Runtime, RuntimeError};

/// The vector width of a store created with no embedding model configured.
const DEFAULT_DIMENSION: usize = 1024;
/// How often the scheduler looks for what's due. Schedules can have seconds,
/// but this is the finest it honors them.
const SCHEDULER_TICK: Duration = Duration::from_secs(5);
/// Where the HTTP server listens unless told otherwise.
pub(crate) const DEFAULT_BIND: &str = "127.0.0.1:8080";
/// How long open requests get to finish once it's told to stop.
const HTTP_GRACE: Duration = Duration::from_secs(25);
/// How long the store waits at shutdown for runs to let go of it.
const STORE_GRACE: Duration = Duration::from_secs(5);

/// The runtime couldn't start, or its connection failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RunError {
    /// A file couldn't be read or created.
    #[error("{path}: {source}")]
    File {
        /// The file.
        path: String,
        /// What went wrong.
        source: std::io::Error,
    },
    /// The models file is wrong.
    #[error("models configuration: {0}")]
    Models(#[from] model::ConfigError),
    /// A settings file is wrong. Says which setting named it, and where.
    #[error("{setting}: {problem}")]
    Settings {
        /// The variable and the file, as `PREFIX_NAME=path`.
        setting: String,
        /// What's wrong with it.
        problem: String,
    },
    /// The configuration is wrong.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The store couldn't be opened.
    #[error(transparent)]
    Store(#[from] store_duckdb::OpenError),
    /// The store setting names a store this build doesn't have, or one it
    /// needs is missing.
    #[error("{variable}: {problem}")]
    StoreSetting {
        /// The variable it's read from.
        variable: String,
        /// What's wrong with it.
        problem: String,
    },
    /// A store other than the default couldn't be opened.
    #[error("the store: {0}")]
    OpenStore(store::StoreError),
    /// The event log couldn't be opened.
    #[error("the event log: {0}")]
    Events(#[from] events::EventError),
    /// The runtime couldn't be put together.
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    /// The connection failed.
    #[error("the connection failed: {0}")]
    Serve(std::io::Error),
    /// An agent, workflow or schedule can't be used.
    #[error(transparent)]
    Definition(#[from] DefinitionError),
    /// The workers can't be set up.
    #[error(transparent)]
    Worker(#[from] WorkerError),
    /// The owner key is missing or too short.
    #[error("{variable}: {problem}")]
    OwnerKey {
        /// The variable it's read from.
        variable: String,
        /// What's wrong with it.
        problem: String,
    },
    /// An export or import couldn't be made.
    #[error(transparent)]
    Archive(#[from] crate::archive::ArchiveError),
    /// The HTTP server can't be set up.
    #[error(transparent)]
    Http(#[from] crate::http::HttpError),
    /// The data lake didn't start, or stopped.
    #[error("the lake: {0}")]
    Lake(String),
    /// The server didn't answer its health check.
    #[error("unhealthy: {0}")]
    Unhealthy(String),
    /// The server couldn't be asked, or refused, when managing people or
    /// keys.
    #[error("the server: {0}")]
    Admin(String),
}

fn read(path: &Path) -> Result<String, RunError> {
    std::fs::read_to_string(path).map_err(|source| RunError::File {
        path: path.display().to_string(),
        source,
    })
}

/// Where everything is, from the environment.
struct Places {
    models: PathBuf,
    config: Option<PathBuf>,
    data: PathBuf,
    extensions: PathBuf,
    definitions: PathBuf,
    plugins: Option<PathBuf>,
}

impl Places {
    fn from(variable: &dyn Fn(&str) -> Option<String>) -> Self {
        let path = |name: &str, default: &str| {
            PathBuf::from(variable(name).unwrap_or_else(|| default.to_owned()))
        };
        Self {
            models: path("MODELS", "models.yaml"),
            config: variable("CONFIG").map(PathBuf::from),
            data: path("DATA_DIR", "data"),
            extensions: path("EXTENSION_DIR", ".cache/duckdb-extensions"),
            definitions: path("DEFINITIONS", "definitions"),
            plugins: variable("PLUGINS").map(PathBuf::from),
        }
    }
}

/// The store that was opened, which decides what closing it takes.
enum OpenStore {
    DuckDb(Arc<DuckDbStore>),
    #[cfg(feature = "neo4j")]
    Neo4j(Arc<store_neo4j::Neo4jStore>),
}

impl OpenStore {
    /// Its name, as an export's manifest gives it.
    const fn name(&self) -> &'static str {
        match self {
            Self::DuckDb(_) => "duckdb",
            #[cfg(feature = "neo4j")]
            Self::Neo4j(_) => "neo4j",
        }
    }

    fn shared(&self) -> Arc<dyn Store> {
        match self {
            Self::DuckDb(store) => Arc::clone(store) as Arc<dyn Store>,
            #[cfg(feature = "neo4j")]
            Self::Neo4j(store) => Arc::clone(store) as Arc<dyn Store>,
        }
    }

    /// Waits, up to `limit`, for everything else holding the store to let
    /// go, so it closes in order rather than whenever the last holder drops.
    async fn wait_unshared(&self, limit: Duration) {
        let shared = || match self {
            Self::DuckDb(store) => Arc::strong_count(store) > 1,
            #[cfg(feature = "neo4j")]
            Self::Neo4j(store) => Arc::strong_count(store) > 1,
        };
        let deadline = tokio::time::Instant::now() + limit;
        while shared() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The `DuckDB` writer has to finish before the process ends. Neo4j's
    /// connections close on their own.
    fn close(self) {
        match self {
            Self::DuckDb(store) => match Arc::try_unwrap(store) {
                Ok(store) => store.close(),
                Err(_) => eprintln!("note: the store was still in use at shutdown"),
            },
            #[cfg(feature = "neo4j")]
            Self::Neo4j(_) => {}
        }
    }
}

/// Opens the store the `STORE` setting names: `duckdb`, the default, or
/// `neo4j` in a build with that feature.
#[cfg_attr(
    not(feature = "neo4j"),
    expect(clippy::unused_async, reason = "only the neo4j store connects")
)]
async fn open_store(
    prefix: &str,
    variable: &dyn Fn(&str) -> Option<String>,
    places: &Places,
    dimension: usize,
) -> Result<OpenStore, RunError> {
    let setting = |problem: String| RunError::StoreSetting {
        variable: format!("{prefix}_STORE"),
        problem,
    };
    match variable("STORE").as_deref() {
        None | Some("duckdb") => Ok(OpenStore::DuckDb(Arc::new(DuckDbStore::open(
            &DuckDbConfig {
                path: Some(places.data.join("store.duckdb")),
                extension_dir: places.extensions.clone(),
                embedding_dimension: dimension,
            },
        )?))),
        #[cfg(feature = "neo4j")]
        Some("neo4j") => {
            let required = |name: &str| {
                variable(name).ok_or_else(|| RunError::StoreSetting {
                    variable: format!("{prefix}_{name}"),
                    problem: "the neo4j store needs it".to_owned(),
                })
            };
            let config = store_neo4j::Neo4jConfig {
                uri: required("NEO4J_URI")?,
                user: variable("NEO4J_USER").unwrap_or_else(|| "neo4j".to_owned()),
                password: required("NEO4J_PASSWORD")?,
                database: variable("NEO4J_DATABASE"),
                embedding_dimension: dimension,
            };
            let store = store_neo4j::Neo4jStore::connect(&config)
                .await
                .map_err(RunError::OpenStore)?;
            Ok(OpenStore::Neo4j(Arc::new(store)))
        }
        #[cfg(not(feature = "neo4j"))]
        Some("neo4j") => Err(setting(
            "this build has no neo4j store; build it with the neo4j feature".to_owned(),
        )),
        Some(other) => Err(setting(format!(
            "unknown store {other}; expected duckdb or neo4j"
        ))),
    }
}

/// Everything both ways of running share.
struct Opened {
    store: OpenStore,
    runtime: Runtime,
    workers: u32,
    definitions: PathBuf,
}

async fn open(product: &str, compiled: &[Arc<dyn Plugin>]) -> Result<Opened, RunError> {
    let prefix = product.to_uppercase();
    let variable = |name: &str| {
        std::env::var(format!("{prefix}_{name}"))
            .ok()
            .filter(|value| !value.is_empty())
    };
    let places = Places::from(&variable);
    let in_file = |name: &str, path: &Path| {
        let setting = format!("{prefix}_{name}={}", path.display());
        move |problem: String| RunError::Settings { setting, problem }
    };
    let catalog = Catalog::from_yaml(&read(&places.models)?, |name| std::env::var(name).ok())
        .map_err(|error| in_file("MODELS", &places.models)(error.to_string()))?;
    let mut config = match &places.config {
        Some(path) => Config::from_yaml(&read(path)?)
            .map_err(|error| in_file("CONFIG", path)(error.to_string()))?,
        None => Config::default(),
    };
    // Unless the configuration names another, requests say which program sent them.
    if config.http.user_agent == tools::HttpConfig::default().user_agent {
        product.clone_into(&mut config.http.user_agent);
    }
    std::fs::create_dir_all(&places.data).map_err(|source| RunError::File {
        path: places.data.display().to_string(),
        source,
    })?;
    let dimension = embedding_dimension(&catalog).unwrap_or(DEFAULT_DIMENSION);
    let store = open_store(&prefix, &variable, &places, dimension).await?;
    let sink: Arc<dyn EventSink> =
        Arc::new(DuckDbSink::open(Some(&places.data.join("events.duckdb")))?);
    let workers = config.workers;
    let grants = match &places.plugins {
        Some(path) => PluginsConfig::from_yaml(&read(path)?)
            .map_err(|error| in_file("PLUGINS", path)(error.to_string()))?,
        None => PluginsConfig::default(),
    };
    let plugins = Plugins {
        compiled: compiled.to_vec(),
        grants,
    };
    let runtime = Runtime::build(
        store.shared(),
        sink,
        catalog,
        config,
        &|name| std::env::var(name).ok(),
        plugins,
    )
    .await?;
    Ok(Opened {
        store,
        runtime,
        workers,
        definitions: places.definitions,
    })
}

/// Serves MCP on stdin and stdout until the client hangs up. `product` is
/// the binary's name, which also prefixes every setting.
///
/// # Errors
///
/// [`RunError`] if it can't start or the connection fails.
pub async fn run_stdio(
    product: &str,
    version: &str,
    plugins: &[Arc<dyn Plugin>],
) -> Result<(), RunError> {
    let Opened {
        store,
        runtime,
        definitions,
        ..
    } = open(product, plugins).await?;
    // The same files the server would read, checked the same way, so a bad
    // one or a missing front door stops it here too.
    let count = runtime.load_definitions(&definitions, Utc::now()).await?;
    eprintln!("{count} definitions loaded");
    let tools = runtime.mcp_tools();
    drop(runtime);
    let served = plugin_api::serve_stdio(product, version, tools)
        .await
        .map_err(RunError::Serve);
    store.close();
    served
}

/// Relays MCP on stdin and stdout to a running server, reading the server's
/// address and the owner key from the environment. It opens no store, so it
/// can run beside the server.
///
/// # Errors
///
/// [`RunError`] if the key is missing or stdin or stdout fails.
pub async fn run_connect(product: &str, url: Option<&str>) -> Result<(), RunError> {
    let prefix = product.to_uppercase();
    let owner_key = std::env::var(format!("{prefix}_OWNER_KEY")).unwrap_or_default();
    check_owner_key(&owner_key).map_err(|problem| RunError::OwnerKey {
        variable: format!("{prefix}_OWNER_KEY"),
        problem,
    })?;
    let url = url.map_or_else(|| format!("http://{DEFAULT_BIND}"), str::to_owned);
    crate::relay(&url, &owner_key, tokio::io::stdin(), tokio::io::stdout())
        .await
        .map_err(RunError::Serve)
}

/// Asks the server's `/health`, for a container's health check. It reads the
/// address from `{PREFIX}_BIND`; with none set there's no HTTP server to ask
/// (stdio, or a server only this host can reach), and it passes.
///
/// # Errors
///
/// [`RunError::Unhealthy`] unless the server answers 200 within five seconds.
pub async fn run_health(product: &str) -> Result<(), RunError> {
    let bind = std::env::var(format!("{}_BIND", product.to_uppercase())).ok();
    let Some(url) = health_url(bind.as_deref()) else {
        println!(
            "no {}_BIND, so no HTTP server to check",
            product.to_uppercase()
        );
        return Ok(());
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|error| RunError::Unhealthy(error.to_string()))?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| RunError::Unhealthy(format!("{url}: {error}")))?;
    if response.status().is_success() {
        println!("{url}: ok");
        Ok(())
    } else {
        Err(RunError::Unhealthy(format!("{url}: {}", response.status())))
    }
}

/// Serves the data lake over HTTP until the process ends. It's a process of
/// its own: it opens no store, and nothing starts it but its command.
///
/// # Errors
///
/// [`RunError::Lake`] when a setting is wrong, the lake doesn't open or its
/// address can't be served.
pub async fn run_lake(
    product: &str,
    tools: Vec<std::sync::Arc<dyn lake::LakeTool>>,
) -> Result<(), RunError> {
    let prefix = format!("{}_", product.to_uppercase());
    let config =
        lake::Config::from(&prefix, |name| std::env::var(name).ok()).map_err(RunError::Lake)?;
    let bind = std::env::var(format!("{prefix}BIND"))
        .ok()
        .filter(|bind| !bind.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1:8080".to_owned());
    lake::serve(config, bind.trim(), tools)
        .await
        .map_err(RunError::Lake)
}

/// `/health` at a bind address, an any-address host asked on loopback. None
/// for no bind, or an empty one.
pub(crate) fn health_url(bind: Option<&str>) -> Option<String> {
    let bind = bind.map(str::trim).filter(|bind| !bind.is_empty())?;
    let host_port = match bind.parse::<std::net::SocketAddr>() {
        Ok(address) if address.ip().is_unspecified() => {
            let loopback: std::net::IpAddr = if address.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            };
            std::net::SocketAddr::new(loopback, address.port()).to_string()
        }
        _ => bind.to_owned(),
    };
    Some(format!("http://{host_port}/health"))
}

/// Resolves when the process is told to stop.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// The server's owner key, checked, and the address it listens on.
fn server_settings(product: &str) -> Result<(String, String), RunError> {
    let prefix = product.to_uppercase();
    let owner_key = std::env::var(format!("{prefix}_OWNER_KEY")).unwrap_or_default();
    check_owner_key(&owner_key).map_err(|problem| RunError::OwnerKey {
        variable: format!("{prefix}_OWNER_KEY"),
        problem,
    })?;
    let bind = std::env::var(format!("{prefix}_BIND"))
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_BIND.to_owned());
    Ok((owner_key, bind))
}

/// Serves HTTP and runs the scheduler and workers, until the process is told
/// to stop. The store takes one process, so they all share this one.
///
/// # Errors
///
/// [`RunError`] if it can't start, or a definition file is wrong.
pub async fn run_server(
    product: &str,
    version: &str,
    plugins: &[Arc<dyn Plugin>],
) -> Result<(), RunError> {
    let (owner_key, bind) = server_settings(product)?;
    let Opened {
        store,
        runtime,
        workers,
        definitions,
    } = open(product, plugins).await?;
    // How people and keys are kept, before anything reads them: a queued
    // job's payer and the metrics read people, and neither waits for a key
    // to be checked, which is what declared them before.
    store
        .shared()
        .register_records(&crate::auth::declarations())
        .await
        .map_err(RunError::OpenStore)?;
    let runtime = runtime.with_definitions(definitions.clone());
    let count = runtime.load_definitions(&definitions, Utc::now()).await?;
    let router = runtime.http_router(product, version, &owner_key)?;
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|source| RunError::File {
            path: bind.clone(),
            source,
        })?;
    let installed = match runtime.plugins().join(", ") {
        none if none.is_empty() => "none".to_owned(),
        listed => listed,
    };
    eprintln!(
        "{count} definitions loaded, plugins: {installed}, {workers} workers, listening on {bind}"
    );

    let transport: Arc<dyn JobTransport> = Arc::new(StoreTransport(store.shared()));
    let options = WorkerOptions {
        concurrency: workers as usize,
        ..WorkerOptions::default()
    };
    let worker = Worker::new(
        Arc::clone(&transport),
        runtime.job_handlers(),
        options,
        format!("{product}-{}", std::process::id()),
    )
    .map(|worker| {
        Arc::new(worker.observed(Arc::clone(&runtime.metrics) as Arc<dyn work::JobObserver>))
    })?;
    let scheduler = Scheduler::new(store.shared(), transport);
    let (stop, shutdown) = watch::channel(false);
    let mut http_stop = shutdown.clone();
    let mut grace_stop = shutdown.clone();
    let serving = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = http_stop.wait_for(|stopping| *stopping).await;
        })
        .into_future();
    let pruning =
        crate::retention::keep_pruning(runtime.clone(), crate::retention::TICK, shutdown.clone());
    let (served, (), (), (), ()) = tokio::join!(
        async move {
            // A client that won't hang up can't hold the process open.
            let grace = async {
                let _ = grace_stop.wait_for(|stopping| *stopping).await;
                tokio::time::sleep(HTTP_GRACE).await;
            };
            tokio::select! {
                served = serving => served,
                () = grace => Ok(()),
            }
        },
        worker.run(shutdown.clone()),
        scheduler.run(SCHEDULER_TICK, shutdown),
        pruning,
        async {
            stop_signal().await;
            eprintln!("stopping");
            // Every run still going ends now, with its receipt, so the
            // grace period has finished runs to wait for.
            runtime.stop_runs();
            // Nobody can be left waiting on a channel nothing listens to.
            let _ = stop.send(true);
        },
    );
    drop(runtime);
    store.wait_unshared(STORE_GRACE).await;
    store.close();
    served.map_err(RunError::Serve)
}

/// Writes everything the store holds into `directory`, which must be new or
/// empty. Run it with the server stopped: `DuckDB` refuses a second process,
/// which keeps the export a snapshot.
///
/// # Errors
///
/// [`RunError`] if the store can't be opened or the export can't be made.
pub async fn run_export(
    product: &str,
    version: &str,
    plugins: &[Arc<dyn Plugin>],
    directory: &Path,
) -> Result<(), RunError> {
    let Opened { store, runtime, .. } = open(product, plugins).await?;
    drop(runtime);
    let shared = store.shared();
    let made = crate::archive::export(
        crate::archive::Source {
            store: shared.as_ref(),
            store_name: store.name(),
            runtime: &format!("{product} {version}"),
            now: Utc::now(),
        },
        directory,
    )
    .await;
    drop(shared);
    store.close();
    let manifest = made?;
    eprintln!(
        "exported to {}: {}",
        directory.display(),
        crate::archive::summary(&manifest.counts)
    );
    Ok(())
}

/// Loads an export into the store, which must be empty. The plugins that
/// wrote its records must be in this build, so their types are declared.
///
/// # Errors
///
/// [`RunError`] if the store can't be opened, or the import is refused or
/// fails.
pub async fn run_import(
    product: &str,
    plugins: &[Arc<dyn Plugin>],
    directory: &Path,
) -> Result<(), RunError> {
    let Opened { store, runtime, .. } = open(product, plugins).await?;
    // The core's own record types, beside the plugins' declared when the
    // runtime was built.
    runtime
        .harness_records()
        .await
        .map_err(RunError::OpenStore)?;
    store
        .shared()
        .register_records(&crate::auth::declarations())
        .await
        .map_err(RunError::OpenStore)?;
    drop(runtime);
    let shared = store.shared();
    let done = crate::archive::import(shared.as_ref(), directory).await;
    drop(shared);
    store.close();
    let counts = done?;
    eprintln!(
        "imported from {}: {}",
        directory.display(),
        crate::archive::summary(&counts)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_health_check_asks_the_bind_address_on_loopback() {
        assert_eq!(health_url(None), None);
        assert_eq!(health_url(Some(" ")), None);
        assert_eq!(
            health_url(Some("0.0.0.0:8080")).as_deref(),
            Some("http://127.0.0.1:8080/health")
        );
        assert_eq!(
            health_url(Some("[::]:9000")).as_deref(),
            Some("http://[::1]:9000/health")
        );
        assert_eq!(
            health_url(Some("127.0.0.1:3011")).as_deref(),
            Some("http://127.0.0.1:3011/health")
        );
        assert_eq!(
            health_url(Some("server:8080")).as_deref(),
            Some("http://server:8080/health")
        );
    }
}
