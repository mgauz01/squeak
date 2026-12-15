use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use tracing::{info, warn};

use crate::app::AppEvent;
use crate::asr::chunking::transcribe_chunked;
use crate::asr::engine::recommended_thread_count;
use crate::asr::engine::{AsrEngine, AsrError};
use crate::asr::factory::create_engine;
use crate::asr::moonshine::configure_ort_runtime;
use crate::asr::provision::{ensure_model, DownloadProgress};
use crate::config::{AsrModelId, ModelTier};

fn model_tag(model: AsrModelId) -> u8 {
    match model {
        AsrModelId::Moonshine(ModelTier::Tiny) => 1,
        AsrModelId::Moonshine(ModelTier::Small) => 2,
        AsrModelId::Moonshine(ModelTier::Medium) => 3,
        #[cfg(feature = "parakeet")]
        AsrModelId::Parakeet => 4,
        #[cfg(feature = "cohere")]
        AsrModelId::Cohere => 5,
        #[cfg(feature = "canary")]
        AsrModelId::Canary => 6,
    }
}

enum WorkerCommand {
    EnsureReady {
        model: AsrModelId,
        reply: Sender<Result<(), AsrError>>,
    },
    Transcribe {
        model: AsrModelId,
        samples: Vec<f32>,
        reply: Sender<Result<String, AsrError>>,
    },
    Reload {
        model: AsrModelId,
    },
    Shutdown,
}

/// Settings for the background ASR worker.
#[derive(Debug, Clone, Copy)]
pub struct AsrWorkerConfig {
    pub threads: usize,
    pub idle_unload_secs: u64,
}

impl AsrWorkerConfig {
    pub fn from_app_config(config: &crate::config::Config) -> Self {
        Self {
            threads: config.asr_thread_count(),
            idle_unload_secs: config.idle_unload_secs,
        }
    }
}

impl Default for AsrWorkerConfig {
    fn default() -> Self {
        Self {
            threads: recommended_thread_count(),
            idle_unload_secs: 600,
        }
    }
}

/// Handle to the background ASR worker (owns loaded engine on a dedicated thread).
pub struct AsrWorker {
    tx: Sender<WorkerCommand>,
    downloading: Arc<AtomicBool>,
    loaded_tag: Arc<AtomicU8>,
    _handle: JoinHandle<()>,
}

impl AsrWorker {
    pub fn spawn(config: AsrWorkerConfig) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let downloading = Arc::new(AtomicBool::new(false));
        let downloading_flag = Arc::clone(&downloading);
        let loaded_tag = Arc::new(AtomicU8::new(0));
        let loaded_flag = Arc::clone(&loaded_tag);

        let handle = thread::Builder::new()
            .name("squeak-asr".into())
            .spawn(move || worker_main(rx, downloading_flag, loaded_flag, config))
            .expect("failed to spawn ASR worker thread");

        Self {
            tx,
            downloading,
            loaded_tag,
            _handle: handle,
        }
    }

    pub fn is_downloading(&self) -> bool {
        self.downloading.load(Ordering::Relaxed)
    }

    pub fn preload_in_background(&self, model: AsrModelId, notify: Option<Sender<AppEvent>>) {
        // Fast path: when the requested model is already warm in memory, skip
        // spawning a thread and signal readiness immediately.
        if self.loaded_tag.load(Ordering::Acquire) == model_tag(model) {
            if let Some(tx) = notify {
                let _ = tx.send(AppEvent::AsrModelReady);
            }
            return;
        }
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        if self
            .tx
            .send(WorkerCommand::EnsureReady {
                model,
                reply: reply_tx,
            })
            .is_err()
        {
            return;
        }
        thread::Builder::new()
            .name("squeak-asr-preload".into())
            .spawn(move || match reply_rx.recv() {
                Ok(Ok(())) => {
                    eprintln!("Speech model ready.");
                    if let Some(tx) = notify {
                        let _ = tx.send(AppEvent::AsrModelReady);
                    }
                }
                Ok(Err(err)) => eprintln!("Speech model load failed: {err}"),
                Err(_) => eprintln!("Speech model load interrupted."),
            })
            .ok();
    }

    /// Transcribe on the warm path with a single RPC. The worker lazily loads
    /// `model` if it isn't the currently-loaded one (cold path only).
    pub fn transcribe(&self, model: AsrModelId, samples: Vec<f32>) -> Result<String, AsrError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.tx
            .send(WorkerCommand::Transcribe {
                model,
                samples,
                reply: reply_tx,
            })
            .map_err(|_| AsrError::WorkerClosed)?;
        reply_rx.recv().map_err(|_| AsrError::WorkerClosed)?
    }

    pub fn reload(&self, model: AsrModelId) -> Result<(), AsrError> {
        self.loaded_tag.store(0, Ordering::Release);
        self.tx
            .send(WorkerCommand::Reload { model })
            .map_err(|_| AsrError::WorkerClosed)
    }
}

impl Drop for AsrWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCommand::Shutdown);
    }
}

struct WorkerState {
    loaded: Option<AsrModelId>,
    engine: Option<Box<dyn AsrEngine>>,
    ort: AsrWorkerConfig,
}

fn worker_main(
    rx: Receiver<WorkerCommand>,
    downloading: Arc<AtomicBool>,
    loaded_tag: Arc<AtomicU8>,
    ort: AsrWorkerConfig,
) {
    let mut state = WorkerState {
        loaded: None,
        engine: None,
        ort,
    };

    loop {
        let cmd = if state.engine.is_some() && state.ort.idle_unload_secs > 0 {
            match rx.recv_timeout(Duration::from_secs(state.ort.idle_unload_secs)) {
                Ok(cmd) => cmd,
                Err(RecvTimeoutError::Timeout) => {
                    unload_idle_engine(&mut state);
                    loaded_tag.store(0, Ordering::Release);
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => break,
            }
        };

        match cmd {
            WorkerCommand::EnsureReady { model, reply } => {
                let result = ensure_ready(&mut state, model, &downloading);
                if result.is_ok() {
                    loaded_tag.store(model_tag(model), Ordering::Release);
                }
                let _ = reply.send(result);
            }
            WorkerCommand::Transcribe {
                model,
                samples,
                reply,
            } => {
                let result = transcribe_loaded(&mut state, model, &samples, &downloading);
                let tag = match (state.loaded, state.engine.is_some()) {
                    (Some(m), true) => model_tag(m),
                    _ => 0,
                };
                loaded_tag.store(tag, Ordering::Release);
                let _ = reply.send(result);
            }
            WorkerCommand::Reload { model } => {
                loaded_tag.store(0, Ordering::Release);
                schedule_reload(&mut state, model);
            }
            WorkerCommand::Shutdown => break,
        }
    }

    loaded_tag.store(0, Ordering::Release);
    info!("ASR worker shutting down");
}

fn unload_idle_engine(state: &mut WorkerState) {
    if state.engine.take().is_some() {
        let model_name = state
            .loaded
            .take()
            .map(|m| m.config_key())
            .unwrap_or_else(|| "unknown".into());
        info!(
            "Unloaded idle speech model ({model_name}) after {}s of inactivity",
            state.ort.idle_unload_secs
        );
    }
}

fn ensure_ready(
    state: &mut WorkerState,
    model: AsrModelId,
    downloading: &AtomicBool,
) -> Result<(), AsrError> {
    if state.loaded == Some(model) && state.engine.is_some() {
        return Ok(());
    }

    downloading.store(true, Ordering::Relaxed);
    let download_result = ensure_model(model, |progress| match &progress {
        DownloadProgress::Starting { model } => {
            info!("Downloading speech model: {}", model.config_key())
        }
        DownloadProgress::Downloading { downloaded, total } => {
            info!("Model download: {downloaded} / {:?}", total)
        }
        DownloadProgress::Extracting => info!("Extracting model archive"),
        DownloadProgress::Complete => info!("Model download complete"),
    });
    downloading.store(false, Ordering::Relaxed);

    let dir = download_result?;

    load_engine(state, model, &dir)?;
    Ok(())
}

fn schedule_reload(state: &mut WorkerState, model: AsrModelId) {
    info!(
        "ASR model scheduled for reload on next ensure_ready ({})",
        model.config_key()
    );
    state.engine = None;
    state.loaded = Some(model);
}

fn load_engine(
    state: &mut WorkerState,
    model: AsrModelId,
    dir: &std::path::Path,
) -> Result<(), AsrError> {
    configure_ort_runtime(model, state.ort.threads);
    state.engine = Some(create_engine(model, dir, state.ort.threads)?);
    state.loaded = Some(model);
    warmup_engine(state);
    info!("Speech model warm-loaded: {}", model.config_key());
    Ok(())
}

/// Prime ONNX graphs so the first real dictation is not paying cold-start cost.
fn warmup_engine(state: &mut WorkerState) {
    const WARMUP_SAMPLES: usize = 16_000;
    let samples = vec![0.0f32; WARMUP_SAMPLES];
    let Some(engine) = state.engine.as_mut() else {
        return;
    };
    match engine.transcribe(&samples) {
        Ok(_) => info!("ASR warmup complete"),
        Err(AsrError::EmptyAudio) | Err(AsrError::AudioTooShort { .. }) => {
            info!("ASR warmup complete (short/silent clip)");
        }
        Err(err) => warn!("ASR warmup failed (non-fatal): {err}"),
    }
}

fn transcribe_loaded(
    state: &mut WorkerState,
    model: AsrModelId,
    samples: &[f32],
    downloading: &AtomicBool,
) -> Result<String, AsrError> {
    if downloading.load(Ordering::Relaxed) {
        return Err(AsrError::Downloading);
    }

    // Lazy-load on the cold path (model not preloaded yet or profile just switched).
    if state.loaded != Some(model) || state.engine.is_none() {
        ensure_ready(state, model, downloading)?;
    }

    let engine = state.engine.as_mut().ok_or(AsrError::NotLoaded)?;
    transcribe_chunked(engine.as_mut(), samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::engine::MockAsrEngine;

    #[test]
    fn mock_engine_still_works_in_worker_tests() {
        let mut mock = MockAsrEngine::new("ok");
        assert_eq!(mock.transcribe(&[0.5]).unwrap(), "ok");
    }

    #[test]
    fn unload_idle_engine_drops_loaded_model() {
        let mut state = WorkerState {
            loaded: Some(AsrModelId::moonshine(crate::config::ModelTier::Small)),
            engine: Some(Box::new(MockAsrEngine::new("ok"))),
            ort: AsrWorkerConfig::default(),
        };
        unload_idle_engine(&mut state);
        assert!(state.engine.is_none());
        assert!(state.loaded.is_none());
    }
}
