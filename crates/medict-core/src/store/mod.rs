//! Dictation store (spec §4): every finished dictation's audio, raw and
//! inserted text, word timings and raw -> inserted trace, kept on this
//! computer for playback, review and training data.
//!
//! Layout under `<data_dir>/dictations/`:
//!
//! ```text
//! index.sqlite             one row per dictation
//! audio/YYYY/MM/<id>.wav   16 kHz mono PCM16 (`.wav.dpapi` when encrypted)
//! ```
//!
//! Writes (save, delete, purge) run on one writer thread fed by a channel,
//! so a dictation never waits on the disk; a failed save is reported through
//! the `on_error` callback (the core raises `StoreWriteFailed`). Nothing is
//! created on disk until the first save with the store enabled.
//!
//! Privacy (§4.3): the text-bearing fields and the audio are encrypted with
//! DPAPI (Windows, user scope) when `encrypt` is on. Other platforms have no
//! backend yet and write plaintext (logged). Deleting files on an SSD is not
//! a secure erase.

mod crypto;
mod export;
pub mod review;
mod training;

use crate::settings::RecordingStoreSettings;
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, TimeDelta, Utc};
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender};
use log::{debug, info, warn};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use crate::text::SpanMap;
pub use export::{default_export_parent, ExportFilter, ExportSummary, MAX_EXAMPLE_SECS};
pub use review::{Correction, CorrectionKind};
pub use training::{PlannedExample, TrainingCounts, TrainingExample, TrainingPlan};
pub use uuid::Uuid;

/// The store's audio format.
pub const SAMPLE_RATE: u32 = 16_000;

/// How often expired dictations are purged (also once at start).
const PURGE_EVERY: Duration = Duration::from_secs(60 * 60);

/// One word as the model timed it, in milliseconds from the start of the
/// recording (chunked runs are already shifted by their chunk's start).
/// When the model gives no word times, one row per chunk carries the chunk's
/// text and bounds instead (playback by chunk, §4.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WordTiming {
    pub text: String,
    pub t0_ms: i64,
    pub t1_ms: i64,
    /// Mean probability of the word's tokens, when the model reports one.
    pub p: Option<f32>,
}

/// Where a dictation was inserted: the identity of the control that had the
/// focus (spec §5.2). Lives in the (encrypted) payload; `serde(default)`
/// keeps rows written before a field existed readable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetInfo {
    /// Executable name, e.g. `RIS.exe`. Indexed for [`DictationStore::find_by_target`].
    pub process_name: String,
    pub process_id: u32,
    /// The top-level window (`HWND` as an integer).
    pub top_hwnd: Option<u64>,
    /// The focused control's own window, when it has one (Win32 controls).
    pub control_hwnd: Option<u64>,
    pub uia_runtime_id: Option<Vec<i32>>,
    /// UI Automation properties; empty when not reported.
    pub automation_id: String,
    pub name: String,
    pub class_name: String,
    /// UIA control type id (`UIA_EditControlTypeId`...), 0 when unknown.
    pub control_type: i32,
    pub backend: TargetBackend,
}

impl TargetInfo {
    /// Whether `other` looks like the same control (same process name
    /// assumed): same window handle or runtime id, else same automation id,
    /// else same class and control type. Handles change across restarts of
    /// the target app, so the weaker keys keep old dictations findable.
    pub fn same_control(&self, other: &TargetInfo) -> bool {
        if self.control_hwnd.is_some() && self.control_hwnd == other.control_hwnd {
            return true;
        }
        if self.uia_runtime_id.is_some() && self.uia_runtime_id == other.uia_runtime_id {
            return true;
        }
        if !self.automation_id.is_empty() && !other.automation_id.is_empty() {
            return self.automation_id == other.automation_id
                && self.class_name == other.class_name;
        }
        self.class_name == other.class_name && self.control_type == other.control_type
    }
}

/// How a control's text is read (and, from phase 5, written).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetBackend {
    /// Not known / not readable.
    #[default]
    Unknown,
    /// Win32 Edit or RichEdit: window messages.
    Win32Edit,
    /// UI Automation `TextPattern`.
    UiaText,
    /// UI Automation `ValuePattern` (text only, no caret).
    UiaValue,
    /// Microsoft Word through COM (not implemented: Word anchors with the
    /// focus hop for now).
    WordCom,
    /// Bring the window to the front, focus the control, paste, go back.
    FocusHop,
}

/// Position of the inserted text in its field and a few words around it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Insertion {
    /// Byte offset of the inserted text in the field's text (UTF-8) as read
    /// back right after inserting.
    pub offset: usize,
    /// Up to [`CONTEXT_WORDS`](crate::target::locate::CONTEXT_WORDS) words
    /// before and after it.
    pub before: String,
    pub after: String,
}

/// Review state of a dictation (corrections, §6).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordStatus {
    /// Not reviewed yet.
    #[default]
    Fresh,
    /// Reviewed (spec §6). `reference` is `None` when the final text could
    /// not be known (field gone, text rewritten): then `final_text` is empty
    /// and there is no correction pair.
    Reviewed {
        final_text: String,
        /// Differences from the inserted text, classified (§6.3).
        #[serde(default)]
        corrections: Vec<Correction>,
        /// The training reference in raw-text space.
        #[serde(default)]
        reference: Option<String>,
    },
    /// Not to be used (e.g. the user deleted the text).
    Discarded,
}

/// A dictation's audio file, relative to the `dictations` directory.
/// Filled in by the store on save; leave it default when building a record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioRef {
    pub path: String,
    pub encrypted: bool,
}

/// Everything kept about one dictation (spec §4.1).
#[derive(Debug, Clone, PartialEq)]
pub struct DictationRecord {
    /// Also the audio file's name.
    pub id: Uuid,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub profile_id: String,
    pub model_id: String,
    pub language: Option<String>,
    pub audio: AudioRef,
    /// The model's output, before the text pipeline.
    pub raw_text: String,
    /// What was written into the field, after the pipeline.
    pub inserted_text: String,
    /// Empty when the model gave no times at all.
    pub words: Vec<WordTiming>,
    pub raw_to_inserted: Vec<SpanMap>,
    pub target: Option<TargetInfo>,
    pub insertion: Option<Insertion>,
    pub status: RecordStatus,
    /// Marked for the training export.
    pub for_training: bool,
}

impl DictationRecord {
    /// Byte offset in `raw_text` where each of `words` starts (`None` when a
    /// word's text isn't found in order).
    pub fn raw_word_starts(&self) -> Vec<Option<usize>> {
        let mut cursor = 0;
        self.words
            .iter()
            .map(|w| {
                let needle = w.text.trim();
                if needle.is_empty() {
                    return Some(cursor);
                }
                let at = cursor + self.raw_text.get(cursor..)?.find(needle)?;
                cursor = at + needle.len();
                Some(at)
            })
            .collect()
    }

    /// The byte offset in `raw_text` that `inserted` (an offset in
    /// `inserted_text`) comes from, through `raw_to_inserted`.
    pub fn raw_offset(&self, inserted: usize) -> usize {
        map_offset(&self.raw_to_inserted, inserted, |m| (&m.inserted, &m.raw))
    }

    /// The byte offset in `inserted_text` that `raw` (an offset in
    /// `raw_text`) became.
    pub fn inserted_offset(&self, raw: usize) -> usize {
        map_offset(&self.raw_to_inserted, raw, |m| (&m.raw, &m.inserted))
    }

    /// Start time (ms into the audio) of the word at `inserted` in
    /// `inserted_text`: playback starts there. 0 when there are no times.
    pub fn time_at(&self, inserted: usize) -> u64 {
        let raw = self.raw_offset(inserted);
        let starts = self.raw_word_starts();
        let word = self
            .words
            .iter()
            .zip(&starts)
            .rfind(|(_, s)| s.is_some_and(|s| s <= raw))
            .map(|(w, _)| w)
            .or(self.words.first());
        word.map_or(0, |w| u64::try_from(w.t0_ms).unwrap_or(0))
    }
}

/// Maps `offset` from one side of `spans` (`sides` gives `(from, to)`) to
/// the other: proportionally inside a span, to the end of the last span
/// before it otherwise.
fn map_offset(
    spans: &[SpanMap],
    offset: usize,
    sides: impl Fn(&SpanMap) -> (&std::ops::Range<usize>, &std::ops::Range<usize>),
) -> usize {
    let Some(m) = spans.iter().rfind(|m| sides(m).0.start <= offset) else {
        return 0;
    };
    let (from, to) = sides(m);
    if offset < from.end {
        to.start + (offset - from.start).min(to.len())
    } else {
        to.end
    }
}

/// The fields that may hold patient data: stored as one (encrypted) blob.
#[derive(Serialize, Deserialize)]
struct Payload {
    raw_text: String,
    inserted_text: String,
    words: Vec<WordTiming>,
    raw_to_inserted: Vec<SpanMap>,
    target: Option<TargetInfo>,
    insertion: Option<Insertion>,
    status: RecordStatus,
}

enum Cmd {
    Save(Box<DictationRecord>, Vec<f32>),
    DeleteAll(Sender<Result<()>>),
    Purge(DateTime<Utc>, Sender<Result<usize>>),
    Flush(Sender<()>),
    SetStatus(Uuid, RecordStatus),
    /// Mark reviewed with this final text (classified on the writer), or
    /// with `None` as reviewed without a known final text.
    Review(Uuid, Option<String>),
    /// Replace (`Some`) or delete (`None`) the notepad draft.
    Draft(Option<Vec<u8>>),
}

/// The notepad draft's file name (`.dpapi` appended when encrypted).
const DRAFT: &str = "notepad-draft.json";

/// Handle to the store. Reads run on the caller's thread; writes are queued
/// to the writer thread. Dropping it finishes the queued writes.
pub struct DictationStore {
    dir: PathBuf,
    tx: Option<Sender<Cmd>>,
    writer: Option<JoinHandle<()>>,
}

impl DictationStore {
    /// The store under `<data_dir>/dictations`. Touches nothing on disk
    /// until a save. `settings` is read on every write (enabled, encrypt,
    /// retention); `on_error` gets every failed background save. Expired
    /// dictations are purged now and then every hour.
    pub fn open(
        data_dir: &Path,
        settings: impl Fn() -> RecordingStoreSettings + Send + 'static,
        on_error: impl Fn(anyhow::Error) + Send + 'static,
    ) -> DictationStore {
        let dir = data_dir.join("dictations");
        let (tx, rx) = unbounded();
        let mut writer = Writer {
            dir: dir.clone(),
            conn: None,
            settings: Box::new(settings),
            warned_plaintext: false,
        };
        let handle = std::thread::Builder::new()
            .name("dictation-store".into())
            .spawn(move || writer.run(rx, on_error));
        let writer = match handle {
            Ok(handle) => Some(handle),
            Err(e) => {
                warn!("Could not start the dictation store writer: {e}");
                None
            }
        };
        DictationStore {
            dir,
            tx: Some(tx),
            writer,
        }
    }

    /// Queues `record` with its 16 kHz mono `samples`. Never blocks. The
    /// store fills in `record.audio`. Skipped if the store is disabled by
    /// the time the writer gets to it.
    pub fn save(&self, record: DictationRecord, samples: Vec<f32>) {
        self.send(Cmd::Save(Box::new(record), samples));
    }

    /// Waits until every write queued before this call is done.
    pub fn flush(&self) {
        let (tx, rx) = bounded(1);
        self.send(Cmd::Flush(tx));
        let _ = rx.recv();
    }

    /// Queues a new review state for a stored dictation (e.g. the user's
    /// final text, spec §8.5). Skipped while the store is disabled.
    pub fn set_status(&self, id: Uuid, status: RecordStatus) {
        self.send(Cmd::SetStatus(id, status));
    }

    /// Marks a dictation reviewed with the user's final text: the
    /// differences are classified and the training reference rebuilt
    /// ([`review`]) on the writer thread.
    pub fn mark_reviewed(&self, id: Uuid, final_text: impl Into<String>) {
        self.send(Cmd::Review(id, Some(final_text.into())));
    }

    /// Marks a dictation reviewed with no known final text (its field is
    /// gone or was rewritten beyond recognition).
    pub fn mark_unreviewable(&self, id: Uuid) {
        self.send(Cmd::Review(id, None));
    }

    /// Queues the notepad draft (any bytes; sealed like the dictations).
    /// Skipped while the store is disabled.
    pub fn save_draft(&self, draft: Vec<u8>) {
        self.send(Cmd::Draft(Some(draft)));
    }

    /// Queues deleting the notepad draft.
    pub fn clear_draft(&self) {
        self.send(Cmd::Draft(None));
    }

    /// The notepad draft, if one is saved.
    pub fn load_draft(&self) -> Result<Option<Vec<u8>>> {
        for (name, encrypted) in [(format!("{DRAFT}.dpapi"), true), (DRAFT.to_string(), false)] {
            let path = self.dir.join(name);
            match std::fs::read(&path) {
                Ok(bytes) if encrypted => {
                    return crypto::unprotect(&bytes)
                        .context("decrypting the notepad draft")
                        .map(Some)
                }
                Ok(bytes) => return Ok(Some(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            }
        }
        Ok(None)
    }

    /// The dictation with this id, if stored.
    pub fn get(&self, id: Uuid) -> Result<Option<DictationRecord>> {
        let Some(conn) = self.reader()? else {
            return Ok(None);
        };
        let row = conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM dictations WHERE id = ?1"),
                [id.to_string()],
                StoredRow::read,
            )
            .optional()?;
        row.map(StoredRow::decode).transpose()
    }

    /// The `limit` most recent dictations, newest first.
    pub fn recent(&self, limit: usize) -> Result<Vec<DictationRecord>> {
        self.query(
            &format!("SELECT {COLUMNS} FROM dictations ORDER BY started_at DESC LIMIT ?1"),
            params![limit as i64],
        )
    }

    /// Up to `limit` dictations inserted into the control `target` (same
    /// process name, [`TargetInfo::same_control`]) since `since`, newest first.
    pub fn find_by_target(
        &self,
        target: &TargetInfo,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<DictationRecord>> {
        // The control's identity is in the sealed payload: filter after decoding.
        let rows = self.query(
            &format!(
                "SELECT {COLUMNS} FROM dictations WHERE target_process = ?1 \
                 AND started_at >= ?2 ORDER BY started_at DESC"
            ),
            params![target.process_name, since.timestamp_millis()],
        )?;
        Ok(rows
            .into_iter()
            .filter(|r| r.target.as_ref().is_some_and(|t| t.same_control(target)))
            .take(limit)
            .collect())
    }

    /// A stored dictation's audio as 16 kHz mono samples in -1..1.
    pub fn audio(&self, id: Uuid) -> Result<Vec<f32>> {
        let record = self
            .get(id)?
            .with_context(|| format!("dictation {id} is not stored"))?;
        let path = self.dir.join(&record.audio.path);
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let bytes = if record.audio.encrypted {
            crypto::unprotect(&bytes).context("decrypting the audio")?
        } else {
            bytes
        };
        let reader = hound::WavReader::new(Cursor::new(bytes))?;
        reader
            .into_samples::<i16>()
            .map(|s| Ok(f32::from(s?) / f32::from(i16::MAX)))
            .collect()
    }

    /// Deletes every stored dictation (index and audio). Waits for it.
    pub fn delete_all(&self) -> Result<()> {
        let (tx, rx) = bounded(1);
        self.send(Cmd::DeleteAll(tx));
        rx.recv().context("the dictation store writer stopped")?
    }

    /// Deletes the dictations older than the retention period as of `now`;
    /// returns how many. Waits for it.
    pub fn purge_expired(&self, now: DateTime<Utc>) -> Result<usize> {
        let (tx, rx) = bounded(1);
        self.send(Cmd::Purge(now, tx));
        rx.recv().context("the dictation store writer stopped")?
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            if tx.send(cmd).is_err() {
                warn!("The dictation store writer is gone");
            }
        }
    }

    /// A connection to an existing index; `None` if nothing was stored yet.
    fn reader(&self) -> Result<Option<Connection>> {
        open_index(&self.dir, false)
    }

    fn query(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<DictationRecord>> {
        let Some(conn) = self.reader()? else {
            return Ok(Vec::new());
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map(args, StoredRow::read)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(StoredRow::decode).collect()
    }
}

impl Drop for DictationStore {
    fn drop(&mut self) {
        // Closing the channel ends the writer once the queue is written.
        self.tx = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS dictations (
    id TEXT PRIMARY KEY,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    profile_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    language TEXT,
    audio_path TEXT NOT NULL,
    encrypted INTEGER NOT NULL,
    payload BLOB NOT NULL,
    for_training INTEGER NOT NULL,
    target_process TEXT
);
CREATE INDEX IF NOT EXISTS dictations_started_at ON dictations(started_at);
CREATE INDEX IF NOT EXISTS dictations_target ON dictations(target_process, started_at);
";

const COLUMNS: &str = "id, started_at, ended_at, profile_id, model_id, language, \
                       audio_path, encrypted, payload, for_training";

/// Opens `dir/index.sqlite`. With `create`, makes the directory and schema;
/// without, `None` when there is no index yet.
fn open_index(dir: &Path, create: bool) -> Result<Option<Connection>> {
    let path = dir.join("index.sqlite");
    if !create && !path.exists() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(SCHEMA)?;
    Ok(Some(conn))
}

/// One index row as stored (payload still sealed).
struct StoredRow {
    id: String,
    started_at: i64,
    ended_at: i64,
    profile_id: String,
    model_id: String,
    language: Option<String>,
    audio_path: String,
    encrypted: bool,
    payload: Vec<u8>,
    for_training: bool,
}

impl StoredRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRow> {
        Ok(StoredRow {
            id: row.get(0)?,
            started_at: row.get(1)?,
            ended_at: row.get(2)?,
            profile_id: row.get(3)?,
            model_id: row.get(4)?,
            language: row.get(5)?,
            audio_path: row.get(6)?,
            encrypted: row.get(7)?,
            payload: row.get(8)?,
            for_training: row.get(9)?,
        })
    }

    fn decode(self) -> Result<DictationRecord> {
        let json = if self.encrypted {
            crypto::unprotect(&self.payload).context("decrypting a dictation")?
        } else {
            self.payload
        };
        let p: Payload = serde_json::from_slice(&json)?;
        let time =
            |ms: i64| DateTime::<Utc>::from_timestamp_millis(ms).context("timestamp out of range");
        Ok(DictationRecord {
            id: Uuid::parse_str(&self.id)?,
            started_at: time(self.started_at)?,
            ended_at: time(self.ended_at)?,
            profile_id: self.profile_id,
            model_id: self.model_id,
            language: self.language,
            audio: AudioRef {
                path: self.audio_path,
                encrypted: self.encrypted,
            },
            raw_text: p.raw_text,
            inserted_text: p.inserted_text,
            words: p.words,
            raw_to_inserted: p.raw_to_inserted,
            target: p.target,
            insertion: p.insertion,
            status: p.status,
            for_training: self.for_training,
        })
    }
}

/// The writer thread's state.
struct Writer {
    dir: PathBuf,
    /// Opened at the first write; closed by `delete_all`.
    conn: Option<Connection>,
    settings: Box<dyn Fn() -> RecordingStoreSettings + Send>,
    warned_plaintext: bool,
}

impl Writer {
    fn run(&mut self, rx: Receiver<Cmd>, on_error: impl Fn(anyhow::Error)) {
        // Purge before taking any command, so a queued save is never caught
        // by the start-up purge halfway through the queue.
        let mut next_purge = Instant::now();
        loop {
            if Instant::now() >= next_purge {
                if let Err(e) = self.purge(Utc::now()) {
                    warn!("Could not purge expired dictations: {e:#}");
                }
                next_purge = Instant::now() + PURGE_EVERY;
            }
            let wait = next_purge.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(Cmd::Save(record, samples)) => {
                    if let Err(e) = self.save(*record, &samples) {
                        warn!("Could not store the dictation: {e:#}");
                        on_error(e);
                    }
                }
                Ok(Cmd::DeleteAll(reply)) => {
                    let _ = reply.send(self.delete_all());
                }
                Ok(Cmd::Purge(now, reply)) => {
                    let _ = reply.send(self.purge(now));
                }
                Ok(Cmd::Flush(reply)) => {
                    let _ = reply.send(());
                }
                Ok(Cmd::Review(id, final_text)) => {
                    if let Err(e) = self.review(id, final_text) {
                        warn!("Could not review dictation {id}: {e:#}");
                        on_error(e);
                    }
                }
                Ok(Cmd::SetStatus(id, status)) => {
                    if let Err(e) = self.set_status(id, status) {
                        warn!("Could not update dictation {id}: {e:#}");
                        on_error(e);
                    }
                }
                Ok(Cmd::Draft(draft)) => {
                    if let Err(e) = self.draft(draft) {
                        warn!("Could not save the notepad draft: {e:#}");
                        on_error(e);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    /// The index connection; `create` opens (and makes) it if needed.
    fn conn(&mut self, create: bool) -> Result<Option<&Connection>> {
        if self.conn.is_none() {
            self.conn = open_index(&self.dir, create)?;
        }
        Ok(self.conn.as_ref())
    }

    fn save(&mut self, mut record: DictationRecord, samples: &[f32]) -> Result<()> {
        let cfg = (self.settings)();
        if !cfg.enabled {
            debug!("Dictation store disabled; not saving");
            return Ok(());
        }
        let encrypt = self.encrypt(&cfg);
        let seal = |bytes: Vec<u8>| {
            if encrypt {
                crypto::protect(&bytes)
            } else {
                Ok(bytes)
            }
        };

        let started = record.started_at;
        record.audio = AudioRef {
            path: format!(
                "audio/{:04}/{:02}/{}.wav{}",
                started.year(),
                started.month(),
                record.id,
                if encrypt { ".dpapi" } else { "" }
            ),
            encrypted: encrypt,
        };
        let audio = seal(wav_bytes(samples)?)?;
        let payload = seal(serde_json::to_vec(&Payload {
            raw_text: record.raw_text,
            inserted_text: record.inserted_text,
            words: record.words,
            raw_to_inserted: record.raw_to_inserted,
            target: record.target.clone(),
            insertion: record.insertion,
            status: record.status,
        })?)?;

        let path = self.dir.join(&record.audio.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&path, audio).with_context(|| format!("writing {}", path.display()))?;
        let inserted = self.conn(true)?.context("no index")?.execute(
            "INSERT INTO dictations (id, started_at, ended_at, profile_id, model_id, language, \
             audio_path, encrypted, payload, for_training, target_process) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                record.id.to_string(),
                record.started_at.timestamp_millis(),
                record.ended_at.timestamp_millis(),
                record.profile_id,
                record.model_id,
                record.language,
                record.audio.path,
                encrypt,
                payload,
                record.for_training,
                record.target.map(|t| t.process_name),
            ],
        );
        if let Err(e) = inserted {
            // No row points at it: don't leave the audio behind.
            let _ = std::fs::remove_file(&path);
            return Err(e.into());
        }
        Ok(())
    }

    /// Whether to encrypt now (warns once when it can't).
    fn encrypt(&mut self, cfg: &RecordingStoreSettings) -> bool {
        let encrypt = cfg.encrypt && crypto::available();
        if cfg.encrypt && !encrypt && !self.warned_plaintext {
            warn!("No encryption backend on this platform: dictations are stored unencrypted");
            self.warned_plaintext = true;
        }
        encrypt
    }

    fn set_status(&mut self, id: Uuid, status: RecordStatus) -> Result<()> {
        if !(self.settings)().enabled {
            return Ok(());
        }
        let Some(conn) = self.conn(false)? else {
            return Ok(());
        };
        let row: Option<(Vec<u8>, bool)> = conn
            .query_row(
                "SELECT payload, encrypted FROM dictations WHERE id = ?1",
                [id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((payload, encrypted)) = row else {
            debug!("Dictation {id} is not stored; status not updated");
            return Ok(());
        };
        let json = if encrypted {
            crypto::unprotect(&payload)?
        } else {
            payload
        };
        let mut p: Payload = serde_json::from_slice(&json)?;
        p.status = status;
        let json = serde_json::to_vec(&p)?;
        // Kept as sealed as it was: the row's flag says how to read it.
        let payload = if encrypted {
            crypto::protect(&json)?
        } else {
            json
        };
        conn.execute(
            "UPDATE dictations SET payload = ?1 WHERE id = ?2",
            params![payload, id.to_string()],
        )?;
        Ok(())
    }

    fn review(&mut self, id: Uuid, final_text: Option<String>) -> Result<()> {
        if !(self.settings)().enabled {
            return Ok(());
        }
        let Some(conn) = self.conn(false)? else {
            return Ok(());
        };
        let row = conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM dictations WHERE id = ?1"),
                [id.to_string()],
                StoredRow::read,
            )
            .optional()?;
        let Some(row) = row else {
            debug!("Dictation {id} is not stored; not reviewed");
            return Ok(());
        };
        let rec = row.decode()?;
        let status = match final_text {
            Some(text) => review::reviewed(&rec, &text),
            None => RecordStatus::Reviewed {
                final_text: String::new(),
                corrections: Vec::new(),
                reference: None,
            },
        };
        self.set_status(id, status)
    }

    fn draft(&mut self, draft: Option<Vec<u8>>) -> Result<()> {
        let cfg = (self.settings)();
        let sealed = self.dir.join(format!("{DRAFT}.dpapi"));
        let plain = self.dir.join(DRAFT);
        let remove = |path: &Path| match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("deleting {}", path.display()))
            }
            _ => Ok(()),
        };
        let Some(draft) = draft.filter(|_| cfg.enabled) else {
            remove(&sealed)?;
            return remove(&plain);
        };
        let encrypt = self.encrypt(&cfg);
        let (path, other, bytes) = if encrypt {
            (sealed, plain, crypto::protect(&draft)?)
        } else {
            (plain, sealed, draft)
        };
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        crate::settings::atomic_write(&path, &bytes)?;
        remove(&other)
    }

    fn delete_all(&mut self) -> Result<()> {
        // Close the index first: Windows can't delete an open file.
        self.conn = None;
        match std::fs::remove_dir_all(&self.dir) {
            Ok(()) => {
                info!("Deleted every stored dictation");
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("deleting {}", self.dir.display())),
        }
    }

    fn purge(&mut self, now: DateTime<Utc>) -> Result<usize> {
        let days = (self.settings)().retention_days;
        let cutoff = (now - TimeDelta::days(i64::from(days))).timestamp_millis();
        let dir = self.dir.clone();
        // The notepad draft follows the same retention.
        for name in [format!("{DRAFT}.dpapi"), DRAFT.to_string()] {
            let path = dir.join(name);
            let modified = std::fs::metadata(&path).and_then(|m| m.modified());
            if let Ok(modified) = modified {
                if DateTime::<Utc>::from(modified).timestamp_millis() < cutoff {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        let Some(conn) = self.conn(false)? else {
            return Ok(0);
        };
        let expired: Vec<String> = conn
            .prepare("SELECT audio_path FROM dictations WHERE started_at < ?1")?
            .query_map([cutoff], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for path in &expired {
            let path = dir.join(path);
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e).with_context(|| format!("deleting {}", path.display()));
                }
            }
        }
        conn.execute("DELETE FROM dictations WHERE started_at < ?1", [cutoff])?;
        if !expired.is_empty() {
            info!("Purged {} expired dictations", expired.len());
        }
        Ok(expired.len())
    }
}

/// `samples` as a 16 kHz mono PCM16 WAV file.
fn wav_bytes(samples: &[f32]) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)?;
        for s in samples {
            writer.write_sample((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16)?;
        }
        writer.finalize()?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests;
