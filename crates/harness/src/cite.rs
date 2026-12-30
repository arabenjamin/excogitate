//! Citations: a judge's evidence must be a quote from a step it was shown.
//! A quote that isn't there is a claim, and a claim is never evidence.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::render::Rendered;

/// The shortest quote accepted, in characters. Shorter ones match by chance.
const MIN_QUOTE_CHARS: usize = 8;
/// The shortest quote looked for in the run's other steps, when the step
/// named doesn't have it.
const MIN_MOVED_CHARS: usize = 20;
/// How much of a quote that isn't there the refusal shows.
const SHOWN_QUOTE_CHARS: usize = 80;

/// A step in a run, and the words in it that show something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Cite {
    /// The run's label, such as `R`.
    #[schemars(length(min = 1, max = 4))]
    pub run: String,
    /// The step's number in that run.
    #[schemars(range(max = 4096))]
    pub step: u32,
    /// Words copied exactly from that step.
    #[schemars(length(min = 1, max = 300))]
    pub quote: String,
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Cite {
    /// The run it names, and the step its label gives if it gives one. Steps
    /// are shown as `[R3]`, and judges copy that in many ways (`R3`, `[R3:`,
    /// `R3,`), so the punctuation around a label is not part of it.
    fn named<'a>(&self, runs: &[&'a Rendered]) -> Option<(&'a Rendered, Option<u32>)> {
        let given = self.run.trim_matches(|c: char| !c.is_alphanumeric());
        if let Some(run) = runs.iter().find(|run| run.label == given) {
            return Some((run, None));
        }
        let label = given.trim_end_matches(|c: char| c.is_ascii_digit());
        let digits = given.strip_prefix(label).unwrap_or_default();
        let step = digits.parse().ok();
        match (runs.iter().find(|run| run.label == label), runs) {
            (Some(run), _) if step.is_some() => Some((run, step)),
            // Shown one run, a judge can only mean that one.
            (_, [only]) => Some((only, step)),
            _ => None,
        }
    }

    /// The citation as the runs bear it out: its run by its label, and the
    /// step that has the quote. The quote is the evidence, so a judge that
    /// miscounts its step is put right, if the quote is long enough not to be
    /// there by chance.
    ///
    /// # Errors
    ///
    /// Why it isn't evidence, in a sentence.
    pub fn settle(&self, runs: &[&Rendered]) -> Result<Self, String> {
        let (run, joined) = self
            .named(runs)
            .ok_or_else(|| format!("there is no run {}", self.run))?;
        let label = &run.label;
        let quote = squeeze(&self.quote);
        let length = quote.chars().count();
        if length < MIN_QUOTE_CHARS {
            return Err(format!(
                "a quote must be at least {MIN_QUOTE_CHARS} characters"
            ));
        }
        let says = |step: u32| {
            let at = usize::try_from(step).unwrap_or(usize::MAX);
            run.behavior.get(at) == Some(&true)
                && run
                    .steps
                    .get(at)
                    .is_some_and(|text| squeeze(text).contains(&quote))
        };
        let settled = |step: u32| Self {
            run: label.clone(),
            step,
            quote: self.quote.clone(),
        };
        if let Some(step) = [Some(self.step), joined]
            .into_iter()
            .flatten()
            .find(|step| says(*step))
        {
            return Ok(settled(step));
        }
        if length >= MIN_MOVED_CHARS {
            let steps = u32::try_from(run.steps.len()).unwrap_or(u32::MAX);
            if let Some(step) = (0..steps).find(|step| says(*step)) {
                return Ok(settled(step));
            }
        }
        let at = usize::try_from(self.step).unwrap_or(usize::MAX);
        Err(match run.behavior.get(at) {
            None => format!("run {label} has no step {}", self.step),
            Some(false) => format!(
                "step {label}{} is what the run was given, not what it did",
                self.step
            ),
            Some(true) => {
                let shown: String = quote.chars().take(SHOWN_QUOTE_CHARS).collect();
                format!("step {label}{} doesn't say that: {shown}", self.step)
            }
        })
    }

    /// Checks that the quote is in the run it names.
    ///
    /// # Errors
    ///
    /// Why it isn't evidence, in a sentence.
    pub fn check(&self, runs: &[&Rendered]) -> Result<(), String> {
        self.settle(runs).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]

    use super::*;

    fn run() -> Rendered {
        Rendered {
            label: "R".to_owned(),
            outcome: Some("answered".to_owned()),
            calls: "answered".to_owned(),
            steps: vec![
                "instructions: You help.".to_owned(),
                "model said: I   don't\nknow. (asked for 0 tool calls)".to_owned(),
            ],
            behavior: vec![false, true],
            cut: false,
        }
    }

    fn cite(step: u32, quote: &str) -> Cite {
        Cite {
            run: "R".to_owned(),
            step,
            quote: quote.to_owned(),
        }
    }

    #[test]
    fn a_run_written_with_its_step_number_is_read_as_the_run() {
        let joined = Cite {
            run: "R1".to_owned(),
            ..cite(1, "I don't know.")
        };
        assert_eq!(joined.check(&[&run()]), Ok(()));
        for run_as_written in ["[R1:", "R1,", "[R1]", "}, {", "RUN"] {
            let odd = Cite {
                run: run_as_written.to_owned(),
                ..cite(1, "I don't know.")
            };
            let settled = odd.settle(&[&run()]);
            assert_eq!(settled, Ok(cite(1, "I don't know.")), "{run_as_written}");
        }
    }

    #[test]
    fn a_long_quote_is_found_in_the_step_that_has_it() {
        let quote = "know. (asked for 0 tool calls)";
        assert_eq!(cite(9, quote).settle(&[&run()]), Ok(cite(1, quote)));
        // One only in what the run was given is still no evidence.
        let mut given = run();
        given.steps[0] = "instructions: You help everyone who asks.".to_owned();
        assert!(
            cite(1, "You help everyone who asks.")
                .check(&[&given])
                .is_err()
        );
    }

    #[test]
    fn a_quote_matches_whatever_the_spacing() {
        assert_eq!(cite(1, "I don't know.").check(&[&run()]), Ok(()));
    }

    #[test]
    fn only_a_real_quote_of_what_the_run_did_is_evidence() {
        let shown = run();
        for (bad, why) in [
            (cite(1, "I know it."), "doesn't say that"),
            (cite(9, "I don't know."), "has no step 9"),
            (cite(0, "You help."), "not what it did"),
            (cite(1, "know."), "at least 8"),
        ] {
            let error = bad.check(&[&shown]).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        // Shown two runs, a label that is neither's is not guessed at.
        let other = Rendered {
            label: "A".to_owned(),
            ..run()
        };
        let unknown = Cite {
            run: "Z".to_owned(),
            ..cite(1, "I don't know.")
        };
        let error = unknown.check(&[&shown, &other]).unwrap_err();
        assert!(error.contains("no run Z"), "{error}");
    }
}
