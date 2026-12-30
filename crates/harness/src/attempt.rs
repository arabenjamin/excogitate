//! One improvement attempt: probe the agent as it is, have the editor write
//! candidates, probe them, have the composer compare the runs, and check what
//! it cites. The attempt records everything, including what the code refused.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use dispatch::{Guardrail, Trajectory, read_trajectory};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use workflow::{Agent, Engine, ProbeRun, Skill, Workflow};

use crate::cite::Cite;
use crate::flow::{
    StepEdit, Target, apply_edits, check_edited_reads, check_workflow_edit, merge_edits,
};
use crate::guard::check_harness;
use crate::lesson::lessons_for;
use crate::render::Rendered;
use crate::roles::{Brief, ComposerReply, Decision, Draft, Effect, Judges, Verdict, listed};

/// How many steps of a probe are read back for the judges.
pub(crate) const MAX_STEPS: usize = 512;
/// The most problems an attempt keeps.
const MAX_PROBLEMS: usize = 32;

/// The longest task an agent is improved on.
/// The longest task: a one-call agent's whole context, as its run kept it.
const MAX_TASK_CHARS: usize = 200_000;

/// What to improve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
// What `check` refuses, said in the schema too: a workflow is improved on
// inputs and never routed; an agent on a task that says something, and
// never on inputs.
#[schemars(extend("allOf" = [{
    "if": {
        "properties": { "target": { "const": "workflow" } },
        "required": ["target"]
    },
    "then": {
        "required": ["inputs"],
        "properties": {
            "inputs": { "type": "object" },
            "routed": { "const": false },
            "task": { "maxLength": 0 }
        }
    },
    "else": {
        "required": ["task"],
        "properties": { "task": { "pattern": "\\S" }, "inputs": false }
    }
}]))]
pub struct Request {
    /// The agent, or the workflow when `target` is `workflow`.
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[a-z0-9_-]{1,64}$"))]
    pub agent: String,
    /// For an agent: a task to run it on, such as one a real run got wrong.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(length(max = 200_000))]
    pub task: String,
    /// For a workflow: the inputs to run it on, checked against its inputs
    /// schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-extension" = "checked against the workflow's inputs schema"))]
    pub inputs: Option<serde_json::Map<String, Value>>,
    /// What to improve: an agent unless it says otherwise.
    #[serde(default, skip_serializing_if = "Target::is_agent")]
    pub target: Target,
    /// True to probe the agent as the routed chat runs it, as a profile or
    /// the writer, rather than as a conversation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub routed: bool,

    /// What went wrong, if someone said.
    #[schemars(length(max = 2000))]
    pub why: Option<String>,
}

impl Request {
    /// Why it can't be run, if it can't: an agent needs a task and a
    /// workflow its inputs, never the other.
    ///
    /// # Errors
    ///
    /// What's wrong, in a sentence.
    pub fn check(&self) -> Result<(), String> {
        if self.routed && self.target != Target::Agent {
            return Err("only an agent is probed routed; a workflow runs as itself".to_owned());
        }
        match self.target {
            Target::Agent if self.inputs.is_some() => {
                Err("an agent is improved on a task; inputs are for a workflow".to_owned())
            }
            Target::Agent if self.task.trim().is_empty() => {
                Err("an agent is improved on a task: give one".to_owned())
            }
            Target::Agent if self.task.chars().count() > MAX_TASK_CHARS => {
                Err(format!("a task is at most {MAX_TASK_CHARS} characters"))
            }
            Target::Workflow if !self.task.is_empty() => {
                Err("a workflow is improved on its inputs; a task is for an agent".to_owned())
            }
            Target::Workflow if self.inputs.is_none() => {
                Err("a workflow is improved on inputs to run it on: give them".to_owned())
            }
            _ => Ok(()),
        }
    }

    /// What it's tested on, as the judges and the leak checks read it: the
    /// task, or a workflow's inputs as JSON.
    #[must_use]
    pub fn task_text(&self) -> String {
        self.inputs.as_ref().map_or_else(
            || self.task.clone(),
            |inputs| Value::Object(inputs.clone()).to_string(),
        )
    }

    /// A workflow's inputs. A request recorded before `inputs` existed held
    /// them in `task`, as JSON.
    #[must_use]
    pub fn workflow_inputs(&self) -> Option<Value> {
        match &self.inputs {
            Some(inputs) => Some(Value::Object(inputs.clone())),
            None => serde_json::from_str::<Value>(&self.task)
                .ok()
                .filter(Value::is_object),
        }
    }
}

/// How the loop runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The read tools a probe really runs.
    pub reads: BTreeSet<String>,
    /// What the judges may spend on one attempt, in millionths of a dollar.
    pub judge_usd_micros: u64,
}

/// What a candidate is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// How the agent works.
    Invariant,
    /// What it knows.
    Domain,
    /// Two candidates combined.
    Merged,
}

/// A probe, in brief. Its trajectory has the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Probed {
    /// The run. For a workflow, its first step's.
    #[schemars(length(max = 36))]
    pub run: String,
    /// For a workflow, each step's run, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 64), inner(length(max = 36)))]
    pub runs: Vec<String>,
    /// The harness it ran under.
    #[schemars(length(max = 64))]
    pub harness: String,
    /// How it ended.
    #[schemars(length(max = 32))]
    pub outcome: Option<String>,
    /// Its calls line.
    #[schemars(length(max = 4200))]
    pub calls: String,
}

/// One candidate and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    /// Its run label.
    #[schemars(length(max = 4))]
    pub label: String,
    /// What it is.
    pub kind: Kind,
    /// Its instructions.
    #[schemars(length(max = 16_000))]
    pub system_prompt: String,
    /// Its skills, all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16))]
    pub skills: Vec<Skill>,
    /// Its guardrails, all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16))]
    pub guardrails: Vec<Guardrail>,
    /// For a workflow, its step edits. Its instructions are empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 32))]
    pub steps: Vec<StepEdit>,
    /// What changed, as the editor put it.
    #[schemars(length(max = 1000))]
    pub change: String,
    /// The editor's evidence that held.
    #[schemars(length(max = 8))]
    pub cites: Vec<Cite>,
    /// The editor's citations that didn't hold, and why. They count for
    /// nothing.
    #[serde(default)]
    #[schemars(length(max = 8), inner(length(max = 2048)))]
    pub dropped: Vec<String>,
    /// Why it wasn't tried, if it wasn't.
    #[schemars(length(max = 2048))]
    pub refused: Option<String>,
    /// Its probe, if it was tried.
    pub probe: Option<Probed>,
}

/// A verdict and whether its evidence held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Checked {
    /// What the composer said.
    pub verdict: Verdict,
    /// Why the evidence didn't hold, if it didn't. Such a verdict counts for
    /// nothing.
    #[schemars(length(max = 2048))]
    pub refused: Option<String>,
    /// Set when the code overrode the verdict, such as a run that ended worse
    /// than the reference whatever the composer said.
    pub overridden: Option<Effect>,
}

/// How an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
// Inline, so the store can see it's a string it can filter on.
#[schemars(inline)]
pub enum Status {
    /// The evidence supports no change.
    Kept,
    /// The evidence supports a change.
    Supported,
    /// The loop couldn't finish.
    Failed,
}

/// One attempt to improve an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    /// What was asked.
    pub request: Request,
    /// When it started.
    pub started_at: DateTime<Utc>,
    /// When it ended.
    pub finished_at: DateTime<Utc>,
    /// The agent's harness when it started.
    #[schemars(length(max = 64))]
    pub base_harness: Option<String>,
    /// The agent as it is, on the task.
    pub reference: Option<Probed>,
    /// What the editor proposed.
    #[schemars(length(max = 3))]
    pub candidates: Vec<Candidate>,
    /// What the composer found, checked.
    #[schemars(length(max = 8))]
    pub verdicts: Vec<Checked>,
    /// What the composer decided.
    pub decision: Option<Decision>,
    /// Why, as the composer put it.
    #[schemars(length(max = 1000))]
    pub reason: Option<String>,
    /// How it ended.
    pub status: Status,
    /// The candidate the evidence supports, for `supported`.
    #[schemars(length(max = 4))]
    pub chosen: Option<String>,
    /// What the code refused or what went wrong, in order.
    #[schemars(length(max = 32), inner(length(max = 2048)))]
    pub problems: Vec<String>,
    /// What the attempt cost: its probes and its judges.
    pub cost_usd_micros: u64,
    /// The model the composer ran on. Only a model that passed its known-answer
    /// test may have its decisions adopted.
    #[schemars(length(max = 256))]
    pub composer_model: Option<String>,
    /// What became of a supported edit, once the system looked at adopting it.
    pub adoption: Option<Adoption>,
    /// The changes whose lessons the editor was shown.
    #[serde(default)]
    #[schemars(length(max = 3), inner(length(max = 36)))]
    pub lessons_shown: Vec<String>,
    /// The supported candidate replayed on other recent tasks, before it's
    /// adopted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<Replay>,
}

/// The most recent tasks a supported candidate is replayed on.
pub const MAX_REPLAYS: usize = 8;

/// A supported candidate replayed on other recent tasks of the same agent,
/// the agent as it is (`R`) against the candidate (`A`) on each, so an edit
/// that fixes one task and breaks others isn't adopted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Replay {
    /// Each task, in the order it was replayed.
    #[schemars(length(max = MAX_REPLAYS))]
    pub tasks: Vec<Replayed>,
    /// True if the candidate did worse on one.
    pub regressed: bool,
    /// True if every task got a checked verdict. Adoption needs it.
    pub finished: bool,
}

impl Replay {
    /// Why the replay stops adoption, if it does.
    #[must_use]
    pub fn blocks(&self) -> Option<String> {
        if self.regressed {
            return Some(format!(
                "replayed on {} other recent task(s), the candidate did worse on one",
                self.tasks.len()
            ));
        }
        (!self.finished).then(|| {
            "the replay on other recent tasks didn't finish, so nothing vouches for the edit \
             beyond the one task"
                .to_owned()
        })
    }
}

/// One task of a replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Replayed {
    /// The task.
    #[schemars(length(max = 200_000))]
    pub task: String,
    /// The agent as it is, on the task.
    pub reference: Option<Probed>,
    /// The candidate, on the task.
    pub candidate: Option<Probed>,
    /// The composer's verdict on the candidate, checked.
    pub verdict: Option<Checked>,
    /// What stopped it, if something did.
    #[schemars(length(max = 2048))]
    pub problem: Option<String>,
}

/// Whether a supported edit was adopted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Adoption {
    /// True if the agent's file was changed.
    pub adopted: bool,
    /// The change, if there is one.
    #[schemars(length(max = 36))]
    pub change_id: Option<String>,
    /// Why, in a sentence.
    #[schemars(length(max = 2048))]
    pub reason: String,
}

impl Candidate {
    fn drafted(label: &str, kind: Kind, draft: Draft, agent: &Agent) -> Self {
        Self {
            system_prompt: if says_unchanged(&draft.system_prompt) {
                agent.system_prompt.clone()
            } else {
                draft.system_prompt
            },
            skills: draft.skills.unwrap_or_else(|| agent.skills.clone()),
            guardrails: draft.guardrails.unwrap_or_else(|| agent.guardrails.clone()),
            ..Self::empty(label, kind, draft.change, draft.cites)
        }
    }

    /// A candidate with nothing in it yet.
    pub(crate) fn empty(label: &str, kind: Kind, change: String, cites: Vec<Cite>) -> Self {
        Self {
            label: label.to_owned(),
            kind,
            system_prompt: String::new(),
            skills: Vec::new(),
            guardrails: Vec::new(),
            steps: Vec::new(),
            change,
            cites,
            dropped: Vec::new(),
            refused: None,
            probe: None,
        }
    }

    /// The agent as this candidate would have it.
    #[must_use]
    pub fn agent(&self, base: &Agent) -> Agent {
        Agent {
            system_prompt: self.system_prompt.clone(),
            skills: self.skills.clone(),
            guardrails: self.guardrails.clone(),
            ..base.clone()
        }
    }

    /// The workflow as this candidate would have it.
    ///
    /// # Errors
    ///
    /// Why one of its edits can't be made, as [`apply_edits`] says.
    pub fn workflow(&self, base: &Workflow, reads: &BTreeSet<String>) -> Result<Workflow, String> {
        apply_edits(base, &self.steps, reads)
    }

    /// Whether it's the agent or workflow as it is.
    fn changes_nothing(&self, base: &Base) -> bool {
        match base {
            Base::Agent(agent) => {
                self.system_prompt.trim() == agent.system_prompt.trim()
                    && self.skills == agent.skills
                    && self.guardrails == agent.guardrails
            }
            Base::Workflow {
                workflow, reads, ..
            } => self.steps.is_empty() || self.workflow(workflow, reads).as_ref() == Ok(workflow),
        }
    }

    /// The candidate as a judge reads it.
    fn shown(&self) -> String {
        if !self.steps.is_empty() {
            return format!("STEP EDITS:\n{}", listed(&self.steps));
        }
        format!(
            "INSTRUCTIONS:\n{}\nSKILLS:\n{}\nGUARDRAILS:\n{}",
            self.system_prompt,
            listed(&self.skills),
            listed(&self.guardrails)
        )
    }
}

/// Why a candidate that is the agent or workflow as it is isn't tried.
const CHANGES_NOTHING: &str = "it changes nothing";

/// Whether an editor wrote a word for the current instructions in place of
/// them, as some do. Taken as written, it would be the agent's whole prompt.
fn says_unchanged(text: &str) -> bool {
    let word = text
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    matches!(word.as_str(), "keep" | "unchanged" | "same" | "no change")
}

/// `first`'s items, then those of `second` with a name not taken.
fn union<T: Clone>(first: &[T], second: &[T], name: impl Fn(&T) -> &str) -> Vec<T> {
    let mut all = first.to_vec();
    for item in second {
        if !all.iter().any(|kept| name(kept) == name(item)) {
            all.push(item.clone());
        }
    }
    all
}

/// What an attempt improves, as it was when the attempt began.
#[derive(Debug, Clone)]
pub(crate) enum Base {
    /// An agent.
    Agent(Agent),
    /// A workflow, the inputs it's tried on, and the tools that only read.
    Workflow {
        workflow: Workflow,
        inputs: Value,
        reads: BTreeSet<String>,
    },
}

impl Attempt {
    /// Why the code refused each candidate, for the editor to put right. None if there's nothing for it to: they
    /// changed nothing, or passed and then couldn't be run.
    pub(crate) fn refused(&mut self) -> Option<String> {
        let refused: Vec<String> = self
            .candidates
            .iter()
            .filter_map(|c| Some((c, c.refused.as_deref()?)))
            .filter(|(_, why)| *why != CHANGES_NOTHING)
            .map(|(c, why)| format!("{}: {why}", c.label))
            .collect();
        if refused.is_empty() || self.candidates.iter().any(|c| c.refused.is_none()) {
            return None;
        }
        let refused = refused.join("\n");
        self.problem(format!(
            "the editor's first answer couldn't be tried, so it was asked again: {refused}"
        ));
        Some(refused)
    }

    /// An attempt stopped before it could finish, such as by its time
    /// limit, so that it's kept all the same.
    #[must_use]
    pub fn stopped(request: Request, started_at: DateTime<Utc>, why: &str) -> Self {
        let mut attempt = Self::begun(request);
        attempt.started_at = started_at;
        attempt.problem(why);
        attempt.end(Status::Failed)
    }

    pub(crate) fn begun(request: Request) -> Self {
        Self {
            request,
            started_at: Utc::now(),
            finished_at: Utc::now(),
            base_harness: None,
            reference: None,
            candidates: Vec::new(),
            verdicts: Vec::new(),
            decision: None,
            reason: None,
            status: Status::Failed,
            chosen: None,
            problems: Vec::new(),
            cost_usd_micros: 0,
            composer_model: None,
            adoption: None,
            lessons_shown: Vec::new(),
            replay: None,
        }
    }

    /// The supported candidate, if there is one.
    #[must_use]
    pub fn supported(&self) -> Option<&Candidate> {
        let chosen = self.chosen.as_ref()?;
        (self.status == Status::Supported)
            .then(|| self.candidates.iter().find(|c| c.label == *chosen))
            .flatten()
    }

    pub(crate) fn problem(&mut self, text: impl Into<String>) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(schema::bounded(&text.into()));
        }
    }

    pub(crate) fn spend(&mut self, cost: u64) {
        self.cost_usd_micros = self.cost_usd_micros.saturating_add(cost);
    }

    pub(crate) fn end(mut self, status: Status) -> Self {
        self.status = status;
        self.finished_at = Utc::now();
        self
    }
}

/// Runs the routed chat as a probe: the route as it is, with one profile or
/// the writer swapped for a candidate, writes stubbed.
#[async_trait::async_trait]
pub trait RouteProbe: Send + Sync + std::fmt::Debug {
    /// Runs the route on `task` with `agent` in `name`'s place.
    ///
    /// # Errors
    ///
    /// Why it couldn't run, such as `name` being neither a profile of the
    /// route nor its writer.
    async fn probe_routed(&self, name: &str, agent: &Agent, task: &str)
    -> Result<ProbeRun, String>;

    /// What `name` does in the route, for the judges, or why it has no part
    /// in it.
    ///
    /// # Errors
    ///
    /// `name` is neither a profile of the route nor its writer.
    async fn part_of(&self, name: &str) -> Result<&'static str, String>;
}

/// What a profile does in the route, for the judges.
pub const PROFILE_PART: &str = "This agent is a profile of the routed chat, not a conversation. \
     The route picks it by its description, picks one of its tools, and uses its instructions \
     only to fill that tool's arguments. Its runs here are routed chats: judge the arguments \
     it filled and what they found.";
/// What the writer does in the route, for the judges.
pub const WRITER_PART: &str = "This agent is the writer of the routed chat, not a conversation. \
     It has no tools: it writes the answer from the results the profiles found. Its runs here \
     are routed chats: judge the answer against those results.";

/// The agent as it is and the candidate, for a replay.
struct Pair<'a> {
    name: &'a str,
    base: &'a Agent,
    edit: Agent,
    shown: String,
    part: Option<&'static str>,
}

/// What the loop runs with.
#[derive(Debug, Clone)]
pub struct Loop<'a> {
    /// Runs the probes.
    pub engine: &'a Engine,
    /// Runs routed probes, when the runtime has a route.
    pub router: Option<&'a dyn RouteProbe>,
    /// The editor and composer.
    pub judges: Judges<'a>,
    /// How it runs.
    pub settings: &'a Settings,
}

fn rank(outcome: Option<&str>) -> u8 {
    u8::from(matches!(outcome, Some("answered" | "completed")))
}

impl Loop<'_> {
    async fn probe(
        &self,
        name: &str,
        agent: &Agent,
        task: &str,
        attempt: &mut Attempt,
    ) -> Option<(ProbeRun, Trajectory)> {
        let probed = if attempt.request.routed {
            match self.router {
                Some(router) => router.probe_routed(name, agent, task).await,
                None => Err("there's no route to probe".to_owned()),
            }
        } else {
            self.engine
                .probe_agent(name, agent, task, self.settings.reads.clone())
                .await
        };
        let probed = match probed {
            Ok(probed) => probed,
            Err(why) => {
                attempt.problem(format!("a probe couldn't run: {why}"));
                return None;
            }
        };
        attempt.spend(probed.receipt.totals.cost_usd_micros);
        let run = probed.run.parse().ok()?;
        if let Ok(Some(trajectory)) =
            read_trajectory(self.engine.sink.as_ref(), run, MAX_STEPS).await
        {
            // A judge is never shown a private run. A probe is never one, so
            // this is a check that it stays so, and a refusal if it doesn't.
            if trajectory.private {
                attempt.problem("a probe's run was private, so no judge may read it");
                return None;
            }
            return Some((probed, trajectory));
        }
        attempt.problem("a probe's trajectory couldn't be read");
        None
    }

    /// Replays the attempt's supported candidate on `tasks`, other recent
    /// tasks of the same agent, and keeps what it found on the attempt. Each
    /// task is probed with the agent as it is and with the candidate, and
    /// the composer's verdict on the candidate is checked as in the attempt.
    /// It stops at the first regression, and at anything that leaves a task
    /// without a checked verdict.
    pub async fn replay(&self, attempt: &mut Attempt, tasks: &[String]) {
        let Some(chosen) = attempt.supported().cloned() else {
            return;
        };
        let name = attempt.request.agent.clone();
        let base = match self.engine.agent(&name).await {
            Ok(Some(agent)) => agent,
            Ok(None) => {
                attempt.problem(format!("the replay: there is no agent {name}"));
                return;
            }
            Err(error) => {
                attempt.problem(format!("the replay: {error}"));
                return;
            }
        };
        let part = match (attempt.request.routed, self.router) {
            (true, Some(router)) => router.part_of(&name).await.ok(),
            _ => None,
        };
        let pair = Pair {
            name: &name,
            base: &base,
            edit: chosen.agent(&base),
            shown: chosen.shown(),
            part,
        };
        let mut replay = Replay {
            tasks: Vec::new(),
            regressed: false,
            finished: true,
        };
        for task in tasks.iter().take(MAX_REPLAYS) {
            let one = self.replay_one(attempt, &pair, task).await;
            match &one.verdict {
                Some(Checked {
                    overridden: Some(Effect::Regressed),
                    ..
                }) => replay.regressed = true,
                Some(Checked {
                    verdict,
                    refused: None,
                    ..
                }) if one.problem.is_none() => {
                    replay.regressed |= verdict.effect == Effect::Regressed;
                }
                _ => replay.finished = false,
            }
            let stop = replay.regressed || !replay.finished;
            replay.tasks.push(one);
            if stop {
                break;
            }
        }
        attempt.replay = Some(replay);
    }

    /// One task of a replay: both probes, then the composer's checked
    /// verdict on the candidate.
    async fn replay_one(&self, attempt: &mut Attempt, pair: &Pair<'_>, task: &str) -> Replayed {
        let mut one = Replayed {
            task: task.chars().take(MAX_TASK_CHARS).collect(),
            reference: None,
            candidate: None,
            verdict: None,
            problem: None,
        };
        let Some((as_is, as_is_run)) = self.probe(pair.name, pair.base, task, attempt).await else {
            one.problem = Some("the agent's probe couldn't run".to_owned());
            return one;
        };
        let Some((edited, edited_run)) = self.probe(pair.name, &pair.edit, task, attempt).await
        else {
            one.problem = Some("the candidate's probe couldn't run".to_owned());
            return one;
        };
        let r = Rendered::new("R", &as_is_run);
        let a = Rendered::new("A", &edited_run);
        one.reference = Some(summary(&as_is, &r));
        one.candidate = Some(summary(&edited, &a));
        let brief = Brief {
            target: Target::Agent,
            instructions: &pair.base.system_prompt,
            tools: &pair.base.tools,
            skills: &pair.base.skills,
            guardrails: &pair.base.guardrails,
            task,
            why: Some(
                "A replay: this is another recent task of the same agent. Judge only whether \
                 candidate A does worse than the agent as it is (R) here.",
            ),
            lessons: &[],
            part: pair.part,
        };
        let money = self.judge_money(attempt);
        let judged = match self
            .judges
            .compose(&brief, &[&r, &a], &[("A", &pair.shown)], money)
            .await
        {
            Ok(judged) => judged,
            Err(error) => {
                attempt.spend(error.cost_usd_micros());
                one.problem = Some(format!("the composer: {error}"));
                return one;
            }
        };
        attempt.spend(judged.cost_usd_micros);
        one.verdict = judged
            .value
            .verdicts
            .into_iter()
            .find(|verdict| verdict.candidate == "A")
            .map(|verdict| {
                let refused = verdict.cite.check(&[&r, &a]).err();
                let worse = rank(a.outcome.as_deref()) < rank(r.outcome.as_deref());
                let overridden =
                    (worse && verdict.effect != Effect::Regressed).then_some(Effect::Regressed);
                Checked {
                    verdict,
                    refused,
                    overridden,
                }
            });
        if one.verdict.is_none() {
            one.problem = Some("the composer gave no verdict on the candidate".to_owned());
        }
        one
    }

    pub(crate) fn judge_money(&self, attempt: &Attempt) -> u64 {
        self.settings
            .judge_usd_micros
            .saturating_sub(attempt.cost_usd_micros)
    }

    /// Whether the run the attempt learns from spent all an attempt may, so
    /// no judge can be paid. Said on the attempt: without it, every model is
    /// refused for reasons that aren't the cause.
    pub(crate) fn nothing_left(&self, attempt: &mut Attempt) -> bool {
        let most = self.settings.judge_usd_micros;
        let spent = most > 0 && self.judge_money(attempt) == 0;
        if spent {
            attempt.problem(format!(
                "the run it learns from cost {} millionths of a dollar and an attempt may \
                 spend {most}, so no judge was asked",
                attempt.cost_usd_micros
            ));
        }
        spent
    }

    /// Runs one attempt. It always returns one, and a failure says why.
    pub async fn improve(&self, request: Request) -> Attempt {
        match request.target {
            Target::Agent => self.improve_agent(request).await,
            Target::Workflow => self.improve_workflow(request).await,
        }
    }

    async fn improve_agent(&self, request: Request) -> Attempt {
        let mut attempt = Attempt::begun(request.clone());
        let agent = match self.engine.agent(&request.agent).await {
            Ok(Some(agent)) => agent,
            Ok(None) => {
                attempt.problem(format!("there is no agent {}", request.agent));
                return attempt.end(Status::Failed);
            }
            Err(error) => {
                attempt.problem(error.to_string());
                return attempt.end(Status::Failed);
            }
        };
        attempt.base_harness = Some(self.engine.agent_harness(&agent));
        let part = if request.routed {
            let found = match self.router {
                Some(router) => router.part_of(&request.agent).await,
                None => Err("there's no route to probe".to_owned()),
            };
            match found {
                Ok(part) => Some(part),
                Err(why) => {
                    attempt.problem(why);
                    return attempt.end(Status::Failed);
                }
            }
        } else {
            None
        };
        let Some((probed, trajectory)) = self
            .probe(&request.agent, &agent, &request.task, &mut attempt)
            .await
        else {
            return attempt.end(Status::Failed);
        };
        let reference = Rendered::new("R", &trajectory);
        attempt.reference = Some(summary(&probed, &reference));
        let lessons = self.lessons(&mut attempt).await;
        let brief = Brief {
            target: Target::Agent,
            instructions: &agent.system_prompt,
            tools: &agent.tools,
            skills: &agent.skills,
            guardrails: &agent.guardrails,
            task: &request.task,
            why: request.why.as_deref(),
            lessons: &lessons,
            part,
        };
        if self.nothing_left(&mut attempt) {
            return attempt.end(Status::Failed);
        }
        let base = Base::Agent(agent.clone());
        let mut wrong: Option<String> = None;
        let runs = loop {
            let money = self.judge_money(&attempt);
            let edited = match self
                .judges
                .edit(&brief, &reference, wrong.as_deref(), money)
                .await
            {
                Ok(edited) => edited,
                Err(error) => {
                    attempt.spend(error.cost_usd_micros());
                    attempt.problem(format!("the editor: {error}"));
                    // Asked again, its first answer still stands as refused.
                    return attempt.end(if wrong.is_some() {
                        Status::Kept
                    } else {
                        Status::Failed
                    });
                }
            };
            attempt.spend(edited.cost_usd_micros);
            attempt.candidates.clear();
            let candidates = [
                Candidate::drafted("A", Kind::Invariant, edited.value.invariant, &agent),
                Candidate::drafted("B", Kind::Domain, edited.value.domain, &agent),
            ];
            let runs = self
                .try_all(&mut attempt, &base, candidates, reference.clone())
                .await;
            if runs.len() > 1 || wrong.is_some() {
                break runs;
            }
            wrong = attempt.refused();
            if wrong.is_none() {
                break runs;
            }
        };
        if runs.len() == 1 {
            attempt.problem("no candidate could be tried");
            return attempt.end(Status::Kept);
        }
        self.decide(attempt, &base, &brief, runs).await
    }

    /// The lessons that fit the attempt, as text, with which were shown
    /// kept on it. Looked up for this task, never carried over.
    pub(crate) async fn lessons(&self, attempt: &mut Attempt) -> Vec<String> {
        let request = &attempt.request;
        let found = lessons_for(
            self.engine.store.as_ref(),
            request.target,
            &request.agent,
            &request.task_text(),
            request.why.as_deref(),
        )
        .await;
        attempt.lessons_shown = found.iter().map(|(change, _)| change.clone()).collect();
        found.into_iter().map(|(_, text)| text).collect()
    }

    /// Checks and probes each candidate, keeping them on the attempt.
    /// Returns the runs to compare, the reference first.
    pub(crate) async fn try_all(
        &self,
        attempt: &mut Attempt,
        base: &Base,
        candidates: [Candidate; 2],
        reference: Rendered,
    ) -> Vec<Rendered> {
        let mut runs = vec![reference.clone()];
        let task = attempt.request.task_text();
        for mut candidate in candidates {
            candidate.refused = self
                .refusal(
                    &mut candidate,
                    base,
                    &task,
                    &reference,
                    attempt.request.routed,
                )
                .await;
            if candidate.refused.is_none()
                && let Some((probed, rendered)) =
                    self.try_candidate(base, &candidate, attempt).await
            {
                candidate.probe = Some(probed);
                runs.push(rendered);
            }
            attempt.candidates.push(candidate);
        }
        runs
    }

    /// Probes a candidate that passed its checks.
    async fn try_candidate(
        &self,
        base: &Base,
        candidate: &Candidate,
        attempt: &mut Attempt,
    ) -> Option<(Probed, Rendered)> {
        let Request {
            agent: name, task, ..
        } = attempt.request.clone();
        match base {
            Base::Agent(agent) => {
                let edit = candidate.agent(agent);
                let (probed, trajectory) = self.probe(&name, &edit, &task, attempt).await?;
                let rendered = Rendered::new(&candidate.label, &trajectory);
                Some((summary(&probed, &rendered), rendered))
            }
            Base::Workflow {
                workflow,
                inputs,
                reads,
            } => {
                let edited = match candidate.workflow(workflow, reads) {
                    Ok(edited) => edited,
                    Err(why) => {
                        attempt.problem(why);
                        return None;
                    }
                };
                self.probe_flow(&name, &edited, inputs, &candidate.label, attempt)
                    .await
            }
        }
    }

    /// Why a candidate can't be run, if it can't: it breaks a rule on what
    /// an edit may do, or wouldn't pass the checks a definition does.
    async fn unusable(
        &self,
        base: &Base,
        candidate: &Candidate,
        task: &str,
        routed: bool,
    ) -> Option<String> {
        match base {
            Base::Agent(agent) => {
                let edit = candidate.agent(agent);
                if routed && edit.guardrails != agent.guardrails {
                    // An agent with a guardrail can't be a profile: adopted,
                    // the edit would drop it from the route.
                    return Some("an agent the route runs takes no new guardrails".to_owned());
                }
                check_harness(&edit, agent, task)
                    .and_then(|()| self.engine.check_candidate(&edit))
                    .err()
            }
            Base::Workflow {
                workflow, reads, ..
            } => {
                let edited = match candidate.workflow(workflow, reads) {
                    Ok(edited) => edited,
                    Err(why) => return Some(why),
                };
                if let Err(why) = check_workflow_edit(&edited, workflow, task)
                    .and_then(|()| check_edited_reads(&edited, workflow, &self.engine.registry))
                {
                    return Some(why);
                }
                self.engine.check_workflow_candidate(&edited).await.err()
            }
        }
    }

    /// Why a candidate can't be tried, if it can't. Citations that don't hold
    /// are dropped, and recorded as dropped.
    async fn refusal(
        &self,
        candidate: &mut Candidate,
        base: &Base,
        task: &str,
        reference: &Rendered,
        routed: bool,
    ) -> Option<String> {
        if candidate.changes_nothing(base) {
            return Some(CHANGES_NOTHING.to_owned());
        }
        if let Some(why) = self.unusable(base, candidate, task, routed).await {
            return Some(why);
        }
        // Every edit traces to a moment in the reference run.
        if candidate.cites.is_empty() {
            return Some("it cites no step of run R".to_owned());
        }
        let mut held = Vec::new();
        for cite in std::mem::take(&mut candidate.cites) {
            match cite.settle(&[reference]) {
                Ok(settled) => held.push(settled),
                Err(why) => candidate.dropped.push(schema::bounded(&why)),
            }
        }
        candidate.cites = held;
        candidate.cites.is_empty().then(|| {
            format!(
                "none of its citations of run R hold: {}",
                candidate.dropped.join("; ")
            )
        })
    }

    pub(crate) async fn decide(
        &self,
        mut attempt: Attempt,
        base: &Base,
        brief: &Brief<'_>,
        runs: Vec<Rendered>,
    ) -> Attempt {
        let tried: Vec<(String, String)> = attempt
            .candidates
            .iter()
            .filter(|c| c.probe.is_some())
            .map(|c| (c.label.clone(), c.shown()))
            .collect();
        let Some(reply) = self.compose(&mut attempt, brief, &runs, &tried).await else {
            return attempt.end(Status::Failed);
        };
        attempt.decision = Some(reply.decision);
        attempt.reason = Some(reply.reason.clone());
        match reply.decision {
            Decision::Keep => attempt.end(Status::Kept),
            Decision::Adopt => {
                let chosen = reply.choose.clone().unwrap_or_default();
                if mitigated(&attempt, &chosen) {
                    attempt.chosen = Some(chosen);
                    attempt.end(Status::Supported)
                } else {
                    attempt.problem(format!(
                        "the composer chose {chosen}, but no checked evidence shows it mitigated anything without regressing"
                    ));
                    attempt.end(Status::Kept)
                }
            }
            Decision::Merge => self.merge(attempt, base, brief, &runs, reply).await,
        }
    }

    async fn compose(
        &self,
        attempt: &mut Attempt,
        brief: &Brief<'_>,
        runs: &[Rendered],
        tried: &[(String, String)],
    ) -> Option<ComposerReply> {
        let shown: Vec<&Rendered> = runs.iter().collect();
        let candidates: Vec<(&str, &str)> = tried
            .iter()
            .map(|(l, p)| (l.as_str(), p.as_str()))
            .collect();
        let money = self.judge_money(attempt);
        let reply = match self.judges.compose(brief, &shown, &candidates, money).await {
            Ok(reply) => reply,
            Err(error) => {
                attempt.spend(error.cost_usd_micros());
                attempt.problem(format!("the composer: {error}"));
                return None;
            }
        };
        attempt.spend(reply.cost_usd_micros);
        attempt.composer_model = Some(reply.model.clone());
        let reference = runs.first().map(|run| rank(run.outcome.as_deref()));
        for verdict in &reply.value.verdicts {
            let refused = if tried.iter().any(|(label, _)| *label == verdict.candidate) {
                verdict.cite.check(&shown).err()
            } else {
                Some(format!("there is no candidate {}", verdict.candidate))
            };
            let worse = runs
                .iter()
                .find(|run| run.label == verdict.candidate)
                .is_some_and(|run| Some(rank(run.outcome.as_deref())) < reference);
            let overridden =
                (worse && verdict.effect != Effect::Regressed).then_some(Effect::Regressed);
            attempt.verdicts.push(Checked {
                verdict: verdict.clone(),
                refused,
                overridden,
            });
        }
        Some(reply.value)
    }

    async fn merge(
        &self,
        mut attempt: Attempt,
        base: &Base,
        brief: &Brief<'_>,
        runs: &[Rendered],
        reply: ComposerReply,
    ) -> Attempt {
        let tried: Vec<String> = attempt
            .candidates
            .iter()
            .filter(|c| c.probe.is_some())
            .map(|c| c.label.clone())
            .collect();
        if tried.len() < 2 || !tried.iter().all(|label| mitigated(&attempt, label)) {
            attempt.problem("a merge needs two candidates that each mitigated something");
            return attempt.end(Status::Kept);
        }
        let mut candidate = Candidate::empty("M", Kind::Merged, reply.reason, Vec::new());
        {
            let pair: Vec<&Candidate> = attempt
                .candidates
                .iter()
                .filter(|c| c.probe.is_some())
                .collect();
            match (base, pair.as_slice()) {
                // The merge keeps both candidates' skills and guardrails.
                (Base::Agent(_), [first, second]) => {
                    candidate.system_prompt = reply.merged.unwrap_or_default();
                    candidate.skills = union(&first.skills, &second.skills, |skill| &skill.name);
                    candidate.guardrails =
                        union(&first.guardrails, &second.guardrails, |rule| &rule.name);
                }
                // A workflow's merge is made in code, not by the composer.
                (Base::Workflow { .. }, [first, second]) => {
                    candidate.steps = merge_edits(&first.steps, &second.steps);
                }
                _ => {}
            }
        }
        let task = attempt.request.task_text();
        candidate.refused = self
            .unusable(base, &candidate, &task, attempt.request.routed)
            .await;
        if candidate.refused.is_some() {
            attempt.candidates.push(candidate);
            return attempt.end(Status::Kept);
        }
        let Some((probed, rendered)) = self.try_candidate(base, &candidate, &mut attempt).await
        else {
            attempt.candidates.push(candidate);
            return attempt.end(Status::Failed);
        };
        candidate.probe = Some(probed);
        let shown = candidate.shown();
        attempt.candidates.push(candidate);
        // The merge is judged on its own run, against the reference.
        let pair: Vec<Rendered> = runs.iter().take(1).cloned().chain([rendered]).collect();
        let tried = [("M".to_owned(), shown)];
        let Some(second) = self.compose(&mut attempt, brief, &pair, &tried).await else {
            return attempt.end(Status::Failed);
        };
        if second.decision == Decision::Adopt
            && second.choose.as_deref() == Some("M")
            && mitigated(&attempt, "M")
        {
            attempt.chosen = Some("M".to_owned());
            attempt.end(Status::Supported)
        } else {
            attempt.problem("the merge, run on its own, didn't hold up");
            attempt.end(Status::Kept)
        }
    }
}

/// True when `label`'s checked verdicts show it mitigated and none show it
/// regressed.
fn mitigated(attempt: &Attempt, label: &str) -> bool {
    let counted: Vec<Effect> = attempt
        .verdicts
        .iter()
        .filter(|checked| checked.verdict.candidate == label)
        .filter(|checked| checked.refused.is_none() || checked.overridden.is_some())
        .map(|checked| checked.overridden.unwrap_or(checked.verdict.effect))
        .collect();
    counted.contains(&Effect::Mitigated) && !counted.contains(&Effect::Regressed)
}

fn summary(probed: &ProbeRun, rendered: &Rendered) -> Probed {
    Probed {
        run: probed.run.clone(),
        runs: Vec::new(),
        harness: probed.harness.clone(),
        outcome: rendered.outcome.clone(),
        calls: rendered.calls.clone(),
    }
}
