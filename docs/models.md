# Models

`crates/model` is the only way Excogitate calls a model. It works with any
endpoint on the OpenAI wire, local or cloud. Models are named in `models.yaml`
(start from `models.example.yaml`) and never in code; agents ask for
capabilities.

## How a model is chosen

Each model is checked in this order, and a model that fails is recorded with
the reason:

1. **Privacy.** Private work goes only to a provider with `no_log: true`.
   Nothing later can override this, so private work fails rather than leak.
2. **Capability.** `chat`, `tools`, `json_schema`, `embeddings` or
   `investigative`.
3. **Size.** The request and its reply must fit the context window.
4. **Permission to pay.** A priced model may only be used for a purpose its
   provider lists in `paid_for`.
5. **Budget.** The worst case must fit what the run has left.

The models left are tried cheapest first, and in configured order among equal
prices. Before a call to a priced model, its worst case is reserved against
the day cap of the person who asked, if a person did
([what a person may spend](api.md#what-a-person-may-spend)), and then against
the provider's daily cap, so concurrent calls can't overrun either together
(and see [a day's allowance](#a-days-allowance) for going past it). The
call then settles at what it really cost, or at the worst case if the server
doesn't report usage. When the server reports what it billed, as a router
does, the call costs the higher of that and the listed price. A router can send
the same model to upstreams at different prices, and the listed price is only
the lowest: in one run, calls billed 1.2 to 6 times it. So a cap counts what was
billed, never less.

A call that fails after it may have reached the model (a timeout, or a reply
too large or malformed to use) may still be billed, so it settles at what its
prompt costs, the least such a call is billed. A refusal, a rate limit or a
request that never got through settles at nothing. Either way the failed
attempt's charge is on the run's receipt: added to the answer's cost when a
later model answers, and on the failed call when none does.

If a call fails, the next model is tried, up to three, whatever the
failure: a refusal too, since models differ in what they take (their
context, parameters and filters), and through a router such as OpenRouter
a 400 may be one upstream provider's. A refusal doesn't cool the model.
When no model can take a call, the error names every model and why.

**An empty reply is a failure too.** A model that answers and is billed,
but writes no text and asks for no tool, hasn't answered: the next model is
tried, and the empty attempt is charged what the server billed for it, not
a guess. Its error says how many tokens it was billed for writing, how many
of those the server says were reasoning, why it ended (`length` when it used
its whole output limit), and the server's id for the call, by which a
router's own record of it is found (OpenRouter's `/generation`). It doesn't
cool the model: another call may well answer. A reasoning model can spend
its whole limit thinking; through a router that's billed and not in the
reply's text.

### A failing model is left alone while it cools

A model that failed in a way the next call would too is left alone for a
while, so a rate limit is waited out by using another model, never by
asking again in a loop:

- **A 429** cools it for as long as its `retry-after` says (seconds), or a
  minute if it doesn't say, and never more than 15 minutes.
- **A timeout, a 5xx, or a server that can't be reached** cools it for a
  minute.
- **A refusal of the request** (a 4xx), or a reply it got wrong, doesn't:
  that says nothing about the next call.

A cooling model is passed over: the call goes straight to the next model
that can take it. When no model that could take it is free:

- **one that only failed or was slow is asked again,** so one timeout
  doesn't stop a one-model setup for a minute;
- **one that said to wait isn't,** until its time is up. When every model
  that could take the call said to wait, the call fails at once with each
  model and the time it's free again.

An answer ends a model's cooling. The cooling is kept in memory, per
server: a restart forgets it.

The trajectory's model step lists each model a call passed over, under
`fell_back`, with why (`rate_limited`, `timeout`, `unreachable`,
`server_error`, `refused`, `bad_reply`, `empty_reply`, or `cooling`), and
`model_failures_total` counts them ([metrics](metrics.md)). A model that's
failing all day shows there.

A run's receipt has each model call's `finish` (`stop`, `length`,
`tool_calls`, `other`), its `reasoning_tokens` when the server reports
them, and its `generation`, the server's id for the call. When a model
answered after others failed, its `detail` names those first, and why.

Excogitate keeps this ledger in the store (`SpendLog`), so a restart can't reset
a cap. `MemoryLedger` forgets on a restart, and is only for tests.

## Roles

A role is a job and the models that do it, in the order to try them, in
`models.yaml`:

```yaml
roles:
  - name: writer
    models: [fast-chat, cheap-chat, small-chat]
```

An agent asks for one with `role: writer`, and its calls go to those models
in that order instead of cheapest first: the model measured best for a job
isn't always the cheapest, and the cheapest-first rule would always pick a
free local model over it. A role changes only the order and which models
are considered. Privacy, `paid_for`, size, the run's budget and the
provider's cap still apply to each model, and a model that's cooling is
passed over. A model outside the role is never used for the call.

A role that names a model not defined above, or names one twice, stops the
server, and so does an agent asking for a role that isn't defined. Agents
name roles, never models: changing the writer is an edit to `models.yaml`.

## Asking for a capable model

The cheapest model that passes the checks answers, so a free local model
answers everything it can. Work that needs more asks for it by capability,
never by name:

- an agent, with `needs` in its definition: `needs: [investigative]`;
- a plugin's `model` calls, with `model_needs` in its grant in
  `plugins.yaml`. The deployment says it, never the plugin.

Only a model marked with each capability asked for in `models.yaml` is
chosen; if it's priced, its provider's `paid_for` still has to name the
purpose (`chat`, `workflow`, `plugin:<name>`), and its daily cap still
holds. Nothing else changes: work that asks for nothing still goes to the
cheapest.

## Credentials

A key is read from the environment variable named by `api_key_env`, and
belongs to its provider, so nothing can send it elsewhere. Redirects aren't
followed, and a key can't be printed.

## Reasoning effort

A reasoning model can spend its whole reply thinking and come back empty.
`reasoning_effort: low` (or `medium`, `high`) on a model in `models.yaml` is
sent with each of its calls as `reasoning_effort`, which OpenRouter and
OpenAI's API take; left out, nothing is sent and the provider decides.

```yaml
  - name: glm-flash
    provider: openrouter
    wire_model: z-ai/glm-5.3-flash
    capabilities: [chat, tools]
    context_tokens: 1048576
    max_output_tokens: 32768
    reasoning_effort: low
```

## Structured output

`generate_structured` returns a typed value. It sends the type's schema (the
server enforces it when the model has `json_schema`; otherwise the model is
told it in a message), takes the first complete JSON object from the reply,
and validates it. A refused reply gets one repair attempt, and then the call
fails, with both reasons. An empty reply says so; a reasoning model can spend
its turn thinking and answer nothing.

Mark a model `json_schema` only once you've measured it that way. A server
that enforces a schema while it decodes can mangle the reply: in one run,
enforcement turned a short field into `", \"R` and dropped required lists, and
the same model got every field right when it was only told the schema.

## A day's allowance

A provider's `allowances` let named work spend past its daily cap on one UTC
day, without raising the cap:

```yaml
  - name: openrouter
    spend_cap_usd_micros_per_day: 1000000
    paid_for: [workflow, chat]
    allowances:
      - {day: 2026-12-19, extra_usd_micros: 1000000, for: [plugin:dev], why: "a dev day"}
```

- `for` names requesters: a job's `requested_by` (`plugin:dev`, `owner`,
  `person:<slug>`), or a plugin's own model calls (`plugin:<name>`). On its
  day, their work is held to the cap plus the extra; any other work stays at
  the cap. Both count on the provider's one account, so the day's spend is
  still in one place. Work nobody asked for (a schedule's, the runtime's)
  is never covered.
- It lapses at the end of its UTC day. An old entry does nothing and can be
  removed.
- It changes only the cap: `paid_for`, privacy, a run's budget and a
  person's own day cap all still apply.
- It needs a `spend_cap_usd_micros_per_day`, an `extra_usd_micros` above 0,
  at least one requester and a `why`; the catalog refuses it otherwise.
- `day_allowance_usd_micros` in [the metrics](metrics.md) shows today's.
- Embeddings name no requester, so no allowance covers them.

