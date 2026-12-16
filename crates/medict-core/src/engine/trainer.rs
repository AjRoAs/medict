//! A worker of its own for LoRA training: it trains an adapter and measures
//! the model with and without it. It runs outside the supervisor's queue, so
//! dictation goes on meanwhile. CPU-only: training does not use the GPU, and
//! dictation may.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use transcribe_cpp_types::{Backend, RunOptions};

use super::protocol::{DeviceSelector, Request, Response};
use super::supervisor::{lock, unexpected, Control, EngineError, Failure, Worker};

/// No call has a deadline: a run takes hours, and one the computer sleeps
/// through must not count as a hang. The user can cancel a stuck one.
const NO_DEADLINE: Duration = Duration::MAX;

/// Stops a [`Trainer`] from any thread by killing its process. It may be
/// cancelled before the trainer starts.
#[derive(Clone, Default)]
pub struct TrainingCancel(Arc<Mutex<CancelState>>);

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    worker: Option<Arc<Control>>,
}

impl TrainingCancel {
    pub fn cancel(&self) {
        let mut state = lock(&self.0);
        state.cancelled = true;
        if let Some(worker) = state.worker.take() {
            worker.kill();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        lock(&self.0).cancelled
    }

    fn attach(&self, worker: &Arc<Control>) {
        let mut state = lock(&self.0);
        if state.cancelled {
            worker.kill();
        } else {
            state.worker = Some(Arc::clone(worker));
        }
    }
}

/// The training process. Dropping it ends the process.
pub struct Trainer {
    worker: Worker,
    cancel: TrainingCancel,
}

impl Trainer {
    pub fn start(cancel: &TrainingCancel) -> Result<Self, EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        let worker = Worker::spawn(true).map_err(Failure::Spawn)?;
        cancel.attach(&worker.control);
        let mut trainer = Self {
            worker,
            cancel: cancel.clone(),
        };
        trainer.expect_ok(&Request::LowerPriority, None)?;
        Ok(trainer)
    }

    /// Loads `model`, with the `lora` adapter if any.
    pub fn load(&mut self, model: &Path, lora: Option<&Path>) -> Result<(), EngineError> {
        let request = Request::Load {
            path: model.to_path_buf(),
            backend: Backend::Cpu,
            device: DeviceSelector::Auto,
            lora: lora.map(Path::to_path_buf),
        };
        match self.call(&request, None)? {
            Response::Loaded(_) => Ok(()),
            other => Err(unexpected(&other).into()),
        }
    }

    pub fn transcribe(&mut self, pcm: &[f32], run: &RunOptions) -> Result<String, EngineError> {
        match self.call(
            &Request::Run {
                options: run.clone(),
            },
            Some(pcm),
        )? {
            Response::Transcript(transcript) => Ok(transcript.text),
            other => Err(unexpected(&other).into()),
        }
    }

    /// Hands over one example for the next [`Self::train`].
    pub fn add_sample(
        &mut self,
        pcm: &[f32],
        text: String,
        language: Option<String>,
    ) -> Result<(), EngineError> {
        self.expect_ok(&Request::TrainSample { text, language }, Some(pcm))
    }

    /// Trains an adapter for `model` on the samples added before and writes it
    /// to `output`. Calls `on_step(done, total)` after every sample.
    pub fn train(
        &mut self,
        model: PathBuf,
        epochs: usize,
        output: PathBuf,
        mut on_step: impl FnMut(usize, usize),
    ) -> Result<(), EngineError> {
        let request = Request::Train {
            model,
            epochs,
            output,
        };
        let mut response = self.call(&request, None)?;
        loop {
            match response {
                Response::TrainStep { done, total } => on_step(done, total),
                Response::Ok => return Ok(()),
                other => return Err(unexpected(&other).into()),
            }
            let next = self.worker.wait(&request, NO_DEADLINE);
            response = self.checked(next)?;
        }
    }

    fn expect_ok(&mut self, request: &Request, pcm: Option<&[f32]>) -> Result<(), EngineError> {
        match self.call(request, pcm)? {
            Response::Ok => Ok(()),
            other => Err(unexpected(&other).into()),
        }
    }

    fn call(&mut self, request: &Request, pcm: Option<&[f32]>) -> Result<Response, EngineError> {
        let result = self.worker.call(request, pcm, NO_DEADLINE);
        self.checked(result)
    }

    /// The death of a cancelled process is the cancel, not a crash.
    fn checked(&self, result: Result<Response, Failure>) -> Result<Response, EngineError> {
        if self.cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        Ok(result?)
    }
}
