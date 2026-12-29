# The data lake

A place for rows that come in volume and are asked about in bulk: readings,
logs, reports, documents. [Memory](memory.md) keeps what the runtime knows;
the lake keeps what happened. It's [DuckLake](https://ducklake.select): the
rows are Parquet files, and a Postgres database is their catalog. DuckDB does
the work, and `crates/lake` is the engine and the service over it.

It's off unless you run it. `excogitate lake` is a process of its own, from the
same image as the server. It opens no store, and the server doesn't need it.

## How rows move

Every table is in one of four schemas:

- **`raw`**: what each source sent, as it sent it, never rewritten. A raw table
  has the columns `received_at TIMESTAMPTZ, source VARCHAR, body JSON`.
- **`clean`**: typed, one row per thing.
- **`marts`**: what questions and reports read.
- **`ops`**: the lake's own record, made by the lake: `ops.transform_runs` and
  `ops.housekeeping_runs`.

You give it two directories of SQL:

- **Tables** (`LAKE_TABLES`): `*.sql`, run in name order each time the lake
  opens, so write `CREATE TABLE IF NOT EXISTS`.
- **Transforms** (`LAKE_TRANSFORMS`): one file a table, named
  `<schema>.<table>.sql` and holding
  `CREATE OR REPLACE TABLE <schema>.<table> AS <query>;`. They run in name
  order, so `clean` before `marts`. The lake finds what each one reads in its
  SQL, and doesn't open if one reads a table nothing makes, or one that runs
  after it.

[`crates/lake/tests/fixture`](../crates/lake/tests/fixture) is a small working
set of both.

After an append, the transforms downstream of that table run once nothing more
has come for `LAKE_QUIET_SECONDS`, or `LAKE_QUIET_CAP_SECONDS` after the first
row. An hourly run catches the rest: a transform whose last run failed, whose
SQL changed, or that asks the time. Once a day it runs them all. A transform
that fails leaves its table as it was, and says why in `ops.transform_runs`.

**Housekeeping**, daily, writes small appends out as files, merges small files,
lets go of snapshots older than `LAKE_KEEP_DAYS` and deletes the files nothing
needs. Time travel (`FROM t AT (VERSION => n)`) reaches back that far.

## The routes

Every key goes in the `x-lake-key` header. `/openapi.json` describes them all.

| Route | Key | What it does |
|---|---|---|
| `POST /append` | a source's | `{"table", "rows"}`: up to 1,000 rows into one of that source's own tables, all or none. |
| `POST /mcp` | the tools' | MCP: `tables` lists what's there, and `query` runs one read-only query, at most 1,000 rows and 20 seconds. |
| `GET /search`, `GET /item` | the search key | Finds sections of documents by their words, and by meaning with an embedder; gives one whole. |
| `GET /health` | none | Whether the catalog answers and the data directory takes a file. |

A query can't write or reach outside the lake, whatever its SQL. It runs in a
DuckDB of its own, with the lake attached read-only through a Postgres role that
may only `SELECT`, access to other files off and its settings locked.

To offer `tables` and `query` to agents, list the lake as a
[remote MCP server](mcp.md#remote-servers). A query's answer can hold any row in
the lake, so give the tools only to agents that may see all of it.

**Search** reads `clean.document_sections`, if a transform makes it, with the
columns `id, repo, path, url, title, status, commit, section, heading, text`.
A section whose `status` is `old` ranks behind current ones.

**Tools of your own.** A binary with its own plugins can add tools to the
lake's, for questions asked often: implement `runtime::LakeTool` and pass it to
`Program::with_lake_tools`.

## Setting it up

The catalog needs a Postgres database and two roles, one that owns it and one
that only reads:

```sql
CREATE ROLE lake LOGIN PASSWORD '…';
CREATE ROLE lake_reader LOGIN PASSWORD '…';
CREATE DATABASE catalog OWNER lake;
\connect catalog
GRANT USAGE ON SCHEMA public TO lake_reader;
ALTER DEFAULT PRIVILEGES FOR ROLE lake IN SCHEMA public
  GRANT SELECT ON TABLES TO lake_reader;
```

Put both passwords in a [password
file](https://www.postgresql.org/docs/current/libpq-pgpass.html) and name it in
`PGPASSFILE`. An address with a password in it is refused.

Run one lake per catalog: one process does all the writing. Back up the
database and the data directory together, since neither is any use alone.

## Settings

Each name starts with the product's name in capitals, as in
[the environment](env.md): `EXCOGITATE_LAKE_KEY`.

| Variable | Default | What it is |
|---|---|---|
| `LAKE_KEY` | none | The tools' key. Required. Every key is at least 24 characters, and no two are the same. |
| `LAKE_SEARCH_KEY` | none | The search key. Without it, `/search` and `/item` refuse everyone. |
| `LAKE_SOURCES` | none | Who may append where: `sensors=raw.readings\|raw.events,crawler=raw.documents`. |
| `LAKE_KEY_<SOURCE>` | none | That source's key, its name in capitals with `-` as `_`. Required for each source. |
| `LAKE_CATALOG` | none | The catalog as its owner reaches it: `postgres:dbname=catalog host=db user=lake`. Required. |
| `LAKE_READER_CATALOG` | none | The same, as the role that only reads. Required. |
| `LAKE_DATA` | `data/lake` | Where the Parquet files go, and what a big query spills. |
| `LAKE_TABLES` | `lake/tables` | The table files. |
| `LAKE_TRANSFORMS` | `lake/transforms` | The transforms. |
| `LAKE_TRANSFORM_MINUTES` | `60` | How often the hourly run comes. `0` turns off every transform, after an append too. |
| `LAKE_QUIET_SECONDS` | `30` | How long nothing more must come after an append before its transforms run. |
| `LAKE_QUIET_CAP_SECONDS` | `120` | The longest they wait. |
| `LAKE_HOUSEKEEP_HOURS` | `24` | How often housekeeping runs. `0` is never. |
| `LAKE_KEEP_DAYS` | `30` | How many days of snapshots it keeps. |
| `LAKE_MEMORY_LIMIT` | `2560MB` | DuckDB's memory, for each of the lake's three DuckDBs. Leave room above it. |
| `LAKE_THREADS` | `4` | DuckDB's threads. |
| `LAKE_ASYNC_THREADS` | `8` | DuckDB's threads for reading files. |
| `LAKE_TEMP_DIR_SIZE` | `20GB` | The most a query may spill to disk. |
| `LAKE_EMBED_URL` | none | An OpenAI-style `/v1/embeddings` address, for search by meaning. |
| `LAKE_EMBED_MODEL` | `bge-m3` | Its model. |

`EXCOGITATE_BIND` says where it listens and `EXCOGITATE_EXTENSION_DIR` where its
extensions are, as for the server. The image sets the paths: data in
`/data/lake`, SQL in `/config/lake/tables` and `/config/lake/transforms`.

## Tests

`crates/lake/tests` need a Postgres whose `postgres` superuser trusts them, and
make a database each:

```bash
docker run --rm -d -p 127.0.0.1:5432:5432 -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18
scripts/fetch_duckdb_extensions.sh
LAKE_TEST_PG="host=127.0.0.1 port=5432" cargo nextest run -p lake
```

Without `LAKE_TEST_PG` they pass without running, and say so.
