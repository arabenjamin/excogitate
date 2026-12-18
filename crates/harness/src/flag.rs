//! A plugin's word on an agent's run: what went wrong with the work it did,
//! seen later than the run itself (a check that failed, a review that sent
//! the work back). One flag is noise, as one failed call is; two runs of an
//! agent flagged the same kind are a pattern the picker acts on.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use store::RecordId;
use uuid::Uuid;

/// The record type of a plugin's flag on a run.
pub const FLAG_TYPE: &str = "harness.flag";

/// A flag on one run, as it's kept. One per run and kind: flagging a run
/// the same kind again replaces it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Flag {
    /// The run.
    #[schemars(length(max = 36))]
    pub run: String,
    /// What went wrong, as a short name: runs flagged the same kind went
    /// wrong the same way.
    #[schemars(length(min = 1, max = 32), regex(pattern = r"^[a-z][a-z0-9_]*$"))]
    pub kind: String,
    /// What the plugin saw, for the editor.
    #[schemars(length(min = 1, max = 2048))]
    pub note: String,
    /// Who flagged it: `plugin:<name>`.
    #[schemars(length(max = 128))]
    pub by: String,
    /// When.
    pub at: DateTime<Utc>,
}

/// A run's flag id: one per run and kind.
#[must_use]
pub fn flag_id(run: &str, kind: &str) -> RecordId {
    let seed = format!("harness.flag|{run}|{kind}");
    RecordId::from_uuid(Uuid::new_v5(&Uuid::NAMESPACE_OID, seed.as_bytes()))
}

/// Whether `kind` is a flag's kind: lowercase, digits and underscores, from
/// a letter, at most 32.
#[must_use]
pub fn is_flag_kind(kind: &str) -> bool {
    let mut chars = kind.chars();
    kind.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The runs flagged, as the picker reads them: each run's kinds and notes.
pub type Flagged = std::collections::BTreeMap<String, Vec<(String, String)>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_has_one_flag_per_kind() {
        assert_eq!(flag_id("a", "x"), flag_id("a", "x"));
        assert_ne!(flag_id("a", "x"), flag_id("a", "y"));
        assert_ne!(flag_id("a", "x"), flag_id("b", "x"));
    }

    #[test]
    fn a_kind_is_a_short_name() {
        assert!(is_flag_kind("review_sent_back"));
        assert!(is_flag_kind("ci2"));
        assert!(!is_flag_kind("Review"));
        assert!(!is_flag_kind("_x"));
        assert!(!is_flag_kind("a b"));
        assert!(!is_flag_kind(""));
        assert!(!is_flag_kind(&"a".repeat(33)));
    }
}
