//! What an error tracker is told, beyond the problems printed where they
//! happen: jobs and runs that failed, and the model and tool calls that did.
//!
//! All of these are kept already, on the job and in the run's events. The
//! tracker groups them, so a new failure stands out from a usual one. It gets
//! the error's own text, and never the prompt, the reply or the arguments.

use dispatch::{CallStatus, Outcome, Step};
use events::Event;
use faults::{Fault, Severity};
use schema::bounded;

use crate::RunError;

/// Connects the tracker `<PREFIX>_ERRORS_DSN` names, or none if it's unset or
/// empty.
pub(crate) fn track(product: &str, version: &str) -> Result<Option<faults::Tracker>, RunError> {
    let setting = format!("{}_ERRORS_DSN", product.to_uppercase());
    match std::env::var(&setting) {
        Ok(address) if !address.trim().is_empty() => {
            faults::start(address.trim(), &format!("{product}@{version}"))
                .map(Some)
                .map_err(|error| RunError::Settings {
                    setting,
                    problem: error.to_string(),
                })
        }
        _ => Ok(None),
    }
}

/// Reports what failed in one event of a run. `agent` finds what ran.
pub(crate) fn note(event: &Event, agent: impl FnOnce() -> String) {
    let Ok(step) = serde_json::from_value::<Step>(event.body.clone()) else {
        return;
    };
    let (severity, kind, about, message) = match step {
        Step::Model {
            error: Some(error), ..
        } => (Severity::Warning, "model call failed", None, error),
        // A refused call never ran: the model asked for something it may not
        // have, and was told so.
        Step::Tool {
            tool,
            status: status @ (CallStatus::Failed | CallStatus::TimedOut),
            reply,
            ..
        } => {
            let kind = if status == CallStatus::Failed {
                "tool failed"
            } else {
                "tool took too long"
            };
            (
                Severity::Warning,
                kind,
                Some(tool),
                reply.unwrap_or_default(),
            )
        }
        Step::Ended { outcome, .. } => {
            let (severity, kind) = match outcome {
                Outcome::ModelFailed => (Severity::Error, "run ended: no model could answer"),
                Outcome::ToolFailed => (Severity::Error, "run ended: a tool failed"),
                Outcome::BudgetHit => (Severity::Warning, "run ended: a budget ran out"),
                Outcome::Answered | Outcome::Refused | Outcome::Direct => return,
            };
            (severity, kind, None, String::new())
        }
        _ => return,
    };
    let agent = agent();
    let run = event.run.to_string();
    faults::report(&Fault {
        severity,
        kind,
        about: about.as_deref().unwrap_or(&agent),
        message: &bounded(&message),
        tags: &[("agent", &agent), ("run", &run)],
    });
}

/// Reports a job's failed attempt: an error if it was the last, a warning if
/// it's tried again.
pub(crate) fn job_failed(job: &store::Job, outcome: work::JobOutcome, message: &str) {
    let (severity, kind) = match outcome {
        work::JobOutcome::Dead => (Severity::Error, "job failed"),
        work::JobOutcome::Retried => (Severity::Warning, "job failed, and is tried again"),
        _ => return,
    };
    let about = job
        .payload
        .get("workflow")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&job.kind);
    let id = job.id.to_string();
    faults::report(&Fault {
        severity,
        kind,
        about,
        message,
        tags: &[
            ("job", &id),
            ("kind", &job.kind),
            ("requested_by", job.requested_by.as_str()),
        ],
    });
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use protocol::RunId;
    use sentry::test::with_captured_events;
    use serde_json::{Value, json};

    use super::*;

    fn event(step: &Step) -> Event {
        Event {
            run: RunId::generate(),
            at: Utc::now(),
            kind: step.kind(),
            data_class: protocol::DataClass::Private,
            body: serde_json::to_value(step).unwrap(),
        }
    }

    fn step(body: Value) -> Step {
        serde_json::from_value(body).unwrap()
    }

    fn tool(status: &str, reply: &str) -> Step {
        step(
            json!({"type": "tool", "index": 0, "tool": "read_page", "status": status,
            "refusal": null, "effect": "read", "by_harness": false,
            "arguments": "{\"q\":\"private question\"}", "reply": reply, "duration_ms": 5}),
        )
    }

    fn ended(outcome: &str) -> Step {
        step(json!({"type": "ended", "outcome": outcome, "budget_hit": null, "cost_usd_micros": 0}))
    }

    #[test]
    fn what_failed_in_a_run_is_told_and_what_went_well_isnt() {
        let steps = [
            tool("ran", "a page's text"),
            tool("refused", "not one you may use"),
            tool("failed", "the page answered 404"),
            ended("answered"),
            ended("model_failed"),
        ];
        let sent = with_captured_events(|| {
            for step in &steps {
                note(&event(step), || "assistant".to_owned());
            }
        });
        let titles: Vec<&str> = sent
            .iter()
            .flat_map(|event| &event.exception.values)
            .map(|exception| exception.ty.as_str())
            .collect();
        assert_eq!(
            titles,
            [
                "tool failed: read_page",
                "run ended: no model could answer: assistant"
            ]
        );
        let all = serde_json::to_string(&sent).unwrap();
        assert!(all.contains("the page answered 404"), "{all}");
        assert!(!all.contains("private question"), "{all}");
        assert!(sent.iter().all(|event| {
            event.tags.contains_key("run")
                && event.tags.get("agent").map(String::as_str) == Some("assistant")
        }));
    }
}
