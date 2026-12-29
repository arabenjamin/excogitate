//! The lake against a real Postgres catalog: `LAKE_TEST_PG` names it
//! (`host=127.0.0.1 port=5432`), with a superuser `postgres` that trusts the
//! tests' connections, and the extensions are where
//! `scripts/fetch_duckdb_extensions.sh` puts them, or in `EXTENSION_DIR`.
//! Without it these pass without running, and say so, unless
//! `LAKE_TEST_REQUIRED` is set, as it is in CI.
//!
//! Each test makes its own database and data directory, and two roles: a
//! writer that owns the catalog and a reader that may only read it, as a
//! deployment has. The tables and transforms are `tests/fixture`'s.

#![allow(
    clippy::unwrap_used,
    reason = "a test's setup fails loudly, naming what failed"
)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use common::{fresh, tempfile_dir};
use lake::{Config, Lake, LakeTool, Settings};
use serde_json::{Value, json};

#[test]
fn rows_go_in_as_given_and_the_tables_say_so() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    let rows = vec![
        json!({"sensor": "roof", "value": 812}),
        json!({"sensor": "cellar", "value": 640}),
    ];
    assert_eq!(lake.append("raw.readings", "sensors", &rows).unwrap(), 2);
    let tables = lake.tables().unwrap();
    let reports = tables.iter().find(|t| t.name == "raw.readings").unwrap();
    assert_eq!(reports.rows, 2);
    assert!(reports.newest.is_some());
    assert_eq!(
        reports
            .columns
            .iter()
            .map(|(c, _)| c.as_str())
            .collect::<Vec<_>>(),
        ["received_at", "source", "body"]
    );
    let found = lake
        .query("SELECT body->>'$.sensor' AS sensor, (body->>'$.value')::INT AS value, source FROM raw.readings ORDER BY sensor DESC")
        .unwrap();
    assert_eq!(found.columns, ["sensor", "value", "source"]);
    assert_eq!(
        found.rows,
        vec![
            json!({"sensor": "roof", "value": 812, "source": "sensors"}),
            json!({"sensor": "cellar", "value": 640, "source": "sensors"})
        ]
    );
    assert_eq!(found.cut, None);
}

#[test]
fn the_reader_says_its_duckdb_settings_and_keeps_them_locked() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    // DuckDB reformats byte sizes on read-back (`20GB` may come back
    // `20.0 GB`), so those two are compared against what a scratch
    // connection of its own says the same string comes back as.
    let scratch = duckdb::Connection::open_in_memory().unwrap();
    for (setting, want) in [
        ("threads", settings.threads.to_string()),
        ("async_threads", settings.async_threads.to_string()),
    ] {
        let found = lake
            .query(&format!("SELECT current_setting('{setting}') AS v"))
            .unwrap();
        let got = match &found.rows[0]["v"] {
            Value::String(text) => text.trim().to_owned(),
            Value::Number(n) => n.to_string(),
            other => format!("{other}"),
        };
        assert_eq!(got, want, "{setting}");
    }
    for (setting, want) in [
        ("memory_limit", settings.memory_limit.as_str()),
        (
            "max_temp_directory_size",
            settings.temp_directory_size.as_str(),
        ),
    ] {
        scratch
            .execute_batch(&format!("SET {setting} = '{}';", want.replace('\'', "''")))
            .unwrap();
        let found = lake
            .query(&format!("SELECT current_setting('{setting}') AS v"))
            .unwrap();
        let mine = found.rows[0]["v"].as_str().unwrap_or_default().trim();
        let echo = scratch
            .query_row(&format!("SELECT current_setting('{setting}')"), [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap();
        assert_eq!(
            mine,
            echo.trim(),
            "{setting}: DuckDB's own way of saying {want}"
        );
    }
    // The temp directory is under the lake's data directory, on its disk.
    let found = lake
        .query("SELECT current_setting('temp_directory') AS v")
        .unwrap();
    let got = found.rows[0]["v"].as_str().unwrap_or_default();
    assert!(
        std::path::Path::new(got) == settings.data.join(".tmp"),
        "temp_directory {got} isn't {data}/.tmp",
        data = settings.data.to_string_lossy()
    );
    // The reader's configuration is still locked: a SET is refused.
    assert!(
        lake.query("SET threads = 12").is_err(),
        "the reader let a SET through"
    );
}

/// A bad thread count or temp-directory size is refused, naming the variable.
#[test]
fn a_bad_thread_count_or_size_is_refused() {
    let base = |bad: &str| -> Option<String> {
        match bad {
            "LAKE_KEY" => Some(TOOLS.to_owned()),
            "LAKE_SOURCES" => Some("sensors=raw.readings".to_owned()),
            "LAKE_KEY_SENSORS" => Some(SENSORS.to_owned()),
            "LAKE_CATALOG" | "LAKE_READER_CATALOG" => {
                Some("postgres:dbname=x host=y user=z".to_owned())
            }
            "LAKE_THREADS" | "LAKE_ASYNC_THREADS" => {
                if bad == "LAKE_THREADS" {
                    Some("0".to_owned())
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    assert!(Config::from("", base).is_err(), "LAKE_THREADS=0 was taken");
    assert!(
        Config::from("", |name| {
            if name == "LAKE_ASYNC_THREADS" {
                Some("many".to_owned())
            } else {
                base(name)
            }
        })
        .is_err(),
        "LAKE_ASYNC_THREADS=many was taken"
    );
    let config = Config::from("", base).unwrap_err();
    assert!(config.contains("LAKE_THREADS"), "{config}");

    // LAKE_TEMP_DIR_SIZE must be a size DuckDB takes.
    assert!(
        Config::from("", |name| if name == "LAKE_TEMP_DIR_SIZE" {
            Some("20".to_owned())
        } else {
            base(name)
        })
        .is_err(),
        "LAKE_TEMP_DIR_SIZE=20 was taken"
    );
    assert!(
        Config::from("", |name| if name == "LAKE_TEMP_DIR_SIZE" {
            Some("plenty".to_owned())
        } else {
            base(name)
        })
        .is_err(),
        "LAKE_TEMP_DIR_SIZE=plenty was taken"
    );

    // LAKE_MEMORY_LIMIT is a size DuckDB takes too.
    assert!(
        Config::from("", |name| if name == "LAKE_MEMORY_LIMIT" {
            Some("2560".to_owned())
        } else {
            base(name)
        })
        .is_err(),
        "LAKE_MEMORY_LIMIT=2560 was taken"
    );
    assert!(
        Config::from("", |name| if name == "LAKE_MEMORY_LIMIT" {
            Some("0GB".to_owned())
        } else {
            base(name)
        })
        .is_err(),
        "LAKE_MEMORY_LIMIT=0GB was taken"
    );
}

#[test]
fn the_reader_cannot_write_or_reach_outside_the_lake() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    lake.append("raw.readings", "sensors", &[json!({"x": 1})])
        .unwrap();
    for (what, sql) in [
        (
            "insert",
            "INSERT INTO raw.readings VALUES (now(), 'me', '{}')",
        ),
        ("delete", "DELETE FROM raw.readings"),
        ("drop", "DROP TABLE raw.readings"),
        ("read a file", "SELECT * FROM read_csv('/etc/passwd')"),
        ("copy out", "COPY (SELECT 1) TO '/tmp/out.csv'"),
        ("attach", "ATTACH '/tmp/x.db' AS x"),
        ("install", "INSTALL httpfs"),
        ("unlock", "SET enable_external_access = true"),
        (
            "the catalog itself",
            "SELECT * FROM postgres_scan('dbname=postgres', 'public', 'ducklake_snapshot')",
        ),
        ("two statements", "SELECT 1; SELECT 2"),
    ] {
        assert!(lake.query(sql).is_err(), "{what} was allowed: {sql}");
    }
    assert_eq!(
        lake.query("SELECT count(*) AS n FROM raw.readings")
            .unwrap()
            .rows,
        vec![json!({"n": 1})]
    );
}

#[test]
fn a_cut_result_says_so() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    let found = lake.query("SELECT range AS n FROM range(5000)").unwrap();
    assert_eq!(found.rows.len(), lake::engine::MAX_ROWS);
    assert!(
        found
            .cut
            .as_deref()
            .is_some_and(|cut| cut.contains("there are more")),
        "{found:?}"
    );
    let whole = lake.query("SELECT range AS n FROM range(10)").unwrap();
    assert_eq!((whole.rows.len(), whole.cut), (10, None));
}

#[test]
fn a_bad_row_stores_none_of_the_call() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    // A table that doesn't exist fails the call, and nothing lands anywhere.
    assert!(lake.append("raw.nope", "x", &[json!({"a": 1})]).is_err());
    assert_eq!(
        lake.query("SELECT count(*) AS n FROM raw.readings")
            .unwrap()
            .rows,
        vec![json!({"n": 0})]
    );
}

#[test]
fn time_travel_reads_an_old_snapshot() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    lake.append("raw.readings", "sensors", &[json!({"n": 1})])
        .unwrap();
    let version = lake
        .query("SELECT max(snapshot_id) AS v FROM ducklake_snapshots('lake')")
        .unwrap()
        .rows[0]["v"]
        .clone();
    lake.append("raw.readings", "sensors", &[json!({"n": 2})])
        .unwrap();
    let now = lake
        .query("SELECT count(*) AS n FROM raw.readings")
        .unwrap()
        .rows;
    let then = lake
        .query(&format!(
            "SELECT count(*) AS n FROM raw.readings AT (VERSION => {version})"
        ))
        .unwrap()
        .rows;
    assert_eq!((now, then), (vec![json!({"n": 2})], vec![json!({"n": 1})]));
}

const TOOLS: &str = "tools-key-tools-key-tools-key";

const SENSORS: &str = "source-key-source-key-source-key";

const SEARCH: &str = "search-key-search-key-search-key";

fn config(settings: &Settings) -> Config {
    config_with(settings, None)
}

/// The test settings, with an embedder at `embed` if given.
fn config_with(settings: &Settings, embed: Option<&str>) -> Config {
    let env = |name: &str| -> Option<String> {
        match name {
            "LAKE_EMBED_URL" => embed.map(str::to_owned),
            "LAKE_KEY" => Some(TOOLS.to_owned()),
            "LAKE_SEARCH_KEY" => Some(SEARCH.to_owned()),
            "LAKE_SOURCES" => Some("sensors=raw.readings|raw.events".to_owned()),
            "LAKE_KEY_SENSORS" => Some(SENSORS.to_owned()),
            "LAKE_CATALOG" => Some(settings.writer_catalog.clone()),
            "LAKE_READER_CATALOG" => Some(settings.reader_catalog.clone()),
            "LAKE_DATA" => Some(settings.data.to_string_lossy().into_owned()),
            "EXTENSION_DIR" => Some(settings.extensions.to_string_lossy().into_owned()),
            "LAKE_TABLES" => Some(settings.tables.to_string_lossy().into_owned()),
            "LAKE_TRANSFORMS" => Some(settings.transforms.to_string_lossy().into_owned()),
            // Never on their own: the tests run them.
            "LAKE_TRANSFORM_MINUTES" | "LAKE_HOUSEKEEP_HOURS" => Some("0".to_owned()),
            _ => None,
        }
    };
    Config::from("", env).unwrap()
}

/// The service on a free port, over a fresh lake: its base URL.
async fn start() -> Option<(String, tempfile_dir::Dir)> {
    start_with(vec![]).await
}

/// [`start`], with a deployment's own tools.
async fn start_with(tools: Vec<Arc<dyn LakeTool>>) -> Option<(String, tempfile_dir::Dir)> {
    let (settings, dir) = fresh()?;
    let config = config(&settings);
    let lake = Lake::open(&settings).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, lake::router(config, lake, tools))
            .await
            .unwrap();
    });
    Some((base, dir))
}

async fn append(base: &str, key: &str, body: Value) -> u16 {
    reqwest::Client::new()
        .post(format!("{base}/append"))
        .header("x-lake-key", key)
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn call(base: &str, key: &str, name: &str, arguments: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .header("x-lake-key", key)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn a_source_appends_only_to_its_own_tables() {
    let Some((base, _dir)) = start().await else {
        return;
    };
    let row = |table: &str| json!({"table": table, "rows": [{"sensor": "roof"}]});
    assert_eq!(append(&base, SENSORS, row("raw.readings")).await, 200);
    assert_eq!(
        append(&base, SENSORS, row("raw.unread")).await,
        403,
        "not its table"
    );
    assert_eq!(
        append(&base, TOOLS, row("raw.readings")).await,
        401,
        "the tools' key isn't a source's"
    );
    assert_eq!(
        append(&base, "nope-nope-nope-nope-nope-nope", row("raw.readings")).await,
        401
    );
    assert_eq!(
        append(&base, SENSORS, json!({"table": "raw.readings", "rows": []})).await,
        400
    );
    let health = reqwest::get(format!("{base}/health")).await.unwrap();
    assert_eq!(health.status().as_u16(), 200);
}

#[tokio::test]
async fn the_tools_answer_their_own_key_and_no_other() {
    let Some((base, _dir)) = start().await else {
        return;
    };
    assert_eq!(
        append(
            &base,
            SENSORS,
            json!({"table": "raw.readings", "rows": [{"sensor": "roof"}]})
        )
        .await,
        200
    );
    let tables = call(&base, TOOLS, "tables", json!({})).await;
    assert!(
        tables["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("raw.readings: 1 rows"),
        "{tables}"
    );
    let found = call(
        &base,
        TOOLS,
        "query",
        json!({"sql": "SELECT body->>'$.sensor' AS m FROM raw.readings"}),
    )
    .await;
    assert_eq!(
        found["result"]["structuredContent"]["rows"],
        json!([{"m": "roof"}]),
        "{found}"
    );
    let refused = call(
        &base,
        TOOLS,
        "query",
        json!({"sql": "DELETE FROM raw.readings"}),
    )
    .await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    // A column named as the query once was named: its value came back in place
    // of the row .
    let named = call(
        &base,
        TOOLS,
        "query",
        json!({"sql": "SELECT 1 AS q, 2 AS n"}),
    )
    .await;
    assert_eq!(
        named["result"]["structuredContent"]["rows"],
        json!([{"q": 1, "n": 2}]),
        "{named}"
    );
    let odd = call(&base, TOOLS, "nothing", json!({})).await;
    assert_eq!(
        odd["error"]["message"], "the tools are tables, query",
        "{odd}"
    );
    let wrong = call(&base, SENSORS, "tables", json!({})).await;
    assert_eq!(
        wrong["error"], "no key, or not this one",
        "a source's key doesn't open the tools: {wrong}"
    );
}

#[test]
fn a_catalog_address_never_holds_a_password() {
    let env = |name: &str| -> Option<String> {
        match name {
            "LAKE_KEY" => Some(TOOLS.to_owned()),
            "LAKE_CATALOG" => {
                Some("postgres:dbname=c host=h user=lake password=hunter2".to_owned())
            }
            "LAKE_READER_CATALOG" => Some("postgres:dbname=c host=h user=lake_reader".to_owned()),
            _ => None,
        }
    };
    assert!(Config::from("", env).unwrap_err().contains("PGPASSFILE"));
}

/// The product's prefix is on each variable read, and in what's said of it.
#[test]
fn settings_are_read_and_named_with_their_prefix() {
    let env = |name: &str| match name {
        "APP_LAKE_KEY" => Some(TOOLS.to_owned()),
        "APP_LAKE_SOURCES" => Some("sensors=raw.readings".to_owned()),
        _ => None,
    };
    let refused = Config::from("APP_", env).unwrap_err();
    assert!(
        refused.starts_with("APP_LAKE_KEY_SENSORS must"),
        "{refused}"
    );
    let refused = Config::from("OTHER_", env).unwrap_err();
    assert!(refused.starts_with("OTHER_LAKE_KEY must"), "{refused}");
}

/// A deployment's own tool.
#[derive(Debug)]
struct LastReading;

impl LakeTool for LastReading {
    fn name(&self) -> &'static str {
        "last_reading"
    }

    fn description(&self) -> &'static str {
        "The newest reading."
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "additionalProperties": false, "properties": {}})
    }

    fn call(&self, lake: &Lake, arguments: Value) -> Result<Value, String> {
        if arguments != json!({}) {
            return Err("it takes nothing".to_owned());
        }
        let found =
            lake.query("SELECT max_by(body->>'$.value', received_at) AS v FROM raw.readings")?;
        Ok(json!({"value": found.rows[0]["v"]}))
    }
}

/// A deployment's tool is listed after the lake's own, and answers or refuses
/// in the same shape.
#[tokio::test]
async fn a_deployment_adds_its_own_tools() {
    let Some((base, _dir)) = start_with(vec![Arc::new(LastReading)]).await else {
        return;
    };
    let row = json!({"table": "raw.readings", "rows": [{"value": "7"}]});
    assert_eq!(append(&base, SENSORS, row).await, 200);
    let listed: Value = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .header("x-lake-key", TOOLS)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["tables", "query", "last_reading"]);
    let found = call(&base, TOOLS, "last_reading", json!({})).await;
    assert_eq!(
        found["result"]["structuredContent"],
        json!({"value": "7"}),
        "{found}"
    );
    let refused = call(&base, TOOLS, "last_reading", json!({"x": 1})).await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let other = call(&base, SENSORS, "last_reading", json!({})).await;
    assert_eq!(other["error"], "no key, or not this one");
}

/// The rows a transform left, by its table's name.
fn rows_of(runs: &[lake::Run], name: &str) -> Option<i64> {
    runs.iter()
        .find(|run| run.name == name)
        .and_then(|run| run.rows)
}

/// A transform that fails is kept with its error, leaves its table as it was,
/// and the others still run.
#[test]
fn a_failed_transform_is_kept_and_the_rest_run() {
    let Some((mut settings, dir)) = fresh() else {
        return;
    };
    let transforms = dir.path().join("transforms");
    std::fs::create_dir_all(&transforms).unwrap();
    std::fs::write(
        transforms.join("clean.broken.sql"),
        "CREATE OR REPLACE TABLE clean.broken AS SELECT no_such_column FROM raw.readings;",
    )
    .unwrap();
    std::fs::write(
        transforms.join("clean.counted.sql"),
        "CREATE OR REPLACE TABLE clean.counted AS SELECT count(*) AS n FROM raw.readings;",
    )
    .unwrap();
    std::fs::write(transforms.join("notes.sql"), "SELECT 1;").unwrap();
    settings.transforms = transforms;
    let lake = Lake::open(&settings).unwrap();
    let runs = lake.transform().unwrap();
    assert_eq!(runs.len(), 3, "{runs:#?}");
    assert!(
        runs[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("no_such_column")),
        "{runs:#?}"
    );
    assert_eq!(
        (runs[1].name.as_str(), runs[1].rows),
        ("clean.counted", Some(1))
    );
    assert!(
        runs[2]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("isn't named schema.table.sql")),
        "{runs:#?}"
    );
    let kept = lake
        .query("SELECT name, error IS NOT NULL AS failed FROM ops.transform_runs ORDER BY name")
        .unwrap();
    assert_eq!(
        kept.rows,
        vec![
            json!({"name": "clean.broken", "failed": true}),
            json!({"name": "clean.counted", "failed": false}),
            json!({"name": "notes", "failed": true}),
        ]
    );
    assert!(lake.query("SELECT * FROM clean.broken").is_err());
}

fn reading(sensor: &str, at: &str, value: f64) -> Value {
    json!({"sensor": sensor, "at": at, "value": value})
}

/// Two sensors over two days, one reading sent again with another value.
fn some_readings(lake: &Lake) {
    for (sensor, at, value) in [
        ("roof", "2026-01-01T06:00:00+00:00", 2.0),
        ("roof", "2026-01-01T18:00:00+00:00", 9.0),
        ("roof", "2026-01-01T18:00:00+00:00", 4.0),
        ("roof", "2026-01-02T06:00:00+00:00", 1.0),
        ("cellar", "2026-01-01T06:00:00+00:00", 11.0),
    ] {
        lake.append("raw.readings", "sensors", &[reading(sensor, at, value)])
            .unwrap();
    }
}

fn some_events(lake: &Lake) {
    let events = [
        json!({"kind": "door"}),
        json!({"kind": "bell"}),
        json!({"kind": "door"}),
    ];
    lake.append("raw.events", "sensors", &events).unwrap();
}

/// Raw rows become typed ones, the last word on each standing, and those
/// become what a question reads.
#[test]
fn readings_become_days() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    some_readings(&lake);
    let runs = lake.transform().unwrap();
    assert_eq!(rows_of(&runs, "clean.readings"), Some(4), "{runs:#?}");
    let days = lake
        .query("SELECT sensor, day::VARCHAR AS day, readings, mean FROM marts.readings_daily ORDER BY ALL")
        .unwrap();
    assert_eq!(
        days.rows,
        vec![
            json!({"sensor": "cellar", "day": "2026-01-01", "readings": 1, "mean": 11.0}),
            json!({"sensor": "roof", "day": "2026-01-01", "readings": 2, "mean": 3.0}),
            json!({"sensor": "roof", "day": "2026-01-02", "readings": 1, "mean": 1.0}),
        ]
    );
}

/// Housekeeping writes the catalog's small appends out as files, lets old
/// snapshots go and keeps each step; the data reads the same after.
#[test]
fn housekeeping_keeps_the_data_and_each_step() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    some_readings(&lake);
    lake.transform().unwrap();
    lake.transform().unwrap();
    let before = lake
        .query("SELECT count(*) AS n FROM raw.readings")
        .unwrap();
    let files = |lake: &Lake| {
        lake.query("SELECT count(*) AS files FROM ducklake_list_files('lake', 'readings', schema => 'raw')")
            .unwrap()
            .rows
    };
    // Small appends live in the catalog until housekeeping writes them out.
    assert_eq!(files(&lake), vec![json!({"files": 0})]);
    let steps = lake.housekeep(0).unwrap();
    assert_eq!(
        steps
            .iter()
            .map(|s| (s.name.as_str(), s.error.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("flush_inlined_data", None),
            ("merge_adjacent_files", None),
            ("expire_snapshots", None),
            ("cleanup_old_files", None),
            ("delete_orphaned_files", None),
        ],
        "{steps:#?}"
    );
    assert_eq!(files(&lake), vec![json!({"files": 1})]);
    assert!(
        steps[2].rows.is_some_and(|n| n > 0),
        "no snapshot let go: {steps:#?}"
    );
    assert_eq!(
        lake.query("SELECT count(*) AS n FROM raw.readings")
            .unwrap()
            .rows,
        before.rows
    );
    assert_eq!(
        lake.query("SELECT count(*) AS n FROM marts.readings_daily")
            .unwrap()
            .rows,
        vec![json!({"n": 3})]
    );
    let kept = lake
        .query("SELECT count(*) AS n, count(error) AS failed FROM ops.housekeeping_runs")
        .unwrap();
    assert_eq!(kept.rows, vec![json!({"n": 5, "failed": 0})]);
    // And the lake carries on: appends and transforms after it.
    lake.append(
        "raw.readings",
        "sensors",
        &[reading("cellar", "2026-01-02T06:00:00+00:00", 12.0)],
    )
    .unwrap();
    let runs = lake.transform().unwrap();
    assert_eq!(rows_of(&runs, "marts.readings_daily"), Some(4), "{runs:#?}");
}

/// Letting snapshots go never holds the writer: it can take
/// minutes, and no source should wait that long.
#[test]
fn snapshots_are_let_go_without_the_writer() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = std::sync::Arc::new(Lake::open(&settings).unwrap());
    lake.append("raw.readings", "sensors", &[json!({"sensor": "roof"})])
        .unwrap();
    let gone = lake
        .while_writing(|| {
            // On a thread, so one that waits for the writer fails the test
            // instead of hanging it.
            let (told, wait) = std::sync::mpsc::channel();
            let lake = std::sync::Arc::clone(&lake);
            std::thread::spawn(move || told.send(lake.expire(0)));
            wait.recv_timeout(std::time::Duration::from_secs(20))
        })
        .unwrap()
        .expect("it waited for the writer")
        .unwrap();
    assert!(gone > 0);
}

/// Appends and transforms carry on while housekeeping runs, and nothing is
/// lost or refused.
#[test]
fn appends_and_transforms_run_beside_housekeeping() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = std::sync::Arc::new(Lake::open(&settings).unwrap());
    some_readings(&lake);
    lake.transform().unwrap();
    let count = |lake: &Lake| {
        lake.query("SELECT count(*) AS n FROM raw.events")
            .unwrap()
            .rows[0]["n"]
            .as_i64()
            .unwrap()
    };
    let changes = |lake: &Lake| {
        lake.query("SELECT * FROM marts.readings_daily ORDER BY ALL")
            .unwrap()
            .rows
    };
    let before = changes(&lake);
    let keeping = std::sync::Arc::clone(&lake);
    let keeper = std::thread::spawn(move || {
        (0..2)
            .flat_map(|_| keeping.housekeep(0).unwrap())
            .collect::<Vec<_>>()
    });
    let mut sent = 0;
    while !keeper.is_finished() || sent == 0 {
        lake.append("raw.events", "sensors", &[json!({"n": sent})])
            .unwrap();
        sent += 1;
        let runs = lake.transform().unwrap();
        assert!(runs.iter().all(|r| r.error.is_none()), "{runs:#?}");
    }
    let steps = keeper.join().unwrap();
    assert!(steps.iter().all(|s| s.error.is_none()), "{steps:#?}");
    assert_eq!(count(&lake), sent);
    assert_eq!(changes(&lake), before);
    // And the catalog still opens, with all of it there.
    drop(lake);
    let lake = Lake::open(&settings).unwrap();
    assert_eq!(count(&lake), sent);
    assert_eq!(changes(&lake), before);
}

/// Snapshots younger than the days kept stay, and time travel with them.
#[test]
fn young_snapshots_are_kept() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    lake.append("raw.readings", "sensors", &[json!({"sensor": "roof"})])
        .unwrap();
    let count = |lake: &Lake| {
        lake.query("SELECT min(snapshot_id) AS first FROM ducklake_snapshots('lake')")
            .unwrap()
            .rows
    };
    let before = count(&lake);
    let steps = lake.housekeep(7).unwrap();
    assert_eq!(steps[2].rows, Some(0), "{steps:#?}");
    assert_eq!(steps[2].error, None);
    assert_eq!(count(&lake), before);
}

fn document(repo: &str, path: &str, status: &str, sections: &[(&str, &str)]) -> Value {
    json!({"repo": repo, "path": path, "url": format!("https://example.com/{repo}/{path}"), "title": path,
           "status": status, "commit": "abc1234", "sha256": "x",
           "sections": sections.iter().map(|(h, t)| json!({"heading": h, "text": t})).collect::<Vec<_>>()})
}

/// Two documents in, and a third in and then taken out of its repo.
fn three_documents(lake: &Lake) {
    let docs = [
        document(
            "handbook",
            "docs/LAKE.md",
            "current",
            &[
                (
                    "The lake",
                    "DuckLake on a Postgres catalog, files on a disk.",
                ),
                (
                    "Housekeeping",
                    "Expire snapshots after thirty days; flush inlined rows daily.",
                ),
            ],
        ),
        document(
            "archive",
            "docs/VAULT_PLAN.md",
            "old",
            &[("Vault", "Secrets sealed with age, a Postgres-free design.")],
        ),
        document(
            "archive",
            "docs/GONE.md",
            "old",
            &[("Gone", "Postgres catalogs everywhere.")],
        ),
    ];
    lake.append("raw.documents", "documents", &docs).unwrap();
    // Taken out of its repo since.
    lake.append(
        "raw.documents",
        "documents",
        &[json!({"repo": "archive", "path": "docs/GONE.md", "removed": true})],
    )
    .unwrap();
}

/// Documents become sections that `/search` finds by their words, best
/// first, old ones saying so; `/item` gives one whole; a document taken out
/// of its repo is gone; only the search key reads.
#[tokio::test]
async fn the_documents_are_searched_by_their_words() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    // Before any document: nothing, not an error.
    assert_eq!(lake.search("openssl", 5).unwrap(), vec![]);
    three_documents(&lake);
    lake.transform().unwrap();
    assert_eq!(lake.index().unwrap(), 3);

    let hits = lake.search("postgres catalog", 5).unwrap();
    let found: Vec<(&str, Option<&str>)> = hits
        .iter()
        .map(|h| (h.id.as_str(), h.status.as_deref()))
        .collect();
    assert_eq!(
        found,
        [
            ("handbook:docs/LAKE.md#1", Some("current")),
            ("archive:docs/VAULT_PLAN.md#1", Some("old"))
        ],
        "{hits:#?}"
    );
    assert!(hits[0].score > hits[1].score);
    assert_eq!(hits[0].heading.as_deref(), Some("The lake"));
    assert_eq!(
        lake.search("snapshots", 5).unwrap()[0].id,
        "handbook:docs/LAKE.md#2"
    );
    assert_eq!(lake.search("nothing matches this", 5).unwrap(), vec![]);

    found_by_meaning(&lake);

    let config = config(&settings);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, lake::router(config, lake, vec![]))
            .await
            .unwrap();
    });
    let get = |path: String, key: &'static str| {
        let base = base.clone();
        async move {
            let response = reqwest::Client::new()
                .get(format!("{base}{path}"))
                .header("x-lake-key", key)
                .send()
                .await
                .unwrap();
            (
                response.status().as_u16(),
                response.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let (status, body) = get("/search?q=sealed%20secrets&limit=3".to_owned(), SEARCH).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["by"], "words",
        "no embedder: words alone, and it says so"
    );
    assert_eq!(body["hits"][0]["id"], "archive:docs/VAULT_PLAN.md#1");
    assert_eq!(
        body["hits"][0]["url"],
        "https://example.com/archive/docs/VAULT_PLAN.md"
    );
    // Only the search key: not a source's, and not the tools' either.
    assert_eq!(get("/search?q=vault".to_owned(), SENSORS).await.0, 401);
    assert_eq!(get("/search?q=vault".to_owned(), TOOLS).await.0, 401);
    let (_, whole) = get("/item?id=handbook:docs/LAKE.md%232".to_owned(), SEARCH).await;
    assert_eq!(
        whole["item"]["text"],
        "Expire snapshots after thirty days; flush inlined rows daily."
    );
    let (_, none) = get("/item?id=archive:docs/GONE.md%231".to_owned(), SEARCH).await;
    assert_eq!(none["item"], Value::Null);
}

/// A stand-in embedder: a text about secrets points one way, anything else
/// another; `broken` answers 500.
async fn embedder(broken: bool) -> String {
    let app = axum::Router::new().route(
        "/v1/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
            if broken {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({})),
                );
            }
            let data: Vec<Value> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let text = text.as_str().unwrap().to_lowercase();
                    let v = if text.contains("vault") || text.contains("keeping keys") {
                        [1.0, 0.0]
                    } else {
                        [0.0, 1.0]
                    };
                    json!({"index": i, "embedding": v})
                })
                .collect();
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({"data": data})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// With an embedder, the sections are embedded in the background, and
/// `/search` finds one by meaning that shares no word with the query; with
/// one that fails, words alone, and the answer says why.
#[tokio::test]
async fn the_documents_are_searched_by_meaning_too() {
    for broken in [false, true] {
        let Some((settings, _dir)) = fresh() else {
            return;
        };
        let lake = Lake::open(&settings).unwrap();
        three_documents(&lake);
        lake.transform().unwrap();
        lake.index().unwrap();
        let url = embedder(broken).await;
        let config = config_with(&settings, Some(&url));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, lake::router(config, lake, vec![]))
                .await
                .unwrap();
        });
        let ask = || async {
            reqwest::Client::new()
                .get(format!("{base}/search?q=keeping%20keys&limit=3"))
                .header("x-lake-key", SEARCH)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };
        let mut body = ask().await;
        // The background round embeds at its start; give it a moment.
        for _ in 0..50 {
            if broken || body["hits"].as_array().is_some_and(|h| !h.is_empty()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            body = ask().await;
        }
        if broken {
            assert!(
                body["by"]
                    .as_str()
                    .unwrap()
                    .starts_with("words only: the embedder answered 500"),
                "{body}"
            );
            assert_eq!(body["hits"], json!([]), "no word matches: {body}");
        } else {
            assert_eq!(body["by"], "words and meaning");
            assert_eq!(
                body["hits"][0]["id"], "archive:docs/VAULT_PLAN.md#1",
                "{body}"
            );
            assert_eq!(body["hits"][0]["matched"], "meaning");
            assert_eq!(
                body["hits"].as_array().unwrap().len(),
                1,
                "the others aren't close: {body}"
            );
        }
    }
}

/// The three documents' sections, given vectors, found by meaning: one a
/// query points at matches by meaning alone, one by words, one by both;
/// indexed again unchanged, none waits.
fn found_by_meaning(lake: &Lake) {
    // By meaning too: each section waits for a vector until given one; a
    // query's vector finds the section it points at, words or not.
    let waiting = lake.unembedded(10).unwrap();
    assert_eq!(waiting.len(), 3);
    let direction = |text: &str| -> Vec<f32> {
        if text.contains("Vault") {
            vec![1.0, 0.0, 0.0]
        } else if text.contains("snapshots") {
            vec![0.0, 0.0, 2.0]
        } else {
            vec![0.0, 1.0, 0.0]
        }
    };
    let got: Vec<(u64, Vec<f32>)> = waiting.iter().map(|(h, t)| (*h, direction(t))).collect();
    assert_eq!(lake.embedded(got).unwrap(), (3, 0));
    let vault = [0.9, 0.1, 0.0];
    let hits = lake.search_by("snapshots", 5, Some(&vault)).unwrap();
    let found: Vec<(&str, Option<&str>)> =
        hits.iter().map(|h| (h.id.as_str(), h.matched)).collect();
    // Each first in its list, so tied: the current document goes ahead of
    // the archive's old one (OLD_WEIGHT).
    assert_eq!(
        found,
        [
            ("handbook:docs/LAKE.md#2", Some("words")),
            ("archive:docs/VAULT_PLAN.md#1", Some("meaning")),
        ],
        "{hits:#?}"
    );
    assert!(hits[0].score.unwrap() > hits[1].score.unwrap(), "{hits:#?}");
    // How close each is in meaning: the vault plan nearly the query's
    // direction, the snapshots section at right angles to it.
    let close: Vec<f32> = hits.iter().map(|h| h.similarity.unwrap()).collect();
    assert!(close[0].abs() < 1e-6 && close[1] > 0.99, "{close:?}");
    let both = lake
        .search_by("snapshots", 5, Some(&[0.0, 0.0, 1.0]))
        .unwrap();
    assert_eq!((both.len(), both[0].matched), (1, Some("both")));
    // Indexed again unchanged: nothing waits, nothing is embedded twice.
    assert_eq!(lake.index().unwrap(), 3);
    assert_eq!(lake.unembedded(10).unwrap(), vec![]);
}

/// The tables `tables/*.sql` make, by name.
fn made_by_tables() -> std::collections::BTreeSet<String> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/tables");
    let mut known = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let sql = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for part in sql.split("CREATE TABLE IF NOT EXISTS ").skip(1) {
            known.insert(part.split_whitespace().next().unwrap().to_owned());
        }
    }
    known
}

fn repo_transforms() -> Vec<(String, String)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/transforms");
    let mut files: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "sql"))
        .map(|p| {
            (
                p.file_stem().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&p).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

fn set(names: &[&str]) -> std::collections::BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

/// Every transform here maps, and an append makes stale what reads it, near
/// or far.
#[test]
fn every_transform_in_the_repo_maps() {
    let map = lake::TransformMap::build(&repo_transforms(), &made_by_tables()).unwrap();
    assert_eq!(map.reads.len(), repo_transforms().len());
    assert_eq!(
        map.downstream(&set(&["raw.readings"])),
        set(&[
            "clean.readings",
            "marts.quiet_sensors",
            "marts.readings_daily"
        ])
    );
    assert_eq!(
        map.downstream(&set(&["raw.events"])),
        set(&["marts.events_by_kind"])
    );
    assert_eq!(map.downstream(&set(&["raw.unread"])), set(&[]));
}

/// A transform that reads a table nothing makes, or one that runs after it,
/// is refused; comments and badly named files don't count.
#[test]
fn a_map_refuses_what_it_cant_order() {
    let known = set(&["raw.a"]);
    let file = |name: &str, sql: &str| (name.to_owned(), sql.to_owned());
    let ok = lake::TransformMap::build(
        &[
            file("clean.a", "-- reads raw.ghost in a comment only\nCREATE OR REPLACE TABLE clean.a AS SELECT * FROM lake.raw.a;"),
            file("marts.a", "CREATE OR REPLACE TABLE marts.a AS SELECT * FROM clean.a JOIN raw.a USING (x);"),
            file("notes", "SELECT * FROM raw.nowhere;"),
        ],
        &known,
    )
    .unwrap();
    assert_eq!(ok.reads["clean.a"], set(&["raw.a"]));
    assert_eq!(ok.reads["marts.a"], set(&["clean.a", "raw.a"]));
    assert!(!ok.reads.contains_key("notes"));
    assert_eq!(
        ok.downstream(&set(&["raw.a"])),
        set(&["clean.a", "marts.a"])
    );

    let unknown = lake::TransformMap::build(&[file("clean.a", "SELECT * FROM raw.ghost")], &known);
    assert!(unknown.unwrap_err().contains("raw.ghost"));
    let later = lake::TransformMap::build(
        &[
            file("clean.a", "SELECT * FROM marts.a"),
            file("marts.a", "SELECT * FROM raw.a"),
        ],
        &known,
    );
    assert!(later.unwrap_err().contains("runs after it"));
}

/// Stale tables are due once nothing new came for the quiet time, or the
/// cap has passed since the first, whichever is sooner; never when empty.
#[test]
fn stale_tables_wait_for_quiet_or_the_cap() {
    use std::time::{Duration, Instant};
    let (quiet, cap) = (Duration::from_secs(30), Duration::from_secs(120));
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut stale = lake::Stale::default();
    assert!(!stale.due(at(500), quiet, cap));
    stale.mark("raw.a", at(0));
    assert!(!stale.due(at(29), quiet, cap));
    assert!(stale.due(at(30), quiet, cap));
    // A burst: every 20 s keeps it quiet-less, until the cap.
    for s in (20..=100).step_by(20) {
        stale.mark("raw.b", at(s));
    }
    assert!(!stale.due(at(119), quiet, cap));
    assert!(stale.due(at(120), quiet, cap));
    assert_eq!(stale.take(), set(&["raw.a", "raw.b"]));
    assert!(!stale.due(at(500), quiet, cap));
}

/// After an append only what's downstream runs, and each run says why.
#[test]
fn an_append_runs_only_what_it_made_stale_and_says_why() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    let runs = lake.transform_after(&set(&["raw.readings"])).unwrap();
    let names: Vec<&str> = runs.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "clean.readings",
            "marts.quiet_sensors",
            "marts.readings_daily"
        ]
    );
    assert!(runs.iter().all(|r| r.error.is_none()), "{runs:#?}");
    assert_eq!(
        lake.transform_after(&set(&["raw.unread"])).unwrap(),
        Vec::new()
    );
    lake.transform().unwrap();
    let kept = lake
        .query("SELECT cause, count(*) AS n FROM ops.transform_runs GROUP BY cause ORDER BY cause")
        .unwrap();
    assert_eq!(
        kept.rows,
        vec![
            json!({"cause": "append raw.readings", "n": 3}),
            json!({"cause": "hourly", "n": repo_transforms().len()}),
        ]
    );
}

fn names(runs: &[lake::Run]) -> std::collections::BTreeSet<String> {
    assert!(runs.iter().all(|r| r.error.is_none()), "{runs:#?}");
    runs.iter().map(|r| r.name.clone()).collect()
}

/// How many times the catalog's tables have been made, changed or dropped.
fn schema_version(lake: &Lake) -> i64 {
    lake.query("SELECT max(schema_version) AS v FROM ducklake_snapshots('lake')")
        .unwrap()
        .rows[0]["v"]
        .as_i64()
        .unwrap()
}

/// Every transform here fills the table it has: run again, over new rows too,
/// none of them makes a table, and the rows are the ones a new
/// lake's first run gives.
#[test]
fn a_transform_run_again_fills_its_table_and_makes_none() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    let all: std::collections::BTreeSet<String> = repo_transforms()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names(&lake.transform().unwrap()), all);
    let made = schema_version(&lake);
    // Empty tables filled, then full ones emptied and filled again.
    some_events(&lake);
    some_readings(&lake);
    three_documents(&lake);
    for _ in 0..2 {
        let runs = lake
            .transform_whole_every(std::time::Duration::ZERO)
            .unwrap();
        assert_eq!(names(&runs), all);
    }
    assert_eq!(
        schema_version(&lake),
        made,
        "a transform made its table anew"
    );

    let Some((settings, _other_dir)) = fresh() else {
        return;
    };
    let once = Lake::open(&settings).unwrap();
    some_events(&once);
    some_readings(&once);
    three_documents(&once);
    assert_eq!(names(&once.transform().unwrap()), all);
    let mut filled = 0;
    for name in &all {
        // When each row came differs between the two lakes.
        let sql = format!(
            "SELECT COLUMNS(lambda c: c NOT IN ('received_at', 'read_at')) FROM {name} ORDER BY ALL"
        );
        let (again, first) = (lake.query(&sql).unwrap(), once.query(&sql).unwrap());
        assert_eq!(again.rows, first.rows, "{name}");
        filled += usize::from(!first.rows.is_empty());
    }
    assert!(filled == 5, "only {filled} tables had rows to compare");
}

/// A transform whose columns changed makes its table anew, on the next hourly
/// run; one that then fails leaves the last rows, and is tried again.
#[test]
fn a_transform_whose_sql_changed_runs_and_may_change_its_columns() {
    let Some((mut settings, dir)) = fresh() else {
        return;
    };
    let transforms = dir.path().join("transforms");
    std::fs::create_dir_all(&transforms).unwrap();
    settings.transforms.clone_from(&transforms);
    let write = |query: &str| {
        std::fs::write(
            transforms.join("clean.counted.sql"),
            format!("CREATE OR REPLACE TABLE clean.counted AS {query} FROM raw.readings;"),
        )
        .unwrap();
    };
    write("SELECT count(*) AS n");
    let lake = Lake::open(&settings).unwrap();
    assert_eq!(lake.transform().unwrap().len(), 1);
    assert_eq!(lake.transform().unwrap(), Vec::new());
    let read = || lake.query("SELECT * FROM clean.counted").unwrap().rows;

    write("SELECT count(*) AS n, 'x' AS kind");
    assert_eq!(names(&lake.transform().unwrap()).len(), 1);
    assert_eq!(read(), vec![json!({"n": 0, "kind": "x"})]);
    // The same names with another type is a change too.
    write("SELECT count(*)::VARCHAR AS n, 'x' AS kind");
    assert_eq!(names(&lake.transform().unwrap()).len(), 1);
    assert_eq!(read(), vec![json!({"n": "0", "kind": "x"})]);

    write("SELECT no_such_column");
    for _ in 0..2 {
        let runs = lake.transform().unwrap();
        assert_eq!(runs.len(), 1);
        assert!(runs[0].error.is_some(), "{runs:#?}");
        assert_eq!(read(), vec![json!({"n": "0", "kind": "x"})]);
    }
    write("SELECT count(*) AS n");
    assert_eq!(names(&lake.transform().unwrap()).len(), 1);
    assert_eq!(read(), vec![json!({"n": 0})]);
}

/// The hourly run leaves out what nothing new has reached: all of it runs
/// first, then only what asks the time, what an append made stale and hasn't
/// been run since, and once a day all of it again.
#[test]
fn the_hourly_run_skips_what_is_up_to_date() {
    let Some((settings, _dir)) = fresh() else {
        return;
    };
    let lake = Lake::open(&settings).unwrap();
    let all = repo_transforms().len();
    assert_eq!(lake.transform().unwrap().len(), all);
    let clock = set(&["marts.quiet_sensors"]);
    assert_eq!(names(&lake.transform().unwrap()), clock);

    // An append no run has followed yet (the worker's was missed).
    let event = [json!({"kind": "door"})];
    lake.append("raw.events", "sensors", &event).unwrap();
    let map = lake::TransformMap::build(&repo_transforms(), &made_by_tables()).unwrap();
    let stale = map.downstream(&set(&["raw.events"]));
    assert!(stale.contains("marts.events_by_kind"), "{stale:?}");
    assert_eq!(
        names(&lake.transform().unwrap()),
        stale.union(&clock).cloned().collect()
    );
    assert_eq!(names(&lake.transform().unwrap()), clock);

    // One the worker did follow needn't be run again.
    lake.append("raw.events", "sensors", &event).unwrap();
    let ran = lake.transform_after(&set(&["raw.events"])).unwrap();
    assert_eq!(names(&ran), stale);
    assert_eq!(names(&lake.transform().unwrap()), clock);

    // A refused append makes nothing stale.
    assert!(lake.append("raw.no_such_table", "sensors", &event).is_err());
    assert_eq!(names(&lake.transform().unwrap()), clock);

    let whole = lake
        .transform_whole_every(std::time::Duration::ZERO)
        .unwrap();
    assert_eq!(whole.len(), all);
}

/// A table that reads one whose run failed is rebuilt when that one works.
#[test]
fn what_reads_a_failed_transform_follows_it() {
    let Some((mut settings, dir)) = fresh() else {
        return;
    };
    let transforms = dir.path().join("transforms");
    std::fs::create_dir_all(&transforms).unwrap();
    settings.transforms.clone_from(&transforms);
    std::fs::write(
        transforms.join("clean.sizes.sql"),
        "CREATE OR REPLACE TABLE clean.sizes AS SELECT (body->>'size')::BIGINT AS size FROM raw.readings;",
    )
    .unwrap();
    std::fs::write(
        transforms.join("marts.total.sql"),
        "CREATE OR REPLACE TABLE marts.total AS SELECT coalesce(sum(size), 0)::BIGINT AS total FROM clean.sizes;",
    )
    .unwrap();
    let lake = Lake::open(&settings).unwrap();
    let total = || lake.query("SELECT total FROM marts.total").unwrap().rows[0]["total"].clone();
    lake.append("raw.readings", "sensors", &[json!({"size": 1})])
        .unwrap();
    assert_eq!(names(&lake.transform().unwrap()).len(), 2);
    lake.append("raw.readings", "sensors", &[json!({"size": "big"})])
        .unwrap();
    let runs = lake.transform_after(&set(&["raw.readings"])).unwrap();
    assert!(
        runs[0].error.is_some() && runs[1].error.is_none(),
        "{runs:#?}"
    );
    assert_eq!(total(), json!(1));
    std::fs::write(
        transforms.join("clean.sizes.sql"),
        "CREATE OR REPLACE TABLE clean.sizes AS SELECT coalesce(TRY_CAST(body->>'size' AS BIGINT), 5) AS size FROM raw.readings;",
    )
    .unwrap();
    assert_eq!(names(&lake.transform().unwrap()).len(), 2);
    assert_eq!(total(), json!(6));
}

/// The document is the router: each route in it, and nothing else.
#[test]
fn the_document_names_every_route() {
    let doc: Value = serde_json::from_str(lake::OPENAPI).unwrap();
    let mut documented: Vec<String> = doc["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, ops)| {
            ops.as_object()
                .unwrap()
                .keys()
                .map(move |method| format!("{} {path}", method.to_uppercase()))
        })
        .collect();
    documented.sort();
    let mut routes: Vec<String> = lake::ROUTES.iter().map(|r| (*r).to_owned()).collect();
    routes.sort();
    assert_eq!(documented, routes);
}

/// Every route answers, and a request the document doesn't allow is a 400
/// in the lake's own shape, never axum's plain text.
#[tokio::test]
async fn every_route_answers_and_refuses_in_json() {
    let Some((base, _dir)) = start().await else {
        return;
    };
    let client = reqwest::Client::new();
    for (method, path) in lake::ROUTES.iter().map(|r| r.split_once(' ').unwrap()) {
        let request = if method == "GET" {
            client.get(format!("{base}{path}"))
        } else {
            client.post(format!("{base}{path}")).json(&json!({}))
        };
        let status = request.send().await.unwrap().status().as_u16();
        assert_ne!(status, 404, "{method} {path} isn't routed");
    }
    for (path, key) in [
        ("/search?q=x&colour=red", SEARCH),
        ("/search?q=x&limit=0", SEARCH),
        ("/search?q=x&limit=many", SEARCH),
        ("/item", SEARCH),
    ] {
        let reply = client
            .get(format!("{base}{path}"))
            .header("x-lake-key", key)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status().as_u16(), 400, "{path}");
        let body: Value = reply.json().await.unwrap();
        assert!(body["error"].is_string(), "{path}: {body}");
    }
    for (path, key, body) in [
        ("/append", SENSORS, "{\"table\": 7}"),
        ("/append", SENSORS, "not json"),
        ("/mcp", TOOLS, "[1, 2]"),
        (
            "/mcp",
            TOOLS,
            "{\"jsonrpc\": \"1.0\", \"method\": \"ping\"}",
        ),
        (
            "/mcp",
            TOOLS,
            "{\"jsonrpc\": \"2.0\", \"id\": {}, \"method\": \"ping\"}",
        ),
    ] {
        let reply = client
            .post(format!("{base}{path}"))
            .header("x-lake-key", key)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status().as_u16(), 400, "{path} {body}");
        let answer: Value = reply.json().await.unwrap();
        assert!(answer["error"].is_string(), "{path} {body}: {answer}");
    }
    // Without a key, the body isn't read: a 401 first.
    let reply = client
        .post(format!("{base}/mcp"))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status().as_u16(), 401);
}
