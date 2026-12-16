//! The on-disk session record (M6-T1/M6-T4).
//!
//! `session.json` is the contract v0.1.x established and the plan keeps
//! (§5.2): the daemon writes which output it created and which outputs it
//! owns, so a crash does not leave a `HEADLESS-*` monitor that nothing can
//! attribute. Writes are atomic (temp file plus rename) so a kill can never
//! leave a half-written record that reconciliation would misread.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The active session as persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedSession {
    /// The `HEADLESS-*` output name.
    ///
    /// The v0.1.x Python recorder wrote this as `output`; accepting both lets
    /// reconciliation clean up a record left by an older install instead of
    /// skipping it as unparseable.
    #[serde(alias = "output")]
    pub name: String,
    /// The committed mode, `WIDTHxHEIGHTxFPS`. Older records did not keep it.
    #[serde(default)]
    pub mode: String,
    /// The last phase the daemon reported.
    #[serde(default)]
    pub phase: String,
}

/// Everything `session.json` holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// The one live session, if any.
    #[serde(default)]
    pub active: Option<RecordedSession>,
    /// Outputs this host created and has not yet removed.
    #[serde(default, rename = "ownedOutputs")]
    pub owned_outputs: Vec<String>,
}

/// The default `session.json` path, matching v0.1.x:
/// `$XDG_STATE_HOME/omascreencast/session.json`.
///
/// # Errors
///
/// [`io::Error`] when the state directory cannot be determined.
pub fn state_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .ok_or_else(|| io::Error::other("neither XDG_STATE_HOME nor HOME is set"))?;
    Ok(base.join("omascreencast").join("session.json"))
}

/// Load the record; a missing file is an empty record.
///
/// # Errors
///
/// [`io::Error`] when the file exists but cannot be read or parsed. A corrupt
/// record is deliberately an error, not a silent reset: resetting would forget
/// outputs the daemon owns and leak them.
pub fn load(path: &Path) -> io::Result<SessionRecord> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SessionRecord::default()),
        Err(error) => Err(error),
    }
}

/// Atomically write the record.
///
/// # Errors
///
/// [`io::Error`] when the directory or file cannot be written.
pub fn save(path: &Path, record: &SessionRecord) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(record)?)?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_is_an_empty_record() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load(&dir.path().join("none.json")).unwrap(),
            SessionRecord::default()
        );
    }

    #[test]
    fn a_record_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let record = SessionRecord {
            active: Some(RecordedSession {
                name: String::from("HEADLESS-1"),
                mode: String::from("1920x1080x60"),
                phase: String::from("casting"),
            }),
            owned_outputs: vec![String::from("HEADLESS-1")],
        };
        save(&path, &record).unwrap();
        assert_eq!(load(&path).unwrap(), record);
        // The v0.1.x field name survives, so the Python and Rust sides agree.
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("ownedOutputs")
        );
    }

    #[test]
    fn a_legacy_record_with_output_and_no_mode_is_still_readable() {
        let json = r#"{
            "active": {"pid": 81381, "output": "HEADLESS-1", "phase": "starting",
                       "updatedAt": "2026-12-16T12:26:39Z"},
            "ownedOutputs": [],
            "version": 1
        }"#;
        let record: SessionRecord = serde_json::from_str(json).unwrap();
        let active = record.active.expect("legacy active session");
        // `output` is adopted as the name so reconciliation removes it.
        assert_eq!(active.name, "HEADLESS-1");
        assert!(active.mode.is_empty());
    }

    #[test]
    fn a_corrupt_record_is_an_error_not_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn state_path_follows_xdg() {
        // The environment is process-global, so this only asserts the shape.
        let path = state_path().unwrap();
        assert!(path.ends_with("omascreencast/session.json"));
    }
}
