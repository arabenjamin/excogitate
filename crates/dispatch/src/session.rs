//! One run: the only path from a model's request to what actually happens.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use events::{Event, EventSink};
use model::{
    Abandoned, Capability, ChatRequest, Completion, FailedAttempt, Gateway, GatewayError, Message,
    Rejection, RoutePolicy, ToolCall, ToolSpec, estimate_tokens,
};
use protocol::{DataClass, RunId, Trust};
use schema::{Refusal, Validator, bounded};
use serde_json::{Value, json};
use tokio::time::timeout;

mod converse;

pub use converse::{ChatResult, Conversation};

use plugin_api::CapabilityUse;

use crate::StopSignal;
use crate::guardrail::{Enforced, Guardrail};
use crate::tool::Registered;
use crate::trajectory::{FellBack, RunSubject, Step};
use crate::{
    Budget, BudgetKind, CallStatus, ModelEntry, Outcome, Receipt, RefusalKind, ToolContext,
    ToolEntry, ToolRegistry, Totals,
};

/// The room a last round keeps for its answer, at most: the reply that
/// [`Session::last_round`] makes sure still fits.
const LAST_ANSWER_TOKENS: u32 = 8_192;
/// The largest arguments any tool may be sent.
const MAX_ARGUMENT_BYTES: usize = 256 * 1024;
/// The most tools one run may be offered.
const MAX_OFFERED: usize = 64;
/// How much of a tool name goes in a receipt.
const MAX_RECORDED_NAME_CHARS: usize = 64;
/// How much of arguments or a reply goes in a trajectory event.
const MAX_EVENT_CHARS: usize = 16_000;
/// The longest a run's opening message is kept: its task, whole.
const MAX_TASK_EVENT_CHARS: usize = 200_000;

/// How many characters of a result go back to the model unless a config
/// says otherwise.
pub const DEFAULT_RESULT_CHARS: usize = 20_000;

/// How one run is set up. All of it comes from the runtime, none from a model.
/// Made with [`SessionConfig::new`], so a field added later doesn't break code
/// that makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionConfig {
    /// The run.
    pub run: RunId,
    /// The tools this run may call.
    pub offered: Vec<String>,
    /// Its limits.
    pub budget: Budget,
    /// The privacy class of its data.
    pub data_class: DataClass,
    /// What the work is for, which decides whether it may pay.
    pub purpose: String,
    /// How much of a result goes back to the model, in characters.
    pub max_result_chars: usize,
    /// What's running and under which harness, for its trajectory.
    pub subject: RunSubject,
    /// Set for a Harness² probe: a run with no side effects.
    pub probe: Option<Probe>,
    /// True if a write waits while another such run's write uses a tool of
    /// the same owner. Jobs do, so two at once are as safe as one after the
    /// other; a person's chat doesn't wait.
    pub takes_turns: bool,
}

impl SessionConfig {
    /// A run of `subject` within `budget`, offered no tools, private, for no
    /// purpose (so it may not pay), returning [`DEFAULT_RESULT_CHARS`] of a
    /// result, not a probe, and not taking turns.
    #[must_use]
    pub fn new(run: RunId, subject: RunSubject, budget: Budget) -> Self {
        Self {
            run,
            offered: Vec::new(),
            budget,
            data_class: DataClass::Private,
            purpose: String::new(),
            max_result_chars: DEFAULT_RESULT_CHARS,
            subject,
            probe: None,
            takes_turns: false,
        }
    }

    /// The same config, offering these tools.
    #[must_use]
    pub fn offering<T: Into<String>>(mut self, tools: impl IntoIterator<Item = T>) -> Self {
        self.offered = tools.into_iter().map(Into::into).collect();
        self
    }

    /// The same config, with this privacy class.
    #[must_use]
    pub const fn with_data_class(mut self, data_class: DataClass) -> Self {
        self.data_class = data_class;
        self
    }

    /// The same config, for this purpose.
    #[must_use]
    pub fn with_purpose(mut self, purpose: impl Into<String>) -> Self {
        self.purpose = purpose.into();
        self
    }

    /// The same config, returning at most this much of a result.
    #[must_use]
    pub const fn with_max_result_chars(mut self, chars: usize) -> Self {
        self.max_result_chars = chars;
        self
    }

    /// The same config, as a probe or not.
    #[must_use]
    pub fn with_probe(mut self, probe: Option<Probe>) -> Self {
        self.probe = probe;
        self
    }

    /// The same config, its writes taking turns with other runs' or not.
    #[must_use]
    pub const fn taking_turns(mut self, takes_turns: bool) -> Self {
        self.takes_turns = takes_turns;
        self
    }
}

/// How a probe runs: every call is checked as usual, but writes never run, and
/// reads run only if they're listed. A stubbed call still counts against the
/// budgets, so a probe hits the same limits a real run would.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// The read tools that really run. Anything else is stubbed.
    pub reads: BTreeSet<String>,
}

/// What a probed run is told in place of a result.
const STUB_REPLY: &str = "This is a test run. The call passed its checks and would have run, \
but nothing was done. Carry on as if it had worked.";

/// A session could not be set up.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// The budget fails its schema.
    #[error("invalid budget: {0}")]
    InvalidBudget(String),
    /// A tool offered isn't registered, or too many were offered.
    #[error("invalid offer: {0}")]
    InvalidOffer(String),
    /// A guardrail can't be enforced, or holds a tool not offered.
    #[error("invalid guardrail: {0}")]
    InvalidGuardrail(String),
}

/// Why a model call didn't produce an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ModelStop {
    /// A budget ran out.
    #[error("budget hit: {0:?}")]
    Budget(BudgetKind),
    /// The model couldn't be reached or refused the call.
    #[error(transparent)]
    Failed(GatewayError),
}

/// What goes back to the model for one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolReply {
    /// The call it answers.
    pub call_id: String,
    /// The result or the refusal, as JSON text the model can act on.
    pub content: String,
    /// What became of the call.
    pub status: CallStatus,
}

/// Reads a model's tool arguments. An empty string means no arguments, as
/// some servers send for a tool with none.
///
/// # Errors
///
/// The parser's message, if it isn't a single JSON value.
pub fn parse_arguments(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(raw).map_err(|error| bounded(&error.to_string()))
}

fn recorded_name(name: &str) -> String {
    name.chars().take(MAX_RECORDED_NAME_CHARS).collect()
}

fn event_text(text: &str) -> String {
    bounded_to(text, MAX_EVENT_CHARS)
}

/// A run's opening messages, as its trajectory keeps them: its task, long
/// enough for a one-call agent's whole context (a brief and the code it
/// works on), so Harness² can replay the run as it was.
fn task_event_text(text: &str) -> String {
    bounded_to(text, MAX_TASK_EVENT_CHARS)
}

fn bounded_to(text: &str, most: usize) -> String {
    let mut cut: String = text.chars().take(most).collect();
    if text.chars().nth(most).is_some() {
        cut.push_str("… (cut)");
    }
    cut
}

/// The models that failed before the one that answered, and why, for the
/// receipt: an empty reply's id is how the server's record of it is found.
fn failed_first(attempts: &[FailedAttempt]) -> Option<String> {
    if attempts.is_empty() {
        return None;
    }
    let said: Vec<String> = attempts
        .iter()
        .map(|attempt| format!("{}: {}", attempt.model, attempt.error))
        .collect();
    Some(bounded_to(
        &format!("failed first: {}", said.join("; ")),
        500,
    ))
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn problems_json(refusal: &Refusal) -> Value {
    let problems: Vec<Value> = refusal
        .problems
        .iter()
        .map(|problem| json!({ "path": problem.path, "message": problem.message }))
        .collect();
    json!({ "problems": problems, "more_problems": refusal.truncated })
}

/// One run.
#[derive(Debug)]
pub struct Session {
    registry: Arc<ToolRegistry>,
    sink: Arc<dyn EventSink>,
    offered: BTreeSet<String>,
    config: SessionConfig,
    started: Instant,
    stop: Option<StopSignal>,
    hit: Option<BudgetKind>,
    totals: Totals,
    model_calls: Vec<ModelEntry>,
    tool_calls: Vec<ToolEntry>,
    calls_not_recorded: u64,
    events_lost: u32,
    answer_cut_off: bool,
    by_harness: bool,
    start_recorded: bool,
    /// How many of the starting messages are on the trajectory already.
    messages_recorded: usize,
    /// The agent's rules on its tools.
    guardrails: Vec<Enforced>,
    /// The skills its instructions include, for its trajectory.
    skills: Vec<String>,
    /// The guardrails the call being made is about, by index.
    about: Vec<usize>,
    /// Guardrails whose claim the answer made without the call.
    claims_unmet: Vec<String>,
    /// What every model it calls must be able to do, beyond chat.
    model_needs: Vec<Capability>,
    model_role: Option<String>,
}

/// A refusal on its way back to the model.
struct Refused {
    kind: RefusalKind,
    detail: String,
    extra: Value,
    /// The guardrail that refused it, if one did.
    guardrail: Option<String>,
}

impl Session {
    /// Starts a run.
    ///
    /// # Errors
    ///
    /// [`SessionError`] if the budget fails its schema, or a tool offered
    /// isn't registered.
    pub fn new(
        registry: Arc<ToolRegistry>,
        sink: Arc<dyn EventSink>,
        config: SessionConfig,
    ) -> Result<Self, SessionError> {
        let invalid = |error: String| SessionError::InvalidBudget(error);
        let raw = serde_json::to_value(config.budget).map_err(|e| invalid(e.to_string()))?;
        Validator::for_type::<Budget>()
            .map_err(|e| invalid(e.to_string()))?
            .check(&raw)
            .map_err(|e| invalid(e.to_string()))?;
        if config.offered.len() > MAX_OFFERED {
            return Err(SessionError::InvalidOffer(format!(
                "at most {MAX_OFFERED} tools can be offered"
            )));
        }
        if let Some(missing) = config
            .offered
            .iter()
            .find(|name| registry.get(name).is_none())
        {
            return Err(SessionError::InvalidOffer(format!(
                "{missing} isn't registered"
            )));
        }
        Ok(Self {
            offered: config.offered.iter().cloned().collect(),
            registry,
            sink,
            config,
            started: Instant::now(),
            stop: None,
            hit: None,
            totals: Totals::default(),
            model_calls: Vec::new(),
            tool_calls: Vec::new(),
            calls_not_recorded: 0,
            events_lost: 0,
            answer_cut_off: false,
            by_harness: false,
            start_recorded: false,
            messages_recorded: 0,
            guardrails: Vec::new(),
            skills: Vec::new(),
            about: Vec::new(),
            claims_unmet: Vec::new(),
            model_needs: Vec::new(),
            model_role: None,
        })
    }

    /// The tools to show the model: the offered ones and no others.
    #[must_use]
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.offered
            .iter()
            .filter_map(|name| self.registry.get(name))
            .map(|registered| ToolSpec {
                name: registered.definition.name.clone(),
                description: registered.definition.description.clone(),
                parameters: schema::for_model(&registered.definition.input_schema),
            })
            .collect()
    }

    /// The limit this run hit, if any. Once hit, nothing else runs.
    #[must_use]
    pub const fn budget_hit(&self) -> Option<BudgetKind> {
        self.hit
    }

    /// The run it's for.
    #[must_use]
    pub const fn run(&self) -> RunId {
        self.config.run
    }

    /// The same session, ended early when `stop` is given.
    #[must_use]
    pub fn with_stop(mut self, stop: StopSignal) -> Self {
        self.stop = Some(stop);
        self
    }

    /// The same session, asking every model it calls for `needs` too: an
    /// agent that needs a capable model says so, and a model without it is
    /// never chosen for it.
    #[must_use]
    pub fn with_model_needs(mut self, needs: Vec<Capability>) -> Self {
        self.model_needs = needs;
        self
    }

    /// Routes every model call by `role`'s models, in its order.
    #[must_use]
    pub fn with_model_role(mut self, role: Option<String>) -> Self {
        self.model_role = role;
        self
    }

    /// Routes the next model calls by `role`'s models, until it's set
    /// again: a routed turn's choices, arguments and answer each have
    /// their own.
    pub fn set_model_role(&mut self, role: Option<String>) {
        self.model_role = role;
    }

    /// Takes `answer` as the run's answer, from a run that writes it
    /// itself rather than by [`Session::converse`]: the receipt says if the
    /// model was cut off, and a guardrail's claim made without its call is
    /// held against it.
    pub fn answer_written(&mut self, answer: &str, cut_off: bool) {
        self.answer_cut_off = cut_off;
        self.answered(answer);
    }

    /// Records a routed turn's decision on the trajectory: a
    /// [`Step::Choice`], [`Step::Arguments`] or [`Step::Rule`]. Any other
    /// step isn't the caller's to record, and is ignored.
    pub async fn record_decision(&mut self, step: Step) {
        if matches!(
            step,
            Step::Choice { .. } | Step::Arguments { .. } | Step::Rule { .. }
        ) {
            self.emit(step).await;
        }
    }

    /// What every model this session calls must be able to do.
    #[must_use]
    pub fn model_needs(&self) -> &[Capability] {
        &self.model_needs
    }

    /// The same session, holding the agent's calls to `guardrails`.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidGuardrail`] if one can't be enforced, or
    /// holds a tool this run isn't offered.
    pub fn with_guardrails(mut self, guardrails: Vec<Guardrail>) -> Result<Self, SessionError> {
        let offered: Vec<String> = self.offered.iter().cloned().collect();
        crate::check_guardrails(&guardrails, &offered).map_err(SessionError::InvalidGuardrail)?;
        self.guardrails = guardrails
            .into_iter()
            .map(Enforced::new)
            .collect::<Result<_, _>>()
            .map_err(SessionError::InvalidGuardrail)?;
        Ok(self)
    }

    /// The same session, its trajectory saying which skills its
    /// instructions include.
    #[must_use]
    pub fn with_skills(mut self, skills: Vec<String>) -> Self {
        self.skills = skills;
        self
    }

    /// Why a guardrail refuses this call, if one does. Only the agent's own
    /// calls are held to them.
    fn guardrail_refusal(&self, tool: &str, arguments: &Value) -> Option<Refused> {
        if self.by_harness {
            return None;
        }
        self.guardrails
            .iter()
            .filter(|enforced| enforced.rule.tool == tool)
            .find_map(|enforced| {
                enforced.breaks(arguments).map(|(detail, limit)| Refused {
                    kind: if limit {
                        RefusalKind::Budget
                    } else {
                        RefusalKind::ArgumentsInvalid
                    },
                    detail,
                    extra: json!({ "guardrail": enforced.rule.name }),
                    guardrail: Some(enforced.rule.name.clone()),
                })
            })
    }

    /// Counts a call that passed its checks against the guardrails it's
    /// about, and keeps which they are until it's known whether it ran.
    fn guardrails_saw(&mut self, tool: &str, arguments: &Value) {
        self.about.clear();
        if self.by_harness {
            return;
        }
        for (index, enforced) in self.guardrails.iter_mut().enumerate() {
            if enforced.rule.tool == tool && enforced.about(arguments) {
                enforced.calls = enforced.calls.saturating_add(1);
                self.about.push(index);
            }
        }
    }

    /// The call being made ran, or didn't, for the guardrails it's about.
    fn guardrails_ran(&mut self, ran: bool) {
        for index in std::mem::take(&mut self.about) {
            if let Some(enforced) = self.guardrails.get_mut(index) {
                enforced.ran |= ran;
            }
        }
    }

    /// The reminder for a guardrail that `answer` needed a call for, which
    /// hasn't run: once each, if there's room for the agent to act on it,
    /// a round to call the tool, one to answer, and a tool call.
    pub(crate) fn reminder(&mut self, answer: &str) -> Option<String> {
        let budget = self.config.budget;
        let room = self.totals.rounds.saturating_add(2) <= budget.max_rounds
            && self.totals.tool_calls < budget.max_tool_calls;
        if !room {
            return None;
        }
        let enforced = self
            .guardrails
            .iter_mut()
            .find(|enforced| enforced.needs_call(answer) && !enforced.ran && !enforced.reminded)?;
        enforced.reminded = true;
        Some(enforced.reminder())
    }

    /// The limit that makes the coming round the last this run can afford,
    /// if one does: the last round by count, no tool call left, or tokens
    /// for this request but not for another after it (each round resends
    /// the conversation, so the next is at least as big, and an answer
    /// needs room). That round is offered no tools, so the run ends with an
    /// answer from what it found instead of none. None for a run offered
    /// no tools: every round of it can answer.
    pub(crate) fn last_round(
        &self,
        messages: &[Message],
        max_output_tokens: u32,
    ) -> Option<BudgetKind> {
        let tools = self.tool_specs();
        if tools.is_empty() {
            return None;
        }
        let budget = self.config.budget;
        if self.totals.rounds.saturating_add(1) >= budget.max_rounds {
            return Some(BudgetKind::Rounds);
        }
        if self.totals.tool_calls >= budget.max_tool_calls {
            return Some(BudgetKind::ToolCalls);
        }
        let probe = ChatRequest {
            messages: messages.to_vec(),
            tools,
            max_output_tokens,
            temperature: None,
            response_schema: None,
        };
        let this = u64::from(estimate_tokens(&probe));
        let answer = u64::from(max_output_tokens.min(LAST_ANSWER_TOKENS));
        let left = budget.max_total_tokens.saturating_sub(self.totals.tokens);
        (this.saturating_mul(2).saturating_add(answer) > left).then_some(BudgetKind::Tokens)
    }

    /// Keeps the claimed guardrails the final answer needed a call for that
    /// never ran, for the receipt.
    pub(crate) fn answered(&mut self, answer: &str) {
        self.claims_unmet = self
            .guardrails
            .iter()
            .filter(|enforced| {
                enforced.rule.claimed.is_some() && enforced.needs_call(answer) && !enforced.ran
            })
            .map(|enforced| enforced.rule.name.clone())
            .collect();
    }

    fn stopping(&self) -> bool {
        self.stop.as_ref().is_some_and(StopSignal::is_stopped)
    }

    fn time_left(&self) -> Duration {
        if self.stopping() {
            return Duration::ZERO;
        }
        Duration::from_millis(self.config.budget.max_duration_ms)
            .saturating_sub(self.started.elapsed())
    }

    /// Waits for `work` within the time left, unless the run is stopped
    /// first.
    async fn within<F: Future>(&self, work: F) -> Waited<F::Output> {
        let stop = self.stop.clone();
        let stopped = async move {
            match stop {
                Some(stop) => stop.stopped().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            done = timeout(self.time_left(), work) => done.map_or(Waited::OutOfTime, Waited::Done),
            () = stopped => Waited::Stopped,
        }
    }

    /// The limit to record when a wait didn't finish.
    const fn cut_short(waited_for_stop: bool) -> BudgetKind {
        if waited_for_stop {
            BudgetKind::Stopped
        } else {
            BudgetKind::Time
        }
    }

    fn mark_hit(&mut self, kind: BudgetKind) -> BudgetKind {
        *self.hit.get_or_insert(kind)
    }

    /// The limit that stops work now, if one does.
    fn stopped(&mut self) -> Option<BudgetKind> {
        if self.hit.is_none() && self.stopping() {
            self.mark_hit(BudgetKind::Stopped);
        }
        if self.hit.is_none() && self.time_left().is_zero() {
            self.mark_hit(BudgetKind::Time);
        }
        self.hit
    }

    fn event(&self, step: &Step) -> Event {
        Event {
            run: self.config.run,
            at: Utc::now(),
            kind: step.kind(),
            data_class: self.config.data_class,
            body: step.body(),
        }
    }

    /// Records a step. A run's first step is always its start, so every
    /// trajectory says what ran and under which harness.
    pub(crate) async fn emit(&mut self, step: Step) {
        let mut events = Vec::with_capacity(2);
        if !self.start_recorded {
            self.start_recorded = true;
            events.push(self.event(&Step::Started {
                agent: self.config.subject.agent.clone(),
                harness: self.config.subject.harness.clone(),
                purpose: self.config.purpose.clone(),
                offered: self.offered.iter().cloned().collect(),
                budget: self.config.budget,
                skills: self.skills.clone(),
                requested_by: self.config.subject.requested_by.clone(),
                private: self.config.subject.private,
            }));
        }
        let count = u32::try_from(events.len() + 1).unwrap_or(u32::MAX);
        events.push(self.event(&step));
        if self.sink.append(events).await.is_err() {
            self.events_lost = self.events_lost.saturating_add(count);
        }
    }

    /// The checks before a model call, and what it's sent: the run's tools,
    /// and as many output tokens as the budget leaves. Says which limit
    /// stops it first, if one does.
    fn ready_call(
        &mut self,
        capabilities: &[Capability],
        mut request: ChatRequest,
        with_tools: bool,
    ) -> Result<(ChatRequest, RoutePolicy, u64), ModelStop> {
        if let Some(kind) = self.stopped() {
            // A call that offers no tools isn't stopped by the tool-call
            // limit: it's how a run that used its calls up still answers.
            // A round of several calls can pass the limit (a call refused
            // for it marks it hit), and then the last round was refused too,
            // so an investigator's twelve reads ended with no report
            // (2026-12-22). The runtime stopping, or time, still stops it.
            let answers_anyway = kind == BudgetKind::ToolCalls
                && !with_tools
                && !self.stopping()
                && !self.time_left().is_zero();
            if !answers_anyway {
                return Err(ModelStop::Budget(kind));
            }
        }
        let budget = self.config.budget;
        if self.totals.rounds >= budget.max_rounds {
            return Err(ModelStop::Budget(self.mark_hit(BudgetKind::Rounds)));
        }
        request.tools = if with_tools {
            self.tool_specs()
        } else {
            Vec::new()
        };
        let request_bytes: usize = request
            .messages
            .iter()
            .map(|m| {
                m.content.len()
                    + m.tool_calls
                        .iter()
                        .map(|c| c.arguments.len())
                        .sum::<usize>()
            })
            .sum();
        if u64::try_from(request_bytes).unwrap_or(u64::MAX) > budget.max_request_bytes {
            return Err(ModelStop::Budget(self.mark_hit(BudgetKind::RequestSize)));
        }
        let estimate = u64::from(estimate_tokens(&request));
        let tokens_left = budget.max_total_tokens.saturating_sub(self.totals.tokens);
        if estimate >= tokens_left {
            return Err(ModelStop::Budget(self.mark_hit(BudgetKind::Tokens)));
        }
        let output_room = u32::try_from(tokens_left - estimate).unwrap_or(u32::MAX);
        request.max_output_tokens = request.max_output_tokens.min(output_room);
        let policy = RoutePolicy {
            capabilities: capabilities.to_vec(),
            data_class: self.config.data_class,
            purpose: self.config.purpose.clone(),
            budget_usd_micros: Some(
                budget
                    .max_usd_micros
                    .saturating_sub(self.totals.cost_usd_micros),
            ),
            embedding_dimension: None,
            only_model: None,
            role: self.model_role.clone(),
            payer: self.config.subject.payer,
            requested_by: self.config.subject.requested_by.clone(),
        };
        Ok((request, policy, estimate))
    }

    /// Calls a model for the next round. The tools in `request` are replaced
    /// by this run's, and its limits are applied.
    ///
    /// # Errors
    ///
    /// [`ModelStop`] if a budget stops the call or no model answers.
    pub async fn call_model(
        &mut self,
        gateway: &Gateway,
        capabilities: &[Capability],
        request: ChatRequest,
    ) -> Result<Completion, ModelStop> {
        self.call_model_offering(gateway, capabilities, request, true)
            .await
    }

    /// Calls a model offering it no tools, as a choice, a reply to a
    /// schema, or an answer written from results already in hand needs,
    /// with every limit and record [`Session::call_model`] has.
    ///
    /// # Errors
    ///
    /// As [`Session::call_model`].
    pub async fn call_model_without_tools(
        &mut self,
        gateway: &Gateway,
        capabilities: &[Capability],
        request: ChatRequest,
    ) -> Result<Completion, ModelStop> {
        self.call_model_offering(gateway, capabilities, request, false)
            .await
    }

    async fn call_model_offering(
        &mut self,
        gateway: &Gateway,
        capabilities: &[Capability],
        request: ChatRequest,
        with_tools: bool,
    ) -> Result<Completion, ModelStop> {
        let (request, policy, estimate) = self.ready_call(capabilities, request, with_tools)?;
        self.totals.rounds += 1;
        let abandoned = Abandoned::default();
        let begun = Instant::now();
        let call = gateway.chat_counting(&policy, &request, Some(&abandoned));
        let waited = self.within(call).await;
        let duration_ms = u64::try_from(begun.elapsed().as_millis()).unwrap_or(u64::MAX);
        let result = match waited {
            Waited::Done(result) => result,
            cut => {
                let stopped = matches!(cut, Waited::Stopped);
                let why = if stopped {
                    "stopped because the runtime is stopping"
                } else {
                    "timed out against the run's time budget"
                };
                // The call was dropped with the wait, and the day's ledger
                // charged it at its prompt's price; so does the run.
                self.record_model_failure(why.to_owned(), 0, abandoned.charged());
                return Err(ModelStop::Budget(self.mark_hit(Self::cut_short(stopped))));
            }
        };
        match result {
            Ok(completion) => {
                let (input_tokens, output_tokens) =
                    self.record_model_success(&completion, estimate, request.max_output_tokens);
                self.emit(Step::Model {
                    model: Some(completion.model.clone()),
                    reply: Some(event_text(&completion.response.content)),
                    tool_calls: u32::try_from(completion.response.tool_calls.len())
                        .unwrap_or(u32::MAX),
                    cost_usd_micros: completion.cost_usd_micros,
                    error: None,
                    input_tokens,
                    output_tokens,
                    duration_ms,
                    fell_back: fell_back(&completion.failed_attempts, &completion.cooling),
                })
                .await;
                Ok(completion)
            }
            Err(error) => {
                let failed = match &error {
                    GatewayError::Failed(attempts) => attempts.len(),
                    _ => 0,
                };
                // A failed attempt that reached a model may be billed.
                let cost_usd_micros = error.cost_usd_micros();
                self.record_model_failure(bounded(&error.to_string()), failed, cost_usd_micros);
                self.emit(Step::Model {
                    model: None,
                    reply: None,
                    tool_calls: 0,
                    cost_usd_micros,
                    error: Some(bounded(&error.to_string())),
                    input_tokens: 0,
                    output_tokens: 0,
                    duration_ms,
                    fell_back: fell_back_of(&error),
                })
                .await;
                if let GatewayError::NoRoute(no_route) = &error
                    && no_route
                        .rejected
                        .iter()
                        .any(|(_, why)| *why == Rejection::OverRunBudget)
                {
                    return Err(ModelStop::Budget(self.mark_hit(BudgetKind::Spend)));
                }
                Err(ModelStop::Failed(error))
            }
        }
    }

    /// Counts a model's answer against the run, and says its input and
    /// output tokens.
    fn record_model_success(
        &mut self,
        completion: &Completion,
        estimate: u64,
        output: u32,
    ) -> (u64, u64) {
        let usage = completion.response.usage;
        let (input_tokens, output_tokens) = usage.map_or((estimate, u64::from(output)), |usage| {
            (
                u64::from(usage.input_tokens),
                u64::from(usage.output_tokens),
            )
        });
        self.totals.tokens = self
            .totals
            .tokens
            .saturating_add(input_tokens)
            .saturating_add(output_tokens);
        self.totals.cost_usd_micros = self
            .totals
            .cost_usd_micros
            .saturating_add(completion.cost_usd_micros);
        self.model_calls.push(ModelEntry {
            model: Some(completion.model.clone()),
            input_tokens,
            output_tokens,
            tokens_estimated: usage.is_none(),
            cost_usd_micros: completion.cost_usd_micros,
            failed_attempts: u32::try_from(completion.failed_attempts.len()).unwrap_or(u32::MAX),
            detail: failed_first(&completion.failed_attempts),
            finish: Some(completion.response.finish.as_str().to_owned()),
            reasoning_tokens: usage.and_then(|usage| usage.reasoning_tokens.map(u64::from)),
            generation: completion.response.generation.clone(),
        });
        (input_tokens, output_tokens)
    }

    fn record_model_failure(&mut self, detail: String, failed_attempts: usize, cost: u64) {
        self.totals.cost_usd_micros = self.totals.cost_usd_micros.saturating_add(cost);
        self.model_calls.push(ModelEntry {
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            tokens_estimated: false,
            cost_usd_micros: cost,
            failed_attempts: u32::try_from(failed_attempts).unwrap_or(u32::MAX),
            detail: Some(detail),
            finish: None,
            reasoning_tokens: None,
            generation: None,
        });
    }

    /// Whether this run offers the tool named.
    #[must_use]
    pub fn offers(&self, tool: &str) -> bool {
        self.offered.contains(tool)
    }

    /// Makes a call on the harness's own initiative, with every check a
    /// model's call gets. The receipt says the model didn't ask for it.
    /// Returns `None`, and makes no call, if it would leave the model no tool
    /// calls of its own.
    pub async fn dispatch_for_harness(&mut self, call: &ToolCall) -> Option<ToolReply> {
        if self.totals.tool_calls.saturating_add(1) >= self.config.budget.max_tool_calls {
            return None;
        }
        self.by_harness = true;
        let reply = self.dispatch(call).await;
        self.by_harness = false;
        Some(reply)
    }

    /// Handles one tool call. It always returns a reply for the model: a
    /// result, or a structured refusal or failure it can act on.
    pub async fn dispatch(&mut self, call: &ToolCall) -> ToolReply {
        let name = recorded_name(&call.name);
        if let Some(kind) = self.stopped() {
            // Past a budget nothing is recorded, or a storm of calls could
            // make the receipt unbounded.
            self.calls_not_recorded = self.calls_not_recorded.saturating_add(1);
            return Self::reply(
                call,
                CallStatus::Refused,
                refusal_json(
                    RefusalKind::Budget,
                    "the run's budget is used up",
                    &json!({ "budget": kind }),
                ),
            );
        }
        if self.totals.tool_calls >= self.config.budget.max_tool_calls {
            let kind = self.mark_hit(BudgetKind::ToolCalls);
            self.calls_not_recorded = self.calls_not_recorded.saturating_add(1);
            return Self::reply(
                call,
                CallStatus::Refused,
                refusal_json(
                    RefusalKind::Budget,
                    "the run's budget is used up",
                    &json!({ "budget": kind }),
                ),
            );
        }
        self.totals.tool_calls += 1;

        let registry = Arc::clone(&self.registry);
        let checked = self.check_call(&registry, call);
        let (registered, arguments) = match checked {
            Ok(accepted) => accepted,
            Err(refused) => {
                let effect = registry.get(&call.name).map(|r| r.definition.effect);
                return self.refuse(call, name, effect, refused).await;
            }
        };
        let effect = registered.tool.effect_of(&arguments);
        if let Some(refused) = self.guardrail_refusal(&name, &arguments) {
            return self.refuse(call, name, Some(effect), refused).await;
        }
        if effect == crate::Effect::Write {
            if self.totals.writes >= self.config.budget.max_writes {
                let kind = self.mark_hit(BudgetKind::Writes);
                let refused = Refused {
                    kind: RefusalKind::Budget,
                    detail: "the run's write budget is used up".to_owned(),
                    extra: json!({ "budget": kind }),
                    guardrail: None,
                };
                return self.refuse(call, name, Some(effect), refused).await;
            }
            self.totals.writes += 1;
        }
        self.guardrails_saw(&name, &arguments);
        if let Some(probe) = &self.config.probe
            && (effect == crate::Effect::Write || !probe.reads.contains(&name))
        {
            return self.stub(call, name, effect).await;
        }
        self.run_tool(call, name, registered, effect, arguments)
            .await
    }

    /// A probe's call that doesn't run: it's recorded, and the model is told.
    async fn stub(&mut self, call: &ToolCall, name: String, effect: crate::Effect) -> ToolReply {
        // In a probe, a stub stands for the call running.
        self.guardrails_ran(true);
        let index = self.call_index();
        self.tool_calls.push(ToolEntry {
            tool: name.clone(),
            status: CallStatus::Stubbed,
            refusal: None,
            effect: Some(effect),
            truncated: false,
            untrusted: false,
            by_harness: self.by_harness,
            duration_ms: 0,
            cost_usd_micros: 0,
            capability_calls: 0,
            detail: None,
            guardrail: None,
        });
        let content = json!({ "stubbed": true, "detail": STUB_REPLY }).to_string();
        self.emit(Step::Tool {
            index,
            tool: name,
            status: CallStatus::Stubbed,
            refusal: None,
            effect: Some(effect),
            by_harness: self.by_harness,
            arguments: event_text(&call.arguments),
            reply: Some(content.clone()),
            duration_ms: 0,
        })
        .await;
        Self::reply(call, CallStatus::Stubbed, content)
    }

    fn check_call<'r>(
        &self,
        registry: &'r ToolRegistry,
        call: &ToolCall,
    ) -> Result<(&'r Registered, Value), Refused> {
        let registered = registry
            .get(&call.name)
            .filter(|_| self.offered.contains(&call.name))
            .ok_or_else(|| Refused {
                kind: RefusalKind::NotOffered,
                detail: "that tool isn't available in this run".to_owned(),
                extra: json!({ "available": self.offered }),
                guardrail: None,
            })?;
        if call.arguments.len() > MAX_ARGUMENT_BYTES {
            return Err(Refused {
                kind: RefusalKind::ArgumentsTooLarge,
                detail: format!("arguments are limited to {MAX_ARGUMENT_BYTES} bytes"),
                extra: json!({}),
                guardrail: None,
            });
        }
        let arguments = parse_arguments(&call.arguments).map_err(|error| Refused {
            kind: RefusalKind::ArgumentsNotJson,
            detail: error,
            extra: json!({}),
            guardrail: None,
        })?;
        registered
            .input
            .check(&arguments)
            .map_err(|refusal| Refused {
                kind: RefusalKind::ArgumentsInvalid,
                detail: "the arguments don't meet the tool's schema".to_owned(),
                extra: problems_json(&refusal),
                guardrail: None,
            })?;
        Ok((registered, arguments))
    }

    async fn refuse(
        &mut self,
        call: &ToolCall,
        name: String,
        effect: Option<crate::Effect>,
        refused: Refused,
    ) -> ToolReply {
        let detail = bounded(&refused.detail);
        let index = self.call_index();
        self.tool_calls.push(ToolEntry {
            tool: name.clone(),
            status: CallStatus::Refused,
            refusal: Some(refused.kind),
            effect,
            truncated: false,
            untrusted: false,
            by_harness: self.by_harness,
            duration_ms: 0,
            cost_usd_micros: 0,
            capability_calls: 0,
            detail: Some(detail.clone()),
            guardrail: refused.guardrail.clone(),
        });
        self.emit(Step::Tool {
            index,
            tool: name,
            status: CallStatus::Refused,
            refusal: Some(refused.kind),
            effect,
            by_harness: self.by_harness,
            arguments: event_text(&call.arguments),
            reply: Some(detail.clone()),
            duration_ms: 0,
        })
        .await;
        Self::reply(
            call,
            CallStatus::Refused,
            refusal_json(refused.kind, &detail, &refused.extra),
        )
    }

    /// The context a tool call gets: none of it from the model.
    fn tool_context(&self) -> ToolContext {
        ToolContext::new(
            self.config.run,
            self.config.data_class,
            self.config
                .budget
                .max_usd_micros
                .saturating_sub(self.totals.cost_usd_micros),
        )
        .with_tool_calls_left(
            self.config
                .budget
                .max_tool_calls
                .saturating_sub(self.totals.tool_calls),
        )
        .with_time_left_ms(u64::try_from(self.time_left().as_millis()).unwrap_or(u64::MAX))
        .with_probing(self.config.probe.is_some())
        .with_reader(
            protocol::Reader::for_requester(self.config.subject.requested_by.as_deref()),
            self.config
                .subject
                .requested_by
                .as_deref()
                .filter(|_| self.config.subject.private)
                .map(protocol::Reader::of),
        )
        .with_payer(self.config.subject.payer)
    }

    /// How a tool call that was waited for went.
    fn finished(
        &mut self,
        joined: Waited<
            Result<Result<crate::ToolOutput, crate::ToolFailure>, tokio::task::JoinError>,
        >,
        registered: &Registered,
    ) -> Finished {
        match joined {
            Waited::OutOfTime | Waited::Stopped => {
                let stopped = matches!(joined, Waited::Stopped);
                self.mark_hit(Self::cut_short(stopped));
                let why = if stopped {
                    "the runtime is stopping, so the tool was stopped"
                } else {
                    "the tool ran out of time"
                };
                Finished::failed(CallStatus::TimedOut, why.to_owned())
            }
            Waited::Done(Err(_)) => {
                Finished::failed(CallStatus::Failed, "the tool crashed".to_owned())
            }
            Waited::Done(Ok(Err(failure))) => {
                Finished::failed(CallStatus::Failed, bounded(failure.message()))
                    .costing(failure.cost_usd_micros())
                    .using(failure.uses().to_vec())
            }
            Waited::Done(Ok(Ok(output))) => match registered.output.check(&output.value) {
                Ok(()) => Finished::ran(
                    &output.value,
                    output.trust,
                    self.config.max_result_chars,
                    output.cost_usd_micros,
                )
                .using(output.uses),
                Err(refusal) => Finished::failed(
                    CallStatus::Failed,
                    format!(
                        "the tool's result failed its schema: {}",
                        bounded(&refusal.to_string())
                    ),
                )
                .costing(output.cost_usd_micros)
                .using(output.uses),
            },
        }
    }

    async fn run_tool(
        &mut self,
        call: &ToolCall,
        name: String,
        registered: &Registered,
        effect: crate::Effect,
        arguments: Value,
    ) -> ToolReply {
        let begun = Instant::now();
        let waited = if self.config.takes_turns && effect == crate::Effect::Write {
            let turn = Arc::clone(&registered.turn).lock_owned();
            match self.within(turn).await {
                Waited::Done(turn) => Ok(Some(turn)),
                Waited::OutOfTime => Err(false),
                Waited::Stopped => Err(true),
            }
        } else {
            Ok(None)
        };
        let finished = match waited {
            Ok(turn) => {
                // Made after the wait, which came out of the time left.
                let context = self.tool_context();
                let tool = Arc::clone(&registered.tool);
                // A task of its own, so a panicking tool doesn't take the run
                // with it. It holds the turn, so one that's stopped gives it
                // up only once it has really ended.
                let task = tokio::spawn(async move {
                    let _turn = turn;
                    tool.run(arguments, context).await
                });
                let abort = task.abort_handle();
                let joined = self.within(task).await;
                if matches!(joined, Waited::OutOfTime | Waited::Stopped) {
                    abort.abort();
                }
                self.finished(joined, registered)
            }
            Err(stopped) => {
                self.mark_hit(Self::cut_short(stopped));
                let why = if stopped {
                    "the runtime is stopping, so the tool never ran"
                } else {
                    "the time ran out while another job was using the same plugin, so the tool never ran"
                };
                Finished::failed(CallStatus::TimedOut, why.to_owned())
            }
        };
        let duration_ms = millis(begun.elapsed());
        self.guardrails_ran(finished.status == CallStatus::Ran);
        // What it spent counts whether or not it worked, and each call a
        // plugin made through a capability counts as a tool call.
        self.totals.cost_usd_micros = self
            .totals
            .cost_usd_micros
            .saturating_add(finished.cost_usd_micros);
        let capability_calls = u32::try_from(finished.uses.len()).unwrap_or(u32::MAX);
        self.totals.tool_calls = self.totals.tool_calls.saturating_add(capability_calls);
        let index = self.call_index();
        self.tool_calls.push(ToolEntry {
            tool: name.clone(),
            status: finished.status,
            refusal: None,
            effect: Some(effect),
            truncated: finished.truncated,
            untrusted: finished.untrusted,
            by_harness: self.by_harness,
            duration_ms,
            cost_usd_micros: finished.cost_usd_micros,
            capability_calls,
            detail: finished.detail,
            guardrail: None,
        });
        self.emit(Step::Tool {
            index,
            tool: name,
            status: finished.status,
            refusal: None,
            effect: Some(effect),
            by_harness: self.by_harness,
            arguments: event_text(&call.arguments),
            reply: Some(event_text(&finished.content)),
            duration_ms,
        })
        .await;
        for used in &finished.uses {
            self.emit(Step::capability(index, used)).await;
        }
        ToolReply {
            call_id: call.id.clone(),
            content: finished.content,
            status: finished.status,
        }
    }

    fn call_index(&self) -> u32 {
        u32::try_from(self.tool_calls.len()).unwrap_or(u32::MAX)
    }

    fn reply(call: &ToolCall, status: CallStatus, content: String) -> ToolReply {
        ToolReply {
            call_id: call.id.clone(),
            content,
            status,
        }
    }

    /// Ends the run and writes its receipt. A claim the record contradicts is
    /// corrected: a run that hit a budget says so whatever was claimed, and
    /// no run counts as answered unless a model answered. One exception: a
    /// run whose tool calls ran out and that then answered, in the round
    /// that offers no tools, answered; `budget_hit` still names the limit.
    pub async fn finish(mut self, claimed: Outcome) -> Receipt {
        let any_answer = self.model_calls.iter().any(|entry| entry.model.is_some());
        let outcome = match (self.hit, claimed) {
            (Some(BudgetKind::ToolCalls), Outcome::Answered) if any_answer => Outcome::Answered,
            (Some(_), _) => Outcome::BudgetHit,
            (None, Outcome::BudgetHit | Outcome::Answered) if !any_answer => Outcome::ModelFailed,
            (None, Outcome::BudgetHit) => Outcome::Answered,
            (None, claimed) => claimed,
        };
        self.totals.duration_ms = millis(self.started.elapsed());
        let mut guardrails_unmet: Vec<String> = self
            .guardrails
            .iter()
            .filter(|enforced| enforced.rule.required && !enforced.ran)
            .map(|enforced| enforced.rule.name.clone())
            .collect();
        guardrails_unmet.append(&mut self.claims_unmet);
        self.emit(Step::Ended {
            outcome,
            budget_hit: self.hit,
            cost_usd_micros: self.totals.cost_usd_micros,
        })
        .await;
        Receipt {
            run: self.config.run.to_string(),
            outcome,
            budget_hit: self.hit,
            answer_cut_off: self.answer_cut_off,
            model_calls: self.model_calls,
            tool_calls: self.tool_calls,
            calls_not_recorded: self.calls_not_recorded,
            events_lost: self.events_lost,
            totals: self.totals,
            guardrails_unmet,
        }
    }
}

fn refusal_json(kind: RefusalKind, detail: &str, extra: &Value) -> String {
    json!({ "status": "refused", "kind": kind, "detail": detail, "info": extra }).to_string()
}

/// How a wait for a model or tool call ended.
enum Waited<T> {
    Done(T),
    OutOfTime,
    Stopped,
}

/// How a started tool call went.
struct Finished {
    status: CallStatus,
    content: String,
    truncated: bool,
    untrusted: bool,
    cost_usd_micros: u64,
    uses: Vec<CapabilityUse>,
    detail: Option<String>,
}

impl Finished {
    fn failed(status: CallStatus, detail: String) -> Self {
        Self {
            status,
            content: json!({ "status": "failed", "detail": detail }).to_string(),
            truncated: false,
            untrusted: false,
            cost_usd_micros: 0,
            uses: Vec::new(),
            detail: Some(detail),
        }
    }

    /// The same outcome, with what the call spent.
    const fn costing(mut self, cost_usd_micros: u64) -> Self {
        self.cost_usd_micros = cost_usd_micros;
        self
    }

    /// The same outcome, with the capability calls it made.
    fn using(mut self, uses: Vec<CapabilityUse>) -> Self {
        self.uses = uses;
        self
    }

    fn ran(value: &Value, trust: Trust, max_chars: usize, cost_usd_micros: u64) -> Self {
        let untrusted = trust == Trust::Untrusted;
        let rendered = value.to_string();
        let total = rendered.chars().count();
        let truncated = total > max_chars;
        let content = if truncated {
            let cut: String = rendered.chars().take(max_chars).collect();
            json!({
                "status": "ok",
                "untrusted": untrusted,
                "truncated": true,
                "shown_chars": max_chars,
                "total_chars": total,
                "partial_result": cut,
            })
        } else {
            json!({ "status": "ok", "untrusted": untrusted, "result": value })
        };
        Self {
            status: CallStatus::Ran,
            content: content.to_string(),
            truncated,
            untrusted,
            cost_usd_micros,
            uses: Vec::new(),
            detail: None,
        }
    }
}

/// The models a call passed over, as the trajectory lists them.
fn fell_back(failed: &[model::FailedAttempt], cooling: &[String]) -> Vec<FellBack> {
    cooling
        .iter()
        .map(|name| FellBack {
            model: bounded(name),
            reason: "cooling".to_owned(),
        })
        .chain(failed.iter().map(|attempt| FellBack {
            model: bounded(&attempt.model),
            reason: attempt.error.kind().to_owned(),
        }))
        .take(32)
        .collect()
}

/// Likewise for a call no model answered.
fn fell_back_of(error: &GatewayError) -> Vec<FellBack> {
    match error {
        GatewayError::Failed(attempts) => fell_back(attempts, &[]),
        GatewayError::NoRoute(no_route) => {
            let cooling: Vec<String> = no_route
                .rejected
                .iter()
                .filter(|(_, why)| matches!(why, Rejection::Cooling { .. }))
                .map(|(name, _)| name.clone())
                .collect();
            fell_back(&[], &cooling)
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests;
