# Environment

Every variable starts with the product's name in capitals. The image and
`compose.yaml` set the paths, so with Docker you only need to set keys.

| Variable | Default outside Docker | What it is |
|---|---|---|
| `EXCOGITATE_MODELS` | `models.yaml` | [The models file](models.md). |
| `EXCOGITATE_CONFIG` | none | Optional settings. See `config.example.yaml` and [`schemas/v1/config.schema.json`](../schemas/v1/config.schema.json). |
| `EXCOGITATE_DATA_DIR` | `data` | Where the store and the event log live. With the Neo4j store, only the event log. |
| `EXCOGITATE_STORE` | `duckdb` | `duckdb`, or `neo4j` in a build with that feature. See [the store](store.md#the-neo4j-store). |
| `EXCOGITATE_NEO4J_URI` | none | With `STORE=neo4j`: the Bolt address, such as `bolt://neo4j:7687`. Required. |
| `EXCOGITATE_NEO4J_PASSWORD` | none | With `STORE=neo4j`: the password. Required. |
| `EXCOGITATE_NEO4J_USER` | `neo4j` | With `STORE=neo4j`: the user. |
| `EXCOGITATE_NEO4J_DATABASE` | the server's default | With `STORE=neo4j`: the database to use. |
| `EXCOGITATE_PLUGINS` | none | `plugins.yaml`: what each compiled-in plugin may use (schema: [`schemas/v1/plugins_config.schema.json`](../schemas/v1/plugins_config.schema.json)). Without it, nothing is granted. See [plugins](plugins.md#two-ways-to-run). |
| `EXCOGITATE_DEFINITIONS` | `definitions` | Where agent, workflow and schedule files live. See [workflows](workflows.md). |
| `EXCOGITATE_OWNER_KEY` | none | The `server` command won't start without it. At least 32 characters. It may do everything, and only it manages people and keys. See [access](api.md#access). |
| `EXCOGITATE_BIND` | `127.0.0.1:8080` | Where the server listens, or [the lake](lake.md), in its own process. |
| `EXCOGITATE_URL` | from `EXCOGITATE_BIND` | Where `people` and `keys` on the command line find the server. See [people and keys](api.md#people-and-keys). |
| `EXCOGITATE_ERRORS_DSN` | none | Where `server` and `serve` send what goes wrong: a project's address on a server that speaks the Sentry protocol, such as GlitchTip. Unset, nothing is sent. See [errors](#errors). |
| `EXCOGITATE_LAKE_…` | see [the lake](lake.md#settings) | The data lake's settings, read only by the `lake` command. |
| `HOST_PORT` | `8080` | Compose only: the port on this machine. |
| `FEATURES` | none | Compose only: features to build in, such as `app/neo4j`. |
| `EXCOGITATE_EXTENSION_DIR` | `.cache/duckdb-extensions` | DuckDB's extensions, from `scripts/fetch_duckdb_extensions.sh`. The image includes them. Nothing is downloaded at run time. |

Keys are read from whatever variable the configuration names:
`api_key_env` for a provider in `models.yaml`, and `env` for a
[credential](tools.md#configuration) in `http_request`. Put them in `.env`,
which is never committed and never copied into the image.

With Docker, `.env` is optional. A local model server needs no keys.

## Errors

With `EXCOGITATE_ERRORS_DSN` set, these go to the error tracker it names,
grouped by what failed:

- crashes (panics), with where in the code
- jobs that failed: a warning while they're tried again, an error at the last
- runs that no model could answer, that a tool stopped, or that ran out of
  budget
- model calls that failed after every fallback, and tools that failed or took
  too long
- a workflow's own tool call that was refused, such as one whose arguments
  the tool no longer takes. A model's refused call isn't sent: it's told why,
  and can try again
- what the server otherwise only prints, such as a request that failed inside
  or a schedule that couldn't fire

Each carries the error's text and the job's or run's id to look it up by, never
the prompt, the reply or a tool's arguments. **An error's text can still hold
private content**, such as what a page said, so use a tracker you run yourself.
At most ten of one kind are sent a minute, and the next one says how many
weren't (`alike_not_sent`). If the tracker can't be reached, they're dropped,
and nothing waits for it.
