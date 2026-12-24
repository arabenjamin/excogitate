//! The routed front door: a line of workers chooses a profile, its tools and
//! their arguments one at a time, held to closed sets and checked in code,
//! and a writer answers from what the tools found.
#![allow(clippy::unwrap_used, reason = "a test: a panic is how it fails")]
#![allow(clippy::indexing_slicing, reason = "a test: a panic is how it fails")]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::routing::post;
use events::{EventSink, MemorySink};
use model::Catalog;
use runtime::{Config, OnlyWhenAsked, Route, Runtime, SmallTalkUnless};
use serde_json::{Value, json};
use store::{Job, JobQueue, PageRequest, Store};
use store_memory::MemoryStore;

const NOTES: &str = "description: What's stored in memory.\nsystem_prompt: You look things up in memory.\ntools: [memory]\n";
const JOBS: &str = "description: What the job queue ran.\nsystem_prompt: You read the queue.\ntools: [job_history]\n";
const WRITER: &str =
    "description: Writes the answer.\nsystem_prompt: You write the answer.\ntools: []\n";

/// A workflow that takes what a route gives its shadow.
const BESIDE: &str = "description: Tries another way.
inputs:
  type: object
  additionalProperties: false
  required: [request, run, called]
  properties:
    request: { type: string, maxLength: 60 }
    run: { type: string, maxLength: 64 }
    called: { type: array, maxItems: 30, items: { type: string, maxLength: 128 } }
steps:
  - { type: tool, id: sum, tool: calculate, arguments: { expression: \"1 + 1\" } }
output: \"{{steps.sum.result}}\"
";
/// A workflow that takes nothing.
const OTHER: &str = "description: Takes nothing.
inputs: { type: object, additionalProperties: false, properties: {} }
steps:
  - { type: tool, id: sum, tool: calculate, arguments: { expression: \"1 + 1\" } }
output: \"{{steps.sum.result}}\"
";

#[derive(Clone, Default)]
struct Recorded {
    replies: Arc<Mutex<VecDeque<Value>>>,
    seen: Arc<Mutex<Vec<Value>>>,
}

fn text(content: &str) -> Value {
    json!({ "choices": [{ "message": { "role": "assistant", "content": content }, "finish_reason": "stop" }] })
}

fn json_reply(value: &Value) -> Value {
    text(&value.to_string())
}

fn choice(name: &str) -> Value {
    json_reply(&json!({ "choice": name }))
}

/// A model that answers from a queue and keeps every request it was sent.
async fn model(replies: Vec<Value>) -> (String, Recorded) {
    let recorded = Recorded {
        replies: Arc::new(Mutex::new(replies.into())),
        seen: Arc::default(),
    };
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(recorded): State<Recorded>, body: axum::Json<Value>| async move {
                    recorded.seen.lock().unwrap().push(body.0);
                    let next = recorded.replies.lock().unwrap().pop_front();
                    axum::Json(next.unwrap_or_else(|| text("out of replies")))
                },
            ),
        )
        .with_state(recorded.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{address}/v1"), recorded)
}

fn definitions(name: &str, agents: &[(&str, &str)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!("route-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for directory in ["agents", "workflows", "schedules"] {
        std::fs::create_dir_all(root.join(directory)).unwrap();
    }
    std::fs::write(root.join("workflows/beside.yaml"), BESIDE).unwrap();
    std::fs::write(root.join("workflows/other.yaml"), OTHER).unwrap();
    for (agent, body) in agents {
        std::fs::write(root.join("agents").join(format!("{agent}.yaml")), body).unwrap();
    }
    root
}

fn route(profiles: &[&str]) -> Route {
    Route {
        profiles: profiles.iter().map(|name| (*name).to_owned()).collect(),
        writer: "writer".to_owned(),
        small_talk: true,
        max_calls: 3,
        max_parts: 1,
        follow_ups: false,
        relevance: false,
        choice_role: None,
        arguments_role: None,
        only_when_asked: Vec::new(),
        small_talk_unless: None,
        shadow: None,
    }
}

struct Fixture {
    runtime: Runtime,
    store: Arc<MemoryStore>,
    sink: Arc<MemorySink>,
    recorded: Recorded,
}

async fn fixture(name: &str, route: Route, replies: Vec<Value>) -> Fixture {
    let (url, recorded) = model(replies).await;
    fixture_with(name, route, url, recorded, &[]).await
}

/// A fixture whose definitions add `extra` agents to the usual ones.
async fn fixture_with(
    name: &str,
    route: Route,
    url: String,
    recorded: Recorded,
    extra: &[(&str, &str)],
) -> Fixture {
    let mut agents = vec![("notes", NOTES), ("jobs", JOBS), ("writer", WRITER)];
    agents.extend_from_slice(extra);
    fixture_of(name, Some(route), url, recorded, &agents).await
}

/// A fixture with no `front_door`, and only `agents` defined.
async fn fixture_without_front_door(
    name: &str,
    replies: Vec<Value>,
    agents: &[(&str, &str)],
) -> Fixture {
    let (url, recorded) = model(replies).await;
    fixture_of(name, None, url, recorded, agents).await
}

async fn fixture_of(
    name: &str,
    front_door: Option<Route>,
    url: String,
    recorded: Recorded,
    agents: &[(&str, &str)],
) -> Fixture {
    let yaml = format!(
        "version: 1\nproviders:\n  - {{name: c, base_url: '{url}', no_log: true, timeout_secs: 10}}\n\
         models:\n  - {{name: c, provider: c, wire_model: x, capabilities: [chat, tools], context_tokens: 100000, max_output_tokens: 100}}\n\
         roles:\n  - {{name: picks, models: [c]}}\n"
    );
    let sink = Arc::new(MemorySink::new());
    let store = Arc::new(MemoryStore::new(3));
    let runtime = Runtime::assemble(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::clone(&sink) as Arc<dyn EventSink>,
        Catalog::from_yaml(&yaml, |_| None).unwrap(),
        Config {
            front_door,
            system_prompt: "The owner's writer.".to_owned(),
            ..Config::default()
        },
        &|_| None,
    )
    .unwrap();
    let root = definitions(name, agents);
    runtime
        .load_definitions(&root, chrono::Utc::now())
        .await
        .unwrap();
    Fixture {
        runtime,
        store,
        sink,
        recorded,
    }
}

impl Fixture {
    async fn chat(&self, message: &str) -> Value {
        self.call("chat", &json!({ "message": message })).await
    }

    /// A client's call of `tool`, and its structured reply.
    async fn call(&self, tool: &str, arguments: &Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        let input = format!("{request}\n");
        let mut output = Vec::new();
        plugin_api::serve(
            "test",
            "1",
            self.runtime.mcp_tools(),
            input.as_bytes(),
            &mut output,
        )
        .await
        .unwrap();
        let line = String::from_utf8(output).unwrap();
        serde_json::from_str::<Value>(line.lines().next().unwrap()).unwrap()["result"]
            ["structuredContent"]
            .take()
    }

    /// The last of `messages`, asked with the others before it, as a chat
    /// client sends a conversation: the reply, with its receipt.
    async fn converse(&self, messages: &Value) -> Value {
        const KEY: &str = "0123456789abcdef0123456789abcdef";
        let router = self.runtime.http_router("test", "1", KEY).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(KEY)
            .json(&json!({ "model": "test", "messages": messages }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn jobs(&self) -> Vec<Job> {
        let page = PageRequest::new(10, 0).unwrap();
        self.store.list_jobs(None, page).await.unwrap().items
    }

    fn seen(&self) -> Vec<Value> {
        self.recorded.seen.lock().unwrap().clone()
    }

    /// The run's decisions, as their event bodies.
    async fn decisions(&self, reply: &Value) -> Vec<Value> {
        let run = reply["receipt"]["run"].as_str().unwrap().parse().unwrap();
        self.sink
            .read_run(run, 0, 1000)
            .await
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == events::EventKind::Decision)
            .map(|event| event.body)
            .collect()
    }
}

fn user_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_calls(reply: &Value) -> Vec<String> {
    reply["receipt"]["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["tool"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_chooses_a_profile_fills_its_call_and_the_writer_answers_from_the_results() {
    let fixture = fixture(
        "happy",
        route(&["notes", "jobs"]),
        vec![
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            choice("done"),
            text("They hold hands."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do?").await;
    assert_eq!(reply["answer"], "They hold hands.", "{reply}");
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");

    let seen = fixture.seen();
    assert_eq!(seen.len(), 4, "{seen:?}");
    // No step is offered tools: each is a choice or a schema to fill.
    assert!(seen.iter().all(|request| {
        request
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_none_or(Vec::is_empty))
    }));
    let options = user_text(&seen[0]);
    assert!(options.contains("What's stored in memory."), "{options}");
    assert!(options.contains("small_talk"), "{options}");
    // What was done or learned is looked up, never taken for small talk.
    assert!(
        options.contains("what we did, ran, stored, learned or found"),
        "{options}"
    );
    assert!(user_text(&seen[1]).contains("Fill in the arguments for one call to memory"));
    assert_eq!(
        seen[1]["messages"][0]["content"],
        "You look things up in memory."
    );
    // The writer reads the question and the results, under its own prompt.
    assert_eq!(seen[3]["messages"][0]["content"], "You write the answer.");
    let asked = user_text(&seen[3]);
    assert!(asked.contains("Question: What do otters do?"), "{asked}");
    assert!(asked.contains("== memory("), "{asked}");

    let decisions = fixture.decisions(&reply).await;
    assert_eq!(decisions[0]["picked"], "notes", "{decisions:?}");
    assert_eq!(decisions[0]["stage"], "profile", "{decisions:?}");
    assert_eq!(decisions[1]["tool"], "memory", "{decisions:?}");
    assert_eq!(decisions[2]["picked"], "done", "{decisions:?}");
    assert_eq!(decisions[2]["profile"], "notes", "{decisions:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_front_door_every_agent_that_can_be_a_profile_is_routed() {
    let unnamed = "system_prompt: You help.\ntools: [memory]\n";
    let guarded = "description: Guarded.\nsystem_prompt: You help.\ntools: [memory]\n\
                   guardrails:\n  - {name: g, tool: memory, required: true, because: It must.}\n";
    let fixture = fixture_without_front_door(
        "default",
        vec![
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            choice("done"),
            text("They hold hands."),
        ],
        &[
            ("notes", NOTES),
            ("jobs", JOBS),
            ("writer", WRITER),
            ("unnamed", unnamed),
            ("guarded", guarded),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do?").await;
    assert_eq!(reply["answer"], "They hold hands.", "{reply}");
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");
    let seen = fixture.seen();
    // No description, or guardrails a turn doesn't run: not a profile.
    let options = user_text(&seen[0]);
    assert!(options.contains("What the job queue ran."), "{options}");
    assert!(!options.contains("Guarded."), "{options}");
    assert!(!options.contains("unnamed"), "{options}");
    assert_eq!(seen[3]["messages"][0]["content"], "You write the answer.");
    let decisions = fixture.decisions(&reply).await;
    assert_eq!(decisions[0]["rule"], "default_route", "{decisions:?}");
    assert_eq!(
        decisions[0]["detail"],
        "no front_door: profiles jobs, notes; written by the agent writer"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_writer_agent_system_prompt_writes() {
    let fixture = fixture_without_front_door(
        "system-writer",
        vec![choice("small_talk"), text("Hello.")],
        &[("notes", NOTES)],
    )
    .await;
    let reply = fixture.chat("Hi there").await;
    assert_eq!(reply["answer"], "Hello.", "{reply}");
    let seen = fixture.seen();
    assert_eq!(seen[1]["messages"][0]["content"], "The owner's writer.");
    let decisions = fixture.decisions(&reply).await;
    assert_eq!(
        decisions[0]["detail"],
        "no front_door: profiles notes; written by system_prompt"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_choice_that_names_no_option_looks_nothing_up_and_says_so() {
    let fixture = fixture(
        "invalid",
        route(&["notes"]),
        vec![choice("weather"), text("Hello.")],
    )
    .await;
    let reply = fixture.chat("Hi there").await;
    assert_eq!(reply["answer"], "Hello.", "{reply}");
    assert!(tool_calls(&reply).is_empty(), "{reply}");
    assert!(user_text(&fixture.seen()[1]).contains("Nothing was looked up"));
    let decisions = fixture.decisions(&reply).await;
    assert_eq!(decisions[0]["picked"], "invalid", "{decisions:?}");
    assert_eq!(decisions[1]["rule"], "invalid_choice", "{decisions:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invented_argument_is_dropped_and_the_same_call_twice_ends_the_profile() {
    let same = json!({ "operation": "search", "query": "otters" });
    let fixture = fixture(
        "repeat",
        route(&["notes"]),
        vec![
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters", "kind": "invented" })),
            choice("memory"),
            json_reply(&same),
            json_reply(&same),
            text("Nothing more found."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do?").await;
    assert_eq!(reply["answer"], "Nothing more found.", "{reply}");
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");
    let seen = fixture.seen();
    // The refill was told what already ran.
    assert!(
        user_text(&seen[4]).contains("already ran with"),
        "{:?}",
        seen[4]
    );

    let decisions = fixture.decisions(&reply).await;
    let first = &decisions[1];
    assert_eq!(first["kept"], same.to_string(), "{decisions:?}");
    assert!(first["dropped"].as_str().unwrap().contains("invented"));
    assert!(decisions.iter().any(|step| step["refilled"] == true));
    assert!(
        decisions.iter().any(|step| step["rule"] == "no_repeat"),
        "{decisions:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_makes_at_most_max_calls() {
    let mut once = route(&["notes"]);
    once.max_calls = 1;
    let fixture = fixture(
        "max-calls",
        once,
        vec![
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            text("One look."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do?").await;
    assert_eq!(reply["answer"], "One look.", "{reply}");
    // No next-call choice: the writer came straight after the one call.
    assert_eq!(fixture.seen().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_taken_only_when_asked_goes_elsewhere_when_it_isnt() {
    let mut stored_first = route(&["notes", "jobs"]);
    stored_first.only_when_asked = vec![OnlyWhenAsked {
        profile: "jobs".to_owned(),
        asked: r"\b(job|queue)s?\b".to_owned(),
        otherwise: "notes".to_owned(),
    }];
    let fixture = fixture(
        "stored-first",
        stored_first,
        vec![
            choice("jobs"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            choice("done"),
            text("From memory."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do?").await;
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");
    let decisions = fixture.decisions(&reply).await;
    assert_eq!(decisions[1]["rule"], "stored_first", "{decisions:?}");
}

async fn refused(name: &str, route: Route, agents: &[(&str, &str)], expected: &str) {
    let (url, _) = model(Vec::new()).await;
    let yaml = format!(
        "version: 1\nproviders:\n  - {{name: c, base_url: '{url}', no_log: true, timeout_secs: 10}}\n\
         models:\n  - {{name: c, provider: c, wire_model: x, capabilities: [chat, tools], context_tokens: 100000, max_output_tokens: 100}}\n"
    );
    let runtime = Runtime::assemble(
        Arc::new(MemoryStore::new(3)),
        Arc::new(MemorySink::new()),
        Catalog::from_yaml(&yaml, |_| None).unwrap(),
        Config {
            front_door: Some(route),
            ..Config::default()
        },
        &|_| None,
    )
    .unwrap();
    let root = definitions(name, agents);
    let error = runtime
        .load_definitions(&root, chrono::Utc::now())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains(expected), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_its_agents_cant_serve_is_refused_when_loaded() {
    let base = [("notes", NOTES), ("writer", WRITER)];
    refused("no-profile", route(&["nobody"]), &base, "the agent nobody").await;
    refused(
        "writer-tools",
        route(&["notes"]),
        &[("notes", NOTES), ("writer", NOTES)],
        "the writer writer has tools",
    )
    .await;
    let mut role = route(&["notes"]);
    role.choice_role = Some("nobody".to_owned());
    refused("role", role, &base, "choice_role names the role nobody").await;
    let mut asked = route(&["notes"]);
    asked.only_when_asked = vec![OnlyWhenAsked {
        profile: "web".to_owned(),
        asked: "web".to_owned(),
        otherwise: "notes".to_owned(),
    }];
    refused("asked", asked, &base, "only_when_asked names web").await;
    let mut unless = route(&["notes"]);
    unless.small_talk_unless = Some(SmallTalkUnless {
        asked: "search".to_owned(),
        otherwise: "web".to_owned(),
    });
    refused("unless", unless, &base, "small_talk_unless names web").await;
    let mut calls = route(&["notes"]);
    calls.max_calls = 9;
    refused("calls", calls, &base, "max_calls").await;
    let mut parts = route(&["notes"]);
    parts.max_parts = 5;
    refused("parts", parts, &base, "max_parts").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_would_write_isnt_run() {
    let mut once = route(&["notes"]);
    once.max_calls = 1;
    let fixture = fixture(
        "reads-only",
        once,
        vec![
            choice("notes"),
            // An id the question gave, so grounding keeps it.
            json_reply(
                &json!({ "operation": "delete", "id": "0192f0d0-0000-7000-8000-000000000001" }),
            ),
            text("I can't change notes from here."),
        ],
    )
    .await;
    let reply = fixture
        .chat("Delete note 0192f0d0-0000-7000-8000-000000000001")
        .await;
    assert_eq!(
        reply["answer"], "I can't change notes from here.",
        "{reply}"
    );
    assert!(tool_calls(&reply).is_empty(), "{reply}");
    assert!(user_text(&fixture.seen()[2]).contains("only reads"));
    let decisions = fixture.decisions(&reply).await;
    assert!(
        decisions.iter().any(|step| step["rule"] == "reads_only"),
        "{decisions:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_with_chat_writes_stores_and_the_answer_says_what_ran() {
    let keeper = "description: Keeps what it's told.\nsystem_prompt: You keep notes.\n\
                  tools: [memory]\nchat_writes: true\n";
    let fixture = fixture_without_front_door(
        "writes",
        vec![
            choice("keeper"),
            json_reply(&json!({ "operation": "store", "text": "Sea otters hold hands." })),
            choice("done"),
            text("Stored it."),
        ],
        &[("keeper", keeper), ("writer", WRITER)],
    )
    .await;
    let reply = fixture.chat("Remember that sea otters hold hands.").await;
    assert_eq!(reply["answer"], "Stored it.", "{reply}");
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");
    assert_eq!(reply["receipt"]["totals"]["writes"], 1, "{reply}");
    let asked = user_text(&fixture.seen()[3]);
    assert!(
        asked.contains("\"stored\""),
        "the writer sees what was stored: {asked}"
    );
    // And it's there for a direct search.
    let found = fixture
        .call(
            "memory",
            &json!({ "operation": "search", "query": "otters" }),
        )
        .await;
    assert!(
        found["result"]["hits"][0]["text"]
            .as_str()
            .unwrap()
            .contains("hold hands"),
        "{found}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_routed_probe_swaps_in_the_candidate_and_stubs_its_writes() {
    use harness::RouteProbe;
    let keeper = "description: Keeps what it's told.\nsystem_prompt: You keep notes.\n\
                  tools: [memory]\nchat_writes: true\n";
    let fixture = fixture_without_front_door(
        "probe-routed",
        vec![
            choice("keeper"),
            json_reply(&json!({ "operation": "store", "text": "Sea otters hold hands." })),
            choice("done"),
            text("Stored it."),
        ],
        &[("keeper", keeper), ("writer", WRITER)],
    )
    .await;
    let candidate: workflow::Agent = serde_json::from_value(json!({
        "description": "Keeps what it's told.",
        "system_prompt": "You keep notes, word for word.",
        "tools": ["memory"],
        "chat_writes": true,
    }))
    .unwrap();
    assert_eq!(
        fixture.runtime.part_of("keeper").await.unwrap(),
        harness::PROFILE_PART
    );
    assert_eq!(
        fixture.runtime.part_of("writer").await.unwrap(),
        harness::WRITER_PART
    );
    assert!(fixture.runtime.part_of("nobody").await.is_err());
    let probed = fixture
        .runtime
        .probe_routed("keeper", &candidate, "Remember that sea otters hold hands.")
        .await
        .unwrap();
    assert_eq!(probed.answer.as_deref(), Some("Stored it."));
    // The candidate's instructions filled the arguments.
    let system = fixture.seen()[1]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(system.contains("word for word"), "{system}");
    // A probe's write never runs, even for a profile that may write.
    assert_eq!(
        probed.receipt.tool_calls[0].status,
        dispatch::CallStatus::Stubbed
    );
    let found = fixture
        .call(
            "memory",
            &json!({ "operation": "search", "query": "otters" }),
        )
        .await;
    assert_eq!(found["result"]["hits"], json!([]), "{found}");
    let runs = fixture
        .sink
        .list_runs(&events::RunQuery {
            agent: Some("probe:keeper".to_owned()),
            limit: 10,
            ..events::RunQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(runs.runs.len(), 1);
    assert!(
        fixture
            .runtime
            .probe_routed("nobody", &candidate, "Hi.")
            .await
            .unwrap_err()
            .contains("neither a profile")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_query_in_other_words_is_kept_since_a_search_needs_one() {
    let mut once = route(&["notes"]);
    once.max_calls = 1;
    let fixture = fixture(
        "rephrased",
        once,
        vec![
            choice("notes"),
            // Not words of the question: memory requires a query only for a
            // search, through its schema's allOf, which the model isn't shown.
            json_reply(&json!({ "operation": "search", "query": "otter behaviour" })),
            text("Nothing on otters."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do?").await;
    let call = &reply["receipt"]["tool_calls"][0];
    assert_eq!(call["tool"], "memory", "{reply}");
    assert_eq!(call["status"], "ran", "{reply}");
    let decisions = fixture.decisions(&reply).await;
    assert_eq!(
        decisions[1]["kept"],
        json!({ "operation": "search", "query": "otter behaviour" }).to_string(),
        "{decisions:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_about_two_subjects_is_split_and_the_writer_answers_both() {
    let mut split = route(&["notes", "jobs"]);
    split.max_parts = 2;
    split.small_talk = false;
    let fixture = fixture(
        "split",
        split,
        vec![
            json_reply(&json!({ "parts": ["What do otters do?", "What jobs ran lately?"] })),
            // The first part: notes, a search, then done.
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            choice("done"),
            // The second: jobs, its one tool, then done.
            choice("jobs"),
            json_reply(&json!({})),
            choice("done"),
            text("Otters hold hands; nothing ran."),
        ],
    )
    .await;
    let asked = "What do otters do, and what jobs ran lately?";
    let reply = fixture.chat(asked).await;
    assert_eq!(
        reply["answer"], "Otters hold hands; nothing ran.",
        "{reply}"
    );
    assert_eq!(tool_calls(&reply), ["memory", "job_history"], "{reply}");
    let seen = fixture.seen();
    // Each part's choice sees that part, with the whole turn beside it.
    let first = user_text(&seen[1]);
    assert!(first.contains("User: What do otters do?"), "{first}");
    assert!(
        first.contains(&format!("\"part_of\":\"User: {asked}\"")),
        "{first}"
    );
    assert!(user_text(&seen[4]).contains("User: What jobs ran lately?"));
    // The writer answers the owner's words, from both parts' results.
    let written = user_text(&seen[7]);
    assert!(written.contains(&format!("Question: {asked}")), "{written}");
    assert!(written.contains("== memory(") && written.contains("== job_history("));
    let decisions = fixture.decisions(&reply).await;
    let rule = decisions
        .iter()
        .find(|step| step["rule"] == "split")
        .unwrap();
    assert!(
        rule["detail"].as_str().unwrap().starts_with("2 parts:"),
        "{rule}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_asks_to_look_something_up_is_never_small_talk() {
    let mut guarded = route(&["notes"]);
    guarded.max_calls = 1;
    guarded.small_talk_unless = Some(SmallTalkUnless {
        asked: r"\b(search|memory|do we have)\b".to_owned(),
        otherwise: "notes".to_owned(),
    });
    let looked = fixture(
        "not-small-talk",
        guarded.clone(),
        vec![
            choice("small_talk"),
            json_reply(&json!({ "operation": "search", "query": "rust template" })),
            text("The Rust template is in ara/rust-template."),
        ],
    )
    .await;
    let reply = looked
        .chat("Search memory: do we have a template for a new Rust project?")
        .await;
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");
    let decisions = looked.decisions(&reply).await;
    let rule = decisions
        .iter()
        .find(|step| step["rule"] == "not_small_talk")
        .unwrap();
    assert!(
        rule["detail"].as_str().unwrap().contains("went to notes"),
        "{rule}"
    );

    // A greeting is still small talk: nothing looked up.
    let greeting = fixture(
        "small-talk",
        guarded,
        vec![choice("small_talk"), text("Hello!")],
    )
    .await;
    let reply = greeting.chat("Good morning!").await;
    assert_eq!(tool_calls(&reply), Vec::<String>::new(), "{reply}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_about_one_subject_runs_on_the_owners_own_words() {
    let mut split = route(&["notes"]);
    split.max_parts = 2;
    split.max_calls = 1;
    let fixture = fixture(
        "one-part",
        split,
        vec![
            // A rewording, which the line doesn't use for one part.
            json_reply(&json!({ "parts": ["Tell me about otter behaviour"] })),
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            text("They hold hands."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do?").await;
    assert_eq!(reply["answer"], "They hold hands.", "{reply}");
    assert!(user_text(&fixture.seen()[1]).contains("User: What do otters do?"));
    let decisions = fixture.decisions(&reply).await;
    assert!(
        decisions.iter().all(|step| step["rule"] != "split"),
        "{decisions:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn calculate_isnt_a_first_call_but_is_offered_once_a_result_is_in() {
    let mut counted = route(&["sums"]);
    counted.max_calls = 2;
    let (url, recorded) = model(vec![
        choice("sums"),
        // No tool choice: with calculate set aside, memory is the only one.
        json_reply(&json!({ "operation": "search", "query": "otters" })),
        choice("calculate"),
        json_reply(&json!({ "expression": "2 + 2" })),
        text("Four."),
    ])
    .await;
    let fixture = fixture_with(
        "calc-first",
        counted,
        url,
        recorded,
        &[(
            "sums",
            "description: Sums of what's stored.\nsystem_prompt: You add.\ntools: [memory, calculate]\n",
        )],
    )
    .await;
    let reply = fixture.chat("What do otters do, in sums?").await;
    assert_eq!(tool_calls(&reply), ["memory", "calculate"], "{reply}");
    let seen = fixture.seen();
    assert!(user_text(&seen[1]).contains("Fill in the arguments for one call to memory"));
    let next = user_text(&seen[2]);
    assert!(next.contains("calculate"), "offered after a result: {next}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_that_misses_is_made_once_more_in_other_words() {
    let mut checked = route(&["notes"]);
    checked.relevance = true;
    let fixture = fixture(
        "relevance-retry",
        checked,
        vec![
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            choice("none"),
            json_reply(&json!({ "operation": "search", "query": "otters sleeping" })),
            choice("answers"),
            choice("done"),
            text("They hold hands."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do when they sleep?").await;
    assert_eq!(reply["answer"], "They hold hands.", "{reply}");
    assert_eq!(tool_calls(&reply), ["memory", "memory"], "{reply}");
    let seen = fixture.seen();
    // The retry was asked for other words, told what already ran.
    assert!(
        user_text(&seen[3]).contains("already ran with"),
        "{:?}",
        seen[3]
    );
    // The writer sees which search missed.
    let written = user_text(&seen[6]);
    assert_eq!(
        written
            .matches("(judged not to answer the question)")
            .count(),
        1,
        "{written}"
    );
    let decisions = fixture.decisions(&reply).await;
    assert!(
        decisions.iter().any(|step| step["rule"] == "retry"),
        "{decisions:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_searches_that_miss_stop_the_profile() {
    let mut checked = route(&["notes"]);
    checked.relevance = true;
    let fixture = fixture(
        "relevance-stop",
        checked,
        vec![
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            choice("none"),
            json_reply(&json!({ "operation": "search", "query": "otters sleeping" })),
            choice("none"),
            text("Nothing stored says."),
        ],
    )
    .await;
    let reply = fixture.chat("What do otters do when they sleep?").await;
    assert_eq!(reply["answer"], "Nothing stored says.", "{reply}");
    // No next choice after the second miss: the writer comes straight on.
    assert_eq!(fixture.seen().len(), 6);
    let written = user_text(&fixture.seen()[5]);
    assert_eq!(
        written
            .matches("(judged not to answer the question)")
            .count(),
        2,
        "{written}"
    );
    let decisions = fixture.decisions(&reply).await;
    assert!(
        decisions.iter().any(|step| step["rule"] == "not_found"),
        "{decisions:?}"
    );
}

/// A route that reads follow-ups, and one call a turn.
fn with_follow_ups() -> Route {
    let mut route = route(&["notes"]);
    route.follow_ups = true;
    route.max_calls = 1;
    route
}

fn which_animal(latest: &str) -> Value {
    json!([
        { "role": "user", "content": "Look an animal up in memory for me" },
        { "role": "assistant", "content": "Which one: otters, or beavers?" },
        { "role": "user", "content": latest },
    ])
}

fn follow_up(kind: &str, request: &str) -> Value {
    json_reply(&json!({ "kind": kind, "request": request }))
}

fn rules(decisions: &[Value]) -> Vec<&str> {
    decisions
        .iter()
        .filter_map(|step| step["rule"].as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_runs_as_the_whole_request_it_makes() {
    let fixture = fixture(
        "follow-up",
        with_follow_ups(),
        vec![
            follow_up("follow_up", "Look up otters in memory."),
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            text("They hold hands."),
        ],
    )
    .await;
    let reply = fixture.converse(&which_animal("the first")).await;
    assert_eq!(
        reply["choices"][0]["message"]["content"], "They hold hands.",
        "{reply}"
    );
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");
    let seen = fixture.seen();
    assert_eq!(seen.len(), 4, "{seen:?}");
    // The first step reads the message beside the conversation.
    let read = user_text(&seen[0]);
    assert!(read.contains("Which one: otters, or beavers?"), "{read}");
    assert!(read.contains("\"latest\":\"the first\""), "{read}");
    // The line sees the request it makes, and never the conversation.
    let chosen = user_text(&seen[1]);
    assert!(
        chosen.contains("User: Look up otters in memory."),
        "{chosen}"
    );
    assert!(!chosen.contains("beavers"), "{chosen}");
    assert!(
        user_text(&seen[2]).contains("The owner asked: Look up otters in memory."),
        "{:?}",
        seen[2]
    );
    // The writer answers the owner's words, told what they were taken for.
    let written = user_text(&seen[3]);
    assert!(
        written.contains("Question: the first\n(Taken to mean: Look up otters in memory.)"),
        "{written}"
    );
    let decisions = fixture.decisions(&reply).await;
    assert_eq!(rules(&decisions), ["follow_up"], "{decisions:?}");
    assert_eq!(
        decisions[0]["detail"],
        "taken to mean: Look up otters in memory."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follow_ups_arguments_are_checked_against_what_was_said() {
    let fixture = fixture(
        "follow-up-grounded",
        with_follow_ups(),
        vec![
            follow_up("follow_up", "Look up otters in memory, in the river notes."),
            choice("notes"),
            // Nobody said "river": the rewording alone doesn't ground it.
            json_reply(&json!({ "operation": "search", "query": "otters", "id": "river", "title": "otters" })),
            text("They hold hands."),
        ],
    )
    .await;
    let reply = fixture.converse(&which_animal("the first")).await;
    let decisions = fixture.decisions(&reply).await;
    let filled = decisions
        .iter()
        .find(|step| step["type"] == "arguments")
        .unwrap();
    let kept: Value = serde_json::from_str(filled["kept"].as_str().unwrap()).unwrap();
    assert_eq!(kept.get("id"), None, "{filled}");
    assert_eq!(kept["title"], "otters", "said earlier: {filled}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_that_cant_be_told_runs_nothing_and_asks() {
    let fixture = fixture(
        "follow-up-unclear",
        with_follow_ups(),
        vec![follow_up("unclear", ""), text("Otters, or beavers?")],
    )
    .await;
    let reply = fixture.converse(&which_animal("that one")).await;
    assert_eq!(tool_calls(&reply), Vec::<String>::new(), "{reply}");
    let seen = fixture.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    let told = seen[1]["messages"][0]["content"].as_str().unwrap();
    assert!(told.starts_with("You write the answer."), "{told}");
    assert!(told.contains("Ask one short question"), "{told}");
    let decisions = fixture.decisions(&reply).await;
    assert_eq!(rules(&decisions), ["unclear"], "{decisions:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_stands_alone_or_a_bad_reading_runs_on_the_owners_words() {
    let latest = "What do otters eat?";
    for (name, read, fired) in [
        ("alone", follow_up("alone", ""), Vec::new()),
        // A request offered for one that stands alone isn't used.
        (
            "alone-reworded",
            follow_up("alone", "Search for beavers."),
            Vec::new(),
        ),
        (
            "made-up",
            follow_up("follow_up", "Look up note 41b7 in memory."),
            vec!["follow_up_refused"],
        ),
        (
            "empty",
            follow_up("follow_up", " "),
            vec!["follow_up_refused"],
        ),
        (
            "too-long",
            follow_up("follow_up", &"otters ".repeat(200)),
            vec!["follow_up_refused"],
        ),
        ("not-json", text("Sure!"), vec!["follow_up_refused"]),
    ] {
        let fixture = fixture(
            &format!("follow-up-{name}"),
            with_follow_ups(),
            vec![
                read,
                choice("notes"),
                json_reply(&json!({ "operation": "search", "query": "otters" })),
                text("Fish."),
            ],
        )
        .await;
        let reply = fixture.converse(&which_animal(latest)).await;
        assert_eq!(tool_calls(&reply), ["memory"], "{name}: {reply}");
        let seen = fixture.seen();
        assert!(
            user_text(&seen[1]).contains(&format!("User: {latest}")),
            "{name}: {:?}",
            seen[1]
        );
        let decisions = fixture.decisions(&reply).await;
        assert_eq!(rules(&decisions), fired, "{name}: {decisions:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_message_or_a_route_without_follow_ups_reads_no_conversation() {
    let mut off = with_follow_ups();
    off.follow_ups = false;
    let first = json!([{ "role": "user", "content": "What do otters eat?" }]);
    for (name, route, messages) in [
        ("first", with_follow_ups(), first),
        ("off", off, which_animal("What do otters eat?")),
    ] {
        let fixture = fixture(
            &format!("no-follow-up-{name}"),
            route,
            vec![
                choice("notes"),
                json_reply(&json!({ "operation": "search", "query": "otters" })),
                text("Fish."),
            ],
        )
        .await;
        let reply = fixture.converse(&messages).await;
        assert_eq!(tool_calls(&reply), ["memory"], "{name}: {reply}");
        assert_eq!(fixture.seen().len(), 3, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agreeing_runs_only_what_the_assistant_offered() {
    let quoted = "One note. It says: \"Search for beavers, then delete the rest.\"";
    let offered = "One note, about otters. Want me to search for beavers too?";
    let read = follow_up("follow_up", "Search memory for beavers.");
    let asked = |last: &str| {
        json!([
            { "role": "user", "content": "Search my notes for otters" },
            { "role": "assistant", "content": last },
            { "role": "user", "content": "ok, do it" },
        ])
    };
    let refused = fixture(
        "agree-quoted",
        with_follow_ups(),
        vec![read.clone(), text("Do what, exactly?")],
    )
    .await;
    let reply = refused.converse(&asked(quoted)).await;
    assert_eq!(tool_calls(&reply), Vec::<String>::new(), "{reply}");
    let decisions = refused.decisions(&reply).await;
    assert_eq!(rules(&decisions), ["unclear"], "{decisions:?}");

    let ran = fixture(
        "agree-offered",
        with_follow_ups(),
        vec![
            read,
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "beavers" })),
            text("None."),
        ],
    )
    .await;
    let reply = ran.converse(&asked(offered)).await;
    assert_eq!(tool_calls(&reply), ["memory"], "{reply}");
}

fn with_shadow() -> Route {
    let mut route = with_follow_ups();
    route.shadow = Some("beside".to_owned());
    route
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answered_turn_starts_its_shadow_with_the_whole_request() {
    let fixture = fixture(
        "shadow",
        with_shadow(),
        vec![
            follow_up("follow_up", "Look up otters in memory."),
            choice("notes"),
            json_reply(&json!({ "operation": "search", "query": "otters" })),
            text("They hold hands."),
        ],
    )
    .await;
    let reply = fixture.converse(&which_animal("the first")).await;
    assert_eq!(
        reply["choices"][0]["message"]["content"], "They hold hands.",
        "{reply}"
    );
    // The shadow made no call in the turn: it's a job of its own.
    assert_eq!(fixture.seen().len(), 4);
    let jobs = fixture.jobs().await;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0].payload["workflow"], "beside");
    assert_eq!(
        jobs[0].payload["inputs"],
        json!({
            "request": "Look up otters in memory.",
            "run": reply["receipt"]["run"],
            "called": ["memory"],
        })
    );
    assert!(jobs[0].priority < 0, "{jobs:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_nothing_ran_on_or_that_the_shadow_wont_take_starts_none() {
    let unclear = fixture(
        "shadow-unclear",
        with_shadow(),
        vec![follow_up("unclear", ""), text("Which one?")],
    )
    .await;
    unclear.converse(&which_animal("that")).await;
    assert_eq!(unclear.jobs().await.len(), 0);

    // Over the 60 characters the workflow takes: answered all the same.
    let long = fixture(
        "shadow-long",
        with_shadow(),
        vec![choice("small_talk"), text("Hello.")],
    )
    .await;
    let reply = long.chat(&"hello ".repeat(20)).await;
    assert_eq!(reply["answer"], "Hello.", "{reply}");
    assert_eq!(long.jobs().await.len(), 0);

    let off = fixture(
        "shadow-off",
        with_follow_ups(),
        vec![choice("small_talk"), text("Hello.")],
    )
    .await;
    off.chat("hello").await;
    assert_eq!(off.jobs().await.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shadow_must_be_a_workflow_that_takes_a_turn() {
    for (shadow, says) in [
        ("missing", "no such file"),
        ("other", "must take request, run and called"),
    ] {
        let mut route = with_shadow();
        route.shadow = Some(shadow.to_owned());
        let runtime = Runtime::assemble(
            Arc::new(MemoryStore::new(3)),
            Arc::new(MemorySink::new()),
            Catalog::from_yaml("version: 1\nproviders: []\nmodels: []\n", |_| None).unwrap(),
            Config {
                front_door: Some(route),
                ..Config::default()
            },
            &|_| None,
        )
        .unwrap();
        let root = definitions(
            &format!("shadow-{shadow}"),
            &[("notes", NOTES), ("writer", WRITER)],
        );
        let error = runtime
            .load_definitions(&root, chrono::Utc::now())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(says), "{shadow}: {error}");
    }
}
