//! The lake itself: `DuckDB` with `DuckLake` attached twice, as a writer and as a
//! reader that can't write.
//!
//! The reader is a `DuckDB` instance of its own: the lake attached `READ_ONLY`
//! through a catalog role that may only `SELECT`, then external access off
//! except the lake's data directory, and its configuration locked. So a query
//! can't attach, install, read another file or copy out, whatever its SQL
//!.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use duckdb::{Connection, InterruptHandle, params};
use serde::Serialize;
use serde_json::{Map, Value};

/// Where the lake is and what it's made of.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The directory `scripts/fetch_duckdb_extensions.sh` filled, with the
    /// `ducklake`, `postgres_scanner` and `fts` extensions.
    pub extensions: PathBuf,
    /// The catalog as the writer reaches it: `postgres:dbname=… host=… user=lake`,
    /// never with a password (that's in `PGPASSFILE`).
    pub writer_catalog: String,
    /// The catalog as the reader reaches it, through a role that may only read.
    pub reader_catalog: String,
    /// Where the Parquet files go, ending in `/`.
    pub data: PathBuf,
    /// The table files (`*.sql`), applied in name order at start.
    pub tables: PathBuf,
    /// The transforms (`<schema>.<table>.sql`), each rebuilding its table
    /// from raw, run in name order (so `clean.*` before `marts.*`).
    pub transforms: PathBuf,
    /// `DuckDB`'s `memory_limit`, as it takes the string (`2560MB`). Leave
    /// room above it: read-ahead isn't counted in it.
    pub memory_limit: String,
    /// `DuckDB`'s `threads`.
    pub threads: u32,
    /// `DuckDB`'s `async_threads` (2.0's async reads).
    pub async_threads: u32,
    /// `DuckDB`'s `max_temp_directory_size`, as it takes the string (`20GB`).
    pub temp_directory_size: String,
}

/// The most rows `query` returns.
pub const MAX_ROWS: usize = 1_000;
/// The most bytes of rows `query` returns.
pub const MAX_BYTES: usize = 1024 * 1024;
/// The longest a query may run.
pub const MAX_QUERY: Duration = Duration::from_secs(20);
/// The longest a query's text may be.
pub const MAX_SQL: usize = 20_000;

/// The lake, open.
pub struct Lake {
    writer: Mutex<Connection>,
    /// The writer's `DuckDB` again, on a connection of its own, for what may
    /// take minutes and no append should wait for: [`Lake::expire`].
    keeper: Mutex<Connection>,
    reader: Mutex<Connection>,
    interrupt: Arc<InterruptHandle>,
    /// A `DuckDB` of its own holding only the document sections and their
    /// full-text index, rebuilt by [`Lake::index`]: what `/search` reads.
    search: Mutex<Connection>,
    meaning: Mutex<Meaning>,
    data: PathBuf,
    transforms: PathBuf,
    map: TransformMap,
    /// Which transforms' tables are up to date. Changed only while the
    /// writer's lock is held, so it can't disagree with what's committed.
    fresh: Mutex<Fresh>,
}

/// What the hourly run needn't do again. In memory: after a restart nothing
/// is known to be fresh, and the first run is whole.
#[derive(Debug, Default)]
struct Fresh {
    /// Each transform whose last run worked, with no new rows upstream since:
    /// the hash of the SQL it ran.
    done: BTreeMap<String, u64>,
    /// When every transform was last run.
    whole: Option<Instant>,
}

/// How often the hourly run runs every transform, changed or not: it catches
/// rows that came some way other than [`Lake::append`].
pub const WHOLE_EVERY: Duration = Duration::from_hours(24);

impl std::fmt::Debug for Lake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lake")
            .field("data", &self.data)
            .finish_non_exhaustive()
    }
}

/// A table, as `tables` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Table {
    /// `schema.name`.
    pub name: String,
    /// How many rows it has now.
    pub rows: i64,
    /// The newest `received_at`, for tables that have one.
    pub newest: Option<String>,
    /// Its columns and their types.
    pub columns: Vec<(String, String)>,
}

/// One transform's run, as `ops.transform_runs` keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Run {
    /// Its table, `schema.name`.
    pub name: String,
    /// The rows it left, if it worked.
    pub rows: Option<i64>,
    /// Why not, if it didn't: then the table is as the last run left it.
    pub error: Option<String>,
}

/// One housekeeping step, as `ops.housekeeping_runs` keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    /// Which (`flush_inlined_data`, `expire_snapshots`, …).
    pub name: String,
    /// The rows `DuckLake` answered with (the files or tables it touched), if
    /// it worked.
    pub rows: Option<i64>,
    /// Why not, if it didn't.
    pub error: Option<String>,
}

/// How long a file no snapshot needs is kept before it's deleted, so a query
/// that started before it was let go still finds it.
const DELETE_AFTER: &str = "INTERVAL 1 DAY";

/// How long housekeeping leaves the writer alone between its calls. A lock
/// let go and taken straight back may never reach whoever waits for it.
const BREATHER: Duration = Duration::from_millis(250);

/// The most hits a search returns (core asks for at most 50).
pub const MAX_HITS: usize = 50;
/// The most of a hit's text a search returns (core keeps 8,000).
pub const MAX_HIT_TEXT: usize = 8_000;
/// The most of a section `item` returns (core keeps 100,000).
pub const MAX_ITEM_TEXT: usize = 100_000;

/// The layers, and the lake's own record of its runs. Made before the
/// deployment's table files, which may add to them.
const LAYERS: &str = include_str!("layers.sql");

/// The search's table: the sections, as `clean.document_sections` has them.
const SECTIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS sections (id VARCHAR PRIMARY KEY, repo VARCHAR, path VARCHAR, \
    url VARCHAR, title VARCHAR, status VARCHAR, \"commit\" VARCHAR, section BIGINT, heading VARCHAR, text VARCHAR);";
const SECTION_COLUMNS: &str =
    "id, repo, path, url, title, status, \"commit\", section, heading, text";

/// A section of a document, as `/search` and `/item` give it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Section {
    /// `repo:path#n`.
    pub id: String,
    /// Its repo, or whatever else holds it.
    pub repo: String,
    /// Its path in the repo.
    pub path: String,
    /// Where to read it, if there's a link.
    pub url: Option<String>,
    /// The document's title.
    pub title: Option<String>,
    /// `current`, or `old` (history, not instructions).
    pub status: Option<String>,
    /// The commit it was read at.
    pub commit: Option<String>,
    /// Which section, from 1.
    pub section: i64,
    /// The section's heading.
    pub heading: Option<String>,
    /// Its text.
    pub text: String,
    /// How well it matched, for a search: BM25 for words alone; with
    /// meaning too, the two rankings fused (reciprocal rank).
    pub score: Option<f64>,
    /// What it matched by, for a search: `words`, `meaning` or `both`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched: Option<&'static str>,
    /// How close it is in meaning to the query (cosine, -1 to 1), for a
    /// search with the query's vector, when the section has a vector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub similarity: Option<f32>,
}

/// What an embedding is made of: a section's title, heading and text, cut
/// here (bge-m3's limit is in tokens; dense text runs out near 5,800
/// characters).
pub const EMBEDDED_CHARS: usize = 3_000;

/// How close in meaning a section must be to count as a match: below it,
/// bge-m3's vectors are about different things.
pub const MIN_SIMILARITY: f32 = 0.3;

/// Each section's vector, by the hash of what was embedded, so a section
/// that didn't change is never embedded again; and which sections wait for
/// one. In memory: after a restart, they're embedded again.
#[derive(Debug, Default)]
struct Meaning {
    /// Hash of the embedded text to its vector, normalized.
    cache: std::collections::HashMap<u64, Vec<f32>>,
    /// Each indexed section's id and hash.
    sections: Vec<(String, u64)>,
    /// Sections without a vector yet: hash and the text to embed.
    waiting: Vec<(u64, String)>,
}

fn embedded_text(title: Option<&str>, heading: Option<&str>, text: &str) -> String {
    let whole = format!(
        "{}\n{}\n{}",
        title.unwrap_or_default(),
        heading.unwrap_or_default(),
        text
    );
    whole.chars().take(EMBEDDED_CHARS).collect()
}

fn hash_of(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// A vector scaled to length 1, so a dot product is the cosine; none if
/// it's all zeros.
#[must_use]
pub fn normalized(mut v: Vec<f32>) -> Option<Vec<f32>> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if !norm.is_finite() || norm == 0.0 {
        return None;
    }
    for x in &mut v {
        *x /= norm;
    }
    Some(v)
}

/// 1 / (60 + rank), rank counted from 1: a list is at most [`MAX_HITS`] long.
fn reciprocal(rank: usize) -> f64 {
    1.0 / (61.0 + f64::from(u32::try_from(rank).unwrap_or(u32::MAX)))
}

/// How much an old document's score counts beside a current one's: history
/// ranks behind what's true now unless it matches far better.
pub const OLD_WEIGHT: f64 = 0.5;

/// `found` with each old section's score weighed by [`OLD_WEIGHT`], best
/// first (stable), at most `limit`.
#[must_use]
pub fn current_first(mut found: Vec<Section>, limit: usize) -> Vec<Section> {
    for section in &mut found {
        if section.status.as_deref() == Some("old") {
            section.score = section.score.map(|score| score * OLD_WEIGHT);
        }
    }
    found.sort_by(|a, b| b.score.unwrap_or(0.0).total_cmp(&a.score.unwrap_or(0.0)));
    found.truncate(limit.min(MAX_HITS));
    found
}

/// Two rankings fused by reciprocal rank (k = 60): each id's score is the
/// sum of 1 / (60 + its rank) over the lists it's in, best first, and what
/// it matched by.
#[must_use]
pub fn fuse(words: &[String], meaning: &[String]) -> Vec<(String, f64, &'static str)> {
    let mut scores: std::collections::HashMap<&str, (f64, bool, bool)> =
        std::collections::HashMap::new();
    for (rank, id) in words.iter().enumerate() {
        let e = scores.entry(id).or_default();
        e.0 += reciprocal(rank);
        e.1 = true;
    }
    for (rank, id) in meaning.iter().enumerate() {
        let e = scores.entry(id).or_default();
        e.0 += reciprocal(rank);
        e.2 = true;
    }
    let mut fused: Vec<(String, f64, &'static str)> = scores
        .into_iter()
        .map(|(id, (score, w, m))| {
            let by = match (w, m) {
                (true, true) => "both",
                (true, false) => "words",
                _ => "meaning",
            };
            (id.to_owned(), score, by)
        })
        .collect();
    fused.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    fused
}

fn section_of(row: &duckdb::Row<'_>) -> duckdb::Result<Section> {
    Ok(Section {
        id: row.get(0)?,
        repo: row.get(1)?,
        path: row.get(2)?,
        url: row.get(3)?,
        title: row.get(4)?,
        status: row.get(5)?,
        commit: row.get(6)?,
        section: row.get(7)?,
        heading: row.get(8)?,
        text: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
        score: row.get(10)?,
        matched: None,
        similarity: None,
    })
}

/// Cuts `text` at `chars` characters, saying so.
fn cut(text: &mut String, chars: usize) {
    if let Some((at, _)) = text.char_indices().nth(chars) {
        text.truncate(at);
        text.push_str(" [cut]");
    }
}

/// What a query found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Found {
    /// The columns, in order.
    pub columns: Vec<String>,
    /// The rows, each an object of column to value.
    pub rows: Vec<Value>,
    /// Why the rows stop short of the whole result, if they do.
    pub cut: Option<String>,
}

/// Which transform reads which table, found in each transform's SQL, so it can't drift from it: a name
/// `raw.`, `clean.`, `marts.` or `ops.` and a table, outside comments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TransformMap {
    /// Each transform (`schema.table`) and the tables it reads.
    pub reads: BTreeMap<String, BTreeSet<String>>,
}

impl TransformMap {
    /// From each transform's name and SQL, against the tables the lake
    /// holds. A file not named `schema.table` is left out (its run fails, as
    /// ever).
    ///
    /// # Errors
    ///
    /// A transform that reads a table nothing makes, or one that runs after
    /// it (transforms run in name order, so it would read the last run's).
    pub fn build(files: &[(String, String)], known: &BTreeSet<String>) -> Result<Self, String> {
        let names: BTreeSet<&str> = files
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| split(name).is_some())
            .collect();
        let mut reads = BTreeMap::new();
        for (name, sql) in files {
            if split(name).is_none() {
                continue;
            }
            let mut tables = named_tables(sql);
            tables.remove(name);
            for table in &tables {
                if names.contains(table.as_str()) {
                    if table > name {
                        return Err(format!(
                            "transform {name} reads {table}, which runs after it (in name order)"
                        ));
                    }
                } else if !known.contains(table) {
                    return Err(format!(
                        "transform {name} reads {table}, which no table or transform makes"
                    ));
                }
            }
            reads.insert(name.clone(), tables);
        }
        Ok(Self { reads })
    }

    /// The transforms to run after `stale` changed: those that read one of
    /// them, and those that read what those make, and so on.
    #[must_use]
    pub fn downstream(&self, stale: &BTreeSet<String>) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        // Name order is run order, and a transform reads only what runs
        // before it, so one pass finds them all.
        for (name, reads) in &self.reads {
            if reads.iter().any(|t| stale.contains(t) || out.contains(t)) {
                out.insert(name.clone());
            }
        }
        out
    }
}

/// The `schema.table` names in `sql` for the lake's schemas, comments left
/// out.
fn named_tables(sql: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    for line in sql.lines() {
        let code = line.split("--").next().unwrap_or_default();
        for schema in ["raw.", "clean.", "marts.", "ops."] {
            for (at, _) in code.match_indices(schema) {
                // `lake.raw.x` counts; `myraw.x` doesn't.
                let inside = code.get(..at).is_some_and(|before| before.ends_with(part));
                let table: String = code
                    .get(at + schema.len()..)
                    .unwrap_or_default()
                    .chars()
                    .take_while(|c| part(*c))
                    .collect();
                if !inside && !table.is_empty() {
                    found.insert(format!("{schema}{table}"));
                }
            }
        }
    }
    found
}

/// `sql` without its `--` comments, in lower case.
fn code_of(sql: &str) -> String {
    sql.lines()
        .map(|line| line.split("--").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase()
}

/// Whether a transform's result can change with no new rows in what it
/// reads: it asks the time, or reads `ops`, which the lake itself writes.
#[must_use]
pub fn moves_by_itself(sql: &str) -> bool {
    let code = code_of(sql);
    [
        "now(",
        "today(",
        "current_date",
        "current_time",
        "localtime",
        "transaction_timestamp",
        "age(",
        "random(",
        "uuid(",
    ]
    .iter()
    .any(|word| {
        code.match_indices(word).any(|(at, _)| {
            // `min_age(` isn't `age(`; `get_current_timestamp(` is the time.
            word.starts_with("current_")
                || !code
                    .get(..at)
                    .unwrap_or_default()
                    .ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    }) || named_tables(sql)
        .iter()
        .any(|table| table.starts_with("ops."))
}

/// The query in a transform that is only `CREATE OR REPLACE TABLE <name> AS
/// <query>;`. None for any other, which is run as it's written.
fn query_of<'a>(sql: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = sql.trim_start();
    while rest.starts_with("--") {
        rest = rest.split_once('\n')?.1.trim_start();
    }
    for word in ["create", "or", "replace", "table", name, "as"] {
        let (first, after) = rest.split_once(char::is_whitespace)?;
        if !first.eq_ignore_ascii_case(word) {
            return None;
        }
        rest = after.trim_start();
    }
    let query = rest.trim_end().strip_suffix(';')?;
    (!code_of(query).contains(';')).then_some(query)
}

/// The columns of a table and their types, in order; empty if there's none.
fn columns_of(
    con: &Connection,
    database: &str,
    schema: &str,
    table: &str,
) -> Result<Vec<(String, String)>, String> {
    con.prepare(
        "SELECT column_name, data_type FROM duckdb_columns() \
         WHERE database_name = ? AND schema_name = ? AND table_name = ? ORDER BY column_index",
    )
    .map_err(err)?
    .query_map(params![database, schema, table], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .map_err(err)?
    .collect::<Result<_, _>>()
    .map_err(err)
}

/// Runs a transform's SQL, in the caller's transaction. Its table is emptied
/// and filled again, and made anew only when it's missing or its columns
/// changed: every `CREATE OR REPLACE` leaves a dropped table in the catalog
/// until its snapshot expires, and each one after it is slower for that: ten
/// times slower after nine days of hourly runs.
fn rebuild(con: &Connection, schema: &str, table: &str, sql: &str) -> Result<(), String> {
    let Some(query) = query_of(sql, &format!("{schema}.{table}")) else {
        return con.execute_batch(sql).map_err(err);
    };
    // Worked out whole before the table is touched, so the query may read it.
    con.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE lake_next AS {query}\n;"
    ))
    .map_err(err)?;
    let into = format!("lake.\"{schema}\".\"{table}\"");
    let same =
        columns_of(con, "lake", schema, table)? == columns_of(con, "temp", "main", "lake_next")?;
    let fill = if same {
        format!("DELETE FROM {into}; INSERT INTO {into} SELECT * FROM temp.main.lake_next;")
    } else {
        format!("CREATE OR REPLACE TABLE {into} AS SELECT * FROM temp.main.lake_next;")
    };
    con.execute_batch(&format!("{fill} DROP TABLE temp.main.lake_next;"))
        .map_err(err)
}

/// The `*.sql` files in `dir`, in name order.
fn sql_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("the SQL files at {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    files.sort();
    Ok(files)
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// `DuckDB`'s resource limits, set on every connection the lake opens, before
/// the reader's configuration is locked: left alone, each takes most of the
/// machine.
fn tune(con: &Connection, settings: &Settings) -> Result<(), String> {
    con.execute_batch(&format!(
        "SET memory_limit = {}; SET threads = {}; SET async_threads = {}; \
         SET temp_directory = {}; SET max_temp_directory_size = {};",
        quoted(&settings.memory_limit),
        settings.threads,
        settings.async_threads,
        quoted(&settings.data.join(".tmp").to_string_lossy()),
        quoted(&settings.temp_directory_size)
    ))
    .map_err(err)
}

/// A `DuckDB` with its extensions loaded from `extensions`, and nothing ever
/// fetched.
fn base(extensions: &Path) -> Result<Connection, String> {
    let con = Connection::open_in_memory().map_err(err)?;
    con.execute_batch(&format!(
        "SET extension_directories = [{}]; SET autoinstall_known_extensions = false; \
         SET autoload_known_extensions = false; SET allow_community_extensions = false;",
        quoted(&extensions.to_string_lossy())
    ))
    .map_err(err)?;
    for name in ["postgres_scanner", "ducklake", "fts"] {
        con.execute_batch(&format!("LOAD {name};")).map_err(|e| {
            format!(
                "the {name} extension didn't load from {}: {e}",
                extensions.display()
            )
        })?;
    }
    Ok(con)
}

/// Runs `sql` and counts the rows it answers with.
fn counted(con: &Connection, sql: &str) -> Result<i64, String> {
    let mut statement = con.prepare(sql).map_err(err)?;
    let mut rows = statement.query([]).map_err(err)?;
    let mut count = 0;
    while rows.next().map_err(err)?.is_some() {
        count += 1;
    }
    Ok(count)
}

impl Lake {
    /// Opens the writer (creating the catalog if it's new), applies the table
    /// files, then opens the reader.
    ///
    /// # Errors
    ///
    /// When an extension, the catalog or a table file fails.
    pub fn open(settings: &Settings) -> Result<Self, String> {
        std::fs::create_dir_all(&settings.data)
            .map_err(|e| format!("the data directory {}: {e}", settings.data.display()))?;
        let mut data = settings.data.to_string_lossy().into_owned();
        if !data.ends_with('/') {
            data.push('/');
        }
        // Spills go beside the data: a container's own disk may be read-only
        // or small.
        let temp = settings.data.join(".tmp");
        std::fs::create_dir_all(&temp)
            .map_err(|e| format!("the temp directory {}: {e}", temp.display()))?;
        let writer = base(&settings.extensions)?;
        tune(&writer, settings)?;
        writer
            .execute_batch(&format!(
                "ATTACH {} AS lake (DATA_PATH {}); USE lake;",
                quoted(&format!("ducklake:{}", settings.writer_catalog)),
                quoted(&data)
            ))
            .map_err(|e| format!("the catalog didn't attach for writing: {e}"))?;
        writer
            .execute_batch(LAYERS)
            .map_err(|e| format!("the lake's own tables: {e}"))?;
        for file in &sql_files(&settings.tables)? {
            let sql = std::fs::read_to_string(file).map_err(err)?;
            writer
                .execute_batch(&sql)
                .map_err(|e| format!("{}: {e}", file.display()))?;
        }
        let map = {
            let mut names = writer
                .prepare(
                    "SELECT schema_name || '.' || table_name FROM duckdb_tables() WHERE database_name = 'lake'",
                )
                .map_err(err)?;
            let known: BTreeSet<String> = names
                .query_map([], |row| row.get(0))
                .map_err(err)?
                .collect::<Result<_, _>>()
                .map_err(err)?;
            let mut files = Vec::new();
            for file in sql_files(&settings.transforms)? {
                let name = file
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default();
                files.push((name, std::fs::read_to_string(&file).map_err(err)?));
            }
            TransformMap::build(&files, &known)?
        };

        let reader = base(&settings.extensions)?;
        tune(&reader, settings)?;
        reader
            .execute_batch(&format!(
                "ATTACH {} AS lake (READ_ONLY); USE lake;",
                quoted(&format!("ducklake:{}", settings.reader_catalog))
            ))
            .map_err(|e| format!("the catalog didn't attach for reading: {e}"))?;
        reader
            .execute_batch(&format!(
                "SET allowed_directories = [{}]; SET enable_external_access = false; SET lock_configuration = true;",
                quoted(&data)
            ))
            .map_err(err)?;
        let interrupt = reader.interrupt_handle();
        let search = base(&settings.extensions)?;
        tune(&search, settings)?;
        search
            .execute_batch(&format!(
                "{SECTIONS_TABLE} SET enable_external_access = false;"
            ))
            .map_err(err)?;
        let keeper = writer.try_clone().map_err(err)?;
        let lake = Self {
            writer: Mutex::new(writer),
            keeper: Mutex::new(keeper),
            reader: Mutex::new(reader),
            interrupt,
            search: Mutex::new(search),
            meaning: Mutex::new(Meaning::default()),
            data: PathBuf::from(data),
            transforms: settings.transforms.clone(),
            map,
            fresh: Mutex::new(Fresh::default()),
        };
        lake.index()?;
        Ok(lake)
    }

    /// Rebuilds the search's copy of `clean.document_sections` and its
    /// full-text index (BM25 over title, heading and text). How many sections
    /// it holds. None before the documents transform has run.
    ///
    /// # Errors
    ///
    /// When the sections can't be read or indexed.
    pub fn index(&self) -> Result<usize, String> {
        let rows: Vec<Section> = {
            let reader = self.reader.lock().map_err(err)?;
            let exists: i64 = reader
                .query_row(
                    "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'lake' AND schema_name = 'clean' AND table_name = 'document_sections'",
                    [],
                    |row| row.get(0),
                )
                .map_err(err)?;
            if exists == 0 {
                Vec::new()
            } else {
                let mut statement = reader
                    .prepare(&format!(
                        "SELECT {SECTION_COLUMNS}, NULL::DOUBLE FROM clean.document_sections"
                    ))
                    .map_err(err)?;
                statement
                    .query_map([], section_of)
                    .map_err(err)?
                    .collect::<Result<_, _>>()
                    .map_err(err)?
            }
        };
        let search = self.search.lock().map_err(err)?;
        search
            .execute_batch(&format!(
                "BEGIN TRANSACTION; DROP TABLE IF EXISTS sections; {SECTIONS_TABLE}"
            ))
            .map_err(err)?;
        let filled = (|| {
            let mut appender = search.appender("sections").map_err(err)?;
            for row in &rows {
                appender
                    .append_row(params![
                        row.id,
                        row.repo,
                        row.path,
                        row.url,
                        row.title,
                        row.status,
                        row.commit,
                        row.section,
                        row.heading,
                        row.text
                    ])
                    .map_err(err)?;
            }
            appender.flush().map_err(err)?;
            drop(appender);
            if !rows.is_empty() {
                search
                    .execute_batch(
                        "PRAGMA create_fts_index('sections', 'id', 'title', 'heading', 'text', overwrite = 1);",
                    )
                    .map_err(err)?;
            }
            Ok::<_, String>(())
        })();
        match filled {
            Ok(()) => search.execute_batch("COMMIT;").map_err(err)?,
            Err(why) => {
                let _ = search.execute_batch("ROLLBACK;");
                return Err(format!("the search index: {why}"));
            }
        }
        drop(search);
        let mut meaning = self.meaning.lock().map_err(err)?;
        let mut sections = Vec::with_capacity(rows.len());
        let mut waiting = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for row in &rows {
            let text = embedded_text(row.title.as_deref(), row.heading.as_deref(), &row.text);
            let hash = hash_of(&text);
            sections.push((row.id.clone(), hash));
            if !meaning.cache.contains_key(&hash) && seen.insert(hash) {
                waiting.push((hash, text));
            }
        }
        let kept: std::collections::HashSet<u64> = sections.iter().map(|(_, h)| *h).collect();
        meaning.cache.retain(|hash, _| kept.contains(hash));
        meaning.sections = sections;
        meaning.waiting = waiting;
        Ok(rows.len())
    }

    /// Up to `most` sections waiting for a vector: the hash to give back
    /// with it, and the text to embed.
    ///
    /// # Errors
    ///
    /// When the lock is poisoned.
    pub fn unembedded(&self, most: usize) -> Result<Vec<(u64, String)>, String> {
        let meaning = self.meaning.lock().map_err(err)?;
        Ok(meaning.waiting.iter().take(most).cloned().collect())
    }

    /// Keeps vectors for sections [`Self::unembedded`] gave; how many
    /// sections have one now, and how many wait.
    ///
    /// # Errors
    ///
    /// When the lock is poisoned.
    pub fn embedded(&self, got: Vec<(u64, Vec<f32>)>) -> Result<(usize, usize), String> {
        let mut meaning = self.meaning.lock().map_err(err)?;
        for (hash, vector) in got {
            if let Some(v) = normalized(vector) {
                meaning.cache.insert(hash, v);
            }
        }
        let Meaning {
            cache,
            waiting,
            sections,
        } = &mut *meaning;
        waiting.retain(|(hash, _)| !cache.contains_key(hash));
        let with = sections
            .iter()
            .filter(|(_, h)| cache.contains_key(h))
            .count();
        Ok((with, waiting.len()))
    }

    /// How close each of `ids` is in meaning to `query` (normalized), for
    /// those with a vector.
    fn similarities(
        &self,
        query: &[f32],
        ids: &[&str],
    ) -> Result<std::collections::HashMap<String, f32>, String> {
        let meaning = self.meaning.lock().map_err(err)?;
        Ok(ids
            .iter()
            .filter_map(|id| {
                let (_, hash) = meaning.sections.iter().find(|(sid, _)| sid == id)?;
                let v = meaning.cache.get(hash)?;
                (v.len() == query.len()).then(|| {
                    let close: f32 = v.iter().zip(query).map(|(a, b)| a * b).sum();
                    ((*id).to_owned(), close)
                })
            })
            .collect())
    }

    /// The sections closest in meaning to `query` (a vector), best first, at
    /// most `limit`: their ids.
    fn closest(&self, query: &[f32], limit: usize) -> Result<Vec<String>, String> {
        let Some(query) = normalized(query.to_vec()) else {
            return Ok(Vec::new());
        };
        let meaning = self.meaning.lock().map_err(err)?;
        let mut scored: Vec<(f32, &str)> = meaning
            .sections
            .iter()
            .filter_map(|(id, hash)| {
                let v = meaning.cache.get(hash)?;
                let similarity: f32 = v.iter().zip(&query).map(|(a, b)| a * b).sum();
                (v.len() == query.len() && similarity >= MIN_SIMILARITY)
                    .then_some((similarity, id.as_str()))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        Ok(scored
            .into_iter()
            .take(limit)
            .map(|(_, id)| id.to_owned())
            .collect())
    }

    /// The sections best matching `words`, and with `meaning` (the query's
    /// vector) those closest in meaning too, the two rankings fused; at most
    /// `limit` (and [`MAX_HITS`]), each's text cut at [`MAX_HIT_TEXT`]. A
    /// section without a vector yet is found by its words alone.
    ///
    /// # Errors
    ///
    /// When the index can't be read.
    pub fn search_by(
        &self,
        words: &str,
        limit: usize,
        meaning: Option<&[f32]>,
    ) -> Result<Vec<Section>, String> {
        let Some(query) = meaning else {
            return self.search(words, limit);
        };
        let limit = limit.min(MAX_HITS);
        let by_words: Vec<Section> = self.search_words(words, MAX_HITS)?;
        let by_meaning = self.closest(query, MAX_HITS)?;
        let word_ids: Vec<String> = by_words.iter().map(|s| s.id.clone()).collect();
        let mut found = Vec::new();
        // Ranked whole, then old documents behind current ones, then cut.
        for (id, score, by) in fuse(&word_ids, &by_meaning) {
            let section = match by_words.iter().find(|s| s.id == id) {
                Some(s) => Some(s.clone()),
                None => self.section(&id)?.map(|mut s| {
                    cut(&mut s.text, MAX_HIT_TEXT);
                    s
                }),
            };
            if let Some(mut section) = section {
                section.score = Some(score);
                section.matched = Some(by);
                found.push(section);
            }
        }
        if let Some(query) = normalized(query.to_vec()) {
            let ids: Vec<&str> = found.iter().map(|s| s.id.as_str()).collect();
            let close = self.similarities(&query, &ids)?;
            for section in &mut found {
                section.similarity = close.get(&section.id).copied();
            }
        }
        Ok(current_first(found, limit))
    }

    /// The sections best matching `words` (BM25), at most `limit` (and
    /// [`MAX_HITS`]), each's text cut at [`MAX_HIT_TEXT`].
    ///
    /// # Errors
    ///
    /// When the index can't be read.
    pub fn search(&self, words: &str, limit: usize) -> Result<Vec<Section>, String> {
        Ok(current_first(self.search_words(words, MAX_HITS)?, limit))
    }

    /// [`Lake::search`] before old documents are put behind current ones.
    fn search_words(&self, words: &str, limit: usize) -> Result<Vec<Section>, String> {
        let words = words.trim();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let search = self.search.lock().map_err(err)?;
        let indexed: i64 = search
            .query_row(
                "SELECT count(*) FROM duckdb_schemas() WHERE schema_name = 'fts_main_sections'",
                [],
                |row| row.get(0),
            )
            .map_err(err)?;
        if indexed == 0 {
            return Ok(Vec::new());
        }
        let mut statement = search
            .prepare(&format!(
                "SELECT {SECTION_COLUMNS}, score FROM (SELECT *, fts_main_sections.match_bm25(id, ?) AS score FROM sections) \
                 WHERE score IS NOT NULL ORDER BY score DESC, id LIMIT ?"
            ))
            .map_err(err)?;
        let limit = i64::try_from(limit.min(MAX_HITS)).unwrap_or(1);
        let mut found: Vec<Section> = statement
            .query_map(params![words, limit], section_of)
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)?;
        for section in &mut found {
            cut(&mut section.text, MAX_HIT_TEXT);
        }
        Ok(found)
    }

    /// One section whole (cut at [`MAX_ITEM_TEXT`]), or none.
    ///
    /// # Errors
    ///
    /// When the index can't be read.
    pub fn section(&self, id: &str) -> Result<Option<Section>, String> {
        let search = self.search.lock().map_err(err)?;
        let mut statement = search
            .prepare(&format!(
                "SELECT {SECTION_COLUMNS}, NULL::DOUBLE FROM sections WHERE id = ?"
            ))
            .map_err(err)?;
        let mut found: Vec<Section> = statement
            .query_map(params![id], section_of)
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)?;
        Ok(found.pop().map(|mut section| {
            cut(&mut section.text, MAX_ITEM_TEXT);
            section
        }))
    }

    /// Housekeeping, in order: small appends kept in the catalog written out
    /// as files; small files merged; snapshots older than `keep_days` let go
    /// (time travel reaches back that far, no further); then the files no
    /// snapshot needs, and files nothing knows of, deleted once a day old.
    /// Each step is kept in `ops.housekeeping_runs`; a failed one doesn't stop
    /// the rest. The writer is let go between the steps, and isn't held while
    /// snapshots are let go, the one step that takes minutes.
    ///
    /// # Errors
    ///
    /// When a step's record can't be kept.
    pub fn housekeep(&self, keep_days: u32) -> Result<Vec<Step>, String> {
        let steps = [
            (
                "flush_inlined_data",
                Some("CALL ducklake_flush_inlined_data('lake')".to_owned()),
            ),
            (
                "merge_adjacent_files",
                Some("CALL ducklake_merge_adjacent_files('lake')".to_owned()),
            ),
            ("expire_snapshots", None),
            (
                "cleanup_old_files",
                Some(format!(
                    "CALL ducklake_cleanup_old_files('lake', older_than => now() - {DELETE_AFTER})"
                )),
            ),
            (
                "delete_orphaned_files",
                Some(format!(
                    "CALL ducklake_delete_orphaned_files('lake', older_than => now() - {DELETE_AFTER})"
                )),
            ),
        ];
        let mut done = Vec::new();
        for (name, sql) in steps {
            let (ran, took) = if let Some(sql) = sql {
                let con = self.writer.lock().map_err(err)?;
                let began = Instant::now();
                (counted(&con, &sql), began.elapsed())
            } else {
                let began = Instant::now();
                (self.expire(keep_days), began.elapsed())
            };
            let (rows, error) = match ran {
                Ok(rows) => (Some(rows), None),
                Err(why) => (None, Some(why)),
            };
            let step = Step {
                name: name.to_owned(),
                rows,
                error,
            };
            let millis = i64::try_from(took.as_millis()).unwrap_or(i64::MAX);
            self.writer
                .lock()
                .map_err(err)?
                .execute(
                    "INSERT INTO lake.ops.housekeeping_runs VALUES (now(), ?, ?, ?, ?)",
                    params![step.name, millis, step.rows, step.error],
                )
                .map_err(|e| format!("the {} step wasn't kept: {e}", step.name))?;
            done.push(step);
            std::thread::sleep(BREATHER);
        }
        Ok(done)
    }

    /// Lets go the snapshots older than `keep_days`, and how many went. The
    /// newest is never let go.
    ///
    /// Not on the writer: each call goes through every table's inlined data
    /// in the catalog, dropped tables' too, so on a busy lake it takes tens
    /// of seconds however few it lets go. `DuckLake` commits it beside the writer's appends: it only takes away what no
    /// snapshot still kept can see.
    ///
    /// # Errors
    ///
    /// When `DuckLake` can't: then none went.
    pub fn expire(&self, keep_days: u32) -> Result<i64, String> {
        let con = self.keeper.lock().map_err(err)?;
        counted(
            &con,
            &format!(
                "CALL ducklake_expire_snapshots('lake', older_than => now() - INTERVAL {keep_days} DAY)"
            ),
        )
    }

    /// Runs `f` with the writer held, as a long append would: for the test
    /// that what needn't wait for it doesn't.
    ///
    /// # Errors
    ///
    /// When the writer can't be held.
    #[doc(hidden)]
    pub fn while_writing<T>(&self, f: impl FnOnce() -> T) -> Result<T, String> {
        let _held = self.writer.lock().map_err(err)?;
        Ok(f())
    }

    /// Which transform reads which table, as built at open.
    #[must_use]
    pub const fn map(&self) -> &TransformMap {
        &self.map
    }

    /// The hourly run: the transforms whose table may be out of date, in name
    /// order, each in a transaction of its own, each kept in
    /// `ops.transform_runs` with the cause `hourly`. Those are the ones with
    /// new rows upstream, whose last run failed, whose SQL changed or that
    /// move by themselves ([`moves_by_itself`]), and all that read them.
    /// Every transform runs the first time, and each [`WHOLE_EVERY`]. A
    /// failed one leaves its table as it was, and the rest still run.
    ///
    /// # Errors
    ///
    /// When the transforms can't be listed or a run can't be kept.
    pub fn transform(&self) -> Result<Vec<Run>, String> {
        self.transform_whole_every(WHOLE_EVERY)
    }

    /// [`Lake::transform`], with every transform run if that was last done
    /// `whole_every` ago or more.
    ///
    /// # Errors
    ///
    /// As [`Lake::transform`].
    pub fn transform_whole_every(&self, whole_every: Duration) -> Result<Vec<Run>, String> {
        self.run_transforms(None, whole_every, "hourly")
    }

    /// Runs only the transforms downstream of `stale` (tables appended to),
    /// as [`Lake::transform`] runs them, their cause `append` and the tables.
    ///
    /// # Errors
    ///
    /// As [`Lake::transform`].
    pub fn transform_after(&self, stale: &BTreeSet<String>) -> Result<Vec<Run>, String> {
        let only = self.map.downstream(stale);
        if only.is_empty() {
            return Ok(Vec::new());
        }
        let cause = format!(
            "append {}",
            stale.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        self.run_transforms(Some(&only), WHOLE_EVERY, &cause)
    }

    fn run_transforms(
        &self,
        only: Option<&BTreeSet<String>>,
        whole_every: Duration,
        cause: &str,
    ) -> Result<Vec<Run>, String> {
        let mut files = Vec::new();
        for file in sql_files(&self.transforms)? {
            let name = file
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            files.push((name, std::fs::read_to_string(&file).map_err(err)?));
        }
        let con = self.writer.lock().map_err(err)?;
        let due = match only {
            Some(only) => only.clone(),
            None => self.due(&files, whole_every)?,
        };
        let mut runs = Vec::new();
        for (name, sql) in files {
            if !due.contains(&name) {
                continue;
            }
            let began = std::time::Instant::now();
            let done = (|| {
                let (schema, table) = split(&name)
                    .ok_or_else(|| format!("{name}.sql isn't named schema.table.sql"))?;
                con.execute_batch("BEGIN TRANSACTION;").map_err(err)?;
                let rows = rebuild(&con, schema, table, &sql).and_then(|()| {
                    con.query_row(
                        &format!("SELECT count(*) FROM lake.\"{schema}\".\"{table}\""),
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(|e| format!("it left no table {name}: {e}"))
                });
                match rows {
                    Ok(rows) => con.execute_batch("COMMIT;").map_err(err).map(|()| rows),
                    Err(why) => {
                        let _ = con.execute_batch("ROLLBACK;");
                        Err(why)
                    }
                }
            })();
            {
                let mut fresh = self.fresh.lock().map_err(err)?;
                if done.is_ok() {
                    fresh.done.insert(name.clone(), hash_of(&sql));
                } else {
                    fresh.done.remove(&name);
                }
            }
            let run = match done {
                Ok(rows) => Run {
                    name,
                    rows: Some(rows),
                    error: None,
                },
                Err(why) => Run {
                    name,
                    rows: None,
                    error: Some(why),
                },
            };
            let millis = i64::try_from(began.elapsed().as_millis()).unwrap_or(i64::MAX);
            con.execute(
                "INSERT INTO lake.ops.transform_runs (ran_at, name, millis, rows_out, error, cause) \
                 VALUES (now(), ?, ?, ?, ?, ?)",
                params![run.name, millis, run.rows, run.error, cause],
            )
            .map_err(|e| format!("the run of {} wasn't kept: {e}", run.name))?;
            runs.push(run);
        }
        Ok(runs)
    }

    /// The transforms an hourly run has to run, and notes a whole run when
    /// it's all of them. The caller holds the writer.
    fn due(
        &self,
        files: &[(String, String)],
        whole_every: Duration,
    ) -> Result<BTreeSet<String>, String> {
        let mut fresh = self.fresh.lock().map_err(err)?;
        if fresh.whole.is_none_or(|at| at.elapsed() >= whole_every) {
            fresh.whole = Some(Instant::now());
            return Ok(files.iter().map(|(name, _)| name.clone()).collect());
        }
        let mut due: BTreeSet<String> = files
            .iter()
            .filter(|(name, sql)| {
                fresh.done.get(name) != Some(&hash_of(sql)) || moves_by_itself(sql)
            })
            .map(|(name, _)| name.clone())
            .collect();
        // What reads a table rebuilt now is rebuilt after it.
        due.extend(self.map.downstream(&due));
        Ok(due)
    }

    /// Appends `rows` to `table`, which the caller has checked the source may
    /// write: one row each, received now, from `source`, as given. All or
    /// none.
    ///
    /// # Errors
    ///
    /// When a row isn't stored: none of them are.
    pub fn append(&self, table: &str, source: &str, rows: &[Value]) -> Result<usize, String> {
        let (schema, name) = split(table).ok_or_else(|| format!("{table} isn't schema.name"))?;
        let con = self.writer.lock().map_err(err)?;
        con.execute_batch("BEGIN TRANSACTION;").map_err(err)?;
        let stored = (|| {
            let mut insert = con
                .prepare(&format!(
                    "INSERT INTO lake.\"{schema}\".\"{name}\" (received_at, source, body) VALUES (now(), ?, ?::JSON)"
                ))
                .map_err(err)?;
            for row in rows {
                insert
                    .execute(params![source, row.to_string()])
                    .map_err(err)?;
            }
            Ok::<_, String>(rows.len())
        })();
        match stored {
            Ok(count) => {
                con.execute_batch("COMMIT;").map_err(err)?;
                // The rows are in: nothing from here may say they aren't.
                let mut fresh = self
                    .fresh
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for name in self.map.downstream(&BTreeSet::from([table.to_owned()])) {
                    fresh.done.remove(&name);
                }
                Ok(count)
            }
            Err(why) => {
                let _ = con.execute_batch("ROLLBACK;");
                Err(why)
            }
        }
    }

    /// Each table: its row count, its newest `received_at` and its columns.
    ///
    /// # Errors
    ///
    /// When the catalog can't be read.
    pub fn tables(&self) -> Result<Vec<Table>, String> {
        let con = self.reader.lock().map_err(err)?;
        let mut names = con
            .prepare(
                "SELECT schema_name, table_name FROM duckdb_tables() WHERE database_name = 'lake' ORDER BY 1, 2",
            )
            .map_err(err)?;
        let names: Vec<(String, String)> = names
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)?;
        let mut tables = Vec::new();
        for (schema, name) in names {
            let mut columns = con
                .prepare(
                    "SELECT column_name, data_type FROM duckdb_columns() WHERE database_name = 'lake' AND schema_name = ? AND table_name = ? ORDER BY column_index",
                )
                .map_err(err)?;
            let columns: Vec<(String, String)> = columns
                .query_map(params![schema, name], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(err)?
                .collect::<Result<_, _>>()
                .map_err(err)?;
            let from = format!("lake.\"{schema}\".\"{name}\"");
            let rows: i64 = con
                .query_row(&format!("SELECT count(*) FROM {from}"), [], |row| {
                    row.get(0)
                })
                .map_err(err)?;
            let newest = if columns.iter().any(|(column, _)| column == "received_at") {
                con.query_row(
                    &format!("SELECT max(received_at)::VARCHAR FROM {from}"),
                    [],
                    |row| row.get::<_, Option<String>>(0),
                )
                .map_err(err)?
            } else {
                None
            };
            tables.push(Table {
                name: format!("{schema}.{name}"),
                rows,
                newest,
                columns,
            });
        }
        Ok(tables)
    }

    /// Runs one query on the reader: at most [`MAX_ROWS`] rows and
    /// [`MAX_BYTES`], stopped after [`MAX_QUERY`]. A result cut short says so.
    ///
    /// # Errors
    ///
    /// When the SQL isn't one query, fails, or runs too long.
    pub fn query(&self, sql: &str) -> Result<Found, String> {
        let sql = sql.trim().trim_end_matches(';').trim();
        if sql.is_empty() {
            return Err("no SQL given".to_owned());
        }
        if sql.len() > MAX_SQL {
            return Err(format!(
                "the SQL is {} characters, over {MAX_SQL}",
                sql.len()
            ));
        }
        let con = self.reader.lock().map_err(err)?;
        // The columns, without running it: a query only (anything else isn't
        // valid inside a subquery), and one only (DuckDB won't prepare two).
        let mut shape = con
            .prepare(&format!("SELECT * FROM ({sql}) AS lake_found LIMIT 0"))
            .map_err(|e| format!("not one query: {e}"))?;
        let _ = shape.query([]).map_err(err)?;
        let columns: Vec<String> = shape.column_names();
        drop(shape);

        // A watchdog interrupts the query past its time.
        let (done, wait) = mpsc::channel::<()>();
        let interrupt = Arc::clone(&self.interrupt);
        let watchdog = std::thread::spawn(move || {
            if wait.recv_timeout(MAX_QUERY).is_err() {
                interrupt.interrupt();
                true
            } else {
                false
            }
        });
        let run = (|| {
            let mut statement = con
                .prepare(&format!(
                    "SELECT to_json(lake_found)::VARCHAR FROM ({sql}) AS lake_found LIMIT {}",
                    MAX_ROWS + 1
                ))
                .map_err(err)?;
            let found: Vec<String> = statement
                .query_map([], |row| row.get(0))
                .map_err(err)?
                .collect::<Result<_, _>>()
                .map_err(err)?;
            Ok::<_, String>(found)
        })();
        let _ = done.send(());
        let interrupted = watchdog.join().unwrap_or(false);
        let found = match run {
            Ok(found) => found,
            Err(_) if interrupted => {
                return Err(format!(
                    "the query ran past {} s and was stopped: narrow it (a WHERE, fewer columns) and ask again",
                    MAX_QUERY.as_secs()
                ));
            }
            Err(why) => return Err(why),
        };
        let mut rows = Vec::new();
        let mut bytes = 0;
        let mut cut = None;
        for (at, text) in found.iter().enumerate() {
            if at == MAX_ROWS {
                cut = Some(format!(
                    "stopped at {MAX_ROWS} rows: there are more; count them with count(*) or narrow the query"
                ));
                break;
            }
            bytes += text.len();
            if bytes > MAX_BYTES {
                cut = Some(format!(
                    "stopped at {at} rows, {MAX_BYTES} bytes of results: there are more; select fewer columns or rows"
                ));
                break;
            }
            let row: Value =
                serde_json::from_str(text).unwrap_or_else(|_| Value::Object(Map::new()));
            rows.push(row);
        }
        Ok(Found { columns, rows, cut })
    }

    /// Whether the catalog answers and the data directory takes a file.
    ///
    /// # Errors
    ///
    /// Saying which doesn't.
    pub fn health(&self) -> Result<(), String> {
        let con = self.writer.lock().map_err(err)?;
        let _: i64 = con
            .query_row(
                "SELECT count(*) FROM ducklake_snapshots('lake')",
                [],
                |row| row.get(0),
            )
            .map_err(|e| format!("the catalog doesn't answer: {e}"))?;
        drop(con);
        let probe = self.data.join(".health");
        std::fs::write(&probe, b"ok")
            .map_err(|e| format!("the data directory takes no file: {e}"))?;
        let _ = std::fs::remove_file(&probe);
        Ok(())
    }
}

/// `schema.name`, each part a plain lower-case identifier.
#[must_use]
pub fn split(table: &str) -> Option<(&str, &str)> {
    let (schema, name) = table.split_once('.')?;
    let plain = |part: &str| {
        !part.is_empty()
            && part.len() <= 63
            && part.starts_with(|c: char| c.is_ascii_lowercase())
            && part
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    (plain(schema) && plain(name)).then_some((schema, name))
}

/// The tables in words, for a tool's text answer.
#[must_use]
pub fn describe(tables: &[Table]) -> String {
    let mut text = String::new();
    for table in tables {
        let _ = write!(text, "{}: {} rows", table.name, table.rows);
        if let Some(newest) = &table.newest {
            let _ = write!(text, ", newest {newest}");
        }
        let columns: Vec<String> = table
            .columns
            .iter()
            .map(|(name, kind)| format!("{name} {kind}"))
            .collect();
        let _ = writeln!(text, " ({})", columns.join(", "));
    }
    if text.is_empty() {
        text.push_str("No tables yet.");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_name_is_two_plain_parts() {
        assert_eq!(split("raw.readings"), Some(("raw", "readings")));
        for bad in [
            "readings",
            "raw.",
            ".x",
            "Raw.x",
            "raw.x;drop",
            "raw.x.y",
            "raw.\"x\"",
            "1raw.x",
        ] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }
}

#[cfg(test)]
mod transform_tests {
    use super::*;

    #[test]
    fn a_plain_transform_gives_its_query() {
        let sql = "-- Why; and how.\n\ncreate or replace TABLE clean.x AS\nSELECT 1 AS n -- one; only\nFROM raw.y;\n";
        assert_eq!(
            query_of(sql, "clean.x"),
            Some("SELECT 1 AS n -- one; only\nFROM raw.y")
        );
        for other in [
            "CREATE OR REPLACE TABLE clean.other AS SELECT 1;",
            "CREATE TABLE clean.x AS SELECT 1;",
            "CREATE OR REPLACE TABLE clean.x AS SELECT 1; DROP TABLE clean.y;",
            "CREATE OR REPLACE TABLE clean.x (n INT);",
            "CREATE OR REPLACE TABLE clean.x AS SELECT 1",
            "SELECT 1;",
            "-- nothing",
            "",
        ] {
            assert_eq!(query_of(other, "clean.x"), None, "{other}");
        }
    }

    #[test]
    fn a_transform_that_asks_the_time_or_reads_ops_moves_by_itself() {
        for sql in [
            "SELECT NOW() - INTERVAL 1 DAY",
            "SELECT current_date",
            "SELECT get_current_timestamp()",
            "SELECT * FROM ops.transform_runs",
        ] {
            assert!(moves_by_itself(sql), "{sql}");
        }
        for sql in [
            "SELECT 1 -- as of now()",
            "SELECT max_age(x), known(y) FROM raw.readings",
        ] {
            assert!(!moves_by_itself(sql), "{sql}");
        }
    }
}

#[cfg(test)]
mod meaning_tests {
    use super::*;

    #[test]
    fn two_rankings_fuse_by_reciprocal_rank() {
        let ids = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let fused = fuse(&ids(&["a", "b", "c"]), &ids(&["c", "d"]));
        let got: Vec<(&str, &str)> = fused.iter().map(|(id, _, by)| (id.as_str(), *by)).collect();
        // c is third by words and first by meaning: it beats a, first by one.
        // b (second by words) and d (second by meaning) tie: by id.
        assert_eq!(
            got,
            [
                ("c", "both"),
                ("a", "words"),
                ("b", "words"),
                ("d", "meaning")
            ]
        );
        assert!(fused.is_sorted_by(|a, b| a.1 >= b.1));
        assert!(fused.first().map(|f| f.1) > fused.get(1).map(|f| f.1));
        assert_eq!(fuse(&[], &[]), Vec::new());
    }

    #[test]
    fn a_vector_is_scaled_to_one_and_zeros_are_none() {
        let v = normalized(vec![3.0, 4.0]).unwrap();
        let off = v
            .iter()
            .zip([0.6, 0.8])
            .map(|(got, want)| (got - want).abs());
        assert!(v.len() == 2 && off.into_iter().all(|by| by < 1e-6), "{v:?}");
        assert_eq!(normalized(vec![0.0, 0.0]), None);
        assert_eq!(normalized(vec![f32::NAN]), None);
    }
}
