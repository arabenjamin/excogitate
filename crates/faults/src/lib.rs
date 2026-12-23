//! What went wrong, for whoever runs this: printed as it always was, and sent
//! to an error tracker when one is set.
//!
//! The tracker is any server that speaks the Sentry protocol. With none set,
//! nothing is sent. An error's text can carry private content, such as what
//! a page or a person said, so the tracker should be one the owner runs.
//!
//! [`report`] is for a failure that's already kept or answered elsewhere,
//! [`problem`] for one that only the log would have. Panics are sent on
//! their own once [`start`] has run.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use sentry::protocol::{Event, Exception, Values};

/// The longest message sent.
const MAX_MESSAGE_CHARS: usize = 2_000;
/// The longest tag sent, which is also the protocol's limit.
const MAX_TAG_CHARS: usize = 200;
/// The most of one kind of failure sent in a [`WINDOW`]. Something that fails
/// at every poll, such as a store that's down, would send thousands.
const MOST_ALIKE: u32 = 10;
/// How long [`MOST_ALIKE`] covers.
const WINDOW: Duration = Duration::from_mins(1);
/// The most kinds of failure counted before the counts start again.
const MOST_KINDS: usize = 1_000;

/// How bad it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Something didn't get done.
    Error,
    /// Something failed, and is tried again or worked around.
    Warning,
}

/// One failure.
#[derive(Debug, Clone, Copy)]
pub struct Fault<'a> {
    /// How bad it is.
    pub severity: Severity,
    /// What failed, such as `job failed`. With `about`, it's what makes two
    /// failures the same one, so it never holds an id or a message.
    pub kind: &'a str,
    /// Which one, such as the workflow's name. Empty when there's only one.
    pub about: &'a str,
    /// Why, in the failure's own words.
    pub message: &'a str,
    /// What to find it by, such as the job's id.
    pub tags: &'a [(&'a str, &'a str)],
}

/// The tracker's address can't be read. It holds a key, so it isn't repeated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadAddress;

impl std::fmt::Display for BadAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a tracker's address, as http://<key>@<host>/<project>")
    }
}

impl std::error::Error for BadAddress {}

/// Keeps the tracker connected. Dropping it sends what's still waiting, for
/// up to two seconds.
#[must_use = "dropping it disconnects the tracker"]
pub struct Tracker(#[allow(dead_code, reason = "held for its drop")] sentry::ClientInitGuard);

impl std::fmt::Debug for Tracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tracker")
    }
}

/// Connects the tracker at `address`, as `release`. Call it before anything
/// else runs: threads started earlier wouldn't send.
///
/// # Errors
///
/// [`BadAddress`] if it isn't one.
pub fn start(address: &str, release: &str) -> Result<Tracker, BadAddress> {
    let dsn = address
        .parse::<sentry::types::Dsn>()
        .map_err(|_| BadAddress)?;
    let mut options = sentry::ClientOptions::new()
        .release(release.to_owned())
        .send_default_pii(false)
        .max_breadcrumbs(0);
    options.dsn = Some(dsn);
    Ok(Tracker(sentry::init(options)))
}

/// Sends a failure to the tracker, if one is connected.
pub fn report(fault: &Fault<'_>) {
    if !sentry::Hub::with_active(|hub| hub.client().is_some_and(|client| client.is_enabled())) {
        return;
    }
    let Some(unsent) = admit(fault, Instant::now()) else {
        return;
    };
    let title = if fault.about.is_empty() {
        fault.kind.to_owned()
    } else {
        format!("{}: {}", fault.kind, fault.about)
    };
    let mut tags: BTreeMap<String, String> = fault
        .tags
        .iter()
        .map(|(name, value)| ((*name).to_owned(), cut(value, MAX_TAG_CHARS)))
        .collect();
    if unsent > 0 {
        tags.insert("alike_not_sent".to_owned(), unsent.to_string());
    }
    sentry::capture_event(Event {
        level: match fault.severity {
            Severity::Error => sentry::Level::Error,
            Severity::Warning => sentry::Level::Warning,
        },
        fingerprint: vec![fault.kind.to_owned().into(), fault.about.to_owned().into()].into(),
        exception: Values::from(vec![Exception {
            ty: cut(&title, MAX_TAG_CHARS),
            value: Some(cut(fault.message, MAX_MESSAGE_CHARS)),
            ..Exception::default()
        }]),
        tags,
        ..Event::default()
    });
}

/// Prints `<kind>: <message>`, and sends it as an error.
pub fn problem(kind: &str, message: &str) {
    problem_about(kind, "", message);
}

/// Prints `<kind> (<about>): <message>`, and sends it as an error, apart from
/// the same failure about something else.
pub fn problem_about(kind: &str, about: &str, message: &str) {
    if about.is_empty() {
        eprintln!("{kind}: {message}");
    } else {
        eprintln!("{kind} ({about}): {message}");
    }
    report(&Fault {
        severity: Severity::Error,
        kind,
        about,
        message,
        tags: &[],
    });
}

fn cut(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        None => text.to_owned(),
        Some(_) => text
            .chars()
            .take(most.saturating_sub(1))
            .chain(['…'])
            .collect(),
    }
}

/// One kind of failure lately.
#[derive(Debug)]
struct Lately {
    since: Instant,
    sent: u32,
    unsent: u64,
}

static LATELY: Mutex<Option<HashMap<(String, String), Lately>>> = Mutex::new(None);

/// How many like it went unsent before this one, or `None` when there have
/// been too many like it to send this one either.
fn admit(fault: &Fault<'_>, now: Instant) -> Option<u64> {
    let mut lately = LATELY.lock().unwrap_or_else(PoisonError::into_inner);
    let lately = lately.get_or_insert_with(HashMap::new);
    let key = (fault.kind.to_owned(), fault.about.to_owned());
    if lately.len() >= MOST_KINDS && !lately.contains_key(&key) {
        lately.clear();
    }
    let alike = lately.entry(key).or_insert(Lately {
        since: now,
        sent: 0,
        unsent: 0,
    });
    if now.duration_since(alike.since) >= WINDOW {
        alike.since = now;
        alike.sent = 0;
    }
    if alike.sent >= MOST_ALIKE {
        alike.unsent = alike.unsent.saturating_add(1);
        return None;
    }
    alike.sent = alike.sent.saturating_add(1);
    Some(std::mem::take(&mut alike.unsent))
}

#[cfg(test)]
mod tests {
    use sentry::test::with_captured_events;

    use super::*;

    fn fault<'a>(kind: &'a str, message: &'a str) -> Fault<'a> {
        Fault {
            severity: Severity::Warning,
            kind,
            about: "daily-brief",
            message,
            tags: &[("job", "7")],
        }
    }

    #[test]
    fn a_failure_is_sent_with_what_groups_it_and_what_finds_it() {
        let sent = with_captured_events(|| {
            report(&fault("sent whole", "no model answered"));
            report(&fault("sent whole", &"é".repeat(5_000)));
        });
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].level, sentry::Level::Warning);
        assert_eq!(sent[0].fingerprint, sent[1].fingerprint);
        assert_eq!(sent[0].fingerprint.as_ref(), ["sent whole", "daily-brief"]);
        let exception = &sent[0].exception.values[0];
        assert_eq!(exception.ty, "sent whole: daily-brief");
        assert_eq!(exception.value.as_deref(), Some("no model answered"));
        assert_eq!(sent[0].tags.get("job").map(String::as_str), Some("7"));
        assert!(sent[0].server_name.is_none() && sent[0].user.is_none());
        let long = sent[1].exception.values[0].value.as_deref().unwrap();
        assert_eq!(long.chars().count(), MAX_MESSAGE_CHARS);
    }

    #[test]
    fn a_failure_at_every_poll_is_sent_ten_times_a_minute_and_says_how_many_more() {
        let now = Instant::now();
        let same = fault("at every poll", "the store is down");
        let sent = (0..25).filter(|_| admit(&same, now).is_some()).count();
        assert_eq!(sent, 10);
        assert_eq!(admit(&fault("another kind", ""), now), Some(0));
        assert_eq!(admit(&same, now + WINDOW), Some(15));
        assert_eq!(admit(&same, now + WINDOW), Some(0));
    }

    #[test]
    fn a_bad_address_is_refused_without_repeating_it() {
        let refused = start("http://s3cret-with-no-project@host", "x@1").unwrap_err();
        assert!(!refused.to_string().contains("s3cret"));
    }

    #[test]
    fn nothing_is_sent_with_no_tracker() {
        report(&fault("no tracker", "nobody hears"));
        assert!(!LATELY.lock().unwrap().as_ref().is_some_and(|lately| {
            lately.contains_key(&("no tracker".to_owned(), "daily-brief".to_owned()))
        }));
    }
}
