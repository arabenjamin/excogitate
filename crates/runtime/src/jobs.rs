//! The kinds of job the runtime runs.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use dispatch::Outcome;
use protocol::Actor;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use store::{Job, JobId, JobStatus};
use uuid::Uuid;
use work::{JobFailure, JobHandler};
use workflow::RunOutcome;

use crate::Runtime;
use crate::mcp::{ChatArgs, ChatReply};

/// What scheduled chats are for, which decides whether they may pay.
const SCHEDULE_PURPOSE: &str = "schedule";
/// Time past a run's own budget for it to finish and be recorded.
const MARGIN: Duration = Duration::from_secs(10);

/// Whether a job's runs are private to whoever asked: its payload says so,
/// as a chat's or a workflow's does.
pub(crate) fn is_private(job: &Job) -> bool {
    job.payload.get("private").and_then(Value::as_bool) == Some(true)
}

/// The kind of job that runs a workflow.
pub(crate) const WORKFLOW_KIND: &str = "workflow";

/// A queued workflow run, never retried: a retry would repeat whatever the
/// earlier steps did. With a key, its id is the same each time for the same
/// `scope`, workflow and key, so a start made twice is one job.
pub(crate) fn workflow_job(
    workflow: &str,
    inputs: Value,
    priority: i32,
    requested_by: Actor,
    private: bool,
    key: Option<(&str, &str)>,
) -> Job {
    let id = key.map_or_else(JobId::generate, |(scope, key)| {
        let seed = format!("{scope}|{workflow}|{key}");
        JobId::from_uuid(Uuid::new_v5(&Uuid::NAMESPACE_OID, seed.as_bytes()))
    });
    Job {
        id,
        kind: WORKFLOW_KIND.to_owned(),
        payload: serde_json::to_value(WorkflowArgs {
            workflow: workflow.to_owned(),
            inputs,
            private,
        })
        .unwrap_or_default(),
        priority,
        status: JobStatus::Queued,
        requested_by,
        run_at: Utc::now(),
        attempts: 0,
        max_attempts: 1,
        lease: None,
        last_error: None,
        result: None,
        finished_at: None,
    }
}

/// What a workflow job says to run.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowArgs {
    /// The workflow.
    #[schemars(length(min = 1, max = 64))]
    pub workflow: String,
    /// Its inputs, which must fit what it declares.
    #[schemars(extend("x-extension" = "checked against the workflow's inputs schema"))]
    pub inputs: Value,
    /// True if its runs are private to whoever asked. False if left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
}

/// Runs a chat as a job. A run that doesn't end in an answer is a failed
/// job, so it can't look as though it worked.
#[derive(Debug)]
pub(crate) struct ChatJob(pub(crate) Runtime);

#[async_trait]
impl JobHandler for ChatJob {
    fn kind(&self) -> &'static str {
        "chat"
    }

    fn payload_schema(&self) -> Value {
        schema::schema_of::<ChatArgs>()
    }

    fn time_limit(&self) -> Duration {
        Duration::from_millis(self.0.config.budget.max_duration_ms).saturating_add(MARGIN)
    }

    async fn run(&self, job: &Job) -> Result<Value, JobFailure> {
        let args: ChatArgs =
            serde_json::from_value(job.payload.clone()).map_err(|error| error.to_string())?;
        // A front door with a longer budget of its own is held to the job's
        // limit, so the run ends itself and keeps its receipt.
        let cap = self.0.config.budget.max_duration_ms;
        let result = self
            .0
            .chat(
                args.message,
                SCHEDULE_PURPOSE,
                Some(cap),
                Some(job.requested_by.to_string()),
                args.private.unwrap_or(false),
            )
            .await
            .map_err(|failure| failure.message().to_owned())?;
        let answered = result.receipt.outcome == Outcome::Answered;
        let message = result
            .stopped_because
            .clone()
            .unwrap_or_else(|| format!("the run ended as {:?}", result.receipt.outcome));
        let reply =
            serde_json::to_value(ChatReply::from(result)).map_err(|error| error.to_string())?;
        if answered {
            Ok(reply)
        } else {
            Err(JobFailure {
                message,
                result: Some(reply),
            })
        }
    }
}

/// Runs a workflow as a job. One that stops at a failed step is a failed
/// job, naming the step.
#[derive(Debug)]
pub(crate) struct WorkflowJob(pub(crate) Runtime);

#[async_trait]
impl JobHandler for WorkflowJob {
    fn kind(&self) -> &'static str {
        WORKFLOW_KIND
    }

    fn payload_schema(&self) -> Value {
        schema::schema_of::<WorkflowArgs>()
    }

    fn time_limit(&self) -> Duration {
        self.0.workflows.limits.time_limit.saturating_add(MARGIN)
    }

    /// Its workflow: two runs of one use the same plugins, so the second
    /// would hold a slot only to wait its turn.
    fn lane(&self, job: &Job) -> Option<String> {
        Some(job.payload.get("workflow")?.as_str()?.to_owned())
    }

    /// Runs that only read have no turn to wait for.
    async fn keeps_lane(&self, job: &Job) -> bool {
        let Some(workflow) = self.lane(job) else {
            return false;
        };
        // One that can't be read fails when it runs, and says why.
        self.0.workflows.writes(&workflow).await.unwrap_or(false)
    }

    async fn run(&self, job: &Job) -> Result<Value, JobFailure> {
        let args: WorkflowArgs =
            serde_json::from_value(job.payload.clone()).map_err(|error| error.to_string())?;
        let payer = self.0.payer_for(Some(job.requested_by.as_str())).await;
        let run = self
            .0
            .workflows
            .for_requester(Some(job.requested_by.to_string()), args.private)
            .paid_by(payer)
            .taking_turns()
            .run(&args.workflow, args.inputs)
            .await
            .map_err(|error| error.to_string())?;
        let completed = run.outcome == RunOutcome::Completed;
        let message = run
            .failure
            .clone()
            .unwrap_or_else(|| "the workflow failed".to_owned());
        let report = serde_json::to_value(run).map_err(|error| error.to_string())?;
        if completed {
            Ok(report)
        } else {
            Err(JobFailure {
                message,
                result: Some(report),
            })
        }
    }
}

impl Runtime {
    /// Every kind of job this runtime runs.
    #[must_use]
    pub fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        vec![
            Arc::new(ChatJob(self.clone())),
            Arc::new(WorkflowJob(self.clone())),
            Arc::new(crate::harness::HarnessJob(self.clone())),
            Arc::new(crate::harness::PickJob(self.clone())),
            Arc::new(crate::harness::ReviewJob(self.clone())),
        ]
    }
}
