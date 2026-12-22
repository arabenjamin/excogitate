# The bundled tools

Five tools come with Excogitate: `memory`, so a model can keep what it learns,
`http_request`, so it has something to learn from, `job_history`, so it can
say what it has done, `calculate`, so it doesn't do arithmetic in its
head, and `tools_list`, so a step can see what else there is to call.
Everything else comes from plugins. All five are in `crates/tools`, and
they treat the model as an
adversary: its arguments say what it wants, and Excogitate decides where data
may go, who may see it and how far it can be trusted.

Each call's real effect goes on the receipt. `memory` counts as a read for
`search`, `recent`, `count`, `get` and `open`, `job_history`, `calculate`
and `tools_list` always do, and `http_request` for `GET` and `HEAD`. Anything else
counts against the run's write budget.

## `memory`

One flat argument object, with an `operation` of `store`, `search`, `recent`,
`count`, `get`, `update`, `delete` or `open`. The schema states which fields each one
needs. A search can set `min_similarity` to keep only notes close in meaning,
and each hit reports its `similarity`.

`recent` lists the notes stored in a time window, the latest first, for a
question with no query in it ("what did we keep today?"). The window is
`days` (the last so many, up to now) or `since`, and `until` ends it, not
included; `since` and `until` are RFC 3339 times or dates, a date meaning
its start in UTC. The answer gives the window it used, `total` (how many
notes it holds, listed or not) and `has_more`, and each note's start as
`excerpt`, marked `truncated`; `get` reads one whole. It lists 20 unless
`limit` says otherwise, at most 50.

`count` says how many notes mention a word or phrase (`query`) in their
title or text, case ignored, which a search can't: a search ranks and
stops. `days`, or `since` and `until`, keep a window, as for `recent`;
without one it counts every note. The answer gives `total`, `has_more`
and the latest of the notes, as `recent` lists them (10 unless `limit`
says otherwise), so a count can be drilled into. It matches the letters
as written: `e-mail` doesn't count `email`.

A search also reads the sources plugins offer. Their items come back under
`sources`, ranked with the notes, so `score` compares across both; each says
which source it's from and its `id` there. `sources_skipped` names any source
left out because it failed, ran out of time or couldn't be searched by this
query. `open` reads one item whole, given its `source` and `item`, and
answers with `result: item`, its text marked `truncated` if it was cut.
Items from a source are always untrusted, and a result holding one is too.

| Excogitate sets | To |
|---|---|
| Privacy class | The run's. A model can't widen it. |
| What a run can see | Everything for a private run, only public notes for a public one. |
| Trust | Untrusted, for everything written through this tool. |
| Who stored it | `run:<id>` |
| Money | Embedding is charged to the run, and to the person who asked for it, and can't exceed what either has left. |

A note the owner wrote can't be changed or deleted through this tool, so a
prompt injection can't rewrite it. An `update` that changes nothing is a
failure. How search works is in [memory.md](memory.md).

## `job_history`

What the job queue ran, the latest `run_at` first: each job's id, kind, its
workflow if it's a workflow run, status (`queued`, `running`, `succeeded` or
`dead`), who asked for it, when it ran and finished, its attempts, and
`last_error`. `status` keeps one status, `limit` is how many (10 unless
given, at most 50), and `has_more` says there are more. It never lists a
job's inputs or result, which can hold private data; a public run gets no
`last_error` either, as a plugin's own look at its jobs doesn't. Errors are
text from tools and pages, so the result is untrusted.

## `calculate`

Works out an arithmetic `expression` and answers its `value`, with `text`,
the value to 12 significant digits. It knows `+ - * /`, `^` for a power,
`%` after a number for a percent (`18% * 2.40`), parentheses, and
`round(x)` or `round(x, digits)`, `floor`, `ceil`, `abs`, `sqrt`, `min`,
`max`, `pi` and `e`. There are no other names, so an expression can't run
or read anything. It refuses what isn't arithmetic, division by zero and
a result that isn't a finite number, and says why. It takes numbers
only: it can't count a list or read a result, so each number is written
out, from the question or a result such as a `total`. The numbers come from
the run, so the result is trusted: nothing in it can instruct.

## `tools_list`

Every tool the runtime has, by name: the bundled ones, each plugin's and
each MCP server's. For each, its `effect` (`read`, or `write` when it can
change something; a tool whose effect depends on its arguments, such as
`http_request`, is listed by the most it can do), the first 300
characters of its `description` (`description_cut` says there's more), and
the names of its input fields, `required` and `optional` (32 of each at
most, `fields_cut` says there are more). `effect` keeps one effect,
`prefix` keeps names that start with it (`lake_`, `dev_`), `limit` is how
many (100 unless given, at most 200) and `offset` how many to skip; `total`
counts every match and `has_more` says there are more. `shapes: true` adds,
for each listed field (required first), what JSON it takes: `types` (its
JSON types, empty when its schema doesn't say), `items` (an array's item
types) and `values`, the only values it may take as JSON text when its
schema lists them (`enum`, `const`, through `$ref`, `anyOf` and `oneOf`;
12 at most, `values_cut` says it may take others), so a step that writes
another tool's arguments can check them before the call. It lists the whole
registry, not what the calling agent may call: an agent's `tools:` still
decides that. The list is read once every tool is registered, when the
runtime is built, and doesn't change while it runs. It names tools and
fields, never a key or a host. A description is written by the tool's
author, so the result is untrusted. It's what a step that chooses what to
read (a context builder, a workflow that writes workflows) starts from,
where before only an MCP client's `tools/list` had the list, and no step could call it.

## `http_request`

Arguments: `url`, `method` (default `GET`), `headers`, `body`, and `mode`
(`text` for a page's readable text, `raw` for the response as it came).

The result has the status, the final URL, the content type, the title, the
body, and whatever kept the answer from being whole: `truncated`,
`omitted_reason` (binary, or a page with no readable text), `decoding_errors`
and `redirect_not_followed`. It's always labelled untrusted. A 404 is a
successful call that reports a 404.

### What it defends against

- **Internal addresses.** Loopback, private, link-local and similar ranges are
  blocked, including IPv6 forms that carry an IPv4 address. Names are checked
  after DNS, on the addresses the connection will use, so a name can't
  rebind to something internal. Address literals are checked directly.
- **Redirects.** They're followed by hand, up to a limit, and each hop is
  checked. A model's headers stop at the origin it named. 301, 302 and 303
  become `GET` and lose the body.
- **Keys.** Excogitate attaches a key to requests for its exact host, from
  an environment variable the model never sees. A request carrying a key won't
  follow a redirect to another origin, and says so in the result. Keys go over
  https unless `allow_insecure` is set. If a response echoes a key, it's
  replaced with `[redacted]`.
- **Headers.** A model can't set `authorization`, `cookie`, `host`, `proxy-*`,
  a header that carries a configured key, or anything that changes how the
  request is framed or decoded.
- **Size and time.** Reading stops at `max_read_bytes`, the returned text at
  `max_body_chars`, and the whole call, redirects included, at
  `timeout_seconds`.
- **Hostile pages.** Readable text comes from an HTML tokenizer with no tree
  and no recursion, so its work grows with the page's length. It's fuzzed.

### What it doesn't stop

Remote MCP servers' tools go through the same address guard, with their
own rules: see [MCP](mcp.md#remote-servers).

**A run that can read private data and reach the web can send that data out,**
in a URL's query or path, even with only `GET`. Allowing `POST` widens that.
The defaults (`GET` and `HEAD`, and no keys) bound this, and don't remove it.
Run with less if the data matters: a public run, or a run without
`http_request`.

Text in a character set other than UTF-8 is decoded lossily, and
`decoding_errors` says when that happened.

### Configuration

The owner's, and validated at startup against
[`schemas/v1/http_config.schema.json`](../schemas/v1/http_config.schema.json).

```yaml
allowed_methods: [GET, HEAD]          # for every host
allowed_ranges: ["192.0.2.10/32"]     # reachable even though it's blocked
credentials:
  - host: api.example.com
    header: authorization
    prefix: "Bearer "
    env: EXAMPLE_API_KEY
    methods: [POST]                   # POST to this host only
  - host: search.example.net
    query: api_key                    # a service that takes its key no other way
    env: SEARCH_API_KEY
  - host: builder.internal
    header: x-builder-key
    env: BUILDER_KEY
    methods: [POST]
    for: [plugin:builder]             # that plugin's own requests, never a model's
```

Leaving out `blocked_ranges` keeps the built-in list. Replacing it removes
the built-in list, and it can't be empty.

**A method for one host.** `allowed_methods` holds for every host, so
adding POST there lets a model send to anywhere. A credential's `methods`
allow more only for its own host: an API that takes only POST is reachable,
and the model's calls everywhere else stay GET and HEAD. The worst a model
can do with them is what that API allows with your key, such as spending
its quota. They don't follow a redirect off the host, since a request
with a key never does.

**A key for one plugin.** A credential with `for: [plugin:<name>, ...]`
goes only on those plugins' own requests (their `http` capability), never
on a model's `http_request` or another plugin's; without `for` it goes on
everyone's. A key that opens something a plugin drives (a sidecar that
writes, pushes or holds private data) should be its plugin's alone: a model
that reads the web can be told by a page what to fetch and where to send
it, and it would carry the key there. Its `methods` are that plugin's
alone too, so a model can't POST to the host at all. For one host, a
plugin's own credential comes before one for everyone, so a host can hold
a narrow key for everyone and a wider one for one plugin. Among one
caller's credentials for a host, the one whose `methods` name the
request's method is carried, then one it needs no extra method for, then
the first listed: a plugin can hold a GET key and a POST key for the same
host (until 0.42.0 the first was carried whatever the method). A refused
method names only where the caller itself may send more: a model, or
another plugin, is never told about a host whose key is someone else's.

**Where the key goes.** A credential names a `header` (with an optional
`prefix`) or a `query` parameter, one of the two. A query key is added as
the request leaves, so the address the call keeps and returns never holds
it; it's scrubbed, as is a header's, from anything a response echoes back;
and a call that sets that parameter itself is refused. Prefer a header
where the service takes one: an address can end up in the service's own
logs.
