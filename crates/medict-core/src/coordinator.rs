//! Dictation lifecycle state machine, ported from Handy's
//! `transcription_coordinator.rs`.
//!
//! Every input (keyboard shortcut, dictation-device button, tray, CLI) goes
//! through one thread, so they share one session: a device button can stop a
//! recording the keyboard started. The release grace (X11 auto-repeat), the
//! hold-vs-tap rule, the presses remembered while the pipeline is busy and the
//! cancel handling are unchanged; Handy's `binding_id` is now an
//! [`InputSource`].

use log::{debug, error, warn};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(30);
const RELEASE_GRACE: Duration = Duration::from_millis(50);

/// Hold-or-toggle: a press at least this long is a hold (Handy's default
/// `hold_threshold_ms`).
pub(crate) const HOLD_THRESHOLD: Duration = Duration::from_millis(300);

/// Where an input came from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InputSource {
    /// The global keyboard shortcut.
    Keyboard,
    /// A dictation device (SpeechMike, PowerMic), by its device id.
    Device(String),
    /// The tray menu.
    Tray,
    /// A command-line flag sent to the running instance.
    Cli,
}

impl InputSource {
    /// Tray and CLI inputs are deliberate one-off edges, never key repeats,
    /// so they are exempt from the debounce.
    fn is_external(&self) -> bool {
        matches!(self, InputSource::Tray | InputSource::Cli)
    }
}

/// One input for the dictation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationInput {
    /// Key or button down. The keyboard follows `Settings.activation`; every
    /// other source is hold-to-record (each release stops).
    Press(InputSource),
    /// Key or button up.
    Release(InputSource),
    /// Starts a dictation, or stops the one running.
    Toggle(InputSource),
    /// Abandons the dictation: nothing is pasted.
    Cancel(InputSource),
    /// Anchors dictation to the focused text field (handled by the core).
    Anchor(InputSource),
    /// Releases the anchor (handled by the core).
    ReleaseAnchor(InputSource),
}

/// How a press/release pair is read (Handy's `ShortcutActivation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Every release stops.
    PushToTalk,
    /// Releases are ignored; the next press stops.
    Toggle,
    /// A long hold stops on release; a tap locks recording until the next press.
    HoldOrToggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PttAction {
    Passthrough,
    DeferRelease,
    CancelRelease,
}

/// A key-up deferred by `RELEASE_GRACE` so a synthesized X11 auto-repeat
/// press can cancel it (#1539). When the grace elapses the hold is resolved
/// by [`CoordinatorState::finish_hold`] (recording) or
/// [`CoordinatorState::finish_pending_hold`] (press remembered while busy).
struct PendingRelease {
    source: InputSource,
    deadline: Instant,
    /// When the key actually went up. The hold duration is measured to this
    /// instant, not to the grace expiry.
    released_at: Instant,
    /// Holds at least this long stop recording; shorter ones lock it on.
    /// Push-to-talk passes zero so every release stops.
    hold_threshold: Duration,
}

/// A press that arrived while the pipeline was still busy processing the
/// previous transcription. Toggle-style triggers flip state on every edge, so
/// dropping a busy press desyncs the parity: the next edge starts a recording
/// nobody will ever stop.
struct PendingPress {
    source: InputSource,
    /// The real key-down time, so a hold that straddles the drain is still
    /// measured from when the user pressed, not from when recording began.
    pressed_at: Instant,
    /// The recording will start locked on when the pipeline drains: set from
    /// the start for toggle, and for hold-or-toggle once the key came back up
    /// within the threshold (a tap). An unlocked pending press is a key we
    /// believe is still held.
    locked: bool,
}

impl PendingPress {
    fn remembered(&self) -> Remembered {
        if self.locked {
            Remembered::Locked
        } else {
            Remembered::Held
        }
    }
}

/// What kind of press is already waiting for the pipeline to drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Remembered {
    /// The key is still down as far as we know.
    Held,
    /// A toggle press or a classified tap: it will start a locked session.
    Locked,
}

/// Bookkeeping for the key press that started the current recording.
struct Hold {
    pressed_at: Instant,
    /// Recording outlives the key: the next press stops it, releases are
    /// ignored. Always set for toggle; set for hold-or-toggle once a release
    /// has been classified as a tap.
    locked: bool,
}

/// What to do with an input that arrives while the pipeline is busy
/// (`Stage::Processing`). `remembered` is the press for the same source
/// already waiting for the pipeline to drain, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusyAction {
    /// Ignore the input entirely.
    Ignore,
    /// Remember the press; start recording when the pipeline finishes.
    Remember,
    /// This press cancels a previously remembered press: two presses during
    /// one busy window net to no-op, exactly as a press stops a locked
    /// session once recording.
    Forget,
}

fn classify_busy_input(is_pressed: bool, mode: Mode, remembered: Option<Remembered>) -> BusyAction {
    use Mode::*;
    match (mode, is_pressed, remembered) {
        // Toggle: presses alternate remember/forget to preserve parity.
        (Toggle, true, Some(_)) => BusyAction::Forget,
        (Toggle, true, None) => BusyAction::Remember,
        // Toggle mode ignores releases.
        (Toggle, false, _) => BusyAction::Ignore,
        // Hold modes: a press while busy means the user is holding the key —
        // start as soon as the pipeline drains. A press on a queued tap stops
        // it (parity); a press while the key is already down is a repeat.
        (PushToTalk | HoldOrToggle, true, None) => BusyAction::Remember,
        (PushToTalk | HoldOrToggle, true, Some(Remembered::Locked)) => BusyAction::Forget,
        (PushToTalk | HoldOrToggle, true, Some(Remembered::Held)) => BusyAction::Ignore,
        // Releases of a held pending press are deferred by the grace window
        // before reaching here and resolved by `finish_pending_hold`; any
        // other release (no press remembered, or already locked) is noise.
        (PushToTalk | HoldOrToggle, false, _) => BusyAction::Ignore,
    }
}

/// Pipeline lifecycle.
#[derive(Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    Recording(InputSource),
    Processing,
}

/// One key/button edge.
struct InputEvent {
    source: InputSource,
    is_pressed: bool,
    mode: Mode,
    /// Hold-or-toggle: minimum press duration that counts as a hold.
    hold_threshold: Duration,
    /// External triggers (tray, CLI) rather than physical keys. They fire on
    /// every edge by design and must never be debounced — dropping one
    /// desyncs toggle parity and wedges recording on.
    external: bool,
    /// When the sender observed the edge, not when the coordinator thread
    /// dequeues it. The coordinator executes `Effect::Start` inline, and the
    /// first activation spends hundreds of milliseconds initializing the
    /// microphone; a release queued behind that block must still be measured
    /// from the real key-up, or a short tap classifies as a hold and the
    /// just-started recording stops with zero samples (#2089).
    received_at: Instant,
}

impl InputEvent {
    /// The hold duration at or above which a release stops recording.
    fn effective_hold_threshold(&self) -> Duration {
        match self.mode {
            Mode::HoldOrToggle => self.hold_threshold,
            // Every release stops; toggle never defers releases at all.
            Mode::PushToTalk | Mode::Toggle => Duration::ZERO,
        }
    }
}

/// A side effect decided by [`CoordinatorState`]; the coordinator thread is
/// the only executor. Keeping decisions pure lets tests drive the exact
/// production transitions without real timers.
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Start { source: InputSource },
    Stop { source: InputSource },
}

/// Commands processed sequentially by the coordinator thread.
enum Command {
    Input(InputEvent),
    Cancel { recording_was_active: bool },
    ProcessingFinished,
    Shutdown,
}

/// Decide whether a key-up should be deferred (so auto-repeat can cancel it)
/// or a key-down cancels a deferred release. `hold_to_talk` is whether a
/// release currently ends the session: true for push-to-talk and for an
/// unlocked hold-or-toggle session, false for toggle and a locked session.
/// `held_source` is the source whose key we believe is down — the one
/// recording, or the one remembered while the pipeline is busy.
fn classify_ptt_event(
    pending_release_source: Option<&InputSource>,
    is_pressed: bool,
    hold_to_talk: bool,
    source: &InputSource,
    held_source: Option<&InputSource>,
) -> PttAction {
    if !hold_to_talk {
        return PttAction::Passthrough;
    }

    if is_pressed {
        if pending_release_source == Some(source) {
            PttAction::CancelRelease
        } else {
            PttAction::Passthrough
        }
    } else if held_source == Some(source) && pending_release_source.is_none() {
        PttAction::DeferRelease
    } else {
        PttAction::Passthrough
    }
}

/// Pure lifecycle state machine: owns every transition decision (release
/// grace, hold-vs-tap classification, debounce, busy-pipeline
/// remember/forget, cancel, drain). Produces [`Effect`]s instead of touching
/// the pipeline, so unit tests exercise the real production logic.
///
/// All three modes run through one machine. A recording starts on key-down
/// in every mode; what differs is how it ends:
///
/// * push-to-talk — every release stops (hold threshold of zero)
/// * toggle — releases are ignored, the next press stops (locked from the start)
/// * hold-or-toggle — a release after a long hold stops; a release after a
///   short tap locks the session, and the next press stops
///
/// Sources share the session: a toggle press (or any press on a locked
/// session) from another source stops it, while a held key's release only
/// counts for the source that holds it.
struct CoordinatorState {
    stage: Stage,
    hold: Option<Hold>,
    last_press: Option<Instant>,
    pending_release: Option<PendingRelease>,
    pending_press: Option<PendingPress>,
}

impl CoordinatorState {
    fn new() -> Self {
        Self {
            stage: Stage::Idle,
            hold: None,
            last_press: None,
            pending_release: None,
            pending_press: None,
        }
    }

    /// Deadline of the deferred release, if any — drives `recv_timeout`.
    fn grace_deadline(&self) -> Option<Instant> {
        self.pending_release.as_ref().map(|p| p.deadline)
    }

    /// Whether the current session (recording, or remembered for the drain)
    /// outlives the key, so releases are ignored and the next press ends it.
    fn is_locked(&self) -> bool {
        self.hold.as_ref().is_some_and(|h| h.locked)
            || self.pending_press.as_ref().is_some_and(|p| p.locked)
    }

    fn on_input(&mut self, input: InputEvent, now: Instant) -> Option<Effect> {
        let pending_release_source = self.pending_release.as_ref().map(|p| &p.source);
        let held_source = match &self.stage {
            Stage::Recording(source) => Some(source),
            Stage::Processing => self.pending_press.as_ref().map(|p| &p.source),
            Stage::Idle => None,
        };
        let hold_to_talk = input.mode != Mode::Toggle && !self.is_locked();

        match classify_ptt_event(
            pending_release_source,
            input.is_pressed,
            hold_to_talk,
            &input.source,
            held_source,
        ) {
            PttAction::CancelRelease => {
                self.pending_release = None;
                return None;
            }
            PttAction::DeferRelease => {
                self.pending_release = Some(PendingRelease {
                    hold_threshold: input.effective_hold_threshold(),
                    source: input.source,
                    deadline: now + RELEASE_GRACE,
                    released_at: now,
                });
                return None;
            }
            PttAction::Passthrough => {}
        }

        // Debounce rapid-fire press events (key repeat / double-tap).
        // Releases in the hold modes are deferred above to absorb X11
        // auto-repeat. External triggers are exempt: each one is a deliberate
        // edge, and dropping it desyncs toggle parity.
        if input.is_pressed && !input.external {
            if self
                .last_press
                .is_some_and(|t| now.duration_since(t) < DEBOUNCE)
            {
                debug!("Debounced press from {:?}", input.source);
                return None;
            }
            self.last_press = Some(now);
        }

        // A busy pipeline can't accept lifecycle changes now: classify the
        // input against any already-remembered press instead of dropping it
        // silently.
        if let Stage::Processing = self.stage {
            // Only one press can be remembered. Once a source has claimed it,
            // inputs from a different source are ignored rather than silently
            // replacing the remembered press and breaking its parity.
            if let Some(pending) = &self.pending_press {
                if pending.source != input.source {
                    debug!(
                        "Ignoring input from {:?}: {:?} is already pending",
                        input.source, pending.source
                    );
                    return None;
                }
            }
            let remembered = self.pending_press.as_ref().map(|p| p.remembered());
            match classify_busy_input(input.is_pressed, input.mode, remembered) {
                BusyAction::Remember => {
                    debug!("Remembering press from {:?}: pipeline busy", input.source);
                    self.pending_press = Some(PendingPress {
                        // Toggle never ends on a release: locked from the start.
                        locked: input.mode == Mode::Toggle,
                        source: input.source,
                        pressed_at: now,
                    });
                }
                BusyAction::Forget => {
                    debug!("Forgetting remembered press from {:?}", input.source);
                    self.pending_press = None;
                }
                BusyAction::Ignore => {
                    debug!("Ignoring input from {:?}: pipeline busy", input.source);
                }
            }
            return None;
        }

        if input.is_pressed {
            match &self.stage {
                Stage::Idle => {
                    // Toggle never ends on a release: locked from the start.
                    let locked = input.mode == Mode::Toggle;
                    return Some(self.begin_recording(input.source, now, locked));
                }
                Stage::Recording(source) => {
                    // A locked session ends on the next press, from any
                    // source. In toggle mode every press ends it, even if the
                    // recording began under a hold mode (the setting changed
                    // mid-recording, or another source toggles) — otherwise
                    // nothing but a cancel could stop it.
                    if self.is_locked() || input.mode == Mode::Toggle {
                        return Some(self.begin_processing(input.source));
                    }
                    // The key is still held (its release will end this
                    // recording), so a repeated press means nothing.
                    if *source == input.source {
                        debug!("Ignoring press from {:?}: key is held", input.source);
                    } else {
                        debug!(
                            "Ignoring press from {:?}: {:?} holds the recording",
                            input.source, source
                        );
                    }
                }
                Stage::Processing => unreachable!("handled above"),
            }
        } else if hold_to_talk
            && matches!(&self.stage, Stage::Recording(source) if *source == input.source)
        {
            // A release that was not deferred (one is already pending for this
            // source): resolve it immediately rather than dropping it.
            let threshold = input.effective_hold_threshold();
            return self.finish_hold(input.source, now, threshold);
        }
        None
    }

    /// The `RELEASE_GRACE` window elapsed with no cancelling press arriving:
    /// resolve the deferred release against whatever that source's key was
    /// holding — the live recording, or a press remembered while busy.
    fn on_grace_expired(&mut self) -> Option<Effect> {
        let pending = self.pending_release.take()?;
        match &self.stage {
            Stage::Recording(source) if *source == pending.source => {
                self.finish_hold(pending.source, pending.released_at, pending.hold_threshold)
            }
            Stage::Processing => {
                self.finish_pending_hold(&pending);
                None
            }
            _ => None,
        }
    }

    /// A press remembered while the pipeline was busy has been released for
    /// real, still before the drain. A completed hold has nothing left to
    /// start; a tap queues a locked session so the drain starts it — the
    /// same hold-vs-tap rule as [`CoordinatorState::finish_hold`].
    fn finish_pending_hold(&mut self, release: &PendingRelease) {
        let Some(pending) = self
            .pending_press
            .as_mut()
            .filter(|p| p.source == release.source)
        else {
            return;
        };
        let held = release
            .released_at
            .saturating_duration_since(pending.pressed_at);
        if held < release.hold_threshold {
            debug!(
                "Tap ({held:?}) from {:?} while busy: will start locked on when the pipeline drains",
                release.source
            );
            pending.locked = true;
        } else {
            debug!(
                "Forgetting remembered press from {:?}: released after a {held:?} hold while busy",
                release.source
            );
            self.pending_press = None;
        }
    }

    /// The key that started the current recording has been released for real.
    /// A hold at least `threshold` long stops recording; anything shorter was a
    /// tap, which locks the session on until the next press.
    fn finish_hold(
        &mut self,
        source: InputSource,
        released_at: Instant,
        threshold: Duration,
    ) -> Option<Effect> {
        let held = self
            .hold
            .as_ref()
            .map(|h| released_at.saturating_duration_since(h.pressed_at))
            // No hold bookkeeping means we cannot tell a tap from a hold;
            // stopping is the safe reading (it is what push-to-talk always did).
            .unwrap_or(Duration::MAX);
        if held >= threshold {
            return Some(self.begin_processing(source));
        }
        if let Some(hold) = &mut self.hold {
            debug!("Tap ({held:?}) from {source:?}: recording locked on until the next press");
            hold.locked = true;
        }
        None
    }

    fn on_cancel(&mut self, recording_was_active: bool) {
        self.pending_release = None;
        // An explicit cancel abandons any remembered start too — the user
        // asked for silence, not a deferred recording.
        self.pending_press = None;
        // Don't reset during processing — wait for the pipeline to finish.
        if !matches!(self.stage, Stage::Processing)
            && (recording_was_active || matches!(self.stage, Stage::Recording(_)))
        {
            self.stage = Stage::Idle;
            self.hold = None;
        }
    }

    fn on_processing_finished(&mut self) -> Option<Effect> {
        self.stage = Stage::Idle;
        self.hold = None;
        let pending = self.pending_press.take()?;
        debug!(
            "Pipeline drained; starting remembered press from {:?}",
            pending.source
        );
        Some(self.begin_recording(pending.source, pending.pressed_at, pending.locked))
    }

    /// Reconcile the optimistic `Stage::Recording` after the executor reports
    /// whether recording actually began (microphone access can be denied).
    fn on_start_result(&mut self, source: &InputSource, started: bool) {
        if !started && matches!(&self.stage, Stage::Recording(s) if s == source) {
            self.stage = Stage::Idle;
            self.hold = None;
        }
    }

    /// Optimistic transition to `Recording`; rolled back via
    /// [`CoordinatorState::on_start_result`] if the effect fails to start
    /// recording for real.
    fn begin_recording(
        &mut self,
        source: InputSource,
        pressed_at: Instant,
        locked: bool,
    ) -> Effect {
        self.stage = Stage::Recording(source.clone());
        self.hold = Some(Hold { pressed_at, locked });
        Effect::Start { source }
    }

    fn begin_processing(&mut self, source: InputSource) -> Effect {
        self.stage = Stage::Processing;
        self.hold = None;
        Effect::Stop { source }
    }
}

/// What the coordinator thread does with its effects.
pub(crate) trait Effects: Send + Sync + 'static {
    /// Start a recording; whether it actually began.
    fn start(&self, source: &InputSource) -> bool;
    /// Stop the recording and process it. Must not block: when processing
    /// ends, call [`Coordinator::notify_processing_finished`].
    fn stop(&self, source: &InputSource);
    /// A cancel arrived while recording or processing: cancel the pipeline.
    /// Runs on the coordinator thread, so it is ordered with every start.
    fn cancelled(&self);
}

/// Serialises all dictation lifecycle events through a single thread to
/// eliminate races between inputs and the transcribe-paste pipeline. The
/// thread is a thin shell: it transports commands to the pure
/// [`CoordinatorState`] and executes the returned [`Effect`]s.
#[derive(Clone)]
pub(crate) struct Coordinator {
    tx: Sender<Command>,
}

impl Coordinator {
    /// Starts the coordinator thread; its handle lets the owner wait for it
    /// to stop after [`shutdown`](Self::shutdown).
    pub(crate) fn spawn(effects: Arc<dyn Effects>) -> (Self, Option<thread::JoinHandle<()>>) {
        let (tx, rx) = mpsc::channel();

        let spawned = thread::Builder::new()
            .name("dictation-coordinator".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut state = CoordinatorState::new();
                    loop {
                        let cmd = if let Some(deadline) = state.grace_deadline() {
                            match rx
                                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                            {
                                Ok(cmd) => cmd,
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    if let Some(effect) = state.on_grace_expired() {
                                        run_effect(&*effects, &mut state, effect);
                                    }
                                    continue;
                                }
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        } else {
                            match rx.recv() {
                                Ok(cmd) => cmd,
                                Err(_) => break,
                            }
                        };

                        match cmd {
                            Command::Input(input) => {
                                // Hold durations are measured edge-to-edge via
                                // the sender's stamp, so time spent blocked in a
                                // prior effect (first-activation mic init)
                                // cannot turn a tap into a hold (#2089).
                                let now = input.received_at;
                                if let Some(effect) = state.on_input(input, now) {
                                    run_effect(&*effects, &mut state, effect);
                                }
                            }
                            Command::Cancel {
                                recording_was_active,
                            } => {
                                // A cancel while transcribing ends the take too.
                                let busy =
                                    recording_was_active || !matches!(state.stage, Stage::Idle);
                                state.on_cancel(recording_was_active);
                                if busy {
                                    effects.cancelled();
                                }
                            }
                            Command::ProcessingFinished => {
                                if let Some(effect) = state.on_processing_finished() {
                                    run_effect(&*effects, &mut state, effect);
                                }
                            }
                            Command::Shutdown => break,
                        }
                    }
                    debug!("Dictation coordinator exited");
                }));
                if let Err(e) = result {
                    error!("Dictation coordinator panicked: {e:?}");
                }
            });
        let handle = match spawned {
            Ok(handle) => Some(handle),
            Err(e) => {
                error!("Failed to start the dictation coordinator: {e}");
                None
            }
        };

        (Self { tx }, handle)
    }

    pub(crate) fn input(&self, source: InputSource, is_pressed: bool, mode: Mode) {
        self.send(Command::Input(InputEvent {
            external: source.is_external(),
            source,
            is_pressed,
            mode,
            hold_threshold: HOLD_THRESHOLD,
            received_at: Instant::now(),
        }));
    }

    pub(crate) fn notify_cancel(&self, recording_was_active: bool) {
        self.send(Command::Cancel {
            recording_was_active,
        });
    }

    pub(crate) fn notify_processing_finished(&self) {
        self.send(Command::ProcessingFinished);
    }

    pub(crate) fn shutdown(&self) {
        self.send(Command::Shutdown);
    }

    fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_err() {
            warn!("Dictation coordinator channel closed");
        }
    }
}

fn run_effect(effects: &dyn Effects, state: &mut CoordinatorState, effect: Effect) {
    match effect {
        Effect::Start { source } => {
            let started = effects.start(&source);
            if !started {
                debug!("Start from {source:?} did not begin recording; staying idle");
            }
            state.on_start_result(&source, started);
        }
        Effect::Stop { source } => effects.stop(&source),
    }
}

#[cfg(test)]
mod tests;
