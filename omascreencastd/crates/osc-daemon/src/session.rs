//! The session manager (M2-T4/T6/T8/T10).
//!
//! One client at a time (D17): [`SessionManager`] holds at most one
//! [`ActiveSession`], and a second `/launch` while one is live is refused with a
//! readable reason rather than interleaving two streams.
//!
//! # Why the manager is the only writer
//!
//! `gs-http` decides *when* to launch and `gs-rtsp` decides *how* to stream, but
//! both must agree on which output and which mode the session committed to.
//! That fact lives here, behind a mutex, so `/launch` creates it and the RTSP
//! loop reads it without either owning the other.
//!
//! # Teardown removes only what we created
//!
//! [`SessionManager::cancel`] removes the exact output name recorded at launch
//! and clears the slot whether or not removal succeeds. The latter is
//! deliberate: a compositor that refuses removal must not wedge the host in a
//! permanently busy state (the output becomes an orphan for M6-T1 to reconcile,
//! not a lock on the session slot).

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gs_http::{LaunchOutcome, SessionController, SessionError};
use gs_proto::ipc::{IpcEvent, phase};
use gs_proto::{StreamMode, dto::LaunchParams};

use crate::ipc::IpcHub;
use crate::output::{HyprlandOutput, OutputManager};
use crate::state::{self, RecordedSession};

/// The mode used when the client omits `mode=` or sends something unparseable.
///
/// This is the D14 default, not a guess: 1080p60 is the cap and the value a
/// client is told it got when it asks for nothing in particular.
pub const DEFAULT_MODE: StreamMode = StreamMode {
    width: 1920,
    height: 1080,
    fps: 60,
};

/// What to do with the virtual output when the client drops (M6-T2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DropPolicy {
    /// Keep the output for the reconnect window so the client can resume.
    #[default]
    Keep,
    /// Remove the output as soon as the drop is observed.
    Remove,
}

impl DropPolicy {
    /// The wire/panel spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Remove => "remove",
        }
    }

    /// Parse the panel's spelling; anything else is not a policy.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "keep" => Some(Self::Keep),
            "remove" => Some(Self::Remove),
            _ => None,
        }
    }

    /// How long the output survives a drop under this policy.
    #[must_use]
    pub fn grace(self, keep_grace: Duration) -> Duration {
        match self {
            Self::Keep => keep_grace,
            Self::Remove => Duration::ZERO,
        }
    }
}

/// The one live stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSession {
    /// The `HEADLESS-*` output name this session created. Teardown removes
    /// exactly this name (M2-T8).
    pub output: String,
    /// The committed mode, already clamped (D14).
    pub mode: StreamMode,
    /// The `rikey` the client sent on `/launch`, which keys the control
    /// channel's AES-GCM messages and, when the client asks for it, the audio
    /// payloads. `None` when the client sent none.
    pub rikey: Option<gs_rtsp::RtspKey>,
    /// The `rikeyid` from `/launch`, the big-endian base of the per-packet
    /// audio IV. `None` when the client sent none.
    pub rikeyid: Option<u32>,
    /// Whether RTSP `PLAY` started the media pipeline for this session.
    pub played: bool,
    /// The IP of the HTTPS peer that launched the session, when the request
    /// carried a parseable address.
    ///
    /// The RTSP plane pins stream ownership to this launcher instead of to
    /// whichever host sends the first RTSP request, so an unpaired host
    /// polling the RTSP port cannot adopt a session another client launched.
    /// `None` keeps the historical first-request pin for launches that carry
    /// no owner (tests, synthetic paths).
    pub owner_ip: Option<IpAddr>,
}

/// How long a session may sit played without any control-channel activity
/// before it is treated as a disconnected client.
///
/// Disconnect detection lives on the ENet control channel, so a client that
/// launched, set up and played and then died *before* connecting ENet would
/// otherwise keep the capture and the headless output alive until the daemon
/// restarted. Half a minute after the play without a single control-channel
/// event, no real client is coming back.
const PLAYED_WITHOUT_CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether a played session has overstayed without control-channel activity.
///
/// `played_at` is when RTSP `PLAY` started the pipeline and `control_seen`
/// the last instant anything arrived on the control channel (a connect or a
/// message). Activity recorded before the play does not count: the client
/// must prove it is still there after the stream started. `None` for either
/// side means the condition cannot be evaluated and the session is left
/// alone.
fn play_without_control_expired(
    played_at: Option<Instant>,
    control_seen: Option<Instant>,
    now: Instant,
    timeout: Duration,
) -> bool {
    let Some(played_at) = played_at else {
        return false;
    };
    if now.duration_since(played_at) < timeout {
        return false;
    }
    control_seen.is_none_or(|seen| seen < played_at)
}

/// The hook the streaming side registers to learn that a session was
/// cancelled.
///
/// HTTP `/cancel`, IPC `SessionCancel` and the reaper all free the slot and
/// remove the output without touching the RTSP [`Connection`], so the capture
/// run would keep encoding against a destroyed output for up to a full
/// teardown cycle — long enough for a relaunching client to get a `200 OK`
/// behind a dying run and a permanently black stream. The hook bridges that
/// gap by signalling the current run's stop flag; see `rtsp.rs` for what it
/// does. It must never join threads or take the connection mutex: a cancel
/// can arrive from a path that already holds it, and joining would trade the
/// stall for a lock-order deadlock with the capture thread.
#[derive(Default)]
struct CancelHook(Mutex<Option<Box<dyn Fn() + Send + Sync>>>);

impl std::fmt::Debug for CancelHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let registered = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        f.debug_struct("CancelHook")
            .field("registered", &registered)
            .finish()
    }
}

/// Owns the single session slot and the output lifecycle.
#[derive(Debug)]
pub struct SessionManager {
    outputs: Arc<dyn OutputManager>,
    hub: IpcHub,
    active: Mutex<Option<ActiveSession>>,
    /// When the client dropped, for the bounded reconnect window (M6-T3).
    disconnected_since: Mutex<Option<Instant>>,
    /// Whether a drop keeps or removes the output (M6-T2).
    drop_policy: Mutex<DropPolicy>,
    /// When the active session last reached RTSP `PLAY`, for the
    /// never-connected detection below.
    played_at: Mutex<Option<Instant>>,
    /// The last instant anything arrived on the control channel, for the
    /// never-connected detection below.
    control_activity: Mutex<Option<Instant>>,
    /// The hook the streaming side registered; invoked when the active
    /// session is cancelled so the capture run can be signalled to stop.
    cancel_hook: CancelHook,
    /// Where the on-disk record lives; `None` in tests that do not persist.
    state_path: Option<PathBuf>,
}

impl SessionManager {
    /// Build a manager over a real `hyprctl` boundary and an event hub.
    #[must_use]
    pub fn new(hub: IpcHub) -> Self {
        Self::with_state(
            Arc::new(HyprlandOutput::new()),
            hub,
            state::state_path().ok(),
        )
    }

    /// Build a manager with an explicit output boundary, for tests.
    #[must_use]
    pub fn with_outputs(outputs: Arc<dyn OutputManager>, hub: IpcHub) -> Self {
        Self::with_state(outputs, hub, None)
    }

    /// Build a manager that persists to `state_path`, for reconciliation tests.
    #[must_use]
    pub fn with_state(
        outputs: Arc<dyn OutputManager>,
        hub: IpcHub,
        state_path: Option<PathBuf>,
    ) -> Self {
        Self {
            outputs,
            hub,
            active: Mutex::new(None),
            disconnected_since: Mutex::new(None),
            drop_policy: Mutex::new(DropPolicy::Keep),
            played_at: Mutex::new(None),
            control_activity: Mutex::new(None),
            cancel_hook: CancelHook::default(),
            state_path,
        }
    }

    /// Register the hook invoked when the active session is cancelled.
    ///
    /// Called once by the RTSP server at bind time, before it can serve a
    /// `PLAY`; a later registration replaces the previous hook.
    pub(crate) fn set_cancel_hook(&self, hook: Box<dyn Fn() + Send + Sync>) {
        *self
            .cancel_hook
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    /// Signal the streaming side that the active session was cancelled.
    ///
    /// Runs with no session-slot lock held (both callers take the slot
    /// first and release it), and a failing lock on the hook side is
    /// tolerated: a cancelled session must still be torn down.
    fn run_cancel_hook(&self) {
        if let Some(hook) = self
            .cancel_hook
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            hook();
        }
    }

    /// Write the record after a slot change.
    ///
    /// `active` is the new session (or `None`), and `removed` names an output
    /// whose removal succeeded and which should leave the owned list. A write
    /// failure is logged, not fatal: streaming must not stop because a state
    /// file is read-only, and the next successful write repairs the record.
    fn persist(&self, active: Option<&ActiveSession>, removed: Option<&str>) {
        let Some(path) = &self.state_path else {
            return;
        };
        let mut record = match state::load(path) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(%error, "could not read the session record; not overwriting it");
                return;
            }
        };
        // Carry through fields another writer (the Python engine) put on the
        // active record: its identity guards read `pid`/`updatedAt`.
        let carried = record
            .active
            .as_ref()
            .map(|recorded| recorded.extra.clone())
            .unwrap_or_default();
        record.active = active.map(|session| RecordedSession {
            name: session.output.clone(),
            mode: session.mode.to_wire(),
            phase: String::from("casting"),
            extra: carried,
        });
        if let Some(session) = active
            && !record.owned_outputs.contains(&session.output)
        {
            record.owned_outputs.push(session.output.clone());
        }
        if let Some(name) = removed {
            record.owned_outputs.retain(|owned| owned != name);
        }
        if let Err(error) = state::save(path, &record) {
            tracing::warn!(%error, "could not persist the session record");
        }
    }

    /// The active session, if any.
    #[must_use]
    pub fn active(&self) -> Option<ActiveSession> {
        self.lock().clone()
    }

    /// Record that RTSP `PLAY` started the media pipeline.
    ///
    /// The play time also starts the never-connected clock: a session played
    /// this long ago with no control-channel activity since belongs to a
    /// client that died before it could connect ([`Self::reap`]).
    pub fn mark_played(&self) {
        if let Some(active) = self.lock().as_mut() {
            active.played = true;
        }
        *self
            .played_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }

    /// Record that the control channel observed the client.
    ///
    /// Any event counts, not only a connect: a client may connect ENet
    /// before `PLAY`, so "connected since the play" is answered by the
    /// freshest event, not by the connection itself.
    pub fn mark_control_activity(&self, now: Instant) {
        *self
            .control_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(now);
    }

    /// Record that the client connection ended while a session is live.
    ///
    /// The session is kept (the TV may reconnect) but the clock starts: after
    /// [`Self::reap`]'s grace window it is torn down with a terminal phase.
    pub fn mark_disconnected(&self, now: Instant) {
        let Some(active) = self.active() else {
            return;
        };
        let mut marker = self
            .disconnected_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if marker.is_some() {
            return;
        }
        *marker = Some(now);
        drop(marker);
        self.hub.emit(&IpcEvent::session_phase(
            &active.output,
            phase::DISCONNECTED,
            Some(String::from("client disconnected; waiting to reconnect")),
        ));
    }

    /// A client came back: stop the reconnect countdown.
    pub fn clear_disconnected(&self) {
        *self
            .disconnected_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Set what a client drop does to the output.
    pub fn set_drop_policy(&self, policy: DropPolicy) {
        *self
            .drop_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// The current drop policy.
    #[must_use]
    pub fn drop_policy(&self) -> DropPolicy {
        *self
            .drop_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Tear the session down if the reconnect window has expired.
    ///
    /// Returns whether it did. This is the terminal state M6-T3 asks for: a
    /// dropped client is never left with a `HEADLESS-*` output forever.
    ///
    /// A session whose client never brought the control channel up is fed
    /// into the same path first: [`Self::mark_disconnected`] starts the same
    /// reconnect countdown the ENet disconnect path uses, and a later call
    /// cancels it when the window expires.
    ///
    /// The teardown is identity-checked ([`Self::cancel_matching`]): a
    /// launch that grabbed the slot between the expiry check and the cancel
    /// step belongs to a different client, and neither its output nor its
    /// clocks may be touched by this session's expiry.
    pub fn reap(&self, now: Instant, keep_grace: Duration) -> bool {
        if play_without_control_expired(
            *self
                .played_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            *self
                .control_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            now,
            PLAYED_WITHOUT_CONTROL_TIMEOUT,
        ) && !self.is_disconnected()
        {
            tracing::warn!(
                "a played session has no control-channel activity; \
                 treating the client as disconnected"
            );
            self.mark_disconnected(now);
        }
        let grace = self.drop_policy().grace(keep_grace);
        let expired = self
            .disconnected_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|since| now.saturating_duration_since(since) >= grace);
        if !expired {
            return false;
        }
        // Name the exact session the expiry belongs to and cancel only
        // that one: the ERROR event below must describe an output the
        // current client actually had.
        let Some(expected) = self.active().map(|active| active.output) else {
            // The slot emptied between the expiry check and here: whoever
            // took it also cleared the clocks, and there is no output left
            // to report.
            self.clear_disconnected();
            return false;
        };
        if !self.cancel_matching(&expected) {
            // A launch replaced the expired session before the teardown
            // ran; cancelling the replacement or reporting the old
            // session's terminal phase to it would be wrong. The next
            // reap tick re-evaluates whoever owns the slot now.
            return false;
        }
        self.hub.emit(&IpcEvent::session_phase(
            &expected,
            phase::ERROR,
            Some(String::from("reconnect window expired; output removed")),
        ));
        true
    }

    fn lock(&self) -> MutexGuard<'_, Option<ActiveSession>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Cancel the session only when it is still the one named
    /// `expected_output`.
    ///
    /// The reaper's teardown is identity-checked: [`Self::reap`] reads the
    /// active session and then cancels, and a launch that grabbed the slot
    /// in between must not be cancelled here, nor receive the expired
    /// session's terminal phase. A different session — or an empty slot —
    /// leaves the world untouched, apart from an emptied slot's clock
    /// reset so a stale marker cannot outlive the session it belonged to.
    ///
    /// Returns whether the named session was cancelled.
    fn cancel_matching(&self, expected_output: &str) -> bool {
        let taken = {
            let mut slot = self.lock();
            match slot.as_ref() {
                Some(active) if active.output == expected_output => slot.take(),
                _ => None,
            }
        };
        let Some(active) = taken else {
            if !self.is_streaming() {
                self.clear_disconnected();
                *self
                    .played_at
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            return false;
        };
        // Same ordering as the public cancel: signal the run first, then
        // remove the output.
        self.run_cancel_hook();
        // A failed removal leaves an orphan for reconciliation, not a
        // stuck session, exactly as the public [`Self::cancel`] treats it.
        let _ = self.teardown(&active);
        true
    }

    /// Remove a session that has been taken out of the slot: reset the
    /// clocks, drop its output, and report the cancellation.
    ///
    /// Shared by [`Self::cancel`] and [`Self::cancel_matching`]; both take
    /// the slot under the session mutex first.
    fn teardown(&self, active: &ActiveSession) -> Result<(), crate::output::OutputError> {
        self.clear_disconnected();
        *self
            .played_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let removal = self.outputs.remove_output(&active.output);
        self.persist(None, removal.is_ok().then_some(active.output.as_str()));
        self.hub.emit(&IpcEvent::session_phase(
            &active.output,
            phase::DISCONNECTED,
            Some(String::from("cancelled")),
        ));
        removal
    }
}

impl SessionController for SessionManager {
    fn launch(
        &self,
        params: &LaunchParams,
        owner_ip: Option<IpAddr>,
    ) -> Result<LaunchOutcome, SessionError> {
        // Hold the slot for the whole create so two concurrent launches cannot
        // both observe an empty slot and race to create two outputs (D17).
        let mut slot = self.lock();
        if let Some(active) = slot.as_ref() {
            return Err(SessionError::Busy(format!(
                "{} is already streaming at {}; only one client may stream at a time",
                active.output,
                active.mode.to_wire()
            )));
        }
        // Reserve the slot before the (possibly slow) compositor call so a
        // second launch sees it occupied.
        let mode = params.stream_mode().unwrap_or(DEFAULT_MODE).clamp();
        let output = self.outputs.create_headless(mode).map_err(|error| {
            SessionError::Unavailable(format!("could not create the stream output: {error}"))
        })?;
        let active = ActiveSession {
            output: output.clone(),
            mode,
            rikey: params
                .rikey
                .as_deref()
                .and_then(|hex| gs_rtsp::RtspKey::from_hex(hex).ok()),
            // Moonlight formats the IV's first four bytes as a signed
            // decimal, so a key id above 0x7FFF_FFFF arrives negative. Cast
            // (do not range-check) to recover the same bit pattern Sunshine
            // reads with `(int)` and reinterprets as big-endian `uint32_t`.
            rikeyid: params.rikeyid.map(|value| value as u32),
            played: false,
            owner_ip,
        };
        *slot = Some(active.clone());
        drop(slot);
        self.clear_disconnected();
        // A new session has not played yet; the previous client's control
        // activity says nothing about this one, and `mark_played` will move
        // the clock when the fresh session plays.
        *self
            .played_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.persist(Some(&active), None);
        self.hub.emit(&IpcEvent::session_phase(
            &output,
            phase::CASTING,
            Some(format!("launch {}", mode.to_wire())),
        ));
        Ok(LaunchOutcome {
            mode,
            session_url: String::new(),
        })
    }

    fn resume(
        &self,
        params: &LaunchParams,
        owner_ip: Option<IpAddr>,
    ) -> Result<LaunchOutcome, SessionError> {
        // A resume while a session is live is the same session: report what it
        // already committed to rather than creating a second output. The live
        // session keeps its recorded owner; only a resume that establishes a
        // session (the `launch` fall-through) records the resuming caller.
        if let Some(active) = self.active() {
            self.clear_disconnected();
            return Ok(LaunchOutcome {
                mode: active.mode,
                session_url: String::new(),
            });
        }
        self.launch(params, owner_ip)
    }

    fn cancel(&self) -> Result<(), SessionError> {
        let Some(active) = self.lock().take() else {
            return Ok(());
        };
        // With the slot released, tell the streaming side before the
        // (possibly slow) output removal: the capture run must start
        // unwinding now, not after the compositor call returns.
        self.run_cancel_hook();
        let removal = self.teardown(&active);
        removal.map_err(|error| {
            // The slot is already cleared above: a failed removal leaves an
            // orphan for reconciliation, not a stuck session.
            SessionError::Unavailable(format!(
                "could not remove output {}: {error}",
                active.output
            ))
        })
    }

    fn is_streaming(&self) -> bool {
        self.active().is_some()
    }

    fn owner_ip(&self) -> Option<IpAddr> {
        self.active().and_then(|active| active.owner_ip)
    }

    fn has_played(&self) -> bool {
        self.active().is_some_and(|active| active.played)
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn apply_drop_policy(&self, policy: &str) {
        if let Some(policy) = DropPolicy::parse(policy) {
            self.set_drop_policy(policy);
        }
    }

    fn drop_policy_name(&self) -> &'static str {
        self.drop_policy().as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct FakeOutputs {
        created: AtomicUsize,
        removed: Mutex<Vec<String>>,
        fail: Mutex<bool>,
    }

    impl OutputManager for FakeOutputs {
        fn create_headless(&self, _mode: StreamMode) -> Result<String, crate::output::OutputError> {
            if *self.fail.lock().unwrap() {
                return Err(crate::output::OutputError::HyprlandUnavailable);
            }
            let index = self.created.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(format!("HEADLESS-{index}"))
        }

        fn remove_output(&self, name: &str) -> Result<(), crate::output::OutputError> {
            self.removed.lock().unwrap().push(name.to_owned());
            Ok(())
        }

        fn list_outputs(&self) -> Result<Vec<String>, crate::output::OutputError> {
            Ok(Vec::new())
        }
    }

    fn manager(fail: bool) -> (Arc<FakeOutputs>, SessionManager) {
        let outputs = Arc::new(FakeOutputs::default());
        *outputs.fail.lock().unwrap() = fail;
        let manager = SessionManager::with_outputs(outputs.clone(), IpcHub::new());
        (outputs, manager)
    }

    fn params(mode: &str) -> LaunchParams {
        LaunchParams::from_pairs([("mode", mode)])
    }

    #[test]
    fn a_launch_creates_one_output_at_the_clamped_mode() {
        let (outputs, manager) = manager(false);
        let outcome = manager.launch(&params("3840x2160x120"), None).unwrap();
        assert_eq!(outcome.mode.to_wire(), "3840x2160x30");
        assert_eq!(outputs.created.load(Ordering::SeqCst), 1);
        let active = manager.active().unwrap();
        assert_eq!(active.output, "HEADLESS-1");
        assert!(manager.is_streaming());
    }

    #[test]
    fn an_absent_mode_falls_back_to_the_default() {
        let (_outputs, manager) = manager(false);
        let outcome = manager.launch(&LaunchParams::default(), None).unwrap();
        assert_eq!(outcome.mode, DEFAULT_MODE);
    }

    #[test]
    fn a_second_launch_is_refused_while_one_is_active() {
        let (_outputs, manager) = manager(false);
        manager.launch(&params("1280x720x60"), None).unwrap();
        let second = manager.launch(&params("1920x1080x60"), None);
        assert!(matches!(second, Err(SessionError::Busy(_))));
    }

    #[test]
    fn resume_reports_the_live_session_rather_than_creating_another() {
        let (outputs, manager) = manager(false);
        let first = manager.launch(&params("1280x720x60"), None).unwrap();
        let resumed = manager.resume(&params("1920x1080x60"), None).unwrap();
        assert_eq!(resumed.mode, first.mode);
        assert_eq!(outputs.created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn resume_starts_a_session_when_none_is_live() {
        let (outputs, manager) = manager(false);
        manager.resume(&params("1280x720x60"), None).unwrap();
        assert_eq!(outputs.created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancel_removes_exactly_the_output_it_created_and_frees_the_slot() {
        let (outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        manager.cancel().unwrap();
        assert_eq!(
            outputs.removed.lock().unwrap().as_slice(),
            [String::from("HEADLESS-1")]
        );
        assert!(!manager.is_streaming());
        // The slot is free again.
        assert!(manager.launch(&params("1920x1080x60"), None).is_ok());
    }

    #[test]
    fn launch_and_cancel_keep_the_record_in_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let outputs = Arc::new(FakeOutputs::default());
        let manager = SessionManager::with_state(outputs, IpcHub::new(), Some(path.clone()));

        manager.launch(&params("1920x1080x60"), None).unwrap();
        let record = state::load(&path).unwrap();
        assert_eq!(record.active.unwrap().name, "HEADLESS-1");
        assert_eq!(record.owned_outputs, [String::from("HEADLESS-1")]);

        manager.cancel().unwrap();
        let record = state::load(&path).unwrap();
        assert!(record.active.is_none());
        assert!(record.owned_outputs.is_empty());
    }

    #[test]
    fn a_disconnected_session_is_reaped_after_the_grace_window() {
        let (outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        let now = Instant::now();
        manager.mark_disconnected(now);
        assert!(!manager.reap(now + Duration::from_secs(29), Duration::from_secs(30)));
        assert!(manager.is_streaming());
        assert!(manager.reap(now + Duration::from_secs(31), Duration::from_secs(30)));
        assert!(!manager.is_streaming());
        assert_eq!(
            outputs.removed.lock().unwrap().as_slice(),
            [String::from("HEADLESS-1")]
        );
    }

    #[test]
    fn the_remove_policy_reaps_immediately_and_keep_waits() {
        let (outputs, remove_manager) = manager(false);
        remove_manager
            .launch(&params("1920x1080x60"), None)
            .unwrap();
        let now = Instant::now();
        remove_manager.set_drop_policy(DropPolicy::Remove);
        remove_manager.mark_disconnected(now);
        assert!(remove_manager.reap(now + Duration::from_millis(1), Duration::from_secs(30)));
        assert!(!remove_manager.is_streaming());
        assert_eq!(
            outputs.removed.lock().unwrap().as_slice(),
            [String::from("HEADLESS-1")]
        );

        let (_outputs, keep_manager) = manager(false);
        keep_manager.launch(&params("1920x1080x60"), None).unwrap();
        keep_manager.set_drop_policy(DropPolicy::Keep);
        keep_manager.mark_disconnected(now);
        assert!(!keep_manager.reap(now + Duration::from_secs(29), Duration::from_secs(30)));
        assert!(keep_manager.is_streaming());
    }

    #[test]
    fn the_drop_policy_parses_only_known_values() {
        assert_eq!(DropPolicy::parse("keep"), Some(DropPolicy::Keep));
        assert_eq!(DropPolicy::parse("remove"), Some(DropPolicy::Remove));
        assert_eq!(DropPolicy::parse("sometimes"), None);
        assert_eq!(DropPolicy::default(), DropPolicy::Keep);
    }

    #[test]
    fn a_resume_clears_the_reconnect_window() {
        let (_outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        let now = Instant::now();
        manager.mark_disconnected(now);
        manager.resume(&params("1920x1080x60"), None).unwrap();
        assert!(!manager.reap(now + Duration::from_secs(60), Duration::from_secs(30)));
        assert!(manager.is_streaming());
    }

    #[test]
    fn reaping_without_a_disconnect_is_a_no_op() {
        let (_outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        assert!(!manager.reap(Instant::now(), Duration::from_secs(0)));
        assert!(manager.is_streaming());
    }

    #[test]
    fn reaping_cancels_only_the_session_the_expiry_belongs_to() {
        // The race the reaper can hit: the expired session A is read, then
        // a new client launches B, and only then does the cancel step run.
        // The identity-checked helper the reaper now uses must refuse to
        // cancel B (or emit A's terminal phase for it) when the name does
        // not match.
        let (outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        manager.mark_disconnected(Instant::now());
        // A is gone and B owns the slot, exactly as the interleaving
        // between reap's expiry check and cancel step would produce.
        manager.cancel().unwrap();
        manager.launch(&params("1920x1080x60"), None).unwrap();
        assert_eq!(manager.active().unwrap().output, "HEADLESS-2");

        assert!(!manager.cancel_matching("HEADLESS-1"));
        assert!(
            manager.is_streaming(),
            "the replacement session must survive the expired one's reap"
        );
        assert_eq!(
            outputs.removed.lock().unwrap().as_slice(),
            [String::from("HEADLESS-1")],
            "only A's output was ever removed, by A's own cancel"
        );

        // The same helper still cancels when the name matches.
        assert!(manager.cancel_matching("HEADLESS-2"));
        assert!(!manager.is_streaming());
        assert_eq!(
            outputs.removed.lock().unwrap().as_slice(),
            [String::from("HEADLESS-1"), String::from("HEADLESS-2")]
        );
    }

    #[test]
    fn reaping_an_emptied_slot_is_a_no_op() {
        // The session the window expired for was already cancelled: the
        // reap must not report anything and must not leave the stale
        // reconnect marker behind.
        let (outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        let now = Instant::now();
        manager.mark_disconnected(now);
        manager.cancel().unwrap();
        assert!(!manager.reap(now + Duration::from_secs(31), Duration::from_secs(30)));
        assert!(!manager.is_streaming());
        assert_eq!(
            outputs.removed.lock().unwrap().as_slice(),
            [String::from("HEADLESS-1")]
        );
        assert!(
            !manager.is_disconnected(),
            "a stale marker must not outlive the session it belonged to"
        );
    }

    #[test]
    fn marking_disconnected_without_a_session_is_a_no_op() {
        let (_outputs, manager) = manager(false);
        manager.mark_disconnected(Instant::now());
        assert!(!manager.reap(Instant::now(), Duration::from_secs(0)));
    }

    #[test]
    fn play_without_control_activity_expires_only_past_the_window_and_since_the_play() {
        let now = Instant::now();
        let timeout = PLAYED_WITHOUT_CONTROL_TIMEOUT;
        // No play: never.
        assert!(!play_without_control_expired(None, None, now, timeout));
        // Played just now: inside the window.
        assert!(!play_without_control_expired(
            Some(now - Duration::from_secs(5)),
            None,
            now,
            timeout
        ));
        // Played long ago with no control activity at all: a dead client.
        assert!(play_without_control_expired(
            Some(now - timeout - Duration::from_secs(1)),
            None,
            now,
            timeout
        ));
        // Control activity before the play does not count.
        assert!(play_without_control_expired(
            Some(now - timeout - Duration::from_secs(1)),
            Some(now - timeout - Duration::from_secs(2)),
            now,
            timeout
        ));
        // Control activity since the play: a live client, never expired.
        assert!(!play_without_control_expired(
            Some(now - timeout - Duration::from_secs(1)),
            Some(now - Duration::from_secs(1)),
            now,
            timeout
        ));
    }

    #[test]
    fn a_session_played_without_any_control_activity_is_treated_as_disconnected() {
        let (outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        manager.mark_played();
        let after_play = Instant::now();
        // Still inside the window: nothing happens.
        assert!(!manager.reap(
            after_play + PLAYED_WITHOUT_CONTROL_TIMEOUT - Duration::from_secs(1),
            Duration::from_secs(30)
        ));
        assert!(manager.is_streaming());
        // Past the window: the session is marked for the same reconnect
        // window an ENet disconnect uses, and the output survives until it
        // expires.
        let marked = after_play + PLAYED_WITHOUT_CONTROL_TIMEOUT + Duration::from_secs(1);
        assert!(!manager.reap(marked, Duration::from_secs(30)));
        assert!(manager.is_streaming());
        assert!(manager.is_disconnected());
        // The reconnect window then tears it down like any drop.
        assert!(manager.reap(marked + Duration::from_secs(31), Duration::from_secs(30)));
        assert!(!manager.is_streaming());
        assert_eq!(
            outputs.removed.lock().unwrap().as_slice(),
            [String::from("HEADLESS-1")]
        );
        // The play clock is cleared with the slot, so a fresh session does
        // not inherit the countdown.
        assert!(manager.launch(&params("1920x1080x60"), None).is_ok());
        assert!(!manager.is_disconnected());
    }

    #[test]
    fn a_session_with_control_activity_after_the_play_is_left_alone() {
        let (_outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        manager.mark_played();
        // The client connected before the play and pings again after it.
        manager.mark_control_activity(Instant::now() - Duration::from_secs(10));
        manager.mark_control_activity(Instant::now());
        let now = Instant::now();
        assert!(!manager.reap(
            now + PLAYED_WITHOUT_CONTROL_TIMEOUT * 2,
            Duration::from_secs(30)
        ));
        assert!(!manager.is_disconnected());
        assert!(manager.is_streaming());
    }

    #[test]
    fn a_session_that_never_played_is_never_reaped_for_the_missing_control_channel() {
        let (_outputs, manager) = manager(false);
        manager.launch(&params("1920x1080x60"), None).unwrap();
        let now = Instant::now();
        assert!(!manager.reap(
            now + PLAYED_WITHOUT_CONTROL_TIMEOUT * 2,
            Duration::from_secs(30)
        ));
        assert!(manager.is_streaming());
        assert!(!manager.is_disconnected());
    }

    #[test]
    fn cancel_with_no_session_is_a_no_op() {
        let (outputs, manager) = manager(false);
        manager.cancel().unwrap();
        assert!(outputs.removed.lock().unwrap().is_empty());
    }

    #[test]
    fn cancel_signals_the_cancellation_hook_only_for_a_session() {
        let (_outputs, manager) = manager(false);
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_cancelled = Arc::clone(&cancelled);
        manager.set_cancel_hook(Box::new(move || {
            hook_cancelled.store(true, Ordering::SeqCst);
        }));
        // No session: nothing to cancel, so the hook stays quiet.
        manager.cancel().unwrap();
        assert!(!cancelled.load(Ordering::SeqCst));
        // A real cancellation reaches the hook, which is how the streaming
        // side learns to signal its capture run.
        manager.launch(&params("1920x1080x60"), None).unwrap();
        manager.cancel().unwrap();
        assert!(cancelled.load(Ordering::SeqCst));
    }

    #[test]
    fn a_failed_output_creation_is_unavailable_not_busy() {
        let (_outputs, manager) = manager(true);
        let result = manager.launch(&params("1920x1080x60"), None);
        assert!(matches!(result, Err(SessionError::Unavailable(_))));
        // The slot never became occupied.
        assert!(!manager.is_streaming());
    }
}
