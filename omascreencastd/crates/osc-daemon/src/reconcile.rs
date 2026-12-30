//! Startup reconciliation of recorded sessions against reality (M6-T1/T4).
//!
//! A crash can leave two kinds of debris: a `HEADLESS-*` output the daemon
//! created, and a `session.json` record pointing at it. Reconciliation
//! removes outputs the record proves are ours and clears the record, so a
//! restart is clean. A `HEADLESS-*` output that is **not** in the record is
//! only reported: it may be the user's own virtual monitor, and removing it
//! behind their back would be worse than leaving it.
//!
//! The daemon keeps its stream in-process, so unlike v0.1.x there is no
//! recorder PID to inspect: if the record names an output that still exists,
//! the output is ours by construction.

use std::collections::BTreeSet;
use std::path::Path;

use crate::output::{OutputError, OutputManager};
use crate::state;

/// The prefix Hyprland gives headless outputs.
pub const HEADLESS_PREFIX: &str = "HEADLESS-";

/// What reconciliation did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Outputs removed because the record proved they were ours.
    pub removed: Vec<String>,
    /// Foreign `HEADLESS-*` outputs left alone, for the user to decide about.
    pub orphans: Vec<String>,
    /// The active session name that was cleared, if any.
    pub cleared_active: Option<String>,
    /// Outputs that could not be removed; they stay in the record for a retry.
    pub errors: Vec<String>,
}

impl ReconcileReport {
    /// Whether anything changed on disk or in the compositor.
    #[must_use]
    pub fn changed(&self) -> bool {
        !self.removed.is_empty() || self.cleared_active.is_some() || !self.errors.is_empty()
    }
}

/// Why reconciliation could not run.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    /// The session record could not be read or written.
    #[error("session record: {0}")]
    State(#[from] std::io::Error),
    /// The compositor could not be queried.
    #[error("compositor: {0}")]
    Output(#[from] OutputError),
}

/// Converge `session.json` with the outputs the compositor reports.
///
/// # Errors
///
/// [`ReconcileError`] when the record or the compositor cannot be read.
pub fn reconcile(
    outputs: &dyn OutputManager,
    path: &Path,
) -> Result<ReconcileReport, ReconcileError> {
    let mut record = state::load(path)?;
    let monitors: BTreeSet<String> = outputs.list_outputs()?.into_iter().collect();
    let mut report = ReconcileReport::default();
    let mut owned: BTreeSet<String> = record.owned_outputs.iter().cloned().collect();

    // The active session is the strongest claim: remove exactly its output.
    if let Some(active) = record.active.take() {
        report.cleared_active = Some(active.name.clone());
        if monitors.contains(&active.name) {
            match outputs.remove_output(&active.name) {
                Ok(()) => {
                    report.removed.push(active.name.clone());
                    owned.remove(&active.name);
                }
                Err(error) => {
                    report.errors.push(format!("{}: {error}", active.name));
                    owned.insert(active.name.clone());
                }
            }
        } else {
            // The output is already gone; the record is all that was left.
            owned.remove(&active.name);
        }
    }

    // Outputs recorded as ours but with no active session (a crash between
    // creation and the active write, or a failed teardown).
    for name in owned.clone() {
        if !monitors.contains(&name) {
            owned.remove(&name);
            continue;
        }
        match outputs.remove_output(&name) {
            Ok(()) => {
                report.removed.push(name.clone());
                owned.remove(&name);
            }
            Err(error) => report.errors.push(format!("{name}: {error}")),
        }
    }

    // Anything headless that is neither active nor owned is somebody else's.
    report.orphans = monitors
        .iter()
        .filter(|name| {
            name.starts_with(HEADLESS_PREFIX)
                && !owned.contains(*name)
                && !report.removed.contains(*name)
        })
        .cloned()
        .collect();

    record.owned_outputs = owned.into_iter().collect();
    state::save(path, &record)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::SessionRecord;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct FakeOutputs {
        monitors: Mutex<Vec<String>>,
        removed: Mutex<Vec<String>>,
        refuse: Mutex<BTreeSet<String>>,
    }

    impl OutputManager for FakeOutputs {
        fn create_headless(&self, _mode: gs_proto::StreamMode) -> Result<String, OutputError> {
            Err(OutputError::HyprlandUnavailable)
        }

        fn remove_output(&self, name: &str) -> Result<(), OutputError> {
            if self.refuse.lock().unwrap().contains(name) {
                return Err(OutputError::Command {
                    operation: "remove",
                    detail: String::from("refused"),
                });
            }
            self.removed.lock().unwrap().push(name.to_owned());
            self.monitors.lock().unwrap().retain(|item| item != name);
            Ok(())
        }

        fn list_outputs(&self) -> Result<Vec<String>, OutputError> {
            Ok(self.monitors.lock().unwrap().clone())
        }
    }

    fn outputs(names: &[&str]) -> FakeOutputs {
        FakeOutputs {
            monitors: Mutex::new(names.iter().map(|name| (*name).to_owned()).collect()),
            ..FakeOutputs::default()
        }
    }

    fn record(dir: &tempfile::TempDir, value: &SessionRecord) -> std::path::PathBuf {
        let path = dir.path().join("session.json");
        state::save(&path, value).unwrap();
        path
    }

    #[test]
    fn a_stale_active_output_is_removed_and_the_record_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = outputs(&["eDP-1", "HEADLESS-1"]);
        let path = record(
            &dir,
            &SessionRecord {
                active: Some(state::RecordedSession {
                    name: String::from("HEADLESS-1"),
                    mode: String::from("1920x1080x60"),
                    phase: String::from("casting"),
                    extra: Default::default(),
                }),
                owned_outputs: vec![String::from("HEADLESS-1")],
                extra: Default::default(),
            },
        );
        let report = reconcile(&outputs, &path).unwrap();
        assert_eq!(report.removed, [String::from("HEADLESS-1")]);
        assert_eq!(report.cleared_active.as_deref(), Some("HEADLESS-1"));
        assert_eq!(outputs.removed.lock().unwrap().as_slice(), ["HEADLESS-1"]);
        let after = state::load(&path).unwrap();
        assert!(after.active.is_none());
        assert!(after.owned_outputs.is_empty());
    }

    #[test]
    fn an_active_output_that_is_already_gone_only_clears_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = outputs(&["eDP-1"]);
        let path = record(
            &dir,
            &SessionRecord {
                active: Some(state::RecordedSession {
                    name: String::from("HEADLESS-2"),
                    mode: String::from("1280x720x60"),
                    phase: String::from("casting"),
                    extra: Default::default(),
                }),
                owned_outputs: vec![String::from("HEADLESS-2")],
                extra: Default::default(),
            },
        );
        let report = reconcile(&outputs, &path).unwrap();
        assert!(report.removed.is_empty());
        assert!(outputs.removed.lock().unwrap().is_empty());
        assert!(state::load(&path).unwrap().owned_outputs.is_empty());
    }

    #[test]
    fn an_owned_orphan_from_a_crash_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = outputs(&["eDP-1", "HEADLESS-3"]);
        let path = record(
            &dir,
            &SessionRecord {
                active: None,
                owned_outputs: vec![String::from("HEADLESS-3")],
                extra: Default::default(),
            },
        );
        let report = reconcile(&outputs, &path).unwrap();
        assert_eq!(report.removed, [String::from("HEADLESS-3")]);
        // A removed output is not also reported as a foreign orphan.
        assert!(report.orphans.is_empty());
        assert!(state::load(&path).unwrap().owned_outputs.is_empty());
    }

    #[test]
    fn a_foreign_headless_output_is_reported_never_removed() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = outputs(&["eDP-1", "HEADLESS-9"]);
        let path = record(&dir, &SessionRecord::default());
        let report = reconcile(&outputs, &path).unwrap();
        assert_eq!(report.orphans, [String::from("HEADLESS-9")]);
        assert!(outputs.removed.lock().unwrap().is_empty());
    }

    #[test]
    fn a_refused_removal_keeps_the_output_recorded_for_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = outputs(&["HEADLESS-4"]);
        outputs
            .refuse
            .lock()
            .unwrap()
            .insert(String::from("HEADLESS-4"));
        let path = record(
            &dir,
            &SessionRecord {
                active: None,
                owned_outputs: vec![String::from("HEADLESS-4")],
                extra: Default::default(),
            },
        );
        let report = reconcile(&outputs, &path).unwrap();
        assert!(!report.errors.is_empty());
        assert_eq!(
            state::load(&path).unwrap().owned_outputs,
            [String::from("HEADLESS-4")]
        );
    }

    #[test]
    fn a_non_headless_output_is_never_touched() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = outputs(&["eDP-1", "DP-1"]);
        let path = record(&dir, &SessionRecord::default());
        let report = reconcile(&outputs, &path).unwrap();
        assert!(report.orphans.is_empty());
        assert!(outputs.removed.lock().unwrap().is_empty());
    }
}
