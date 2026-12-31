//! The dictation notepad (spec §8): a destination that always works, because
//! it is medict's own. Dictated text goes straight into its model through a
//! [`TextTarget`] (no clipboard, focused or not); the user edits, listens and
//! sends the text to the window they were working in.
//!
//! [`Doc`] is the model: the text plus the spans that tie each stretch of it
//! to its dictation, shifted and trimmed on every edit so the reviewed text
//! of each dictation is exact (§8.5). [`Notepad`] is the controller; it lives
//! on the UI thread (like the overlay's) and everything else reaches it with
//! `slint::invoke_from_event_loop`.

use crate::markdown::{self, Prefix};
use crate::overlay::corona::Corona;
use crate::overlay::{preview_tail, PREVIEW_MAX_CHARS};
use crate::prompts_ui::add_words;
use crate::spelling::{self, Speller};
use crate::{
    DoubtfulWord, NotepadConfirm, NotepadCopy, NotepadDictation, NotepadFormat, NotepadWindow,
    SpellingMark,
};
use log::{info, warn};
use medict_core::audio::playback::PlaybackProgress;
use medict_core::output::{active_window_id, window_is_own, window_title};
use medict_core::store::{DictationRecord, Uuid, SAMPLE_RATE};
use medict_core::target::{InsertReport, TargetError, TextTarget};
use medict_core::{
    ClearAfterSend, Core, CoreEvent, DictationInput, DictationState, InputSource, NotepadFont,
    Notice, NoticeCode,
};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Weak};
use std::time::Duration;

/// Words the model gave less than this probability are listed for review.
const DOUBTFUL_BELOW: f32 = 0.6;
/// At most this many doubtful words in the strip.
const DOUBTFUL_MAX: usize = 30;
/// Most misspelled words listed at once.
const SPELLING_MAX: usize = 30;
/// Pause in typing before the spelling is checked again.
const SPELLING_DELAY: Duration = Duration::from_millis(350);
/// The words added to the spell checker before it shared the profiles'
/// vocabulary, in the data directory.
const PERSONAL_DICTIONARY: &str = "spelling.txt";
/// How often the notepad looks at the foreground window and autosaves.
const TICK: Duration = Duration::from_millis(500);
/// Autosave every this many ticks (5 s).
const SAVE_EVERY_TICKS: u32 = 10;
/// Undo steps kept.
const UNDO_MAX: usize = 200;
/// Headings in the preview (Slint's styled text has no heading sizes).
/// `Theme.accent-ink`, light and dark.
const HEADING_COLORS: [&str; 2] = ["#0B6E78", "#8AD6DE"];

// ---------------------------------------------------------------- model --

/// A stretch of the notepad's text that came from one dictation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// Byte range in the notepad's text.
    pub range: Range<usize>,
    /// The dictation; `None` until it finishes (its text arrives first).
    pub id: Option<Uuid>,
    /// Byte range in the dictation's `inserted_text`.
    pub inserted: Range<usize>,
}

/// The notepad's text and its dictation spans, in text order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Doc {
    pub text: String,
    pub spans: Vec<Span>,
    /// How much of the dictation in progress was inserted so far.
    pending: usize,
}

/// `at` moved back to a char boundary of `text` (and into it).
fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The one edit that turns `old` into `new`: bytes `a..b` of `old` became
/// `n` bytes. Found by the common prefix and suffix (char aligned).
pub fn diff(old: &str, new: &str) -> (usize, usize, usize) {
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(x, y)| x == y)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let room = old.len().min(new.len()) - prefix;
    let mut suffix = 0;
    for (x, y) in old[prefix..].chars().rev().zip(new[prefix..].chars().rev()) {
        if x != y || suffix + x.len_utf8() > room {
            break;
        }
        suffix += x.len_utf8();
    }
    (prefix, old.len() - suffix, new.len() - suffix - prefix)
}

/// Moves the spans for an edit that replaced bytes `a..b` with `n` bytes.
/// Text typed right at a span's edge is not part of it; a change inside
/// (or overlapping) it is (it is the user's correction). Emptied spans go.
pub fn shift_spans(spans: &mut Vec<Span>, a: usize, b: usize, n: usize) {
    let moved = |x: usize| x - b + a + n;
    for s in spans.iter_mut() {
        let (start, end) = (s.range.start, s.range.end);
        let new_start = if start < a {
            start
        } else if start >= b {
            moved(start)
        } else {
            a
        };
        let new_end = if end <= a {
            end
        } else if end >= b {
            moved(end)
        } else {
            a + n
        };
        s.range = new_start..new_end.max(new_start);
    }
    spans.retain(|s| !s.range.is_empty());
}

impl Doc {
    /// Replaces bytes `range` (char aligned) with `with`, moving the spans.
    pub fn replace(&mut self, range: Range<usize>, with: &str) {
        self.text.replace_range(range.clone(), with);
        shift_spans(&mut self.spans, range.start, range.end, with.len());
    }

    /// Inserts dictated `text` at byte `at`, with a space before it when it
    /// would stick to the previous word. Returns where the text went.
    pub fn insert_dictated(&mut self, at: usize, text: &str) -> Range<usize> {
        let at = floor_boundary(&self.text, at);
        let glued = self.text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace() && c != '(')
            && text.chars().next().is_some_and(|c| {
                !c.is_whitespace() && !matches!(c, ',' | '.' | ';' | ':' | '?' | '!' | ')')
            });
        let sep = if glued { " " } else { "" };
        self.replace(at..at, &format!("{sep}{text}"));
        let range = at + sep.len()..at + sep.len() + text.len();
        self.spans.push(Span {
            range: range.clone(),
            id: None,
            inserted: self.pending..self.pending + text.len(),
        });
        self.spans.sort_by_key(|s| s.range.start);
        self.pending += text.len();
        range
    }

    /// The dictation whose text was inserted since the last call finished.
    pub fn finish_dictation(&mut self, id: Uuid, inserted_len: usize) {
        for s in self.spans.iter_mut().filter(|s| s.id.is_none()) {
            s.id = Some(id);
            s.inserted = s.inserted.start.min(inserted_len)..s.inserted.end.min(inserted_len);
        }
        self.pending = 0;
    }

    fn can_undo_dictation(
        &self,
        end: Option<usize>,
        shown: &str,
        cursor: usize,
        anchor: Option<usize>,
    ) -> bool {
        self.pending == 0 && end == Some(cursor) && anchor == end && self.text == shown
    }

    /// The user changed the text to `new`.
    pub fn user_edit(&mut self, new: String) {
        let (a, b, n) = diff(&self.text, &new);
        self.text = new;
        shift_spans(&mut self.spans, a, b, n);
    }

    /// The span holding byte `at` (its end counts, so a caret right after a
    /// dictation still finds it).
    pub fn span_at(&self, at: usize) -> Option<&Span> {
        self.spans
            .iter()
            .find(|s| s.range.contains(&at))
            .or_else(|| self.spans.iter().find(|s| s.range.end == at))
    }

    /// Each dictation's final text in the notepad (its spans joined), in
    /// order of first appearance.
    pub fn finals(&self) -> Vec<(Uuid, String)> {
        let mut out: Vec<(Uuid, String)> = Vec::new();
        for s in &self.spans {
            let Some(id) = s.id else { continue };
            let Some(piece) = self.text.get(s.range.clone()) else {
                continue;
            };
            match out.iter_mut().find(|(i, _)| *i == id) {
                Some((_, text)) => text.push_str(piece),
                None => out.push((id, piece.to_string())),
            }
        }
        out
    }

    /// Where to play from for the caret at `at`: the dictation and the
    /// offset in its `inserted_text`.
    pub fn locate(&self, at: usize) -> Option<(Uuid, usize)> {
        let s = self.span_at(at)?;
        let into = (at - s.range.start).min(s.inserted.len());
        Some((s.id?, s.inserted.start + into))
    }
}

/// Words of `record` below the confidence threshold that fall inside
/// `span`: their text, byte offset in the notepad and start time.
fn doubtful_words(record: &DictationRecord, span: &Span, text: &str) -> Vec<(String, usize, u64)> {
    record
        .words
        .iter()
        .zip(record.raw_word_starts())
        .filter(|(w, _)| w.p.is_some_and(|p| p < DOUBTFUL_BELOW))
        .filter_map(|(w, start)| {
            let ins = record.inserted_offset(start?);
            if !span.inserted.contains(&ins) {
                return None;
            }
            let at = span.range.start + (ins - span.inserted.start);
            (at < span.range.end).then(|| {
                (
                    w.text.trim().to_string(),
                    floor_boundary(text, at),
                    u64::try_from(w.t0_ms).unwrap_or(0),
                )
            })
        })
        .collect()
}

/// The notepad byte range of the word that starts at `ins` (an offset in
/// the dictation's `inserted_text`), when one of the dictation's `spans`
/// still holds it.
fn word_range(text: &str, spans: &[Span], ins: usize) -> Option<Range<usize>> {
    let span = spans.iter().find(|s| s.inserted.contains(&ins))?;
    let at = floor_boundary(text, span.range.start + (ins - span.inserted.start));
    let rest = text.get(at..span.range.end)?.trim_start();
    let at = span.range.end - rest.len();
    let end = at + rest.find(char::is_whitespace).unwrap_or(rest.len());
    (end > at).then_some(at..end)
}

/// `ms` as `m:ss`.
fn clock(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

// ---------------------------------------------------------------- draft --

/// The notepad as autosaved in the store.
#[derive(Serialize, Deserialize)]
struct Draft {
    text: String,
    spans: Vec<DraftSpan>,
}

#[derive(Serialize, Deserialize)]
struct DraftSpan {
    start: usize,
    end: usize,
    id: String,
    ins_start: usize,
    ins_end: usize,
}

impl Draft {
    fn of(doc: &Doc) -> Draft {
        Draft {
            text: doc.text.clone(),
            spans: doc
                .spans
                .iter()
                .filter_map(|s| {
                    Some(DraftSpan {
                        start: s.range.start,
                        end: s.range.end,
                        id: s.id?.to_string(),
                        ins_start: s.inserted.start,
                        ins_end: s.inserted.end,
                    })
                })
                .collect(),
        }
    }

    /// Back to a `Doc`, dropping spans that don't fit the text.
    fn into_doc(self) -> Doc {
        let text = self.text;
        let spans = self
            .spans
            .into_iter()
            .filter(|s| s.start < s.end && text.get(s.start..s.end).is_some())
            .filter_map(|s| {
                Some(Span {
                    range: s.start..s.end,
                    id: Some(Uuid::parse_str(&s.id).ok()?),
                    inserted: s.ins_start..s.ins_end.max(s.ins_start),
                })
            })
            .collect();
        Doc {
            text,
            spans,
            pending: 0,
        }
    }
}

// ----------------------------------------------------------- controller --

/// A dictation the notepad knows: its record and, for this session's
/// dictations, its audio (restored drafts load it from the store).
struct Entry {
    record: DictationRecord,
    samples: Option<Arc<[f32]>>,
}

#[derive(Clone)]
struct Snapshot {
    doc: Doc,
    cursor: usize,
}

struct Notepad {
    window: NotepadWindow,
    corona: Corona,
    core: Weak<Core>,
    doc: Doc,
    undo: Vec<Snapshot>,
    voice_undo_end: Option<usize>,
    redo: Vec<Snapshot>,
    entries: HashMap<Uuid, Entry>,
    /// The strip's words: notepad offset, start time and dictation.
    doubtful: Vec<(usize, u64, Uuid)>,
    /// The window "Send" pastes into: the last foreground window not ours.
    target: Option<u64>,
    /// Text changed since the last send or clear.
    unsent: bool,
    /// Text changed since the last autosave.
    draft_dirty: bool,
    draft_loaded: bool,
    ticks: u32,
    timer: Timer,
    /// Modes behind the combo box entries (`None`: the one in use).
    modes: Vec<Option<String>>,
    alive: Arc<AtomicBool>,
    sending: bool,
    /// The dictation playing and the word of it selected as it sounds.
    playing: Option<(Uuid, Option<Range<usize>>)>,
    /// The spell checker for the notepad's profile (rebuilt when stale).
    speller: Option<Speller>,
    /// The underlined words and where they are in the text.
    misspelled: Vec<(Range<usize>, String)>,
    /// Checks the spelling once typing pauses.
    spelling_timer: Timer,
    /// Dictionary suggestions per word, filled in the background.
    suggestions: HashMap<String, Vec<String>>,
    /// Words whose suggestions are being looked up.
    looking_up: HashSet<String>,
    /// Words ignored until the app quits (lowercase).
    ignored: HashSet<String>,
}

thread_local! {
    static NOTEPAD: RefCell<Option<Notepad>> = const { RefCell::new(None) };
}

/// Path commands of a zigzag `width` long in a 3-unit-high viewbox.
fn wave(width: f32) -> String {
    let mut path = String::from("M 0 2.5");
    let mut x = 0.0;
    let mut up = true;
    while x < width {
        x = (x + 2.0).min(width);
        path.push_str(&format!(" L {x:.1} {}", if up { 0.5 } else { 2.5 }));
        up = !up;
    }
    path
}

/// Runs `f` on the notepad (UI thread only); `None` if it isn't installed.
fn with<R>(f: impl FnOnce(&mut Notepad) -> R) -> Option<R> {
    NOTEPAD.with(|n| n.borrow_mut().as_mut().map(f))
}

/// Runs `f` for a window callback. Some callbacks fire synchronously while
/// Rust is already working on the notepad (moving the caret calls
/// `caret-moved`); those run on the next turn of the event loop instead.
fn on_ui(f: impl FnOnce(&mut Notepad) + 'static) {
    let busy = NOTEPAD.with(|n| n.try_borrow_mut().is_err());
    if busy {
        Timer::single_shot(Duration::ZERO, move || {
            with(f);
        });
    } else {
        with(f);
    }
}

/// Runs `f` on the notepad from any thread.
fn later(f: impl FnOnce(&mut Notepad) + Send + 'static) {
    if let Err(e) = slint::invoke_from_event_loop(move || {
        with(f);
    }) {
        warn!("Notepad call dropped: {e}");
    }
}

/// Runs `f` on the notepad from a worker thread and waits for its answer.
fn ask<T: Send + 'static>(
    f: impl FnOnce(&mut Notepad) -> Result<T, TargetError> + Send + 'static,
) -> Result<T, TargetError> {
    let (tx, rx) = mpsc::channel();
    slint::invoke_from_event_loop(move || {
        let _ = tx.send(with(f).unwrap_or(Err(TargetError::Gone)));
    })
    .map_err(|e| TargetError::Failed(e.to_string()))?;
    rx.recv_timeout(Duration::from_secs(3))
        .map_err(|_| TargetError::Failed("the notepad did not answer".into()))?
}

/// The notepad as the core's destination.
struct NotepadTarget {
    alive: Arc<AtomicBool>,
}

impl TextTarget for NotepadTarget {
    fn insert_at_caret(&self, text: &str) -> Result<InsertReport, TargetError> {
        let text = text.to_string();
        ask(move |n| n.insert_dictated(&text))
    }

    fn undo_dictation(&self) -> bool {
        let requested = std::time::Instant::now();
        ask(move |n| {
            if requested.elapsed() >= Duration::from_secs(2)
                || !n.is_open()
                || !n.window.get_destination()
                || n.undo.is_empty()
                || !n.doc.can_undo_dictation(
                    n.voice_undo_end,
                    n.window.get_text().as_str(),
                    n.cursor(),
                    usize::try_from(n.window.get_anchor()).ok(),
                )
            {
                return Ok(false);
            }
            n.step(true);
            Ok(true)
        })
        .unwrap_or(false)
    }

    fn insertion_context(&self) -> Result<(String, usize), TargetError> {
        ask(|n| {
            let anchor = usize::try_from(n.window.get_anchor()).unwrap_or(0);
            Ok((n.window.get_text().to_string(), n.cursor().min(anchor)))
        })
    }

    fn read_text(&self) -> Result<String, TargetError> {
        ask(|n| Ok(n.doc.text.clone()))
    }

    fn caret(&self) -> Result<Option<usize>, TargetError> {
        ask(|n| Ok(Some(n.cursor())))
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn dictation_finished(&self, record: &DictationRecord, samples: Arc<[f32]>) {
        let record = record.clone();
        later(move |n| n.dictation_finished(record, samples));
    }
}

/// Hands the words of the old personal dictionary, separated by commas, to
/// `add`, and sets the file aside once they are kept.
fn import_personal(
    path: &Path,
    add: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let words = match std::fs::read_to_string(path) {
        Ok(s) => s.lines().collect::<Vec<_>>().join(","),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    add(&words)?;
    std::fs::rename(path, path.with_extension("txt.old"))?;
    Ok(())
}

/// Creates the notepad controller (hidden) on the UI thread.
pub fn install(window: NotepadWindow, core: Weak<Core>, data_dir: &Path) {
    spelling::warm_up();
    if let Some(core) = core.upgrade() {
        let imported = import_personal(&data_dir.join(PERSONAL_DICTIONARY), |words| {
            // The file counted for every profile.
            for p in core.profiles() {
                core.update_profile(&p.id, |p| add_words(&mut p.vocabulary, words))?;
            }
            Ok(())
        });
        if let Err(e) = imported {
            warn!("Moving the personal dictionary to the vocabulary: {e:#}");
        }
    }
    connect(&window);
    window.window().on_close_requested(|| {
        with(|n| n.request_close());
        slint::CloseRequestResponse::KeepWindowShown
    });
    let notepad = Notepad {
        window,
        corona: Corona::default(),
        core,
        doc: Doc::default(),
        undo: Vec::new(),
        voice_undo_end: None,
        redo: Vec::new(),
        entries: HashMap::new(),
        doubtful: Vec::new(),
        target: None,
        unsent: false,
        draft_dirty: false,
        draft_loaded: false,
        ticks: 0,
        timer: Timer::default(),
        modes: Vec::new(),
        alive: Arc::new(AtomicBool::new(false)),
        sending: false,
        playing: None,
        speller: None,
        misspelled: Vec::new(),
        spelling_timer: Timer::default(),
        suggestions: HashMap::new(),
        looking_up: HashSet::new(),
        ignored: HashSet::new(),
    };
    NOTEPAD.with(|n| *n.borrow_mut() = Some(notepad));
}

/// Opens the notepad, or closes it if it is open. Any thread.
pub fn toggle() {
    later(|n| {
        if n.is_open() {
            n.request_close();
        } else {
            n.open();
        }
    });
}

/// The dictation device's Play: plays (or pauses) the dictation under the
/// notepad's caret. Outside the notepad it does nothing yet (phase 3).
pub fn play() {
    later(|n| {
        if n.is_open() {
            n.play_at_cursor();
        }
    });
}

/// Follows the core's events the notepad shows. Any thread.
pub fn core_event(event: &CoreEvent) {
    if let CoreEvent::State(state) = event {
        // Even while hidden, so the button is right when the notepad opens.
        let dictation = match state {
            DictationState::Idle => NotepadDictation::Idle,
            DictationState::Recording => NotepadDictation::Recording,
            DictationState::Transcribing | DictationState::Pasting => NotepadDictation::Busy,
        };
        later(move |n| {
            n.window.set_dictation(dictation);
            if dictation != NotepadDictation::Busy {
                n.set_live("", "");
            }
            n.window.set_level(0.0);
            n.corona = Corona::default();
            n.window.set_corona(n.corona.image());
        });
    }
    if let CoreEvent::Spectrum(bands) = event {
        let bands = bands.clone();
        later(move |n| {
            if n.is_open() && n.window.get_dictation() == NotepadDictation::Recording {
                n.corona.update(&bands);
                n.window.set_corona(n.corona.image());
            }
        });
    }
    if let CoreEvent::LiveText {
        committed,
        tentative,
    } = event
    {
        let (committed, tentative) = preview_tail(committed, tentative, PREVIEW_MAX_CHARS);
        later(move |n| {
            // In progressive output the committed text is already in the editor.
            let committed = if n.doc.pending > 0 { "" } else { &committed };
            n.set_live(committed, &tentative);
        });
    }
    if let CoreEvent::Level(raw) = event {
        let level = crate::overlay::scale_level(*raw);
        later(move |n| {
            if n.is_open() && n.window.get_dictation() == NotepadDictation::Recording {
                n.window.set_level(level);
            }
        });
    }
    if matches!(
        event,
        CoreEvent::SettingsChanged | CoreEvent::ProfilesChanged
    ) {
        later(|n| {
            if n.is_open() {
                n.refresh_settings();
            }
        });
    }
}

fn connect(w: &NotepadWindow) {
    w.on_toggle_dictation(|| {
        on_ui(move |n| {
            if let Some(core) = n.core.upgrade() {
                core.input(DictationInput::Toggle(InputSource::Tray));
            }
            n.window.invoke_focus_editor();
        });
    });
    w.on_edited(|| {
        on_ui(Notepad::edited);
    });
    w.on_undo(|| {
        on_ui(move |n| n.step(true));
    });
    w.on_redo(|| {
        on_ui(move |n| n.step(false));
    });
    w.on_destination_toggled(|on| {
        on_ui(move |n| {
            if let Some(core) = n.core.upgrade() {
                n.voice_undo_end = None;
                core.set_notepad_destination(on);
            }
        });
    });
    w.on_mode_selected(|i| {
        on_ui(move |n| n.select_mode(i));
    });
    w.on_on_top_toggled(|on| {
        on_ui(move |n| n.update_settings(move |s| s.notepad.always_on_top = on));
    });
    w.on_send(|| {
        on_ui(Notepad::send);
    });
    w.on_copy_all(|| {
        on_ui(move |n| {
            let how = if n.window.get_rich_copy() {
                NotepadCopy::Rich
            } else {
                NotepadCopy::Plain
            };
            n.copy_as(how);
        });
    });
    w.on_copy_as(|how| {
        on_ui(move |n| n.copy_as(how));
    });
    w.on_format(|what| {
        on_ui(move |n| n.format(what));
    });
    w.on_view_changed(|| {
        on_ui(Notepad::save_view);
    });
    w.on_preview_toggled(|_| {
        on_ui(move |n| {
            n.render_preview();
            n.refresh_spelling();
        });
    });
    w.on_clear(|| {
        on_ui(Notepad::clear);
    });
    w.on_save_txt(|| {
        on_ui(Notepad::save_txt);
    });
    w.on_spelling_replace(|i, s| {
        on_ui(move |n| n.replace_misspelled(i, &s));
    });
    w.on_spelling_add(|i| {
        on_ui(move |n| n.add_to_dictionary(i));
    });
    w.on_spelling_ignore(|i| {
        on_ui(move |n| n.ignore_word(i));
    });
    w.on_spellcheck_toggled(|on| {
        on_ui(move |n| n.set_spellcheck(on));
    });
    w.on_layout_changed(|| {
        on_ui(Notepad::refresh_spelling);
    });
    w.on_caret_moved(|| {
        on_ui(Notepad::refresh_spelling);
    });
    w.on_doubtful_clicked(|i| {
        on_ui(move |n| n.play_doubtful(i));
    });
    w.on_play(|| {
        on_ui(Notepad::play_at_cursor);
    });
    w.on_seek(|back| {
        on_ui(move |n| {
            if let Some(core) = n.core.upgrade() {
                let ms = i64::from(core.settings().playback.seek_ms);
                core.playback().seek(if back { -ms } else { ms });
            }
        });
    });
    w.on_stop(|| {
        on_ui(move |n| {
            if let Some(core) = n.core.upgrade() {
                core.playback().stop();
            }
        });
    });
    w.on_confirm_answered(|yes| {
        on_ui(move |n| n.confirm_answered(yes));
    });
}

impl Notepad {
    fn is_open(&self) -> bool {
        self.window.window().is_visible()
    }

    fn store_enabled(&self) -> bool {
        self.core
            .upgrade()
            .is_some_and(|c| c.settings().recording_store.enabled)
    }

    fn cursor(&self) -> usize {
        floor_boundary(
            &self.doc.text,
            usize::try_from(self.window.get_cursor()).unwrap_or(0),
        )
    }

    fn set_cursor(&self, at: usize) {
        let at = i32::try_from(at).unwrap_or(i32::MAX);
        self.window.invoke_select(at, at);
    }

    fn open(&mut self) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        if !self.is_open() {
            self.track_foreground();
            if !self.draft_loaded && self.doc.text.is_empty() {
                self.load_draft(&core);
            }
            self.alive.store(true, Ordering::Release);
            core.set_notepad(Some(Arc::new(NotepadTarget {
                alive: Arc::clone(&self.alive),
            })));
            core.set_notepad_destination(self.window.get_destination());
            self.timer.start(TimerMode::Repeated, TICK, || {
                with(Notepad::tick);
            });
            self.refresh_settings();
            self.refresh();
            info!("Dictation notepad opened");
        }
        if let Err(e) = self.window.show() {
            warn!("Showing the notepad: {e}");
        } else {
            crate::overlay::set_notepad_open(true);
        }
        self.window.invoke_focus_editor();
    }

    fn load_draft(&mut self, core: &Core) {
        self.draft_loaded = true;
        if !core.settings().recording_store.enabled {
            return;
        }
        match core.store().load_draft() {
            Ok(Some(bytes)) => match serde_json::from_slice::<Draft>(&bytes) {
                Ok(draft) => {
                    self.doc = draft.into_doc();
                    self.window.set_text(self.doc.text.as_str().into());
                    self.set_cursor(self.doc.text.len());
                    self.unsent = !self.doc.text.trim().is_empty();
                }
                Err(e) => warn!("Ignoring an unreadable notepad draft: {e}"),
            },
            Ok(None) => {}
            Err(e) => warn!("Could not read the notepad draft: {e:#}"),
        }
    }

    /// The window's close button, the tray, the shortcut or the device.
    fn request_close(&mut self) {
        let unsaved = self.unsent && !self.doc.text.trim().is_empty() && !self.store_enabled();
        if unsaved {
            self.window.set_confirm(NotepadConfirm::CloseUnsent);
            if let Err(e) = self.window.show() {
                warn!("Showing the notepad: {e}");
            }
            return;
        }
        self.close();
    }

    fn close(&mut self) {
        self.voice_undo_end = None;
        self.review();
        if let Some(core) = self.core.upgrade() {
            core.playback().stop();
            core.set_notepad(None);
        }
        self.alive.store(false, Ordering::Release);
        self.timer.stop();
        if self.store_enabled() {
            self.save_draft();
        } else {
            // Without the store nothing outlives the notepad (§8.4).
            self.doc = Doc::default();
            self.entries.clear();
            self.undo.clear();
            self.redo.clear();
            self.unsent = false;
            self.window.set_text(SharedString::new());
        }
        self.window.set_confirm(NotepadConfirm::None);
        if let Err(e) = self.window.hide() {
            warn!("Hiding the notepad: {e}");
        } else {
            crate::overlay::set_notepad_open(false);
        }
        info!("Dictation notepad closed");
    }

    /// Remembers the foreground window when it isn't one of ours: "Send"
    /// goes there.
    fn track_foreground(&mut self) {
        let Some(id) = active_window_id().filter(|id| !window_is_own(*id)) else {
            return;
        };
        if self.target != Some(id) {
            self.target = Some(id);
            let mut name = window_title(id).unwrap_or_default();
            if name.chars().count() > 30 {
                name = name.chars().take(29).collect::<String>() + "…";
            }
            self.window.set_target_name(name.into());
        }
    }

    fn tick(&mut self) {
        self.track_foreground();
        // The dictionaries load in the background: check once they are in.
        if self.speller.as_ref().is_some_and(|s| !s.is_ready()) {
            self.speller = None;
            self.refresh_spelling();
        }
        self.ticks += 1;
        if self.ticks.is_multiple_of(SAVE_EVERY_TICKS) && self.draft_dirty {
            self.save_draft();
        }
    }

    fn save_draft(&mut self) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        if !core.settings().recording_store.enabled {
            return;
        }
        if self.doc.text.is_empty() {
            core.store().clear_draft();
        } else {
            match serde_json::to_vec(&Draft::of(&self.doc)) {
                Ok(bytes) => core.store().save_draft(bytes),
                Err(e) => warn!("Could not encode the notepad draft: {e}"),
            }
        }
        self.draft_dirty = false;
        self.window.set_saved(true);
    }

    /// Settings and modes shown in the window.
    fn refresh_settings(&mut self) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        // The profile, its vocabulary or its packs may have changed.
        self.speller = None;
        let settings = core.settings();
        let mut labels: Vec<SharedString> = vec![self.window.get_same_mode_label()];
        self.modes = vec![None];
        for m in core.active_profile().modes() {
            labels.push(m.name.as_str().into());
            self.modes.push(Some(m.name));
        }
        let index = settings
            .notepad
            .mode
            .as_ref()
            .and_then(|mode| self.modes.iter().position(|m| m.as_ref() == Some(mode)))
            .unwrap_or(0);
        self.window
            .set_modes(ModelRc::from(Rc::new(VecModel::from(labels))));
        self.window.set_mode_index(index as i32);
        self.window.set_on_top(settings.notepad.always_on_top);
        self.window
            .set_store_enabled(settings.recording_store.enabled);
        let view = &settings.notepad;
        self.window.set_font_index(match view.font {
            NotepadFont::Sans => 0,
            NotepadFont::Serif => 1,
            NotepadFont::Mono => 2,
        });
        self.window
            .set_text_size(i32::from(view.font_size.clamp(11, 28)));
        self.window.set_page_width(view.page_width);
        self.window.set_rich_copy(view.rich_copy);
        if self.window.get_spellcheck() != settings.notepad.spellcheck {
            self.window.set_spellcheck(settings.notepad.spellcheck);
            self.check_spelling();
        }
        // The preview's headings carry their colour in the text.
        crate::glass::set_dark(settings.dark_mode);
        self.render_preview();
    }

    /// Keeps the view styles the window shows.
    fn save_view(&mut self) {
        let w = &self.window;
        let font = match w.get_font_index() {
            1 => NotepadFont::Serif,
            2 => NotepadFont::Mono,
            _ => NotepadFont::Sans,
        };
        let size = u8::try_from(w.get_text_size().clamp(11, 28)).unwrap_or(15);
        let (page_width, rich_copy) = (w.get_page_width(), w.get_rich_copy());
        self.update_settings(move |s| {
            s.notepad.font = font;
            s.notepad.font_size = size;
            s.notepad.page_width = page_width;
            s.notepad.rich_copy = rich_copy;
        });
    }

    /// Renders the text for the preview, while it shows.
    fn render_preview(&self) {
        if !self.window.get_preview() {
            return;
        }
        let dark = self.window.global::<crate::Glass>().get_dark();
        let md = markdown::to_styled_markdown(&self.doc.text, HEADING_COLORS[usize::from(dark)]);
        let styled = slint::StyledText::from_markdown(&md).unwrap_or_else(|e| {
            warn!("Rendering the notepad preview: {e}");
            slint::StyledText::from_plain_text(&self.doc.text)
        });
        self.window.set_rendered(styled);
    }

    /// A toolbar Markdown edit on the selection (one undo step).
    fn format(&mut self, what: NotepadFormat) {
        // Typed text the window hasn't reported yet is taken as an edit first.
        if self.window.get_text().as_str() != self.doc.text {
            self.edited();
        }
        let text = &self.doc.text;
        let anchor = floor_boundary(text, usize::try_from(self.window.get_anchor()).unwrap_or(0));
        let cursor = self.cursor();
        let sel = cursor.min(anchor)..cursor.max(anchor);
        let (edits, new_sel) = match what {
            NotepadFormat::Bold => markdown::toggle_wrap(text, sel, "**"),
            NotepadFormat::Italic => markdown::toggle_wrap(text, sel, "_"),
            NotepadFormat::Heading | NotepadFormat::Bullet | NotepadFormat::Numbered => {
                let kind = match what {
                    NotepadFormat::Heading => Prefix::Heading,
                    NotepadFormat::Bullet => Prefix::Bullet,
                    _ => Prefix::Numbered,
                };
                let edits = markdown::toggle_prefix(text, sel.clone(), kind);
                let new_sel = markdown::shift(sel.start, &edits)..markdown::shift(sel.end, &edits);
                (edits, new_sel)
            }
        };
        if edits.is_empty() {
            return;
        }
        self.snapshot();
        for (range, with) in &edits {
            self.doc.replace(range.clone(), with);
        }
        self.window.set_text(self.doc.text.as_str().into());
        let (a, f) = (
            i32::try_from(new_sel.start).unwrap_or(i32::MAX),
            i32::try_from(new_sel.end).unwrap_or(i32::MAX),
        );
        self.window.invoke_select(a, f);
        self.changed();
        self.window.invoke_focus_editor();
    }

    fn select_mode(&mut self, index: i32) {
        let mode = usize::try_from(index)
            .ok()
            .and_then(|i| self.modes.get(i).cloned())
            .flatten();
        self.update_settings(move |s| s.notepad.mode = mode);
    }

    fn update_settings(&self, f: impl FnOnce(&mut medict_core::Settings)) {
        if let Some(core) = self.core.upgrade() {
            if let Err(e) = core.update_settings(f) {
                warn!("Saving the notepad settings: {e:#}");
            }
        }
    }

    fn snapshot(&mut self) {
        self.voice_undo_end = None;
        self.undo.push(Snapshot {
            doc: self.doc.clone(),
            cursor: self.cursor(),
        });
        if self.undo.len() > UNDO_MAX {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Something changed the text: mark it and redraw what depends on it.
    fn changed(&mut self) {
        self.unsent = true;
        self.draft_dirty = true;
        self.window.set_saved(false);
        self.refresh();
    }

    fn insert_dictated(&mut self, text: &str) -> Result<InsertReport, TargetError> {
        // Typed text the window hasn't reported yet is taken as an edit first.
        let shown = self.window.get_text();
        if shown.as_str() != self.doc.text {
            self.doc.user_edit(shown.to_string());
        }
        self.snapshot();
        let (cursor, anchor) = (
            self.cursor(),
            floor_boundary(
                &self.doc.text,
                usize::try_from(self.window.get_anchor()).unwrap_or(0),
            ),
        );
        let selection = cursor.min(anchor)..cursor.max(anchor);
        if !selection.is_empty() {
            self.doc.replace(selection.clone(), "");
        }
        // A progressive paste with multiple fragments spans multiple undo
        // steps. Never roll back just its last fragment.
        let single = self.doc.pending == 0;
        let range = self.doc.insert_dictated(selection.start, text);
        self.voice_undo_end = single.then_some(range.end);
        self.window.set_text(self.doc.text.as_str().into());
        self.set_cursor(range.end);
        self.set_live("", "");
        self.changed();
        Ok(InsertReport {
            offset: range.start,
        })
    }

    /// The text of the dictation in progress, under the editor.
    fn set_live(&self, committed: &str, tentative: &str) {
        self.window.set_committed(committed.into());
        self.window.set_tentative(tentative.into());
    }

    fn dictation_finished(&mut self, record: DictationRecord, samples: Arc<[f32]>) {
        self.doc
            .finish_dictation(record.id, record.inserted_text.len());
        self.entries.insert(
            record.id,
            Entry {
                record,
                samples: Some(samples),
            },
        );
        self.changed();
    }

    fn edited(&mut self) {
        let new = self.window.get_text().to_string();
        if new == self.doc.text {
            return;
        }
        self.snapshot();
        self.doc.user_edit(new);
        self.changed();
    }

    /// Undo (`back`) or redo.
    fn step(&mut self, back: bool) {
        self.voice_undo_end = None;
        let (from, to) = if back {
            (&mut self.undo, &mut self.redo)
        } else {
            (&mut self.redo, &mut self.undo)
        };
        let Some(snap) = from.pop() else { return };
        to.push(Snapshot {
            doc: self.doc.clone(),
            cursor: floor_boundary(
                &self.doc.text,
                usize::try_from(self.window.get_cursor()).unwrap_or(0),
            ),
        });
        self.doc = snap.doc;
        self.window.set_text(self.doc.text.as_str().into());
        self.set_cursor(snap.cursor.min(self.doc.text.len()));
        self.changed();
    }

    /// The record of `id`, from this session or the store.
    fn entry(&mut self, id: Uuid) -> Option<&mut Entry> {
        if !self.entries.contains_key(&id) {
            let core = self.core.upgrade()?;
            match core.store().get(id) {
                Ok(Some(record)) => {
                    self.entries.insert(
                        id,
                        Entry {
                            record,
                            samples: None,
                        },
                    );
                }
                Ok(None) => return None,
                Err(e) => {
                    warn!("Reading dictation {id}: {e:#}");
                    return None;
                }
            }
        }
        self.entries.get_mut(&id)
    }

    /// Word count, audio length and the doubtful words.
    fn refresh(&mut self) {
        let w = &self.window;
        w.set_word_count(self.doc.text.split_whitespace().count() as i32);

        let mut ids: Vec<Uuid> = self.doc.spans.iter().filter_map(|s| s.id).collect();
        ids.sort();
        ids.dedup();
        let mut total_ms = 0u64;
        let mut doubtful = Vec::new();
        let spans = self.doc.spans.clone();
        for id in ids.iter().copied() {
            let Some(entry) = self.entry(id) else {
                continue;
            };
            total_ms += match &entry.samples {
                Some(s) => s.len() as u64 * 1000 / u64::from(SAMPLE_RATE),
                None => u64::try_from(
                    (entry.record.ended_at - entry.record.started_at).num_milliseconds(),
                )
                .unwrap_or(0),
            };
        }
        for span in &spans {
            let Some(id) = span.id else { continue };
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            for (text, at, t0) in doubtful_words(&entry.record, span, &self.doc.text) {
                if doubtful.len() < DOUBTFUL_MAX {
                    doubtful.push((text, at, t0, id));
                }
            }
        }
        let w = &self.window;
        w.set_audio_duration(if total_ms > 0 {
            clock(total_ms).into()
        } else {
            SharedString::new()
        });
        let items: Vec<DoubtfulWord> = doubtful
            .iter()
            .enumerate()
            .map(|(i, (text, ..))| DoubtfulWord {
                text: text.as_str().into(),
                index: i as i32,
            })
            .collect();
        w.set_doubtful(ModelRc::from(Rc::new(VecModel::from(items))));
        self.doubtful = doubtful
            .into_iter()
            .map(|(_, at, t0, id)| (at, t0, id))
            .collect();
        self.render_preview();
        self.refresh_spelling();
    }

    fn speller(&mut self) -> Option<&Speller> {
        if self.speller.is_none() {
            let core = self.core.upgrade()?;
            let profile = core.active_profile();
            let known = profile.engine_vocabulary();
            self.speller = Some(Speller::new(
                &profile.language,
                known.iter().map(String::as_str),
            ));
        }
        self.speller.as_ref()
    }

    /// The text or its layout changed: check again once typing pauses
    /// (measuring moves the caret, which is too slow for every keystroke).
    fn refresh_spelling(&mut self) {
        self.spelling_timer
            .start(TimerMode::SingleShot, SPELLING_DELAY, || {
                with(Notepad::check_spelling);
            });
    }

    /// Turns spell checking on or off and remembers it.
    fn set_spellcheck(&mut self, on: bool) {
        self.window.set_spellcheck(on);
        self.update_settings(move |s| s.notepad.spellcheck = on);
        self.check_spelling();
    }

    /// Finds the misspelled words, places their squiggles and menus.
    fn check_spelling(&mut self) {
        if !self.window.get_spellcheck() {
            self.misspelled.clear();
            self.window
                .set_misspelled(ModelRc::from(Rc::new(VecModel::<SpellingMark>::default())));
            return;
        }
        // The editor is hidden: its turn comes when the preview closes.
        if self.window.get_preview() {
            return;
        }
        // Typed text the window hasn't reported yet: wait for it.
        if self.window.get_text().as_str() != self.doc.text {
            self.refresh_spelling();
            return;
        }
        let text = self.doc.text.clone();
        let cursor = self.cursor();
        if self.speller().is_none() {
            return;
        }
        let Some(speller) = self.speller.as_ref() else {
            return;
        };
        let found: Vec<(Range<usize>, String)> = speller
            .misspelled(&text, usize::MAX)
            .into_iter()
            // The word being typed is not wrong yet.
            .filter(|r| r.end != cursor)
            .map(|r| (r.clone(), text[r].to_string()))
            .filter(|(_, w)| !self.ignored.contains(&w.to_lowercase()))
            .take(SPELLING_MAX)
            .collect();
        let known: Vec<Vec<String>> = found
            .iter()
            .map(|(_, w)| speller.suggest_known(w))
            .collect();
        let dicts = speller.dictionaries();
        self.look_up(dicts, found.iter().map(|(_, w)| w.clone()).collect());

        let w = &self.window;
        let anchor = w.get_anchor();
        let line = w.get_line_height();
        w.invoke_begin_probe();
        let marks: Vec<SpellingMark> = found
            .iter()
            .zip(known)
            .enumerate()
            .filter_map(|(i, ((range, word), mut suggestions))| {
                let start = w.invoke_caret_at(i32::try_from(range.start).ok()?);
                let end = w.invoke_caret_at(i32::try_from(range.end).ok()?);
                // A word too long for its line wraps: underline its first line.
                let width = if (end.y - start.y).abs() < line / 2.0 {
                    end.x - start.x
                } else {
                    w.get_editor_width() - start.x
                };
                if width <= 0.0 {
                    return None;
                }
                if let Some(more) = self.suggestions.get(word) {
                    spelling::merge(&mut suggestions, more.clone());
                }
                let items: Vec<SharedString> =
                    suggestions.into_iter().map(SharedString::from).collect();
                Some(SpellingMark {
                    index: i32::try_from(i).ok()?,
                    x: start.x,
                    y: start.y,
                    width,
                    wave: wave(width).into(),
                    suggestions: ModelRc::from(Rc::new(VecModel::from(items))),
                })
            })
            .collect();
        w.invoke_end_probe(anchor, i32::try_from(cursor).unwrap_or(0));
        w.set_misspelled(ModelRc::from(Rc::new(VecModel::from(marks))));
        self.misspelled = found;
    }

    /// Looks up dictionary suggestions for `words` on another thread
    /// (seconds for long words), then redraws the menus.
    fn look_up(&mut self, dicts: Vec<&'static spellbook::Dictionary>, words: Vec<String>) {
        let words: Vec<String> = words
            .into_iter()
            .filter(|w| !self.suggestions.contains_key(w) && !self.looking_up.contains(w))
            .collect();
        if words.is_empty() {
            return;
        }
        self.looking_up.extend(words.iter().cloned());
        let spawned = std::thread::Builder::new()
            .name("spelling-suggest".into())
            .spawn(move || {
                for word in words {
                    let found = spelling::suggest_in(&dicts, &word);
                    later(move |n| {
                        n.looking_up.remove(&word);
                        n.suggestions.insert(word, found);
                        n.refresh_spelling();
                    });
                }
            });
        if let Err(e) = spawned {
            warn!("Could not look up spelling suggestions: {e}");
        }
    }

    /// The underlined word `index`, if the text still reads so there.
    fn misspelled_at(&self, index: i32) -> Option<(Range<usize>, String)> {
        let (range, word) = usize::try_from(index)
            .ok()
            .and_then(|i| self.misspelled.get(i))?;
        (self.doc.text.get(range.clone()) == Some(word.as_str()))
            .then(|| (range.clone(), word.clone()))
    }

    /// Puts `with` in place of underlined word `index` (one undo step).
    fn replace_misspelled(&mut self, index: i32, with: &str) {
        // Typed text the window hasn't reported yet is taken as an edit first.
        if self.window.get_text().as_str() != self.doc.text {
            self.edited();
        }
        let Some((range, _)) = self.misspelled_at(index) else {
            return;
        };
        self.snapshot();
        self.doc.replace(range.clone(), with);
        self.window.set_text(self.doc.text.as_str().into());
        self.set_cursor(range.start + with.len());
        self.changed();
    }

    /// Adds underlined word `index` to the profile's vocabulary, which the
    /// spell checker accepts too.
    fn add_to_dictionary(&mut self, index: i32) {
        let (Some((_, word)), Some(core)) = (self.misspelled_at(index), self.core.upgrade()) else {
            return;
        };
        let id = core.active_profile().id;
        if let Err(e) = core.update_profile(&id, |p| add_words(&mut p.vocabulary, &word)) {
            warn!("Adding a word to the vocabulary: {e:#}");
        }
        self.speller = None;
        self.check_spelling();
    }

    /// Stops flagging underlined word `index` until the app quits.
    fn ignore_word(&mut self, index: i32) {
        if let Some((_, word)) = self.misspelled_at(index) {
            self.ignored.insert(word.to_lowercase());
        }
        self.check_spelling();
    }

    fn play_at_cursor(&mut self) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        if core.playback().is_active() {
            let paused = core.playback().toggle_pause();
            self.window.set_paused(paused);
            return;
        }
        let found = self.doc.locate(self.cursor()).and_then(|(id, ins)| {
            let t0 = self.entry(id)?.record.time_at(ins);
            Some((id, t0))
        });
        match found {
            Some((id, t0)) => self.play_from(&core, id, t0),
            None => core.notice(Notice::new(NoticeCode::NoAudioForText)),
        }
    }

    fn play_doubtful(&mut self, index: i32) {
        let Some(&(at, t0, id)) = usize::try_from(index)
            .ok()
            .and_then(|i| self.doubtful.get(i))
        else {
            return;
        };
        // Select the word as it reads now (the text may have been edited).
        let end = self.doc.text.get(at..).map_or(at, |rest| {
            at + rest.find(char::is_whitespace).unwrap_or(rest.len())
        });
        self.window.invoke_select(at as i32, end as i32);
        self.window.invoke_focus_editor();
        if let Some(core) = self.core.upgrade() {
            self.play_from(&core, id, t0);
        }
    }

    fn play_from(&mut self, core: &Core, id: Uuid, from_ms: u64) {
        let samples = match self.entry(id) {
            Some(Entry {
                samples: Some(s), ..
            }) => Some(Arc::clone(s)),
            Some(entry) => match core.store().audio(id) {
                Ok(s) => {
                    let s: Arc<[f32]> = Arc::from(s);
                    entry.samples = Some(Arc::clone(&s));
                    Some(s)
                }
                Err(e) => {
                    warn!("Loading the audio of {id}: {e:#}");
                    None
                }
            },
            None => None,
        };
        let Some(samples) = samples else {
            core.notice(Notice::new(NoticeCode::NoAudioForText));
            return;
        };
        let started = core.playback().play(samples, from_ms, |p| {
            later(move |n| n.progress(p));
        });
        match started {
            Ok(()) => {
                self.window.set_paused(false);
                // The highlight is the editor's selection: shown with its focus.
                self.window.invoke_focus_editor();
                self.playing = Some((id, None));
            }
            Err(e) => warn!("Playback failed: {e:#}"),
        }
    }

    fn progress(&mut self, p: PlaybackProgress) {
        self.window.set_paused(p.paused);
        self.window
            .set_playback_progress(if p.finished || p.total_ms == 0 {
                0.0
            } else {
                p.position_ms as f32 / p.total_ms as f32
            });
        self.window.set_playback_status(if p.finished {
            SharedString::new()
        } else {
            format!("{} / {}", clock(p.position_ms), clock(p.total_ms)).into()
        });
        if p.finished {
            self.playing = None;
        } else {
            self.highlight_word(p.position_ms);
        }
    }

    /// Selects the word of the playing dictation that sounds at `ms` (the
    /// last one started by then), only when it changes so the user can still
    /// move the caret between words.
    fn highlight_word(&mut self, ms: u64) {
        let Some((id, shown)) = self.playing.clone() else {
            return;
        };
        let spans: Vec<Span> = self
            .doc
            .spans
            .iter()
            .filter(|s| s.id == Some(id))
            .cloned()
            .collect();
        let ms = i64::try_from(ms).unwrap_or(i64::MAX);
        let Some(ins) = self.entry(id).and_then(|e| {
            let record = &e.record;
            let starts = record.raw_word_starts();
            let raw = record
                .words
                .iter()
                .zip(&starts)
                .rfind(|(w, s)| w.t0_ms <= ms && s.is_some())
                .and_then(|(_, s)| *s)?;
            Some(record.inserted_offset(raw))
        }) else {
            return;
        };
        let range = word_range(&self.doc.text, &spans, ins);
        if let Some(r) = range.filter(|r| shown.as_ref() != Some(r)) {
            self.window.invoke_select(r.start as i32, r.end as i32);
            self.playing = Some((id, Some(r)));
        }
    }

    /// Marks each dictation in the notepad as reviewed with its exact final
    /// text (§8.5). Only with the store on: otherwise nothing is kept.
    fn review(&self) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        if !core.settings().recording_store.enabled {
            return;
        }
        for (id, text) in self.doc.finals() {
            core.store().mark_reviewed(id, text);
        }
    }

    fn send(&mut self) {
        let (Some(window), Some(core)) = (self.target, self.core.upgrade()) else {
            return;
        };
        if self.sending || self.doc.text.trim().is_empty() {
            return;
        }
        self.sending = true;
        // Target fields take plain text: the Markdown markers stay here.
        let text = markdown::to_plain(&self.doc.text);
        let spawned = std::thread::Builder::new()
            .name("notepad-send".into())
            .spawn(move || {
                let result = core.send_to_window(window, &text);
                if let Err(e) = &result {
                    warn!("Sending the notepad text failed: {e:#}");
                    core.notice(
                        Notice::new(NoticeCode::NotepadSendFailed).with_detail(format!("{e:#}")),
                    );
                }
                let ok = result.is_ok();
                later(move |n| n.sent(ok));
            });
        if let Err(e) = spawned {
            warn!("Starting the send: {e}");
            self.sending = false;
        }
    }

    fn sent(&mut self, ok: bool) {
        self.sending = false;
        if !ok {
            return;
        }
        self.review();
        self.unsent = false;
        let policy = self
            .core
            .upgrade()
            .map(|c| c.settings().notepad.clear_after_send)
            .unwrap_or_default();
        match policy {
            ClearAfterSend::Always => self.clear_text(),
            ClearAfterSend::Never => {}
            ClearAfterSend::Ask => self.window.set_confirm(NotepadConfirm::ClearAfterSend),
        }
    }

    fn confirm_answered(&mut self, yes: bool) {
        let asked = self.window.get_confirm();
        self.window.set_confirm(NotepadConfirm::None);
        if !yes {
            return;
        }
        match asked {
            NotepadConfirm::CloseUnsent => {
                self.unsent = false;
                self.close();
            }
            NotepadConfirm::ClearAfterSend | NotepadConfirm::Clear => self.clear_text(),
            NotepadConfirm::None => {}
        }
    }

    fn clear(&mut self) {
        self.window.set_confirm(NotepadConfirm::Clear);
    }

    /// Empties the notepad (undoable) after recording the review.
    fn clear_text(&mut self) {
        self.review();
        self.snapshot();
        self.doc = Doc::default();
        self.window.set_text(SharedString::new());
        self.changed();
        self.unsent = false;
    }

    /// Copies the whole text in the `how` format.
    fn copy_as(&mut self, how: NotepadCopy) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let text = &self.doc.text;
        let result = match how {
            NotepadCopy::Plain => core.copy_to_clipboard(&markdown::to_plain(text)),
            NotepadCopy::Rich => {
                core.copy_html_to_clipboard(&markdown::to_html(text), &markdown::to_plain(text))
            }
            NotepadCopy::Html => core.copy_to_clipboard(&markdown::to_html(text)),
            NotepadCopy::Markdown => core.copy_to_clipboard(text),
        };
        if let Err(e) = result {
            warn!("Copying the notepad text: {e:#}");
        }
    }

    fn save_txt(&mut self) {
        let text = self.doc.text.clone();
        let spawned = std::thread::Builder::new()
            .name("notepad-save".into())
            .spawn(move || {
                let Some(path) = ask_save_path() else { return };
                match std::fs::write(&path, text) {
                    Ok(()) => info!("Notepad saved to {}", path.display()),
                    Err(e) => warn!("Saving the notepad to {}: {e}", path.display()),
                }
            });
        if let Err(e) = spawned {
            warn!("Starting the save: {e}");
        }
    }
}

/// Asks where to save the notepad (the system's Save dialog).
#[cfg(windows)]
fn ask_save_path() -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let mut file = [0u16; 1024];
    let name = wide("medict.txt");
    file[..name.len()].copy_from_slice(&name);
    let filter = wide("Text (*.txt)\0*.txt\0\0");
    let ext = wide("txt\0");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrDefExt: ext.as_ptr(),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: every pointer in `ofn` points at a buffer that outlives the
    // call; `nMaxFile` is the file buffer's length.
    if unsafe { GetSaveFileNameW(&mut ofn) } == 0 {
        return None;
    }
    let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
    Some(PathBuf::from(String::from_utf16_lossy(&file[..len])))
}

/// shortcut: no save dialog outside Windows; the file goes to the home
/// folder with a timestamp. Upgrade when a dialog crate is added.
#[cfg(not(windows))]
fn ask_save_path() -> Option<PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(format!("medict-{secs}.txt")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_dictionary_is_set_aside_only_once_kept() {
        let path = std::env::temp_dir().join(format!("medict-spelling-{}.txt", std::process::id()));
        std::fs::write(&path, "Couinaud\n\ntönnis\n").unwrap();
        assert!(import_personal(&path, |_| anyhow::bail!("disk full")).is_err());
        assert!(path.exists());
        let mut vocabulary = vec!["couinaud".to_string()];
        let mut add = |words: &str| {
            add_words(&mut vocabulary, words);
            Ok(())
        };
        import_personal(&path, &mut add).unwrap();
        assert!(!path.exists());
        import_personal(&path, &mut add).unwrap();
        assert_eq!(vocabulary, ["couinaud", "tönnis"]);
        std::fs::remove_file(path.with_extension("txt.old")).unwrap();
    }

    #[test]
    fn word_range_finds_the_word_in_its_span() {
        // "Tome 5 mg" inserted at notepad byte 4, after the user's "Hoy ".
        let text = "Hoy Tome 5 mg ahora";
        let spans = [Span {
            range: 4..13,
            id: None,
            inserted: 0..9,
        }];
        assert_eq!(word_range(text, &spans, 0), Some(4..8));
        assert_eq!(word_range(text, &spans, 5), Some(9..10));
        assert_eq!(word_range(text, &spans, 7), Some(11..13));
        // A gap before the word is skipped.
        assert_eq!(word_range(text, &spans, 4), Some(9..10));
        // Outside the dictation's text.
        assert_eq!(word_range(text, &spans, 9), None);
    }

    fn span(range: Range<usize>) -> Span {
        Span {
            range,
            id: None,
            inserted: 0..0,
        }
    }

    fn ranges(spans: &[Span]) -> Vec<Range<usize>> {
        spans.iter().map(|s| s.range.clone()).collect()
    }

    #[test]
    fn voice_undo_requires_an_unchanged_completed_insert_and_collapsed_caret() {
        let mut doc = Doc::default();
        let end = doc.insert_dictated(0, "tórax").end;
        let valid = |doc: &Doc| doc.can_undo_dictation(Some(end), "tórax", end, Some(end));
        assert!(!valid(&doc));
        doc.finish_dictation(Uuid::new_v4(), end);
        assert!(valid(&doc));
        assert!(!doc.can_undo_dictation(None, "tórax", end, Some(end)));
        assert!(!doc.can_undo_dictation(Some(end), "tórax!", end, Some(end)));
        assert!(!doc.can_undo_dictation(Some(end), "tórax", end, Some(0)));
        assert!(!doc.can_undo_dictation(Some(end), "tórax", 0, Some(0)));
    }

    #[test]
    fn diff_finds_the_one_edit() {
        assert_eq!(diff("hola mundo", "hola gran mundo"), (5, 5, 5));
        assert_eq!(diff("hola mundo", "hola"), (4, 10, 0));
        assert_eq!(diff("abc", "abc"), (3, 3, 0));
        assert_eq!(diff("aXc", "aYYc"), (1, 2, 2));
        // Repeated letters: the prefix wins, the suffix never overlaps it.
        assert_eq!(diff("aa", "aaa"), (2, 2, 1));
        // Multibyte: offsets stay on char boundaries.
        assert_eq!(diff("día", "día!"), (4, 4, 1));
        assert_eq!(diff("dé", "dá"), (1, 3, 2));
    }

    #[test]
    fn edits_before_after_and_at_the_edges() {
        let mut s = vec![span(10..20)];
        shift_spans(&mut s, 0, 0, 3); // typed before
        assert_eq!(ranges(&s), vec![13..23]);
        shift_spans(&mut s, 13, 13, 2); // typed right at its start: not part
        assert_eq!(ranges(&s), vec![15..25]);
        shift_spans(&mut s, 25, 25, 4); // typed right at its end: not part
        assert_eq!(ranges(&s), vec![15..25]);
        shift_spans(&mut s, 30, 31, 0); // deleted after
        assert_eq!(ranges(&s), vec![15..25]);
        shift_spans(&mut s, 0, 5, 0); // deleted before
        assert_eq!(ranges(&s), vec![10..20]);
    }

    #[test]
    fn edits_inside_and_overlapping_are_corrections() {
        let mut s = vec![span(10..20)];
        shift_spans(&mut s, 12, 15, 1); // replace inside
        assert_eq!(ranges(&s), vec![10..18]);
        shift_spans(&mut s, 15, 25, 2); // overlaps the tail
        assert_eq!(ranges(&s), vec![10..17]);
        shift_spans(&mut s, 5, 12, 0); // overlaps the head (trimmed)
        assert_eq!(ranges(&s), vec![5..10]);
        let mut t = s.clone();
        shift_spans(&mut t, 0, 30, 3); // replaced whole: the new text is its final text
        assert_eq!(ranges(&t), vec![0..3]);
        shift_spans(&mut s, 0, 30, 0); // deleted whole: gone
        assert!(s.is_empty());
    }

    #[test]
    fn dictation_insert_paste_and_review() {
        let id = Uuid::new_v4();
        let mut doc = Doc::default();
        doc.user_edit("Informe:".into());
        let r = doc.insert_dictated(8, "sin hallazgos");
        assert_eq!(doc.text, "Informe: sin hallazgos");
        assert_eq!(r, 9..22);
        doc.finish_dictation(id, 13);
        assert_eq!(doc.spans[0].inserted, 0..13);

        // Typed after it: not part of it; then a word typed inside it is a
        // correction.
        doc.user_edit("Informe: sin hallazgos relevantes".into());
        assert_eq!(doc.finals(), vec![(id, "sin hallazgos".to_string())]);
        doc.user_edit("Informe: sin hallazgos".into());
        doc.user_edit("Informe: sin otros hallazgos".into());
        assert_eq!(doc.finals(), vec![(id, "sin otros hallazgos".to_string())]);

        // Caret lookup maps into the dictation's inserted text.
        assert_eq!(doc.locate(13), Some((id, 4)));
        assert_eq!(doc.locate(doc.text.len()), Some((id, 13)));
        assert_eq!(doc.locate(2), None);
    }

    #[test]
    fn progressive_pieces_share_one_dictation() {
        let id = Uuid::new_v4();
        let mut doc = Doc::default();
        doc.insert_dictated(0, "uno");
        doc.insert_dictated(3, " dos");
        doc.finish_dictation(id, 7);
        assert_eq!(doc.text, "uno dos");
        assert_eq!(doc.spans[1].inserted, 3..7);
        assert_eq!(doc.finals(), vec![(id, "uno dos".to_string())]);
        assert_eq!(doc.locate(5), Some((id, 5)));
    }

    #[test]
    fn draft_round_trip_drops_bad_spans() {
        let id = Uuid::new_v4();
        let mut doc = Doc::default();
        doc.insert_dictated(0, "hola");
        doc.finish_dictation(id, 4);
        let json = serde_json::to_vec(&Draft::of(&doc)).unwrap();
        let back = serde_json::from_slice::<Draft>(&json).unwrap().into_doc();
        assert_eq!(back, doc);
        let bad = Draft {
            text: "hi".into(),
            spans: vec![DraftSpan {
                start: 0,
                end: 9,
                id: id.to_string(),
                ins_start: 0,
                ins_end: 2,
            }],
        };
        assert!(bad.into_doc().spans.is_empty());
    }
}
