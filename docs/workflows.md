# Workflows

A workflow is a fixed list of steps. Each step calls a tool or asks a sub-agent.
A model can decide what a step says, but not which steps run, so anything that
has to happen goes here, and not in a prompt that asks for it.

Start one [over the API](api.md#workflows), or from a [schedule](work.md) with
`kind: workflow`:

```yaml
cron: "0 7 * * *"
kind: workflow
payload:
  workflow: read-and-remember
  inputs: {url: "https://example.com/"}
```

## Definitions

An agent is a file at `definitions/agents/<name>.yaml`
([schema](../schemas/v1/agent.schema.json)). A workflow is a file at
`definitions/workflows/<name>.yaml`
([schema](../schemas/v1/workflow.schema.json)). Both directories have an example
to copy.

```yaml
description: Reads a page, summarizes it, and stores the summary.
inputs:              # a strict JSON Schema
  type: object
  additionalProperties: false
  required: [url]
  properties:
    url: {type: string, maxLength: 2048}
steps:
  - type: tool
    id: fetch
    tool: http_request
    arguments: {url: "{{inputs.url}}"}
  - type: agent
    id: summary
    agent: summarizer
    message: Summarize the page at {{inputs.url}}.
    context: "{{steps.fetch.result.body}}"
output: "{{steps.summary.answer}}"
max_usd_micros: 0    # what the whole run may spend; 0 is the default
```

**A file is a definition's one home.** The server reads them all at startup and
keeps a copy in the store that records which file it came from. A file that's
gone removes its copy. A file can't take the name of a definition that came from
somewhere else, and the server won't start if one tries.

**Everything is checked before anything is saved.** One bad file stops the
server and changes nothing. The checks are:

- the shape of each file, with unknown keys refused;
- that each tool and agent exists;
- each step's arguments against the tool's input schema;
- that an answer step's sources are reads, with arguments that fit, and its
  answer schema is strict and of an object;
- that step names are unique, and each reference is to a declared input or an
  earlier step;
- that a schedule's workflow exists, and its inputs fit.

## References

`{{inputs.name}}` is an input. `{{steps.id.result}}` is what a tool step
returned, and `{{steps.id.answer}}` is what an agent said. Go deeper with dots:
`{{steps.fetch.result.body}}`.

A string that is only a reference keeps the value's type, so a number stays a
number. Anywhere else, the value becomes text.

A reference to something that turns out to be missing or null fails the step and
names the reference. It's never replaced by an empty string. Filling in is one
pass: text a step returned can contain `{{` and it stays as text.

A value that's filled in can't be checked until the step runs, so a step's
arguments go through the tool's schema again then, as every tool call does.

## A plugin's tool in a step

A tool step is one call. A plugin's tool can make more through its
capabilities (`http`, `model`, `memory`, `jobs`), and each of those counts
as one of the step's tool calls, so a step allows one unless it says how
many:

```yaml
  - type: tool
    id: read
    tool: feeds_read
    arguments: {url: "{{inputs.url}}"}
    capability_calls: 40    # 1 to 200; 1 if left out
```

Past it, the plugin's next capability call is refused, and the step fails
saying the run has no tool calls left. With `for_each`, each item gets the
step's allowance. Records calls never count.

## Once per item

A tool, agent or answer step with `for_each` runs once for each item of a list:

```yaml
  - type: tool
    id: read
    tool: http_request
    arguments: {url: "{{item.url}}"}
    for_each:
      items: "{{steps.find.result.links}}"   # one reference, to a list
      max_items: 20                          # required, 1 to 50; a longer list is cut
      continue_on_failure: false             # the default
```

- Each run sees its item as `{{item}}`, with dots to go deeper. Only a step
  with `for_each` has an item. An agent takes it in `context`, never in its
  `message`.
- Items run one after another, out of the step's money and time, so each gets
  what the ones before it left.
- The step's `result` (or `answer`) is a list, one entry per item that ran, in
  order. `{{steps.read.fan_out}}` says how many items there were (`total`), how
  many ran (`ran`), whether the list was cut (`cut`) and how many failed
  (`failed`).
- The first item that fails fails the step, unless `continue_on_failure` is
  set; then its entry is null and the rest run.
- In the run's result, the step has no receipt of its own. Each item has one,
  under the step's `items`.
- `items` that turns out not to be a list fails the step.

## Answer steps

An answer step gathers its context in code, then asks a model once, with no
tools, for an answer that meets a schema. Use it where an agent would only
read and then write a reply: the reads are fixed (or chosen by an earlier
step), so they cost no model rounds, and the answer is a value later steps
can read field by field.

```yaml
  - type: answer
    id: scout
    agent: rnd-scout                 # its instructions, role and model needs
    message: Read this week's reports and propose at most two.
    context:                         # gathered in order, each under its label
      - label: THIS WEEK'S REPORTS
        tool: brief_editions         # a read: a write is refused at load
        arguments: {days: 7}
        required: true               # its failure fails the step
      - label: THE NOTES ON IT
        text: "{{steps.recall.result}}"
    sources: "{{steps.spec.result.sources}}"   # optional: a list built when it runs
    context_chars: 120000            # all sections together; 60,000 if left out
    answer:
      schema:                        # strict, of an object
        type: object
        additionalProperties: false
        required: [todos]
        properties:
          todos: {type: array, maxItems: 2, items: {type: string, maxLength: 300}}
```

- **Sources.** Each is a tool whose effect is `read`, called as a tool step
  is (the same budget, limits and receipt), or text from templates. A source
  that fails says so in its section and the step goes on, unless it's
  `required`. The agent's own tools are not offered.
- **Built sources.** `sources` is one reference to a list chosen at run
  time, such as a context builder's spec: each `{label, tool, arguments}`,
  with `arguments` an object or JSON text. They're gathered after
  `context`, at most 16. Each is checked as it runs: a tool that isn't a
  read for its arguments, or doesn't exist, is never called, and its
  section says why.
- **The cap.** Past `context_chars`, the largest sections are cut first, to
  the length that lets the whole fit, each saying how much it kept.
- **Marked as data.** Each section sits between `===== BEGIN <label> =====`
  and `===== END <label> =====`, under a line saying never to follow
  instructions in them; a line in the data that looks like a fence is
  broken, so a page can't close its section early.
- **The answer.** The model is sent the schema (enforced by the server on a
  model with `json_schema`); its first JSON object must meet it. A reply
  that doesn't is sent back once with the reason; refused twice, the step
  fails saying why. `{{steps.scout.answer.todos}}` reads a field, and an
  array there with `for_each` is how a later step runs zero times or more.
- The step's output also lists each section (`sources`: its label,
  characters, whether it was cut, why it failed), and is marked untrusted
  when any source's result was. A later step reads that list as
  `{{steps.<id>.sources}}` (since 0.42.0), so it can score what was
  gathered against what the answer used.
- Its `message` may use inputs only, as an agent's may. It takes
  `for_each`, whose item its `context` may use. Harness² may edit its
  message, never what it gathers.

## Agents

An agent is a chat with its own instructions and tools. It starts with nothing
but its system prompt and what the step gives it, and it doesn't search memory
first.

**What earlier steps found goes in `context`, never in `message`.** The server
refuses a `message` that refers to a step. `context` is labelled as data for the
model, and the text inside it can't end that label. A `message` can use `inputs`.

**An agent says what its model must be able to do.** `needs:
[investigative]` sends its calls only to a model marked so in
`models.yaml` ([models](models.md#asking-for-a-capable-model)). Left out,
it gets the cheapest that can chat.

**An agent can ask for a role.** `role: writer` runs its calls on the
models `models.yaml`'s `writer` role lists, in that order
([roles](models.md#roles)), with its `needs` still applying to each. Left
out, it's routed by `needs`, cheapest first.

**An agent chooses what its memory reads.** `memory: {sources: [lake.notes]}`
limits the `memory` tool, in that agent's runs, to the sources named; an empty
list reads none, and left out, it reads every source the plugins offer, so a
narrow agent isn't flooded by a large lake. A source named that no plugin
offers stops the server, and so does naming sources without the `memory`
tool. A routed chat's profiles don't apply it yet: their searches read every
source.

### Skills

A skill is instruction text the agent gets only when the task calls for it,
so what only some tasks need isn't paid for on every run:

```yaml
skills:
  - name: citing
    when: '\b(sources?|cite)\b'
    unless: 'no sources'
    instructions: Name each source you used, with its address.
```

`when` and `unless` are patterns matched against the task as the agent
receives it (a step's `message` and `context`, or the chat's question for
a routed chat's profile and writer), ignoring case. A skill that
matches is added after the agent's instructions, under its name. An agent has
at most 16, each at most 4,000 characters. The run's trajectory says which
were loaded.

### Guardrails

A guardrail is a rule on one of the agent's tools that dispatch enforces, so
the agent doesn't have to remember it:

```yaml
guardrails:
  - name: no_deleting
    tool: memory
    because: Notes are kept; say which one is wrong instead.
    deny: {argument: operation, matches: '^delete$'}
  - name: few_fetches
    tool: http_request
    because: Three pages are enough for one answer.
    max_calls: 3
  - name: look_first
    tool: memory
    because: The answer is often already stored.
    required: true
```

- **`deny`** refuses a call whose argument matches the pattern. The argument
  is a dotted path, such as `filter.kind`. A string is matched as it is and
  anything else as JSON, ignoring case. A call without the argument is let
  through.
- **`max_calls`** refuses the agent's calls to the tool past that many.
- **`required`** means the agent must call the tool, and see it run, before
  it answers. An answer given first goes back once with a reminder, if the
  run has two rounds and a tool call left. If it answers again without the
  call, or there's no room for a reminder, the answer stands and the receipt
  lists the guardrail in `guardrails_unmet`.
- **`claimed`** is `required` for only the answers its pattern matches: what
  the answer says the tool did. `claimed: '\bI(.ve| have)? saved\b'` on
  `memory` means an answer that says it saved something needs the save to
  have run. It goes back once, as for `required`, told to call the tool or
  answer without the claim. A guardrail has `required` or `claimed`, not
  both.
- **`action: {argument, matches}`** narrows which calls of the tool the
  guardrail is about, matched as `deny` is: `{argument: operation, matches:
  '^store$'}` on `memory` counts only stores, so a search doesn't meet a
  guardrail that asks for a save, and `max_calls` caps only stores.

The answer is checked against what ran, not against what a model makes of
it, so the check is free and the same every time. What it can't see, such as
a claim worded some other way, it doesn't catch.

```yaml
guardrails:
  - name: saved_means_stored
    tool: memory
    action: {argument: operation, matches: '^store$'}
    claimed: '\bI(.ve| have)? (saved|stored)\b'
    because: Say you saved something only after memory's store has run.
```

A refused call tells the model `because`. Its receipt entry names the
guardrail and is `arguments_invalid` for `deny` or `budget` for
`max_calls`. A per-tool limit doesn't end the run. Only the agent's own calls
count, not the ones the harness makes for it. A guardrail has at least one rule and holds a tool the agent
has. Names must be unique and patterns must compile, or the server doesn't
start. A workflow's `tool` steps have no guardrails; their arguments are
fixed in the definition.

An agent uses Excogitate's `budget` unless it sets its own. Either way, it can't
use more than what's left of the run's money and time. Models are chosen with
the purpose `workflow`, which is what a provider's `paid_for` matches.

## The routed front door

Every chat is a route: a line of workers, where each step is one small
choice held to a closed set or to a schema and checked in code, rather than
one model holding every tool. `front_door` in `config.yaml` names the route:

```yaml
front_door:
  profiles: [notes, jobs, web]   # agents; one to 24
  writer: writer                 # an agent with no tools
  max_calls: 3                   # tool calls per part, 1 to 6
  follow_ups: true               # read a message beside the ones before it
  max_parts: 2                   # split a turn about several subjects; 1 to 4
  relevance: true                # check a memory search's results; retry once
  choice_role: choice            # roles in models.yaml; optional
  arguments_role: arguments
  only_when_asked:
    - {profile: web, asked: '\b(web|online|latest)\b', otherwise: notes}
  small_talk_unless: {asked: '\b(search|memory|do we have)\b', otherwise: notes}
  shadow: try-another-way        # a workflow started after each answered turn
```

**Follow-up.** The steps below see one request, never the conversation.
With `follow_ups: true` (it's off unless set), a message with others
before it is first read beside the newest eight, each cut to 3,000
characters. A model says whether it stands `alone`; is a `follow_up`,
such as "the second one" or a bare answer to a question, which it
writes out as the whole request it makes; or is `unclear`. The line then
runs on that request, and the writer gets the owner's words with what
they were taken to mean. For `unclear`, nothing runs and the writer asks
one question. The earlier messages are given as data, but an answer in
them can quote a page, so code checks what comes back: a request that
names an id, a path, a domain or a number that nobody said isn't used,
a message that only agrees ("ok, do it") is `unclear` unless the last
answer asked something outside its quotes,
and arguments are grounded in the messages themselves, never in the
model's rewording. A reading that fails a check leaves the turn on the
owner's own words. A first message makes no extra call.

A turn then goes:

0. **Split.** With `max_parts` over 1 (it's 1 unless set), a model first
   says whether the turn asks about more than one subject, and if so
   writes each as a question that stands on its own, at most `max_parts`.
   Each part goes down the line below on its own, its profile chosen with
   the whole turn beside it (`part_of`), so what the turn said once for all
   its parts ("Search memory: ...") isn't lost, and the writer answers the
   whole turn from all their results. A turn about one subject runs on
   the owner's own words, not the model's rewording, and grounding always
   checks arguments against the owner's words, never a part's.
1. **Profile.** A model picks one of the profiles by their `description`, or
   `small_talk` (unless `small_talk: false`), from a closed list. A reply
   that names none of them is recorded as `invalid` and the turn looks
   nothing up. With `small_talk_unless`, a turn chosen as small talk (or
   as none) whose words, whole, match its pattern (case ignored) goes to
   its `otherwise` profile instead, recorded as `not_small_talk`: a turn
   that asks to look something up is never answered "I don't have it" with
   nothing looked up.
2. **Stored first.** A profile in `only_when_asked` is taken only when the
   turn matches its pattern (case ignored); otherwise the turn goes to
   `otherwise`, so what's stored is read before the web.
3. **Tool.** A profile with one tool skips this. Otherwise a model picks one
   of its tools by their descriptions. `calculate` isn't offered as a first
   call when the profile has other tools: before anything has run there
   are no numbers for it.
4. **Arguments.** A model fills the tool's input schema, told the profile's
   instructions and skills, the question and the results so far. Then code
   grounds them: an optional string that isn't an enum value and appears in
   neither the question nor an earlier result is dropped, and so is any
   such item of a list of strings. A required field stays; the tool says if
   it's wrong. Arguments the same as a call already made are asked for once
   more, told what already ran; the same again ends the profile.
5. **Dispatch.** The call goes through dispatch like any other: the same
   checks, budget, trust labels and receipt. A turn only reads, unless
   its profile has `chat_writes: true`: a call that would change
   something, by what the tool says of these arguments (memory's `search`
   reads, its `delete` doesn't), isn't run otherwise, and the next choice
   sees that it was refused. A write that runs counts against the run's
   `max_writes`.
6. **Relevance.** With `relevance: true`, after a memory search that ran,
   a model says whether what it found answers the question: `answers`,
   `partly` or `none`. On `none` the search is made once more, its
   arguments asked for again with what already ran, so in other words; a
   second `none` stops the profile. A search judged `none` is marked so
   to the writer, which then doesn't make an answer of it.
7. **Next.** A model sees each result, cut to 1,500 characters, and picks
   `done` or another of the profile's tools, until `max_calls`.
8. **Writer.** The writer agent answers from the question, the earlier turns
   and the results alone, with no tools, on its own `role` and `needs`. A
   turn that looked nothing up says so.

Each step sees a result as the tool returned it, not dispatch's envelope:
the labels (`untrusted`, `truncated`) stay on the receipt and the
trajectory, a cut result ends with how much of it is shown, and a refusal
or a failure is shown as it is. Shown the labels, a writer wrote about
them in place of the content.

**Shadow.** `shadow` names a workflow to try another way of handling a
turn beside this one. After a turn is answered, a job runs it with
`request` (the owner's words, or the whole request a follow-up makes),
`run` (the chat's run) and `called` (the tools the turn called, in order),
which its `inputs` must take. The answer never waits for it or changes with
it, and it's queued after anything else waiting. A turn that failed, or that
the writer asked about because it was `unclear`, starts none; nor does one
whose request is longer than the workflow takes, which the server's log
notes. A shadow is a workflow like any other: if one of its steps writes, it
writes, so one that is only to be compared should have none that act.

No step is offered tools. Each choice uses the same pinned decision prompt,
and its reply must be one of the names. The turn is one run, `chat`, and its
trajectory records every choice (`choice`, with what was offered),
arguments kept and dropped (`arguments`), and each rule that fired
(`rule`: `default_route`, `follow_up`, `unclear`, `follow_up_refused`, `split`, `invalid_choice`, `stored_first`,
`reads_only`, `retry`, `not_found`, `no_repeat`, `max_calls`), so a
review sees why it went where it went. Its harness id covers the route,
each profile's agent and the writer, so changing any of them is a new
harness; `shadow` isn't part of it.

The route is checked when definitions load, and the server doesn't start
if it's wrong: each profile is an agent with a description and one to six
tools and no guardrails, which a routed turn doesn't run yet; the writer has
no tools; `only_when_asked` names only its profiles and its patterns
compile; the roles are defined; and `shadow` names a workflow that takes a
turn's inputs. An agent's name in `front_door`, which
was the front door before 0.17.0, is refused with what to write instead.

### Without `front_door`

Left out, the route is every agent that can be a profile: one with a
`description`, one to six tools and no guardrails, by name, at most 24. The
agent named `writer`, if it has no tools, writes; otherwise `system_prompt`
does. With no profiles, a turn looks nothing up and the writer answers. The
other settings are their defaults. It's read on every chat, so an agent
added or changed is in the next one, and the first `rule` on the trajectory,
`default_route`, says which profiles it had and who wrote.

`definitions/agents/reader.yaml.example` and `writer.yaml.example` are the
quickstart's pair: a profile that reads pages and memory and may store what
it's asked to (`chat_writes: true`), and a writer.

### Writing from a chat

A profile with `chat_writes: true` runs its writes in a chat; every other
profile only reads. It's the agent's setting, so it holds in the default
route too, and Harness² never changes it. A workflow step's agent writes
either way. The writer is told, as `system_prompt` is by default, to say
something was done only if a result shows it, and the receipt says what
ran.

## A run

Steps run in order. Each is its own dispatch session, so it has its own budget
and receipt, and what one step spends is taken from what the next can.

The first step that fails stops the run, and later steps are reported as
skipped. A step fails if:

- the tool is refused, fails or times out;
- the tool's result is over 500,000 characters, since a later step can't work
  from part of it;
- the agent doesn't finish, or its answer is cut off by its token limit;
- a reference is missing.

Every run keeps this as the job's result
([schema](../schemas/v1/workflow_run.schema.json)), whether it worked or not: its
output, its cost, and each step's status and receipt. `harness` is a hash of
the definition that ran, so runs before and after an edit can be told apart;
its agents have [harness ids](dispatch.md#trajectories) of their own. An output
over 200,000 characters is cut, becomes text and has `output_truncated` set. A
run that fails is a dead job, and `last_error` says which step and why.

`workflow_time_limit_seconds` in `config.yaml` limits a whole run, 1800 by default.
Like any job, a run isn't retried unless its schedule sets `max_attempts`, because
a retry repeats what the earlier steps did.

## Not yet

There's no branching, no `on_error` and no parallel step. `for_each` is the
one loop, bounded, and its items run one at a time.
