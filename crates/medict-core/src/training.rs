//! Fine-tuning the speech model with the user's corrected dictations: one
//! run at a time, in a process of its own ([`Trainer`]), while dictation
//! goes on. The model is measured on held-out dictations before and after;
//! an adapter that makes no fewer mistakes is kept, but not switched on.
//!
//! Dictated text never goes to the logs or the notices.

use crate::adapters::{Adapter, AdapterStore, ModelFile};
use crate::engine::{EngineError, Trainer, TrainingCancel};
use crate::events::{CoreEvent, Notice, NoticeCode};
use crate::host::Host;
use crate::models::model::supported_code;
use crate::store::{DictationStore, TrainingExample, TrainingPlan};
use crate::target::locate::words;
use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use transcribe_cpp_types::RunOptions;

/// Passes over the examples. More starts to learn them by heart.
const EPOCHS: usize = 4;

/// What a run is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingPhase {
    /// Reading the dictations and checking the model file.
    Preparing,
    /// Transcribing the held-out dictations as the user dictates now: with
    /// the adapter in use, if any.
    MeasuringBefore,
    Training,
    /// Transcribing them again with the adapter.
    MeasuringAfter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainingProgress {
    pub model_id: String,
    pub phase: TrainingPhase,
    pub done: usize,
    pub total: usize,
    /// An estimate for this phase, once there is one.
    pub seconds_left: Option<u64>,
}

/// News of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrainingStatus {
    Running(TrainingProgress),
    /// The adapter is stored, and switched on if it improves the model.
    Finished(Adapter),
    Cancelled,
    /// The reason is in the `TrainingFailed` notice.
    Failed,
}

struct Run {
    cancel: TrainingCancel,
    progress: TrainingProgress,
}

/// Starts, follows and cancels training runs.
#[derive(Clone)]
pub(crate) struct Training {
    host: Host,
    store: Arc<DictationStore>,
    adapters: Arc<AdapterStore>,
    run: Arc<Mutex<Option<Run>>>,
}

/// The run's ending that is not an adapter.
enum Stop {
    Cancelled,
    Failed(anyhow::Error),
}

impl From<EngineError> for Stop {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::Cancelled => Stop::Cancelled,
            e => Stop::Failed(e.into()),
        }
    }
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Stop::Failed(e)
    }
}

impl Training {
    pub fn new(host: Host, store: Arc<DictationStore>, adapters: Arc<AdapterStore>) -> Self {
        Self {
            host,
            store,
            adapters,
            run: Arc::default(),
        }
    }

    fn run(&self) -> MutexGuard<'_, Option<Run>> {
        self.run.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The run in progress, if any.
    pub fn progress(&self) -> Option<TrainingProgress> {
        self.run().as_ref().map(|r| r.progress.clone())
    }

    /// Stops the run in progress; `Cancelled` follows. Never blocks.
    pub fn cancel(&self) {
        if let Some(run) = self.run().as_ref() {
            run.cancel.cancel();
        }
    }

    /// Trains an adapter for `model_id` (the file `model`, which hears
    /// `languages`) with the dictations of `profile_id`, in the background.
    /// Fails if a run is in progress. `keep` stores the finished adapter.
    pub fn start(
        &self,
        model_id: &str,
        model: PathBuf,
        languages: Vec<String>,
        profile_id: String,
        keep: impl FnOnce(&Adapter) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let cancel = TrainingCancel::default();
        let progress = TrainingProgress {
            model_id: model_id.to_string(),
            phase: TrainingPhase::Preparing,
            done: 0,
            total: 0,
            seconds_left: None,
        };
        {
            let mut run = self.run();
            if run.is_some() {
                bail!("a training run is already in progress");
            }
            *run = Some(Run {
                cancel: cancel.clone(),
                progress: progress.clone(),
            });
        }
        self.host
            .emit(CoreEvent::NoticeCleared(NoticeCode::TrainingFailed));
        self.host
            .emit(CoreEvent::Training(TrainingStatus::Running(progress)));
        let training = self.clone();
        let model_id = model_id.to_string();
        let spawned = std::thread::Builder::new()
            .name("training".into())
            .spawn(move || {
                training.finish(&model_id, &model, &languages, profile_id, &cancel, keep)
            });
        if let Err(e) = spawned {
            *self.run() = None;
            self.host
                .emit(CoreEvent::Training(TrainingStatus::Cancelled));
            return Err(e).context("starting the training thread");
        }
        Ok(())
    }

    fn finish(
        &self,
        model_id: &str,
        model: &Path,
        languages: &[String],
        profile_id: String,
        cancel: &TrainingCancel,
        keep: impl FnOnce(&Adapter) -> Result<()>,
    ) {
        let result = self
            .adapters
            .reserve()
            .map_err(Stop::from)
            .and_then(|(id, weights)| {
                self.train(id, &weights, model_id, model, languages, profile_id, cancel)
                    .and_then(|adapter| {
                        keep(&adapter)?;
                        Ok(adapter)
                    })
                    .inspect_err(|_| {
                        // Not there unless training got to the end.
                        let _ = std::fs::remove_file(&weights);
                    })
            });
        *self.run() = None;
        let status = match result {
            Ok(adapter) => {
                info!(
                    "Trained an adapter for {model_id} on {} examples: {} -> {} errors in {} words",
                    adapter.examples,
                    adapter.errors_before,
                    adapter.errors_after,
                    adapter.held_out_words
                );
                TrainingStatus::Finished(adapter)
            }
            Err(Stop::Cancelled) => {
                info!("Training cancelled");
                TrainingStatus::Cancelled
            }
            Err(Stop::Failed(e)) => {
                warn!("Training failed: {e:#}");
                self.host
                    .notice(Notice::new(NoticeCode::TrainingFailed).with_detail(format!("{e:#}")));
                TrainingStatus::Failed
            }
        };
        self.host.emit(CoreEvent::Training(status));
    }

    #[allow(clippy::too_many_arguments)]
    fn train(
        &self,
        id: String,
        weights: &Path,
        model_id: &str,
        model: &Path,
        languages: &[String],
        profile_id: String,
        cancel: &TrainingCancel,
    ) -> Result<Adapter, Stop> {
        // Read first: another person may take over during the run.
        let current = self.adapters.enabled_for(model_id, model);
        let TrainingPlan { train, held_out } = self.store.training_plan(model_id, &profile_id)?;
        let base = ModelFile::of(model)?;
        let mut trainer = Trainer::start(cancel)?;

        // In the model's own code: families refuse a language they don't list.
        let example = |e: &_| {
            let mut example = self.store.training_example(e)?;
            example.language = example
                .language
                .and_then(|l| supported_code(&l, languages).cloned());
            Some(example)
        };
        // All the audio is read before the hours start, so dictations that
        // expire or are deleted meanwhile don't change the measurement.
        let held_out: Vec<TrainingExample> = held_out.iter().filter_map(example).collect();
        let (mut examples, mut train_ms) = (0, 0);
        for e in &train {
            let Some(e) = example(e) else {
                continue;
            };
            examples += 1;
            train_ms += e.audio.len() as i64 * 1000 / i64::from(crate::store::SAMPLE_RATE);
            trainer.add_sample(&e.audio, e.text, e.language)?;
        }
        let held_out_words: usize = held_out.iter().map(|e| words(&e.text).len()).sum();
        if examples == 0 || held_out_words == 0 {
            return Err(anyhow::anyhow!("the dictations' audio can't be read").into());
        }

        use TrainingPhase::{MeasuringAfter, MeasuringBefore};
        // Against what the user dictates with now: a new adapter must not
        // replace a better one.
        let errors_before = self.measure(
            &mut trainer,
            model,
            &current.paths(),
            &held_out,
            MeasuringBefore,
        )?;
        let started = Instant::now();
        self.report(TrainingPhase::Training, 0, examples * EPOCHS, started);
        trainer.train(
            model.to_path_buf(),
            EPOCHS,
            weights.to_path_buf(),
            |done, total| self.report(TrainingPhase::Training, done, total, started),
        )?;
        // The new one takes the place of the trained one, not of the files.
        let mut with_new = current.files;
        with_new.push(weights.to_path_buf());
        let errors_after =
            self.measure(&mut trainer, model, &with_new, &held_out, MeasuringAfter)?;

        let mut adapter = Adapter {
            id,
            profile_id: Some(profile_id),
            model_id: model_id.to_string(),
            base,
            created_at: chrono::Utc::now().timestamp_millis(),
            examples,
            train_ms,
            held_out_words,
            errors_before,
            errors_after,
            enabled: false,
        };
        adapter.enabled = adapter.improves();
        if cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        Ok(adapter)
    }

    /// Transcribes `examples` and counts the wrong words.
    fn measure(
        &self,
        trainer: &mut Trainer,
        model: &Path,
        loras: &[PathBuf],
        examples: &[TrainingExample],
        phase: TrainingPhase,
    ) -> Result<usize, Stop> {
        let started = Instant::now();
        self.report(phase, 0, examples.len(), started);
        trainer.load(model, loras)?;
        let mut errors = 0;
        for (i, e) in examples.iter().enumerate() {
            let options = RunOptions {
                language: e.language.clone(),
                ..RunOptions::default()
            };
            errors += word_errors(&e.text, &trainer.transcribe(&e.audio, &options)?);
            self.report(phase, i + 1, examples.len(), started);
        }
        Ok(errors)
    }

    fn report(&self, phase: TrainingPhase, done: usize, total: usize, started: Instant) {
        let progress = {
            let mut run = self.run();
            let Some(run) = run.as_mut() else { return };
            run.progress = TrainingProgress {
                phase,
                done,
                total,
                // The first steps include loading the model.
                seconds_left: (done >= 3).then(|| {
                    started.elapsed().as_secs() * total.saturating_sub(done) as u64 / done as u64
                }),
                ..run.progress.clone()
            };
            run.progress.clone()
        };
        self.host
            .emit(CoreEvent::Training(TrainingStatus::Running(progress)));
    }
}

/// Words to change, add or remove to turn `text` into `reference`, ignoring
/// case and punctuation.
fn word_errors(reference: &str, text: &str) -> usize {
    let keys = |t: &str| words(t).into_iter().map(|w| w.key).collect::<Vec<_>>();
    strsim::generic_levenshtein(&keys(reference), &keys(text))
}

#[cfg(test)]
mod tests {
    use super::word_errors;

    #[test]
    fn counts_wrong_words_not_punctuation() {
        assert_eq!(
            word_errors("Nódulo hipoecogénico.", "nódulo hipoecogénico"),
            0
        );
        assert_eq!(
            word_errors("nódulo hipoecogénico", "no duro y hipoecogénico"),
            3
        );
        assert_eq!(word_errors("sin hallazgos", ""), 2);
    }
}
