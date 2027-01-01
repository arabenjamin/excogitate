//! Workers: claim a job, run it within its time limit, record what happened.
//!
//! A job can't outlive its lease, because the handler is stopped at its time
//! limit and the lease is longer than any limit. So a lease that lapses means
//! the worker died, and the job is safe to run again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use schema::{Validator, bounded};
use serde_json::Value;
use store::{Job, JobId, StoreError};
use tokio::sync::watch;
use tokio::time::timeout;

use crate::JobTransport;

/// Runs one kind of job.
#[async_trait]
pub trait JobHandler: Send + Sync + std::fmt::Debug {
    /// The kind it runs.
    fn kind(&self) -> &str;

    /// The schema a job's payload must meet.
    fn payload_schema(&self) -> Value;

    /// The longest one job may take.
    fn time_limit(&self) -> Duration;

    /// The jobs that `job` belongs with, by a name of the handler's choosing:
    /// while one that [`JobHandler::keeps_lane`] runs, the others wait in the
    /// queue and leave the slot to other work. None, the default, belongs
    /// with nothing.
    fn lane(&self, job: &Job) -> Option<String> {
        let _ = job;
        None
    }

    /// Whether `job`, now claimed, keeps the rest of its lane waiting until
    /// it ends.
    async fn keeps_lane(&self, job: &Job) -> bool {
        let _ = job;
        true
    }

    /// Does the work. The payload has already met the schema.
    ///
    /// # Errors
    ///
    /// Why it failed, which is kept on the job.
    async fn run(&self, job: &Job) -> Result<Value, JobFailure>;
}

/// Why a job failed, and what it did before it did.
#[derive(Debug, Clone, PartialEq)]
pub struct JobFailure {
    /// Why it failed.
    pub message: String,
    /// What it left behind, kept as the job's result.
    pub result: Option<Value>,
}

impl From<String> for JobFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            result: None,
        }
    }
}

/// How workers behave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerOptions {
    /// How many jobs run at once.
    pub concurrency: usize,
    /// How long to wait when there's nothing to do.
    pub poll: Duration,
    /// The wait before the first retry. It doubles each time.
    pub backoff: Duration,
    /// The longest wait before a retry.
    pub max_backoff: Duration,
    /// How much longer than the longest time limit a lease lasts.
    pub lease_margin: Duration,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            concurrency: 1,
            poll: Duration::from_secs(1),
            backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(3600),
            lease_margin: Duration::from_secs(30),
        }
    }
}

/// Workers couldn't be set up.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WorkerError {
    /// Two handlers claimed one kind.
    #[error("two handlers for job kind {0}")]
    DuplicateKind(String),
    /// A handler's payload schema isn't valid.
    #[error("job kind {kind}: {problem}")]
    BadSchema {
        /// The kind.
        kind: String,
        /// What's wrong.
        problem: String,
    },
}

/// How a job's attempt ended, as recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JobOutcome {
    /// It succeeded.
    Succeeded,
    /// It failed and will be tried again.
    Retried,
    /// It failed on its last attempt, and won't be tried again.
    Dead,
}

impl JobOutcome {
    /// The outcome as a word: `succeeded`, `retried` or `dead`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Retried => "retried",
            Self::Dead => "dead",
        }
    }
}

/// Told how each job's attempt ended once it's recorded, as metrics are.
pub trait JobObserver: Send + Sync + std::fmt::Debug {
    /// `job`'s attempt ended as `outcome`.
    fn finished(&self, job: &Job, outcome: JobOutcome);

    /// `job`'s attempt failed, for `message`, and ended as `outcome`. Told
    /// just before [`JobObserver::finished`] is.
    fn failed(&self, job: &Job, outcome: JobOutcome, message: &str) {
        let _ = (job, outcome, message);
    }
}

#[derive(Debug)]
struct Registered {
    handler: Arc<dyn JobHandler>,
    payload: Validator,
}

/// Claims and runs jobs until told to stop.
#[derive(Debug)]
pub struct Worker {
    transport: Arc<dyn JobTransport>,
    handlers: HashMap<String, Registered>,
    /// The kinds it runs, which are all it claims.
    kinds: Vec<String>,
    options: WorkerOptions,
    lease: Duration,
    name: String,
    observer: Option<Arc<dyn JobObserver>>,
    /// Held while a slot picks a job, so two don't pick from one lane.
    picking: tokio::sync::Mutex<()>,
    /// The lanes taken by the jobs running now.
    taken: Mutex<Vec<Lane>>,
}

/// A lane: a kind of job, and its handler's name for the lane.
type Lane = (String, String);

/// A lane taken for as long as this is held.
#[derive(Debug)]
struct Taken<'a> {
    lanes: &'a Mutex<Vec<Lane>>,
    lane: Lane,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let mut lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = lanes.iter().position(|lane| *lane == self.lane) {
            lanes.swap_remove(at);
        }
    }
}

impl Worker {
    /// A worker for these kinds of job. `name` tells it apart from other
    /// processes on the same queue.
    ///
    /// # Errors
    ///
    /// [`WorkerError`] if a kind is claimed twice or a schema isn't valid.
    pub fn new(
        transport: Arc<dyn JobTransport>,
        handlers: Vec<Arc<dyn JobHandler>>,
        options: WorkerOptions,
        name: impl Into<String>,
    ) -> Result<Self, WorkerError> {
        let longest = handlers
            .iter()
            .map(|handler| handler.time_limit())
            .max()
            .unwrap_or_default();
        let mut registered = HashMap::new();
        for handler in handlers {
            let kind = handler.kind().to_owned();
            let payload = Validator::from_schema(&handler.payload_schema()).map_err(|error| {
                WorkerError::BadSchema {
                    kind: kind.clone(),
                    problem: bounded(&error.to_string()),
                }
            })?;
            let entry = Registered { handler, payload };
            if registered.insert(kind.clone(), entry).is_some() {
                return Err(WorkerError::DuplicateKind(kind));
            }
        }
        let mut kinds: Vec<String> = registered.keys().cloned().collect();
        kinds.sort();
        Ok(Self {
            transport,
            kinds,
            handlers: registered,
            options,
            lease: longest.saturating_add(options.lease_margin),
            name: name.into(),
            observer: None,
            picking: tokio::sync::Mutex::new(()),
            taken: Mutex::default(),
        })
    }

    /// The same worker, telling `observer` how each job's attempt ended.
    #[must_use]
    pub fn observed(mut self, observer: Arc<dyn JobObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    fn tell(&self, job: &Job, outcome: JobOutcome) {
        if let Some(observer) = &self.observer {
            observer.finished(job, outcome);
        }
    }

    /// Runs until `shutdown` turns true. Jobs under way finish first, or are
    /// picked up again once their lease lapses if the process is stopped.
    pub async fn run(self: Arc<Self>, shutdown: watch::Receiver<bool>) {
        let mut slots = Vec::with_capacity(self.options.concurrency);
        for slot in 0..self.options.concurrency.max(1) {
            let worker = Arc::clone(&self);
            let shutdown = shutdown.clone();
            slots.push(tokio::spawn(async move {
                worker.work(slot, shutdown).await;
            }));
        }
        for slot in slots {
            // A slot only ends by shutting down or panicking, and either way
            // there's nothing left for it to do.
            let _ = slot.await;
        }
    }

    async fn work(&self, slot: usize, mut shutdown: watch::Receiver<bool>) {
        let name = format!("{}-{slot}", self.name);
        while !*shutdown.borrow() {
            match self.claim_next(&name).await {
                Some((job, _lane)) => self.process(&name, job).await,
                None => {
                    // A closed channel means nobody can ever say stop.
                    let _ = timeout(self.options.poll, shutdown.changed()).await;
                }
            }
        }
    }

    /// The next job to run, and the lane it takes, if it takes one.
    async fn claim_next(&self, name: &str) -> Option<(Job, Option<Taken<'_>>)> {
        let _picking = self.picking.lock().await;
        match self.claim_free(name).await {
            Ok(job) => {
                let job = job?;
                let lane = self.take_lane(&job).await;
                Some((job, lane))
            }
            Err(error) => {
                faults::problem("couldn't claim a job", &error.to_string());
                None
            }
        }
    }

    /// Claims the next job whose lane is free.
    async fn claim_free(&self, name: &str) -> Result<Option<Job>, StoreError> {
        let waiting = self.held_back().await?;
        let now = Utc::now();
        let lease = TimeDelta::from_std(self.lease).unwrap_or(TimeDelta::MAX);
        let Some(until) = now.checked_add_signed(lease) else {
            return Ok(None);
        };
        self.transport
            .claim(name, &self.kinds, &waiting, now, until)
            .await
    }

    fn lane_of(&self, job: &Job) -> Option<Lane> {
        let name = self.handlers.get(&job.kind)?.handler.lane(job)?;
        Some((job.kind.clone(), name))
    }

    /// The queued jobs whose lane is taken. With none taken, as always with
    /// one worker, the queue isn't read.
    async fn held_back(&self) -> Result<Vec<JobId>, StoreError> {
        let taken = self
            .taken
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if taken.is_empty() {
            return Ok(Vec::new());
        }
        let queued = self.transport.queued().await?;
        Ok(queued
            .iter()
            .filter(|job| self.lane_of(job).is_some_and(|lane| taken.contains(&lane)))
            .map(|job| job.id)
            .collect())
    }

    async fn take_lane(&self, job: &Job) -> Option<Taken<'_>> {
        let lane = self.lane_of(job)?;
        let handler = &self.handlers.get(&job.kind)?.handler;
        if !handler.keeps_lane(job).await {
            return None;
        }
        self.taken
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(lane.clone());
        Some(Taken {
            lanes: &self.taken,
            lane,
        })
    }

    async fn process(&self, name: &str, job: Job) {
        match self.run_job(&job).await {
            Ok(result) => match self.transport.complete(job.id, name, result).await {
                Ok(()) => {
                    eprintln!("job {} ({}) succeeded", job.id, job.kind);
                    self.tell(&job, JobOutcome::Succeeded);
                }
                Err(error) => faults::problem_about(
                    "a job finished but wasn't recorded",
                    &job.kind,
                    &format!("{}: {error}", job.id),
                ),
            },
            Err(failure) => {
                eprintln!(
                    "job {} ({}) failed on attempt {} of {}: {}",
                    job.id,
                    job.kind,
                    job.attempts,
                    job.max_attempts,
                    bounded(&failure.message)
                );
                self.record_failure(name, &job, failure).await;
            }
        }
    }

    async fn run_job(&self, job: &Job) -> Result<Value, JobFailure> {
        let Some(registered) = self.handlers.get(&job.kind) else {
            return Err(format!("no handler for job kind {}", job.kind).into());
        };
        registered
            .payload
            .check(&job.payload)
            .map_err(|refusal| format!("the payload doesn't meet its schema: {refusal}"))?;
        let handler = Arc::clone(&registered.handler);
        let limit = handler.time_limit();
        let owned = job.clone();
        // A task of its own, so a panicking handler can't take the worker.
        let task = tokio::spawn(async move { handler.run(&owned).await });
        let abort = task.abort_handle();
        match timeout(limit, task).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("the job panicked".to_owned().into()),
            Err(_) => {
                abort.abort();
                Err(format!("the job took longer than {}s", limit.as_secs()).into())
            }
        }
    }

    /// The wait before attempt `attempts + 1`.
    fn backoff(&self, attempts: u32) -> Duration {
        let doubled = 2_u32.saturating_pow(attempts.saturating_sub(1));
        self.options
            .backoff
            .saturating_mul(doubled)
            .min(self.options.max_backoff)
    }

    async fn record_failure(&self, name: &str, job: &Job, failure: JobFailure) {
        let wait = TimeDelta::from_std(self.backoff(job.attempts)).unwrap_or(TimeDelta::MAX);
        let now = Utc::now();
        let retry_at = now.checked_add_signed(wait).unwrap_or(now);
        let message = bounded(&failure.message);
        if let Err(error) = self
            .transport
            .fail(job.id, name, &message, failure.result, retry_at)
            .await
        {
            faults::problem_about(
                "a job failed but wasn't recorded",
                &job.kind,
                &format!("{}: {error}; it failed for: {message}", job.id),
            );
            return;
        }
        // The attempt being counted is the job's last when it reaches its
        // most, and then the store marks it dead.
        let outcome = if job.attempts >= job.max_attempts {
            JobOutcome::Dead
        } else {
            JobOutcome::Retried
        };
        if let Some(observer) = &self.observer {
            observer.failed(job, outcome, &message);
        }
        self.tell(job, outcome);
    }
}
