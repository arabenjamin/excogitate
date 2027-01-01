//! Workers against the in-memory store.
#![allow(clippy::unwrap_used, reason = "a test: a panic is how it fails")]
#![allow(clippy::indexing_slicing, reason = "a test: a panic is how it fails")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use protocol::Actor;
use serde_json::{Value, json};
use store::{Job, JobId, JobQueue, JobStatus};
use store_memory::MemoryStore;
use tokio::sync::watch;
use work::{
    Enqueued, JobHandler, JobTransport, StoreTransport, Worker, WorkerError, WorkerOptions,
};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Does {
    Succeed,
    Fail,
    Panic,
    Hang,
    /// Takes most of its time limit.
    Slow,
}

#[derive(Debug)]
struct Fixture {
    kind: &'static str,
    does: Does,
    runs: AtomicUsize,
}

impl Fixture {
    fn new(does: Does) -> Arc<Self> {
        Arc::new(Self {
            kind: "test",
            does,
            runs: AtomicUsize::new(0),
        })
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl JobHandler for Fixture {
    fn kind(&self) -> &str {
        self.kind
    }

    fn payload_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "n": { "type": "integer" } }
        })
    }

    fn time_limit(&self) -> Duration {
        Duration::from_millis(200)
    }

    async fn run(&self, job: &Job) -> Result<Value, work::JobFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        match self.does {
            Does::Succeed => Ok(json!({ "got": job.payload })),
            Does::Fail => Err(work::JobFailure {
                message: "it broke".to_owned(),
                result: Some(json!({ "got": "halfway" })),
            }),
            Does::Panic => panic!("boom"),
            Does::Slow => {
                tokio::time::sleep(Duration::from_millis(150)).await;
                Ok(json!({}))
            }
            Does::Hang => {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(json!({}))
            }
        }
    }
}

fn quick() -> WorkerOptions {
    WorkerOptions {
        concurrency: 1,
        poll: Duration::from_millis(5),
        backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        lease_margin: Duration::from_millis(500),
    }
}

fn job(kind: &str, payload: Value, max_attempts: u32) -> Job {
    Job {
        id: JobId::generate(),
        kind: kind.to_owned(),
        payload,
        priority: 0,
        status: JobStatus::Queued,
        requested_by: Actor::new("test"),
        run_at: Utc::now(),
        attempts: 0,
        max_attempts,
        lease: None,
        last_error: None,
        result: None,
        finished_at: None,
    }
}

struct Rig {
    store: Arc<MemoryStore>,
    transport: Arc<StoreTransport>,
    stop: watch::Sender<bool>,
    running: tokio::task::JoinHandle<()>,
}

impl Rig {
    fn start(handlers: Vec<Arc<dyn JobHandler>>, options: WorkerOptions) -> Self {
        let store = Arc::new(MemoryStore::new(3));
        let transport = Arc::new(StoreTransport(Arc::clone(&store) as _));
        let worker =
            Arc::new(Worker::new(Arc::clone(&transport) as _, handlers, options, "w").unwrap());
        let (stop, shutdown) = watch::channel(false);
        let running = tokio::spawn(worker.run(shutdown));
        Self {
            store,
            transport,
            stop,
            running,
        }
    }

    async fn add(&self, job: &Job) {
        assert_eq!(
            self.transport.enqueue(job.clone()).await.unwrap(),
            Enqueued::Added
        );
    }

    /// Waits for a job to reach a final status, and returns it.
    async fn settled(&self, id: JobId) -> Job {
        for _ in 0..600 {
            let job = self.store.get_job(id).await.unwrap().unwrap();
            if matches!(job.status, JobStatus::Succeeded | JobStatus::Dead) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {id} never settled");
    }

    async fn stop(self) {
        self.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.running)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_runs_and_keeps_its_result() {
    let handler = Fixture::new(Does::Succeed);
    let rig = Rig::start(vec![handler.clone()], quick());
    let queued = job("test", json!({ "n": 1 }), 1);
    rig.add(&queued).await;
    let done = rig.settled(queued.id).await;
    assert_eq!(done.status, JobStatus::Succeeded);
    assert_eq!(done.result, Some(json!({ "got": { "n": 1 } })));
    assert_eq!(handler.runs(), 1);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_job_retries_and_then_says_why_it_died() {
    let handler = Fixture::new(Does::Fail);
    let rig = Rig::start(vec![handler.clone()], quick());
    let queued = job("test", json!({}), 3);
    rig.add(&queued).await;
    let done = rig.settled(queued.id).await;
    assert_eq!(done.status, JobStatus::Dead);
    assert_eq!(done.last_error.as_deref(), Some("it broke"));
    assert_eq!(done.result, Some(json!({ "got": "halfway" })));
    assert_eq!(handler.runs(), 3);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_this_worker_doesnt_run_is_left_for_one_that_does() {
    let handler = Fixture::new(Does::Succeed);
    let rig = Rig::start(vec![handler.clone()], quick());
    let elsewhere = job("nobody", json!({}), 1);
    let ours = job("test", json!({ "n": 1 }), 1);
    rig.add(&elsewhere).await;
    rig.add(&ours).await;
    assert_eq!(rig.settled(ours.id).await.status, JobStatus::Succeeded);
    let waiting = rig.store.get_job(elsewhere.id).await.unwrap().unwrap();
    assert_eq!(waiting.status, JobStatus::Queued);
    assert_eq!(waiting.attempts, 0);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_payload_never_reaches_the_handler() {
    let handler = Fixture::new(Does::Succeed);
    let rig = Rig::start(vec![handler.clone()], quick());
    let queued = job("test", json!({ "surprise": true }), 1);
    rig.add(&queued).await;
    let done = rig.settled(queued.id).await;
    assert_eq!(done.status, JobStatus::Dead);
    assert!(done.last_error.unwrap().contains("schema"));
    assert_eq!(handler.runs(), 0);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_job_does_not_take_the_worker_with_it() {
    let panics = Fixture::new(Does::Panic);
    // A lease long enough that a busy machine can't let it lapse before the
    // panic is recorded: this is about the panic, not the lease.
    let options = WorkerOptions {
        lease_margin: Duration::from_secs(30),
        ..quick()
    };
    let rig = Rig::start(vec![panics.clone()], options);
    let first = job("test", json!({}), 1);
    let second = job("test", json!({}), 1);
    rig.add(&first).await;
    rig.add(&second).await;
    let why = rig.settled(first.id).await.last_error.unwrap();
    assert!(why.contains("panicked"), "{why}");
    assert!(
        rig.settled(second.id)
            .await
            .last_error
            .unwrap()
            .contains("panicked")
    );
    assert_eq!(panics.runs(), 2);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_job_is_stopped_at_its_time_limit() {
    let rig = Rig::start(vec![Fixture::new(Does::Hang)], quick());
    let queued = job("test", json!({}), 1);
    let started = std::time::Instant::now();
    rig.add(&queued).await;
    let done = rig.settled(queued.id).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the limit is 200ms"
    );
    assert_eq!(done.status, JobStatus::Dead);
    assert!(done.last_error.unwrap().contains("longer than"));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_workers_run_each_job_once() {
    let handler = Fixture::new(Does::Succeed);
    let options = WorkerOptions {
        concurrency: 8,
        ..quick()
    };
    let rig = Rig::start(vec![handler.clone()], options);
    let jobs: Vec<Job> = (0..40).map(|_| job("test", json!({}), 1)).collect();
    for queued in &jobs {
        rig.add(queued).await;
    }
    for queued in &jobs {
        assert_eq!(rig.settled(queued.id).await.status, JobStatus::Succeeded);
    }
    assert_eq!(handler.runs(), 40);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_waits_longer_each_time() {
    let handler = Fixture::new(Does::Fail);
    let options = WorkerOptions {
        backoff: Duration::from_secs(200),
        max_backoff: Duration::from_secs(100),
        ..quick()
    };
    let rig = Rig::start(vec![handler.clone()], options);
    let queued = job("test", json!({}), 5);
    rig.add(&queued).await;
    for _ in 0..200 {
        if handler.runs() == 1
            && rig.store.get_job(queued.id).await.unwrap().unwrap().status == JobStatus::Queued
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let waiting = rig.store.get_job(queued.id).await.unwrap().unwrap();
    let wait = waiting.run_at - Utc::now();
    assert!((95..=100).contains(&wait.num_seconds()), "{wait}");
    assert_eq!(handler.runs(), 1, "it waits rather than running again");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_stop_nothing_new_is_claimed() {
    let handler = Fixture::new(Does::Succeed);
    let rig = Rig::start(vec![handler.clone()], quick());
    rig.stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), &mut { rig.running })
        .await
        .unwrap()
        .unwrap();
    rig.transport
        .enqueue(job("test", json!({}), 1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(handler.runs(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_job_keeps_its_lease_until_it_finishes() {
    let handler = Fixture::new(Does::Slow);
    let options = WorkerOptions {
        concurrency: 4,
        lease_margin: Duration::from_millis(100),
        ..quick()
    };
    let rig = Rig::start(vec![handler.clone()], options);
    let queued = job("test", json!({}), 3);
    rig.add(&queued).await;
    assert_eq!(rig.settled(queued.id).await.status, JobStatus::Succeeded);
    assert_eq!(handler.runs(), 1, "nobody else may claim it meanwhile");
    rig.stop().await;
}

#[tokio::test]
async fn enqueueing_the_same_job_twice_changes_nothing() {
    let transport = StoreTransport(Arc::new(MemoryStore::new(3)));
    let queued = job("test", json!({}), 1);
    assert_eq!(
        transport.enqueue(queued.clone()).await.unwrap(),
        Enqueued::Added
    );
    assert_eq!(
        transport.enqueue(queued).await.unwrap(),
        Enqueued::AlreadyThere
    );
}

#[test]
fn one_kind_has_one_handler() {
    let store = Arc::new(MemoryStore::new(3));
    let transport = Arc::new(StoreTransport(store as _));
    let error = Worker::new(
        transport,
        vec![Fixture::new(Does::Succeed), Fixture::new(Does::Fail)],
        quick(),
        "w",
    )
    .unwrap_err();
    assert_eq!(error, WorkerError::DuplicateKind("test".to_owned()));
}

/// Remembers each job attempt's outcome, in order.
#[derive(Debug, Default)]
struct Outcomes(
    std::sync::Mutex<Vec<(JobId, work::JobOutcome)>>,
    std::sync::Mutex<Vec<String>>,
);

impl work::JobObserver for Outcomes {
    fn finished(&self, job: &Job, outcome: work::JobOutcome) {
        self.0.lock().unwrap().push((job.id, outcome));
    }

    fn failed(&self, _: &Job, outcome: work::JobOutcome, message: &str) {
        let told = format!("{}: {message}", outcome.as_str());
        self.1.lock().unwrap().push(told);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_observer_hears_how_each_attempt_ended() {
    let outcomes = Arc::new(Outcomes::default());
    let store = Arc::new(MemoryStore::new(3));
    let transport = Arc::new(StoreTransport(Arc::clone(&store) as _));
    let handlers: Vec<Arc<dyn JobHandler>> = vec![Fixture::new(Does::Fail)];
    let worker = Worker::new(Arc::clone(&transport) as _, handlers, quick(), "w")
        .unwrap()
        .observed(Arc::clone(&outcomes) as Arc<dyn work::JobObserver>);
    let (stop, shutdown) = watch::channel(false);
    let running = tokio::spawn(Arc::new(worker).run(shutdown));
    let failing = job("test", json!({}), 2);
    transport.enqueue(failing.clone()).await.unwrap();
    for _ in 0..600 {
        if outcomes.0.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        *outcomes.0.lock().unwrap(),
        [
            (failing.id, work::JobOutcome::Retried),
            (failing.id, work::JobOutcome::Dead)
        ]
    );
    let dead = store.get_job(failing.id).await.unwrap().unwrap();
    assert_eq!(dead.status, JobStatus::Dead, "the store agrees");
    let why = dead.last_error.unwrap();
    assert_eq!(
        *outcomes.1.lock().unwrap(),
        [format!("retried: {why}"), format!("dead: {why}")],
        "and why each failed"
    );
}

#[test]
fn an_outcome_is_one_word() {
    assert_eq!(work::JobOutcome::Succeeded.as_str(), "succeeded");
    assert_eq!(work::JobOutcome::Retried.as_str(), "retried");
    assert_eq!(work::JobOutcome::Dead.as_str(), "dead");
}

/// Jobs in lanes named by their payload's `lane`. Each takes a moment, and
/// says when it began and ended, by its `n`.
#[derive(Debug, Default)]
struct Laned {
    /// What happened, in order: a job's number, and whether it ended.
    log: std::sync::Mutex<Vec<(u64, bool)>>,
    /// True if no job keeps its lane.
    shares: bool,
}

#[async_trait]
impl JobHandler for Laned {
    fn kind(&self) -> &'static str {
        "laned"
    }

    fn payload_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "n": { "type": "integer" }, "lane": { "type": "string" } }
        })
    }

    fn time_limit(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn lane(&self, job: &Job) -> Option<String> {
        Some(job.payload.get("lane")?.as_str()?.to_owned())
    }

    async fn keeps_lane(&self, _: &Job) -> bool {
        !self.shares
    }

    async fn run(&self, job: &Job) -> Result<Value, work::JobFailure> {
        let n = job.payload["n"].as_u64().unwrap();
        self.log.lock().unwrap().push((n, false));
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.log.lock().unwrap().push((n, true));
        // Every one in lane `a` fails: a failed job gives its lane up too.
        if job.payload["lane"] == "a" {
            return Err("it broke".to_owned().into());
        }
        Ok(json!({}))
    }
}

/// Runs jobs 1 and 2 of lane `a` and then 3 of lane `b` on two workers, and
/// returns what happened.
async fn two_of_a_and_one_of_b(shares: bool) -> Vec<(u64, bool)> {
    let handler = Arc::new(Laned {
        shares,
        ..Laned::default()
    });
    let store = Arc::new(MemoryStore::new(3));
    let transport = Arc::new(StoreTransport(Arc::clone(&store) as _));
    let start = Utc::now() - chrono::Duration::seconds(10);
    let mut ids = Vec::new();
    for (n, lane) in [(1, "a"), (2, "a"), (3, "b")] {
        let mut queued = job("laned", json!({ "n": n, "lane": lane }), 1);
        queued.run_at = start + chrono::Duration::seconds(n);
        ids.push(queued.id);
        transport.enqueue(queued).await.unwrap();
    }
    let options = WorkerOptions {
        concurrency: 2,
        ..quick()
    };
    let worker = Worker::new(transport, vec![handler.clone() as _], options, "w").unwrap();
    let (stop, shutdown) = watch::channel(false);
    let running = tokio::spawn(Arc::new(worker).run(shutdown));
    for id in ids {
        for _ in 0..600 {
            let status = store.get_job(id).await.unwrap().unwrap().status;
            if matches!(status, JobStatus::Succeeded | JobStatus::Dead) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    stop.send(true).unwrap();
    running.await.unwrap();
    handler.log.lock().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_whose_lane_is_taken_leaves_the_slot_to_another() {
    let log = two_of_a_and_one_of_b(false).await;
    let at = |what| log.iter().position(|seen| *seen == what).unwrap();
    // 2 was next in the queue, and 3 ran beside 1 instead. 2 had its turn
    // once 1 had failed.
    assert!(at((3, false)) < at((1, true)), "{log:?}");
    assert!(at((1, true)) < at((2, false)), "{log:?}");
    assert_eq!(log.len(), 6, "{log:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_that_dont_keep_their_lane_run_side_by_side() {
    let log = two_of_a_and_one_of_b(true).await;
    let at = |what| log.iter().position(|seen| *seen == what).unwrap();
    assert!(at((2, false)) < at((1, true)), "{log:?}");
}
