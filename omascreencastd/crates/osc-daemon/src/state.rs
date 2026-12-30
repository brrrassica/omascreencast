//! The on-disk session record (M6-T1/M6-T4).
//!
//! `session.json` is the contract v0.1.x established and the plan keeps
//! (§5.2): the daemon writes which output it created and which outputs it
//! owns, so a crash does not leave a `HEADLESS-*` monitor that nothing can
//! attribute. Writes are atomic (temp file plus rename) so a kill can never
//! leave a half-written record that reconciliation would misread.

use std::io::{self, Write as _};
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
    /// Fields another writer (the Python engine) put in the record.
    ///
    /// `session.json` is shared with `scripts/session.py`, whose identity
    /// guards depend on `pid`/`updatedAt`/`ownedBy`. Dropping them on the
    /// daemon's next save would silently weaken those guards, so unknown
    /// fields are carried through verbatim.
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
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
    /// Fields this writer does not understand, carried through verbatim.
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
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
/// The temporary file is created exclusively (`create_new`) and, where the
/// OS offers it, never follows a symlink: the `<name>.tmp` sibling is a
/// predictable name, so a local attacker who pre-plants a symlink there
/// must not have their target clobbered (the Python side already moved to
/// `mkstemp` in `scripts/_atomic.py` for the same reason). A name that is
/// already taken — a stale tmp, or a planted symlink — fails creation and
/// a fresh name is tried instead. The rename keeps the write atomic.
///
/// Permissions: the temporary is created `0600`, matching the Python
/// writer in `scripts/_atomic.py`. Every reader (the daemon, `session.py`,
/// the QML service through the CLI) runs as the same user, so tightening
/// the mode exposes nothing and stops another local user from reading the
/// owner's session record.
///
/// # Errors
///
/// [`io::Error`] when the directory or file cannot be written.
pub fn save(path: &Path, record: &SessionRecord) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(record)?;
    let (temporary, mut file) = create_temp(path)?;
    let result = file
        .write_all(&bytes)
        .and_then(|()| file.flush())
        .and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        // Do not leave a half-written tmp behind; the target is untouched.
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Create the temporary file the record is staged in, without following
/// anything planted at the predictable tmp name.
///
/// The first choice keeps the historical `<name>.tmp` sibling name. If that
/// name is taken — a stale tmp file, or a pre-planted symlink — creation
/// fails instead of truncating or following it, and a fresh name is tried
/// (exclusive creation makes the fresh name impossible to lose a race for,
/// and `O_NOFOLLOW` closes the swap-in window on Linux).
fn create_temp(path: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    let first = path.with_extension("json.tmp");
    match open_temp(&first) {
        Ok(file) => Ok((first, file)),
        Err(error) if name_unusable(&error) => {
            // Randomized fallback names: nanoseconds plus the pid and an
            // attempt counter, all a same-user attacker already knows but
            // enough to sidestep whatever occupies the first name.
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.subsec_nanos())
                .unwrap_or(0);
            let pid = std::process::id();
            let mut error = error;
            for attempt in 0..8u32 {
                let candidate = path.with_extension(format!("json.tmp.{nonce:x}-{pid}-{attempt}"));
                match open_temp(&candidate) {
                    Ok(file) => return Ok((candidate, file)),
                    Err(retry) if name_unusable(&retry) => error = retry,
                    Err(retry) => return Err(retry),
                }
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

/// Whether a failed tmp creation is worth retrying under a fresh name.
///
/// `AlreadyExists` covers a stale tmp and a planted symlink (`O_EXCL`
/// reports either as an existing name); the loop error covers a symlink
/// swapped in between (`O_NOFOLLOW` reports it as `ELOOP`). Everything
/// else — permissions, a full disk — is a real failure the caller sees.
#[cfg(unix)]
fn name_unusable(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists || error.raw_os_error() == Some(ELOOP)
}

/// `std::fs::OpenOptions` is enough on other platforms: exclusive creation
/// still refuses to follow an existing symlink into a truncate.
#[cfg(not(unix))]
fn name_unusable(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists
}

/// `ELOOP`, the errno `O_NOFOLLOW` reports when the name is a symlink.
#[cfg(unix)]
const ELOOP: i32 = 40;

/// Open a new temporary file exclusively, never following a symlink.
fn open_temp(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // `0600`: same-user readers only, matching the Python state writer.
        options.mode(0o600);
        // Linux `O_NOFOLLOW` (0o400000): the open fails with ELOOP instead
        // of following a symlink planted at this predictable name.
        options.custom_flags(0o4_00000);
    }
    options.open(path)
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
                extra: Default::default(),
            }),
            owned_outputs: vec![String::from("HEADLESS-1")],
            extra: Default::default(),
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
    fn a_planted_symlink_at_the_tmp_name_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        // The attacker's target: a symlink at the predictable tmp name.
        let victim = dir.path().join("secret");
        std::fs::write(&victim, "do not clobber").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("session.json.tmp")).unwrap();

        let record = SessionRecord {
            active: Some(RecordedSession {
                name: String::from("HEADLESS-1"),
                mode: String::from("1280x720x30"),
                phase: String::from("casting"),
                extra: Default::default(),
            }),
            owned_outputs: vec![String::from("HEADLESS-1")],
            extra: Default::default(),
        };
        // Exclusive creation refuses the taken name, a fresh tmp is used,
        // and the record still lands.
        save(&path, &record).unwrap();
        assert_eq!(load(&path).unwrap(), record);
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not clobber",
            "the planted symlink's target must not be clobbered"
        );
    }

    #[test]
    fn a_stale_tmp_file_is_not_truncated_by_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let stale = dir.path().join("session.json.tmp");
        std::fs::write(&stale, "stale tmp").unwrap();
        save(&path, &SessionRecord::default()).unwrap();
        assert_eq!(
            std::fs::read(&stale).unwrap(),
            b"stale tmp",
            "a save must not write through a name it does not own"
        );
        assert_eq!(load(&path).unwrap(), SessionRecord::default());
    }

    #[test]
    fn state_path_follows_xdg() {
        // The environment is process-global, so this only asserts the shape.
        let path = state_path().unwrap();
        assert!(path.ends_with("omascreencast/session.json"));
    }

    #[test]
    fn unknown_fields_from_another_writer_survive_a_save() {
        // The Python engine shares this file and its identity guards read
        // pid/updatedAt; rewriting the record must not silently drop them.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(
            &path,
            r#"{
                "active": {"pid": 4242, "output": "HEADLESS-7", "mode": "1280x720x60",
                           "phase": "casting", "updatedAt": "2026-12-30T00:00:00Z"},
                "ownedOutputs": ["HEADLESS-7"],
                "version": 1,
                "extraTop": {"kept": true}
            }"#,
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        save(&path, &loaded).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"pid\": 4242"), "{text}");
        assert!(text.contains("2026-12-30T00:00:00Z"), "{text}");
        assert!(text.contains("\"version\": 1"), "{text}");
        assert!(text.contains("\"extraTop\""), "{text}");
        assert_eq!(load(&path).unwrap(), loaded);
    }

    #[test]
    #[cfg(unix)]
    fn a_fresh_record_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        save(&path, &SessionRecord::default()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    #[cfg(unix)]
    fn an_existing_record_is_tightened_on_save() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        save(&path, &SessionRecord::default()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
