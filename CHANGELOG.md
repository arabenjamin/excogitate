# Changelog

All notable changes are listed here. The file is generated from the
Conventional Commits by [git-cliff](https://git-cliff.org) (`cliff.toml`).

## [0.49.0] - 2027-01-01

### Added

- **work:** A job that would only wait leaves its slot to another: while a
  workflow with a writing step runs as a job, its other runs stay in the
  queue, and a free worker takes the next job of another sort. Workflows whose
  steps only read still run side by side. With one worker nothing changes. A
  `JobHandler` can name a job's `lane`. `JobTransport` gains `queued`, and its
  `claim` a list of jobs to pass over; stores implement `claim_job_except`
  (breaking for code that implements either). See
  [background work](docs/work.md)

## [0.48.0] - 2027-01-01

### Added

- **dispatch:** Workflow jobs' writes with one plugin's tools
  take turns, so `workers` can be more than one without two jobs undoing each
  other's work. The wait comes out of the waiting run's time, and a call whose
  turn never comes fails and says so. Reads, other plugins' tools and chats
  don't wait. `workers` still defaults to one. `SessionConfig` and `Engine`
  gain `takes_turns` (breaking for code that builds them). See
  [background work](docs/work.md)

## [0.47.1] - 2026-12-29

### Fixed

- **harness:** An attempt gets as far as trying its edits. Most of them ended
  before a candidate ran, for reasons that weren't the edits' own:
  - Block lines the agent's own instructions already speak of are no longer
    taken for the judge's input pasted in
  - A citation is no longer refused over its label's punctuation, or a
    miscounted step when its quote is long enough to find
  - An editor whose answer can't be used is told why and asked once more, and
    so is a judge that answers nothing
  - The nightly pick passes over an agent whose usual run costs half an
    attempt's money or more, and says so. See
    [the harness](docs/harness.md)

## [0.47.0] - 2026-12-29

### Added

- **lake:** The data lake is part of the core: DuckLake on a Postgres catalog,
  with rows appended by keyed sources, tables rebuilt from them by SQL,
  housekeeping, document search and read-only SQL over MCP. It's off unless
  it's run, with the new `lake` command, as a process of its own. A binary can
  add tools to it with `Program::with_lake_tools`. See
  [the data lake](docs/lake.md)

### Changed

- The image is about 114 MB bigger: it carries the lake's DuckDB extensions,
  `ducklake` and `postgres_scanner`
- `scripts/fetch_duckdb_extensions.sh` fetches those two as well, and pins
  every extension by SHA-256

## [0.46.0] - 2026-12-24

### Added

- **route:** `shadow` in `front_door` names a workflow to start after a chat
  turn is answered, to try another way of handling it beside this one. The
  answer never waits for it or changes with it. Off unless set. See
  [the routed front door](docs/workflows.md#the-routed-front-door)

### Changed

- `runtime::Route` has a new public field, `shadow`, which code that builds
  one field by field must set

### Fixed

- **runtime:** A workflow's refused tool call reaches the error tracker, with
  the reason it was refused, and a run that ended badly says which limit it
  used up or where its reason is

## [0.45.0] - 2026-12-24

### Added

- **route:** `follow_ups: true` in `front_door`: a message with others
  before it is first read beside them, and one that leans on them, such as
  "the second one" or a bare answer to a question, is written out as a
  request that stands on its own before the line runs. When it can't be
  told what a message refers to, or it only agrees and nothing was offered,
  nothing runs and the writer asks. Off unless set: only the writer sees
  the conversation, as before. See
  [the routed front door](docs/workflows.md#the-routed-front-door)

### Changed

- `runtime::Route` has a new public field, `follow_ups`, which code that
  builds one field by field must set

## [0.44.0] - 2026-12-23

### Added

- **runtime:** what goes wrong can be sent to an error tracker. With
  `EXCOGITATE_ERRORS_DSN` set to a project's address on a server that speaks
  the Sentry protocol, such as GlitchTip, `server` and `serve` send crashes,
  failed jobs, runs that ended badly, failed model and tool calls, and the
  problems that were only printed. Unset, nothing is sent. See
  [errors](docs/env.md#errors)

### Changed

- Some problems in the server's log are worded with what failed first, such
  as `a schedule couldn't fire (name): why`

## [0.43.0] - 2026-12-23

### Added

- **workflow:** a run report names the version of the workflow it ran:
  `harness`, a hash of the definition, so runs before and after an edit can
  be told apart. `GET /api/v1/definitions/workflow` gives the same hash
  beside each definition, so a run can be matched to its text

### Changed

- Bump `jsonschema` to 0.66.1, `regex` to 1.13.2, `uuid` to 1.29.3 and
  `serde-saphyr` to 2.2.0

## [0.42.0] - 2026-12-22

### Added

- **route:** `small_talk_unless {asked, otherwise}`: a turn chosen as
  small talk, or as nothing, whose words, whole, match `asked` goes to the
  `otherwise` profile, recorded as `not_small_talk`, so a turn that asks to
  look something up is never answered "I don't have it" with nothing
  looked up. A part of a split turn is chosen for with the whole turn
  beside it (`part_of`), so what the turn said once for all its parts
  isn't lost
- **workflow:** a later step reads what an answer step gathered, source by
  source, as `{{steps.<id>.sources}}`

### Fixed

- **http:** among one caller's credentials for a host, the one whose
  `methods` name the request's method is carried; until now the first was,
  whatever the method, and a plugin with a GET key and a POST key for one
  host had its POSTs sent with the GET key and refused

## [0.41.0] - 2026-12-22

### Fixed

- **dispatch:** a run out of tool calls still answers in its last round.
  A model may ask for several tool calls in one round; those past
  `max_tool_calls` are refused and the limit is marked hit, and from then
  on every model call was refused too, the last round included, though it
  offers no tools and is there for exactly this: the run ended
  `budget_hit` with no answer (an investigator's twelve reads, no report).
  Now a call that offers no tools isn't stopped by the tool-call limit
  (the runtime stopping, and time, still stop it), and a run that answers
  there ends `answered`, with `budget_hit: "tool_calls"` on its receipt

- **mcp-remote:** a tool an MCP server drops no longer stops startup.
  One it offered before and doesn't now is kept from its last listing:
  the definitions that name it still load, its description starts
  `UNAVAILABLE`, and every call fails saying the server no longer offers
  it and what it does offer, without asking the server; startup says so.
  A tool a server has never offered still stops startup. Until now one
  renamed tool (Home Assistant's `assist_satellite__HassBroadcast`) kept
  the whole runtime down

## [0.40.0] - 2026-12-22

### Added

- **tools:** `tools_list` takes `shapes: true`, and then gives each listed
  field (required first) what JSON it takes: `types` (its JSON types,
  empty when its schema doesn't say), `items` (an array's item types) and
  `values`, the only values it may take as JSON text when its schema lists
  them (`enum` and `const`, through local `$ref`, `anyOf` and `oneOf`, four
  deep; 12 at most, `values_cut` saying it may take others). Left out, the
  result is as before. A step that writes another tool's arguments, such
  as a context builder, can check them before the call: in its first live
  runs a source it chose from field names alone was refused at run time

## [0.39.0] - 2026-12-22

### Added

- **workflow:** the answer step, a third step kind (`type: answer`). It
  gathers its context in code, each source under its label between
  `BEGIN`/`END` fences and marked as data, then asks the agent's model
  once, with no tools, for an answer that meets `answer.schema` (strict, of
  an object). `context` lists up to 16 sources, each a read tool with
  arguments checked at load (a write is refused) or text from templates;
  `sources` takes one reference to a list chosen at run time, such as a
  context builder's spec, each checked as it runs and never called if it
  isn't a read. A failing source says so in its section and the step goes
  on, unless it's `required`. Past `context_chars` (60,000 by default) the
  largest sections are cut first, each saying how much it kept. A reply
  that misses the schema is sent back once with the reason; refused twice,
  the step fails saying why. One session gathers and answers, so one
  receipt holds every call, under the run's budget, privacy and payer.
  Later steps read `{{steps.<id>.answer.<field>}}`; Harness² may edit its
  message, never what it gathers

## [0.38.0] - 2026-12-21

### Added

- **tools:** `tools_list`, a fifth bundled tool and a read: every tool the
  runtime has (bundled, each plugin's, each MCP server's) by name, with its
  effect, the first 300 characters of its description and its required and
  optional input fields, each cut marked. `effect` and `prefix` filter it,
  `limit` (100, at most 200) and `offset` page it, and `total` and
  `has_more` count what wasn't listed. It's filled once every tool is
  registered and lists the whole registry, not what the calling agent may
  call. Until now only an MCP client's `tools/list` had the list, and no
  workflow step could call it. Its result is untrusted: descriptions come
  from each tool's author

### Fixed

- **http:** a refused method, and `http_request`'s description, named
  every credential's extra methods, hosts scoped to a plugin included
  (`for: [plugin:x]`): an agent's refused POST was told where only a plugin
  may POST, and invited to try. Now they name only where the caller itself
  may send more than GET and HEAD

## [0.37.0] - 2026-12-21

Also the release of 0.36.0's change: the `v0.36.0` tag was put on the
feature commit, whose crates still said 0.35.0, and it had no entry here.

### Added

- **model:** a reply billed with no text and no tool call is a failed
  attempt, and the call goes on to the next model (three dev plans through
  OpenRouter were billed for their whole 16,384-token output and returned
  nothing; each was taken as an answer, and the role's next model never
  asked). The empty attempt is charged what the server billed, not the
  prompt's price, and doesn't cool the model. `ModelError::Empty` says the
  tokens billed, those the server says were reasoning, why the reply ended,
  and the server's id for the call; its `kind()` is `empty_reply`
- **model:** a reply's id is kept (`ChatResponse::generation`, short and
  plain only), and the reasoning tokens a server reports
  (`Usage::reasoning_tokens`); `FinishReason::as_str`
- **dispatch:** a receipt's model calls say why the answer ended
  (`finish`), its `reasoning_tokens` and the server's id for it
  (`generation`), each left out when unknown; `detail` names the models
  that failed before the one that answered, and why
- **http (0.36.0):** a credential can be kept to the plugins it's for:
  `for: [plugin:<name>, ...]` puts it, and the methods it allows, on those
  plugins' own requests only, never a model's `http_request` or another
  plugin's. Without `for` it goes on everyone's, as before; for one host a
  plugin's own credential comes before one for everyone. A `for` that isn't
  `plugin:<name>` is refused at startup

### Changed

- **Breaking:** `ChatResponse` gains `generation`, `Usage` gains
  `reasoning_tokens`, and `ModelError` gains `Empty`: breaking for code
  that builds them or matches `ModelError` exhaustively
- **Breaking (0.36.0):** `HttpRequestTool::request_for_plugin` takes the
  plugin's name first

## [0.35.0] - 2026-12-19

### Fixed

- **model:** a call a model refuses goes on to the next model. A 400, 413
  or 422 ended a call at the first model, on the reasoning that a request
  the server calls bad would fail the same way anywhere; but models differ
  in what they take (their context, parameters and filters), and through a
  router a 400 may be one upstream provider's (an instance's dev plan
  ended twice on OpenRouter's "Provider returned error" from one free
  model, the role's other models never asked). Every failure now goes on,
  up to the three attempts a call already had; a refusal still doesn't
  cool the model

### Changed

- **Breaking:** `ModelError::worth_trying_elsewhere` is gone

## [0.34.1] - 2026-12-18

The release of 0.34.0's change: the `v0.34.0` tag was put on the feature
commit, whose crates still said 0.33.0. Nothing else differs.

### Added

- **model:** a provider's dated allowance, for named work past its cap on
  one day. A provider may list `allowances`: on its UTC day, the work of
  the requesters it names (a job's `requested_by`, such as `plugin:dev` or
  `owner`; a plugin's own model calls as `plugin:<name>`) is held to the
  cap plus the extra, and any other work stays at the cap, both on the
  provider's one account. It lapses with its day; work nobody asked for
  and embeddings are never covered. `day_allowance_usd_micros` shows
  today's (breaking)

### Changed

- **Breaking:** `RoutePolicy` gains `requested_by`, which the session fills
  from its run: breaking for code that builds a `RoutePolicy`

## [0.33.0] - 2026-12-18

### Added

- Plugins can flag a run for Harness²: `JobsCapability::flag` (and
  `JobsFlag` on the wire) names a job the plugin started, one of its agent
  steps, a kind and a note, for work found wrong after the run, such as a
  failed check or a review that sent it back. The job must be the plugin's
  and finished, and the step an agent step that ran. The picker counts a
  flag as it counts a failed call: two runs flagged the same kind pick the
  agent, and the note goes to the editor. A host that doesn't take flags
  refuses (the trait's default)

### Changed

- **Breaking:** a run's opening messages, its task, are kept whole on its
  trajectory up to 200,000 characters (other events still 16,000), and an
  attempt's task may be as long: a one-call agent's task is its whole
  context, which Harness² must replay as it was. `attempt_list`,
  `attempt_view` and `pick_result` carry tasks up to 200,000 characters,
  where they said 8,000

## [0.32.0] - 2026-12-18

### Changed

- An agent's last affordable round has no tools, so a run near its rounds,
  tool calls or tokens answers from what it found instead of ending with
  nothing. The session sees the limit coming (the next request wouldn't
  fit with room for an answer), sends the conversation as plain text with
  a note that this is its last turn, and records the note on the
  trajectory. A last reply of only tool calls still ends as `budget_hit`.
  A loop that used to die at its cap with no answer (three dev research
  and plan runs on 2026-12-18) now answers

## [0.31.2] - 2026-12-17

### Fixed

- An import into a new store passes with MCP servers configured: opening
  the store keeps each server's listing as a record, so the store was never
  empty and every import was refused. The listings are the runtime's cache:
  they don't count, and an export's are left out, since the start that
  imports lists the servers afresh
- Dependencies: `url` 2.5.9 (RUSTSEC-2026-0592), `serde_json` 1.0.157
  (RUSTSEC-2026-0649, -0650, -0659), and `serde` 1.0.230 and
  `pin-project-lite` 0.2.19 in place of yanked versions

## [0.31.1] - 2026-12-17

### Fixed

- The Neo4j store writes a chunk's embedding as 32-bit floats
  (`db.create.setNodeVectorProperty`), half the size of the 64-bit list it
  wrote: 96 MB for 20K chunks of 1024 dimensions, not 192. The vector index
  and the values read back are unchanged; chunks already stored keep their
  lists until written again or exported and imported

## [0.31.0] - 2026-11-21

### Features

- A model in `models.yaml` can set `reasoning_effort` (`low`, `medium` or
  `high`), sent with each of its calls: GLM 5.3 Flash reasoned through its
  whole reply limit on coding tasks and answered with nothing

## [0.30.0] - 2026-11-21

### Features

- A remote MCP tool's arguments that its schema marks `x-mcp-header` go in
  `Mcp-Param-<Name>` headers too, as the 2026-07-28 revision has a server
  ask: GitHub's hosted server refused every repo tool without them

## [0.29.2] - 2026-11-21

### Fixed

- The front door no longer takes a question about what was done, run,
  stored, learned or found for small talk; small talk is greetings, thanks,
  chatter and the conversation's own earlier messages

## [0.29.1] - 2026-11-21

### Fixed

- The server declares how people and keys are kept when it starts. Before,
  until a key was checked, `/metrics` left out every person's spend and a
  person's queued job read its day cap as $0

## [0.29.0] - 2026-11-21

### Features

- The metrics count how each job attempt ended (`jobs_finished_total`, by
  kind, workflow and outcome) and show each priced provider's and each
  person's spend today against its day cap; the worker gains a
  `JobObserver` hook

### Fixed

- An empty structured reply says when the model used its whole output limit

## [0.28.0] - 2026-11-21

### Features

- MCP is served in revisions 2026-07-28 (stateless), 2025-11-25 and
  2025-06-18, on stdio and over HTTP; `mcp-remote` speaks 2026-07-28 to a
  remote server that offers it and opens a handshake otherwise

### Build

- Bump `sha2` to 0.11, `jsonschema` to 0.61.2 and the CI actions

### Fixed

- The content hash is formatted as rustfmt does

## [0.27.0] - 2026-11-20

### Features

- Each person has a day cap on priced models, one total across providers
  inside each provider's cap; $0 unless set on the person or by
  `people.default_day_cap_usd_micros` (breaking for code that builds
  `RoutePolicy`, `EmbedScope` or `workflow::Engine` by hand, or matches
  every `Rejection`)

## [0.26.0] - 2026-11-20

### Features

- A person can keep a run to themselves
- What a private run stores is private too (breaking for store
  implementations: `ClassFilter` is a struct, and `find_note_by_hash` takes
  the note's privacy; the plugin contract only gains fields)

### Fixed

- The private-pick test takes its one line without indexing
- The front door's documented 502 is allowed in the contract check, and its
  image is rebuilt every run

## [0.25.0] - 2026-11-20

### Features

- Run subjects and session configs are made with constructors (breaking)

### Fixed

- A plugin stamped from the template compiles again

## [0.24.0] - 2026-11-20

### Features

- Every run names who asked for it

## [0.23.0] - 2026-11-20

### Features

- People, keys, roles and scopes

## [0.22.0] - 2026-11-19

### Fixed

- The OpenAPI document says what the server does (breaking)

## [0.21.0] - 2026-11-16

### Features

- An OpenAPI document, and every tool over REST

## [0.20.1] - 2026-11-16

### Fixed

- Published schemas keep only the formats JSON Schema defines

## [0.20.0] - 2026-11-16

### Added

- A daily review of answers, and a replay before adoption

## [0.19.0] - 2026-11-16

### Added

- The picker reads routed chats, and the owner can mark a run bad
- Routed attempts, a profile or the writer probed as the route runs it

## [0.18.0] - 2026-11-16

### Added

- Excogitate health, the image's health check

## [0.17.0] - 2026-11-16

### Added

- Every chat is a routed turn, and a profile may write (breaking)

## [0.16.0] - 2026-11-15

### Added

- A routed memory search is checked against the question

## [0.15.1] - 2026-11-15

### Fixed

- Calculate isn't a routed profile's first call

## [0.15.0] - 2026-11-14

### Added

- Memory counts notes, and calculate works out arithmetic (breaking)
- A routed turn about several subjects is split first

## [0.14.0] - 2026-11-14

### Added

- A routed turn shows each result, not dispatch's envelope

## [0.13.1] - 2026-11-14

### Fixed

- Grounding keeps a field the call requires through allOf

## [0.13.0] - 2026-11-14

### Added

- A routed turn only reads

## [0.12.0] - 2026-11-14

### Added

- A failing model is left alone while it cools
- Roles, the models for a job in the order to try them
- The routed front door, a line of workers (breaking)

## [0.11.0] - 2026-11-14

### Added

- Recent, the notes stored in a time window (breaking)
- Job_history, what the job queue ran

## [0.10.0] - 2026-11-13

### Added

- Prometheus metrics, counted from every run's events

## [0.9.0] - 2026-11-13

### Added

- Remote MCP servers' tools, offered as the runtime's own

## [0.8.0] - 2026-11-13

### Added

- An agent or a plugin's grant asks for a capable model

## [0.7.2] - 2026-11-13

### Added

- A tool step says how many capability calls its tool may make

## [0.7.1] - 2026-11-13

### Fixed

- The template's manifest no longer breaks a git dependency's build output

## [0.7.0] - 2026-11-13

### Added

- A TinyFish search plugin, the showcase's first
- A method for one host, and a key in the query (breaking)
- The Daily News Brief, end to end

### Fixed

- The search's publisher is the site's name

## [0.6.1] - 2026-11-12

### Added

- A plugin template, stamped and kept current by script

### Performance

- The Neo4j store searches vectors through its index

## [0.6.0] - 2026-11-12

### Changed

- Settle the published shapes before the freeze (breaking)
- One of each, and the tests the review asked for
- The store port and the event sink changed in 0.5.0 without saying so:
  `Archive` became part of `Store`, `find_note_by_hash` takes a class,
  `prune_jobs` and `EventSink::prune_runs` are required, `WriteOp::RestoreJob`
  and `Job.finished_at` are new. Both are internal before 1.0
  (docs/store.md) (breaking)

### Fixed

- The v0.5.0 review's bugs and holes
- The v0.5.0 review's drift, and failures made visible

## [0.5.0] - 2026-11-12

### Added

- Retention for trajectories and finished jobs
- **plugins:** Batch writes in the records capability
- **plugins:** The memory capability, and no capability writes in a probe
- **plugins:** The jobs capability, to start workflow runs
- **workflow:** A step can run once per item of a list
- **memory:** The lake hook, a plugin's sources read beside the store
- **agents:** Skills and guardrails in agent definitions
- **harness:** Workflows as a target; runs checked by action and by claim
- **store:** Export and import, everything a store holds as versioned JSONL

### Fixed

- Keep dedup within a privacy class, pin calibration, fit delegate's answer
- Count what failed calls and unsaved notes spent; order recall after the task
- A model call the run's time limit cuts off is on its receipt

## [0.4.0] - 2026-11-11

### Added

- **store:** A Neo4j store behind the neo4j feature
- **runtime:** Plugins in the running runtime, and a binary of your own
- **plugins:** The http and model capabilities
- **runtime:** A front door that delegates
- **plugins:** Process plugins with capabilities, on the stock image

### Changed

- Call the core the runtime, and the config config.yaml (breaking)

### Fixed

- The review's fixes before v0.4.0 (breaking)

## [0.3.0] - 2026-11-11

### Added

- **dispatch:** Record each run's trajectory and serve it over REST
- **workflow:** Probe an agent under a candidate harness
- **harness:** Find evidence-backed edits to an agent
- **harness:** Adopt supported edits on their own, with revert and holds
- **harness:** Pick what to improve from real runs that went wrong

### Fixed

- **store:** Finish the writer before a dropped store is gone
- **harness:** What the first real-model run found

## [0.2.0] - 2026-11-11

### Added

- **work:** Add the job workers and scheduler
- **workflow:** Add workflows with checked steps and sub-agents
- **api:** Serve MCP, an OpenAI-compatible front door and REST over HTTP

### Fixed

- **brain:** Tell the model an empty memory isn't ignorance; add connect

## [0.1.0] - 2026-11-11

### Added

- Start the repo with schemas and the store port
- **model:** Add the model port, routing and structured output
- **dispatch:** Add dispatch, receipts, budgets and the chaos model
- **plugins:** Add the plugin contract, host and example plugin
- **store:** Add the DuckDB store and event sink
- **memory:** Add notes, token chunking and hybrid retrieval
- **tools:** Add the memory and http_request tools
- **dispatch:** Add the chat round loop
- **brain:** Serve MCP over stdio
- **store:** Keep spend in the store so caps survive a restart
- Add the Docker image, quickstart and done-test
- **brain:** Search memory before a chat's first round

