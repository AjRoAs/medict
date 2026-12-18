//! The dictation flow with a fake pipeline: coordinator → pipeline → text
//! pipeline → paste, and the events and notices it produces.

use crossbeam_channel::Receiver;
use medict_core::dictation::{active_profile, Dictation, DictationError, Pipeline};
use medict_core::{
    Activation, CoreEvent, DictationInput, DictationState, Host, InputSource, NoticeCode,
    NoticeLevel, Paths, ProfileStore, SettingsStore, StreamingOutput,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Raw transcript the fake returns; the active "General" profile turns the
/// number words into digits and units.
const RAW: &str = "la dosis es de tres coma cinco miligramos";

#[derive(Default)]
struct Fake {
    raw: Mutex<String>,
    previous: Mutex<Option<(char, bool)>>,
    start_error: Mutex<Option<DictationError>>,
    stop_error: Mutex<Option<DictationError>>,
    panic_in_stop: AtomicBool,
    slow_cancel_ms: AtomicUsize,
    paste_fails: AtomicBool,
    silent: AtomicBool,
    /// While set, `stop` blocks until it is cleared (a busy pipeline).
    hold_stop: AtomicBool,
    window: Mutex<Option<u64>>,
    started: AtomicUsize,
    stopped: AtomicUsize,
    cancelled: AtomicUsize,
    pasted: Mutex<Vec<String>>,
    clipboard: Mutex<Vec<String>>,
}

impl Pipeline for Fake {
    fn start(&self) -> Result<(), DictationError> {
        if let Some(e) = self.start_error.lock().unwrap().clone() {
            return Err(e);
        }
        self.started.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&self) -> Result<String, DictationError> {
        self.stopped.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.hold_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.panic_in_stop.swap(false, Ordering::SeqCst) {
            panic!("pipeline bug");
        }
        if let Some(e) = self.stop_error.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.raw.lock().unwrap().clone())
    }

    fn cancel(&self) {
        // Stopping a real recorder can take a while.
        std::thread::sleep(Duration::from_millis(
            self.slow_cancel_ms.load(Ordering::SeqCst) as u64,
        ));
        self.cancelled.fetch_add(1, Ordering::SeqCst);
    }

    fn preceding_character(&self) -> Option<(char, bool)> {
        *self.previous.lock().unwrap()
    }

    fn paste(&self, text: &str) -> anyhow::Result<()> {
        if self.paste_fails.load(Ordering::SeqCst) {
            anyhow::bail!("could not send the paste keystroke");
        }
        self.pasted.lock().unwrap().push(text.to_string());
        Ok(())
    }

    fn copy_to_clipboard(&self, text: &str) -> anyhow::Result<()> {
        self.clipboard.lock().unwrap().push(text.to_string());
        Ok(())
    }

    fn active_window_id(&self) -> Option<u64> {
        *self.window.lock().unwrap()
    }

    fn input_silent(&self) -> bool {
        self.silent.load(Ordering::SeqCst)
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    host: Host,
    rx: Receiver<CoreEvent>,
    settings: SettingsStore,
    profiles: ProfileStore,
    fake: Arc<Fake>,
    dictation: Dictation,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(|_| {})
    }

    fn with(setup: impl FnOnce(&Fake)) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let (host, rx) = Host::new(Paths::in_dir(tmp.path()));
        let settings = SettingsStore::load(&host);
        // Press/Release from the keyboard stop on release (no tap-to-lock).
        settings
            .update(|s| s.activation = Activation::Hold)
            .unwrap();
        let profiles = ProfileStore::load(&host);
        let fake = Arc::new(Fake::default());
        *fake.raw.lock().unwrap() = RAW.to_string();
        setup(&fake);
        let dictation = Dictation::new(
            host.clone(),
            settings.clone(),
            profiles.clone(),
            fake.clone(),
        );
        Rig {
            _tmp: tmp,
            host,
            rx,
            settings,
            profiles,
            fake,
            dictation,
        }
    }

    fn input(&self, input: DictationInput) {
        self.dictation.input(input);
        // Keyboard presses closer than 30 ms are debounced as key repeat.
        std::thread::sleep(Duration::from_millis(60));
    }

    fn processed(&self, raw: &str) -> String {
        let profile = active_profile(&self.settings.get(), &self.profiles);
        medict_core::text::process(raw, &profile)
    }

    /// Events until `stop` matches one (included), or panics after 5 s.
    fn events_until(&self, stop: impl Fn(&CoreEvent) -> bool) -> Vec<CoreEvent> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(e) => {
                    let done = stop(&e);
                    events.push(e);
                    if done {
                        return events;
                    }
                }
                Err(_) => panic!("timed out; events so far: {events:?}"),
            }
        }
    }

    /// Events until the dictation is back to Idle after `Transcribing`.
    fn events_until_done(&self) -> Vec<CoreEvent> {
        let seen_transcribing = std::cell::Cell::new(false);
        self.events_until(|e| match e {
            CoreEvent::State(DictationState::Transcribing) => {
                seen_transcribing.set(true);
                false
            }
            CoreEvent::State(DictationState::Idle) => seen_transcribing.get(),
            _ => false,
        })
    }

    /// Everything that arrives within `ms`.
    fn drain_for(&self, ms: u64) -> Vec<CoreEvent> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut events = Vec::new();
        while let Ok(e) = self
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            events.push(e);
        }
        events
    }

    fn live(&self, committed: &str) {
        self.host.emit(CoreEvent::LiveText {
            committed: committed.to_string(),
            tentative: String::new(),
        });
    }

    fn wait_pasted(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.fake.pasted.lock().unwrap().len() < n {
            assert!(Instant::now() < deadline, "no paste arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn states(events: &[CoreEvent]) -> Vec<DictationState> {
    events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::State(s) => Some(*s),
            _ => None,
        })
        .collect()
}

fn pasted(events: &[CoreEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Pasted { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn notices(events: &[CoreEvent]) -> Vec<NoticeCode> {
    events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Notice(n) => Some(n.code),
            _ => None,
        })
        .collect()
}

use DictationState::*;

#[test]
fn standalone_undo_never_pastes_into_an_external_target() {
    let rig = Rig::with(|f| {
        *f.raw.lock().unwrap() = "Medict deshaz el último dictado.".into();
    });
    rig.profiles
        .update("general", |p| {
            p.punctuation = medict_core::PunctuationMode::Dictated;
        })
        .unwrap();
    rig.input(DictationInput::Press(InputSource::Keyboard));
    rig.input(DictationInput::Release(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert!(notices(&events).contains(&NoticeCode::UndoUnavailable));
    assert!(rig.fake.pasted.lock().unwrap().is_empty());
}

#[test]
fn dictated_correction_edits_only_the_pending_paste() {
    let rig = Rig::with(|f| {
        *f.raw.lock().unwrap() = "lesión derecha. Medict corrige derecha por izquierda".into();
    });
    rig.profiles
        .update("general", |p| {
            p.punctuation = medict_core::PunctuationMode::Dictated;
        })
        .unwrap();
    rig.input(DictationInput::Press(InputSource::Keyboard));
    rig.input(DictationInput::Release(InputSource::Keyboard));
    assert_eq!(pasted(&rig.events_until_done()), ["Lesión izquierda."]);
    assert_eq!(*rig.fake.pasted.lock().unwrap(), ["Lesión izquierda."]);
}

#[test]
fn hold_records_and_pastes() {
    let rig = Rig::new();
    rig.input(DictationInput::Press(InputSource::Keyboard));
    rig.input(DictationInput::Release(InputSource::Keyboard));
    let events = rig.events_until_done();

    assert_eq!(states(&events), [Recording, Transcribing, Pasting, Idle]);
    let expected = rig.processed(RAW);
    assert_ne!(expected, RAW, "the profile must change the raw text");
    assert!(expected.contains("3,5 mg"), "{expected}");
    assert_eq!(pasted(&events), std::slice::from_ref(&expected));
    assert_eq!(*rig.fake.pasted.lock().unwrap(), [expected]);
}

#[test]
fn toggle_twice() {
    let rig = Rig::new();
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    assert_eq!(states(&events), [Recording, Transcribing, Pasting, Idle]);
    assert_eq!(pasted(&events), [rig.processed(RAW)]);
}

#[test]
fn device_and_keyboard_share_state() {
    let rig = Rig::new();
    rig.input(DictationInput::Press(InputSource::Device("d1".into())));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    assert_eq!(states(&events), [Recording, Transcribing, Pasting, Idle]);
    assert_eq!(rig.fake.started.load(Ordering::SeqCst), 1);
    assert_eq!(rig.fake.stopped.load(Ordering::SeqCst), 1);
    assert_eq!(pasted(&events), [rig.processed(RAW)]);
}

#[test]
fn cancel_mid_recording() {
    let rig = Rig::new();
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Cancel(InputSource::Keyboard));
    let events = rig.drain_for(300);

    assert_eq!(states(&events), [Recording, Idle]);
    assert!(pasted(&events).is_empty());
    assert!(rig.fake.cancelled.load(Ordering::SeqCst) >= 1);
    assert_eq!(rig.fake.stopped.load(Ordering::SeqCst), 0);
    assert!(rig.fake.pasted.lock().unwrap().is_empty());

    // The next press starts a fresh dictation.
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(pasted(&events), [rig.processed(RAW)]);
}

#[test]
fn device_disconnect_cancels() {
    let rig = Rig::new();
    let d1 = InputSource::Device("d1".into());
    rig.input(DictationInput::Press(d1.clone()));
    rig.input(DictationInput::Cancel(d1));
    let events = rig.drain_for(300);

    assert_eq!(states(&events), [Recording, Idle]);
    assert!(pasted(&events).is_empty());
    assert!(rig.fake.pasted.lock().unwrap().is_empty());
}

#[test]
fn no_model_notice() {
    let rig = Rig::with(|f| *f.start_error.lock().unwrap() = Some(DictationError::NoModel));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until(|e| matches!(e, CoreEvent::State(Idle)));

    assert_eq!(notices(&events), [NoticeCode::NoModelSelected]);
    assert_eq!(states(&events), [Idle]);
    assert_eq!(rig.fake.started.load(Ordering::SeqCst), 0);

    // Not stuck: once a model exists the next toggle records.
    *rig.fake.start_error.lock().unwrap() = None;
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(states(&events), [Recording, Transcribing, Pasting, Idle]);
}

#[test]
fn paste_failure_notice() {
    let rig = Rig::with(|f| f.paste_fails.store(true, Ordering::SeqCst));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    assert_eq!(notices(&events), [NoticeCode::PasteFailed]);
    assert_eq!(states(&events).last(), Some(&Idle));
    assert!(pasted(&events).is_empty());

    // The next successful dictation clears it.
    rig.fake.paste_fails.store(false, Ordering::SeqCst);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    let cleared = events
        .iter()
        .position(|e| *e == CoreEvent::NoticeCleared(NoticeCode::PasteFailed))
        .expect("PasteFailed cleared");
    let pasted_at = events
        .iter()
        .position(|e| matches!(e, CoreEvent::Pasted { .. }))
        .unwrap();
    assert!(cleared < pasted_at);
}

#[test]
fn transcription_failure_and_silence_notices() {
    let rig = Rig::new();
    // Nothing came out of a silent microphone.
    rig.fake.raw.lock().unwrap().clear();
    rig.fake.silent.store(true, Ordering::SeqCst);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(notices(&events), [NoticeCode::MicrophoneSilent]);
    assert_eq!(states(&events), [Recording, Transcribing, Idle]);

    // A failed transcription is reported; a cancelled one is not.
    *rig.fake.stop_error.lock().unwrap() = Some(DictationError::Failed("boom".into()));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(notices(&events), [NoticeCode::TranscriptionFailed]);
    assert!(pasted(&events).is_empty());

    *rig.fake.stop_error.lock().unwrap() = Some(DictationError::Cancelled);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert!(notices(&events).is_empty());
}

#[test]
fn start_failure_raises_its_notice() {
    let notice = medict_core::Notice::new(NoticeCode::MicrophoneUnavailable).with_detail("denied");
    let rig = Rig::with(|f| {
        *f.start_error.lock().unwrap() = Some(DictationError::StartFailed(notice.clone()))
    });
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until(|e| matches!(e, CoreEvent::State(Idle)));
    assert!(events.contains(&CoreEvent::Notice(notice)));
}

/// Ported from the original coordinator: a press while the previous
/// dictation is still transcribing is remembered and starts recording when
/// the pipeline drains.
#[test]
fn press_while_busy_is_queued() {
    let rig = Rig::with(|f| f.hold_stop.store(true, Ordering::SeqCst));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.events_until(|e| matches!(e, CoreEvent::State(Transcribing)));

    // Busy: this press is remembered, not dropped and not started yet.
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    assert_eq!(rig.fake.started.load(Ordering::SeqCst), 1);

    rig.fake.hold_stop.store(false, Ordering::SeqCst);
    let events = rig.events_until(|e| matches!(e, CoreEvent::State(Recording)));
    assert_eq!(states(&events), [Pasting, Idle, Recording]);
    assert_eq!(rig.fake.started.load(Ordering::SeqCst), 2);

    rig.input(DictationInput::Cancel(InputSource::Keyboard));
}

#[test]
fn preview_mode_pastes_once_at_the_end() {
    let rig = Rig::new();
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.live("la dosis es");
    rig.live("la dosis es de tres coma");
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(*rig.fake.pasted.lock().unwrap(), [rig.processed(RAW)]);
    assert_eq!(pasted(&events), [rig.processed(RAW)]);
}

fn progressive_rig(setup: impl FnOnce(&Fake)) -> Rig {
    let rig = Rig::with(|f| {
        *f.window.lock().unwrap() = Some(1);
        setup(f)
    });
    rig.settings
        .update(|s| s.streaming_output = StreamingOutput::Progressive)
        .unwrap();
    rig
}

#[test]
fn progressive_pastes_fragments_as_they_commit() {
    let first = "el paciente refiere dolor torácico intenso desde ayer";
    let full = format!("{first} por la tarde sin fiebre");
    let rig = progressive_rig(|f| *f.raw.lock().unwrap() = full.clone());
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.live(first);
    rig.wait_pasted(1);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    let pastes = rig.fake.pasted.lock().unwrap().clone();
    assert!(pastes.len() >= 2, "{pastes:?}");
    assert_eq!(pastes.concat(), rig.processed(&full));
    assert_eq!(pasted(&events), [rig.processed(&full)]);
    assert!(notices(&events).is_empty());
}

#[test]
fn progressive_stops_on_focus_change() {
    let first = "el paciente refiere dolor torácico intenso desde ayer";
    let second = format!("{first} por la tarde sin fiebre");
    let full = format!("{second} ni vómitos");
    let rig = progressive_rig(|f| *f.raw.lock().unwrap() = full.clone());
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.live(first);
    rig.wait_pasted(1);
    let pasted_before = rig.fake.pasted.lock().unwrap().clone();

    // The user switched windows: later fragments must not be pasted.
    *rig.fake.window.lock().unwrap() = Some(2);
    rig.live(&second);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    assert_eq!(*rig.fake.pasted.lock().unwrap(), pasted_before);
    assert!(notices(&events).contains(&NoticeCode::FocusChangedDuringProgressive));
    let clipboard = rig.fake.clipboard.lock().unwrap().clone();
    assert_eq!(clipboard.len(), 1, "{clipboard:?}");
    // Nothing is lost: pasted + clipboard is the whole processed text.
    let whole = rig.processed(&full);
    let pasted_text = pasted_before.concat();
    assert!(whole.starts_with(&pasted_text));
    assert_eq!(clipboard[0], whole[pasted_text.len()..].trim_start());
    assert_eq!(pasted(&events), [pasted_text]);
}

#[test]
fn no_duplicate_paste_when_final_matches_committed() {
    let first = "el paciente refiere dolor torácico intenso";
    let full = format!("{first} desde ayer por la tarde");
    let rig = progressive_rig(|f| *f.raw.lock().unwrap() = full.clone());
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.live(first);
    rig.live(&full);
    rig.wait_pasted(1);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    let pastes = rig.fake.pasted.lock().unwrap().concat();
    assert_eq!(pastes, rig.processed(&full), "no text pasted twice");
    assert_eq!(pasted(&events), [rig.processed(&full)]);
    assert!(rig.fake.clipboard.lock().unwrap().is_empty());
}

#[test]
fn progressive_final_that_does_not_extend_committed_pastes_nothing_more() {
    let first = "el paciente refiere dolor torácico intenso";
    let rig = progressive_rig(|f| *f.raw.lock().unwrap() = "otra cosa distinta".into());
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.live(&format!("{first} desde"));
    rig.wait_pasted(1);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    // Only what was fed (the committed words) comes out, once; the final
    // text is not lost: it goes to the clipboard, processed, unpasted.
    let pastes = rig.fake.pasted.lock().unwrap().concat();
    assert_eq!(pastes, rig.processed(first));
    assert_eq!(
        *rig.fake.clipboard.lock().unwrap(),
        [rig.processed("otra cosa distinta")]
    );
    // The user is told the rest is on the clipboard.
    let notice = events
        .iter()
        .find_map(|e| match e {
            CoreEvent::Notice(n) if n.code == NoticeCode::ProgressiveIncomplete => Some(n),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no ProgressiveIncomplete notice: {events:?}"));
    assert_eq!(notice.level, NoticeLevel::Warning);
}

/// The final text differs from the committed live text only in whitespace
/// (a single-chunk transcript with a leading space; the live text trimmed):
/// everything is pasted, nothing goes to the clipboard, no notice.
#[test]
fn progressive_final_with_extra_whitespace_still_pastes_everything() {
    let first = "el paciente refiere dolor torácico intenso";
    let full = format!("{first} desde ayer  por la tarde");
    let raw = format!(" {full} ");
    let rig = progressive_rig(|f| *f.raw.lock().unwrap() = raw.clone());
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.live(&format!("{first} desde"));
    rig.wait_pasted(1);
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();

    let pastes = rig.fake.pasted.lock().unwrap().concat();
    assert_eq!(pastes, rig.processed(&full));
    assert!(
        rig.fake.clipboard.lock().unwrap().is_empty(),
        "{:?}",
        rig.fake.clipboard.lock().unwrap()
    );
    assert!(notices(&events).is_empty(), "{events:?}");
}

#[test]
fn progressive_cancel_pastes_nothing_more() {
    let first = "el paciente refiere dolor torácico intenso";
    let rig = progressive_rig(|_| {});
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.live(&format!("{first} desde"));
    rig.wait_pasted(1);
    let before = rig.fake.pasted.lock().unwrap().clone();
    rig.input(DictationInput::Cancel(InputSource::Keyboard));
    rig.live(&format!("{first} desde ayer por la tarde"));
    let events = rig.drain_for(300);
    assert!(pasted(&events).is_empty());
    assert_eq!(*rig.fake.pasted.lock().unwrap(), before);
}

/// A pipeline that panics while processing must not leave the dictation
/// busy forever (the original's `FinishGuard`).
#[test]
fn a_panicking_pipeline_does_not_wedge_the_dictation() {
    let rig = Rig::with(|f| f.panic_in_stop.store(true, Ordering::SeqCst));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert!(pasted(&events).is_empty());

    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(pasted(&events), [rig.processed(RAW)]);
}

/// `input` is called from the UI event loop: a cancel must return at once
/// even when stopping the recorder is slow.
#[test]
fn cancel_does_not_block_the_caller() {
    let rig = Rig::with(|f| f.slow_cancel_ms.store(500, Ordering::SeqCst));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let t0 = Instant::now();
    rig.dictation
        .input(DictationInput::Cancel(InputSource::Keyboard));
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "{:?}",
        t0.elapsed()
    );
    let events = rig.events_until(|e| matches!(e, CoreEvent::State(Idle)));
    assert_eq!(states(&events), [Recording, Idle]);
    assert!(rig.fake.cancelled.load(Ordering::SeqCst) >= 1);
}

/// A cancel while nothing runs (a dictaphone F4, `--cancel`) must not reach
/// the next recording, however slow cancelling the pipeline is.
#[test]
fn idle_cancel_never_touches_the_next_dictation() {
    let rig = Rig::with(|f| f.slow_cancel_ms.store(300, Ordering::SeqCst));
    rig.input(DictationInput::Cancel(InputSource::Device("d1".into())));
    rig.input(DictationInput::Press(InputSource::Keyboard));
    rig.input(DictationInput::Release(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(states(&events), [Recording, Transcribing, Pasting, Idle]);
    assert_eq!(pasted(&events), [rig.processed(RAW)]);
    assert_eq!(rig.fake.cancelled.load(Ordering::SeqCst), 0);
}

/// Two quick cancels during a recording: one stop, back to idle, nothing
/// pasted, and the next dictation is untouched by either.
#[test]
fn two_quick_cancels_during_a_recording() {
    let rig = Rig::with(|f| f.slow_cancel_ms.store(200, Ordering::SeqCst));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.dictation
        .input(DictationInput::Cancel(InputSource::Keyboard));
    rig.dictation
        .input(DictationInput::Cancel(InputSource::Cli));
    let events = rig.drain_for(600);
    assert_eq!(states(&events), [Recording, Idle]);
    assert!(pasted(&events).is_empty());
    assert_eq!(rig.fake.cancelled.load(Ordering::SeqCst), 1);

    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    let events = rig.events_until_done();
    assert_eq!(pasted(&events), [rig.processed(RAW)]);
    assert_eq!(rig.fake.cancelled.load(Ordering::SeqCst), 1);
}

/// `shutdown` returns only once the cancel it issues has finished.
#[test]
fn shutdown_waits_for_the_cancel() {
    let rig = Rig::with(|f| f.slow_cancel_ms.store(300, Ordering::SeqCst));
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.dictation.shutdown();
    assert_eq!(rig.fake.cancelled.load(Ordering::SeqCst), 1);
}

/// Nothing pasted, but a final text that diverged from the (empty) pasted
/// part still reaches the clipboard instead of being dropped.
#[test]
fn unmatched_final_reaches_the_clipboard_even_when_nothing_was_pasted() {
    let rig = progressive_rig(|f| *f.raw.lock().unwrap() = "otra cosa distinta".into());
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    // A committed filler: fed, but cleanup removes it, so nothing pastes.
    rig.live("ehm ");
    rig.input(DictationInput::Toggle(InputSource::Keyboard));
    rig.events_until_done();
    assert!(rig.fake.pasted.lock().unwrap().is_empty());
    assert_eq!(
        *rig.fake.clipboard.lock().unwrap(),
        [rig.processed("otra cosa distinta")]
    );
}

#[test]
fn continuation_uses_the_cursor_once_in_both_output_modes() {
    for progressive in [false, true] {
        for (previous, raw, expected) in [
            ((',', false), "Sin fiebre punto", " sin fiebre."),
            ((',', true), "Y sin dolor", "y sin dolor"),
            (('.', false), "sin fiebre", " Sin fiebre"),
            (('\n', false), "sin fiebre", "Sin fiebre"),
            ((',', false), "TAC normal", " TAC normal"),
            (('o', false), "nueva linea", "\n"),
            (('o', false), "coma", ","),
            (('o', false), "punto", "."),
            (('o', false), "punto nueva linea", ".\n"),
            (('o', false), "Punto. Nueva linea.", ".\n"),
            (('o', false), ". Nueva linea.", ".\n"),
        ] {
            let rig = if progressive {
                progressive_rig(|_| {})
            } else {
                Rig::new()
            };
            let mut profile = medict_core::Profile::general();
            profile.punctuation = medict_core::PunctuationMode::Dictated;
            rig.profiles.save(profile).unwrap();
            *rig.fake.previous.lock().unwrap() = Some(previous);
            *rig.fake.raw.lock().unwrap() = raw.to_owned();
            rig.input(DictationInput::Toggle(InputSource::Keyboard));
            rig.live(raw.split_whitespace().next().unwrap());
            rig.input(DictationInput::Toggle(InputSource::Keyboard));
            let events = rig.events_until_done();
            assert_eq!(
                pasted(&events),
                [expected],
                "{raw}, progressive={progressive}"
            );
        }
    }
}
