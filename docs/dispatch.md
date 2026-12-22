# Dispatch

`crates/dispatch` is the one path from what a model asks for to what actually
runs. A `Session` belongs to one run.

## What happens to a tool call

In order, and the first failure ends it:

1. **Budget.** Past a limit, nothing else runs.
2. **Offered.** The tool must be one this run was given. A real tool that
   wasn't offered is refused the same as one that doesn't exist.
3. **Size and form.** Arguments are capped, then parsed.
4. **Schema.** They must meet the tool's input schema; unknown keys are refused.
5. **Guardrails.** An agent's [guardrails](workflows.md#guardrails) on the
   tool: a denied argument, or a call past its `max_calls`. The receipt
   names the guardrail.
6. **Write budget**, if the tool writes.
7. **Probe.** In a [Harness² probe](harness.md#probes), a write, or a read
   that isn't allowed, stops here as `stubbed`. The model is told it would
   have run.
8. **Run**, in its own task, so a panic can't take the run with it, and
   within the run's time limit.
9. **Output.** The result must meet the tool's output schema. Then it's cut
   to `max_result_chars` if needed, and says so.

The model always gets a JSON reply it can act on: the result, a refusal with
what to fix, or a failure. Results from outside are labelled `untrusted`.

## The round loop

`Session::converse` is the loop: call the model, run what it asks for, send
back the results, repeat. Each round uses up the rounds budget, so it always
ends. It routes only to models that can use tools when the run has any.

- **An answer** is a reply with text and no tool calls. A reply cut off at
  the output limit is still an answer, and the receipt says `answer_cut_off`.
- **An empty reply isn't one.** The run ends as `model_failed` and says so.
- **A tool that fails** goes back to the model, which decides what to do.
- **The harness can make a call first** (`dispatch_for_harness`), with the
  same checks. The receipt marks it `by_harness`, and it won't take the last
  tool call a run has.
- **The last round it can afford has no tools.** Before each round the
  session checks whether it's the last: the last by count, no tool call
  left, or tokens for this request but not for another after it (each
  round resends the conversation, and an answer needs room, up to 8,192
  tokens). That round is offered no tools, with the conversation as plain
  text (tool calls written in, results as labelled user messages, since a
  provider may refuse tool calls in a request without tools) and a note:
  this is your last turn, answer from what you've found and say what you
  couldn't check. The note is on the trajectory. A reply with only calls
  in it ends as `budget_hit`, as before. A run offered no tools never
  needs one.
- **A round can pass the tool-call limit.** A model may ask for several
  calls at once; those past the limit are refused, and the limit is
  marked hit. The last round is still asked, since it offers no tools, and
  a run that answers there ends `answered`, with `budget_hit:
  "tool_calls"` on its receipt to say it ran out. (Until 0.41.0 it ended
  `budget_hit` with no answer: an investigator's twelve reads, no report.)
- **Hitting a budget** otherwise ends the run at once, with no answer and
  `stopped_because` saying which limit it was.

## Budgets

Every run has limits on rounds, tool calls, writes, tokens, money, request size
and time, with no defaults (`schemas/v1/budget.schema.json`). A refused call
still counts, so a loop of bad calls ends. Hitting one is final for the run;
rounds, tool calls and tokens are seen coming, so the round before is the
last and answers (above).

What a tool spends counts too. It's told how much money, time and how many
tool calls are left, and its cost goes on the receipt, whether it worked or
failed. A tool with both reads and writes says which each call is, so only
real writes use the write budget. A plugin's `http` and `model` calls each
count as a tool call, and each is a `capability` step on the trajectory
under the tool call that made it.

When the server stops, every run still going ends at once, mid-call if need
be, as `budget_hit` with `stopped`, and keeps its receipt. A model call cut
off this way, or by a time limit, is settled in the day's spend at what its
prompt cost, and the run's receipt counts the same charge.

## Receipts

`Session::finish` returns the `Receipt`, built only from what dispatch saw.
Every run ends in one outcome: `answered`, `refused`, `budget_hit`,
`tool_failed`, `model_failed`, or `direct` for a single tool call made with
no model. A claim the record contradicts is corrected.

## Trajectories

A run's trajectory is everything it saw and did, in order: what ran and under
which harness, the messages the model started from, each model call and each
tool call with its arguments and reply, and how the run ended. It goes to the
event sink, apart from the store, one typed step per event
([schema](../schemas/v1/trajectory.schema.json)). Harness² will compare
trajectories, and a person can read one over [REST](api.md#runs).

- **A harness id** is a hash of what decides how a run behaves. For a chat,
  that's its route: the route's settings, each profile's agent and the writer. For an agent,
  it's its instructions, tools, own limits, skills and guardrails (the last
  two only when it has any, so an agent's id didn't change when they were
  added). A client's own system message
  is input, so it's not part of the id. Two runs with the same id ran under the
  same harness.
- **What ran** is `chat`, `agent:<name>`, `tool:<name>`, or `probe:<name>` for
  a Harness² probe of an agent, so probes are never mixed up with real runs.
- **Who asked** is the start's `requested_by`: `owner`, a person such as
  `person:sam`, a job's requester such as `schedule:<name>`, or `harness`. It
  comes from the key a client sent, or the job the run belongs to, never from
  a model. It's left out when it isn't known, such as over stdio.
- **The calls line** sums a run up in one line, such as
  `memory ran (harness) → http_request refused → answered`. Read it first: it
  keeps runs from being confused with each other.
- **A model step names what it passed over:** each model that failed the
  call first, or was left alone while it cooled, and why, under
  `fell_back` ([models](models.md#a-failing-model-is-left-alone-while-it-cools)).
- **Long text is cut** at 16,000 characters and says so, except a run's
  opening messages, its task, kept up to 200,000: a one-call agent's task
  is its whole context, and Harness² replays it as the run had it.
- **A lost event doesn't stop the run.** The receipt counts it in
  `events_lost`.
- **Trajectories hold private data,** the same as the run, so they aren't
  kept forever. The server removes whole runs, every event and the index
  entry together, `retention.trajectory_days` after they started: 30 by
  default, at least 8 so the week of runs Harness² reads is always there,
  and `null` to keep them. It sweeps at start and then hourly, and logs what
  it removed and anything that failed.

## Testing against a hostile model

`crates/chaos-model` is an OpenAI-wire server that plays a seeded script of
malformed bodies, wrong types, extra fields, huge strings, made-up tools,
false token counts and obeyed prompt injections. `crates/dispatch/tests/chaos.rs`
runs the round loop against it through the real HTTP client, and checks that each
run stays within budget, that its receipt matches what really ran, and that
nothing not offered ever executes.

Parsers of model output also have property tests, and fuzz targets in `fuzz/`
that run weekly on a pinned nightly (`.github/workflows/fuzz.yml`).
