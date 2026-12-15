use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::Receiver;
use tracing::{info, warn};

use crate::app::single_instance::SingleInstance;
use crate::app::state::{is_update_blocked_state, AppState, StateMachine, TransitionError};
use crate::app::{AppEvent, UserAction};
use crate::asr::{
    model_dir, model_is_complete, ort_accelerator_summary, AsrError, AsrWorker, AsrWorkerConfig,
};
use crate::audio::{
    log_audio_stats, maybe_write_debug_wav, peak_normalize, trim_leading_silence,
    trim_trailing_silence, AudioCapture, AudioError, AudioLevelMeter, TARGET_SAMPLE_RATE,
};
use crate::config::{AsrModelId, Config, GrammarModelId};
use crate::hotkeys;
use crate::output::{DeliveryChain, DeliveryError, DeliveryOutcome};
use crate::platform::win::autostart;
use crate::platform::win::focus::FocusTarget;
use crate::platform::win::process::foreground_process_name;
use crate::postprocess::{self, GrammarWorker, InputContext, PostProcessOptions};
use crate::ui::{overlay, tray};
use crate::ui_visual::ui_phase;

pub struct AppRuntime {
    state: StateMachine,
    config: Config,
    events: Receiver<AppEvent>,
    asr: AsrWorker,
    grammar: GrammarWorker,
    audio: Option<AudioCapture>,
    delivery: DeliveryChain,
    running: Arc<AtomicBool>,
    overlay_tx: crossbeam_channel::Sender<overlay::OverlayCommand>,
    tray_tx: crossbeam_channel::Sender<tray::TrayCommand>,
    event_tx: crossbeam_channel::Sender<AppEvent>,
    audio_meter: Arc<AudioLevelMeter>,
    mic_armed: bool,
    injection_target: Option<FocusTarget>,
    update_in_progress: AtomicBool,
    _single_instance: SingleInstance,
}

impl AppRuntime {
    pub fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let single_instance = SingleInstance::acquire()?;
        let config = Config::load();
        let asr = AsrWorker::spawn(AsrWorkerConfig::from_app_config(&config));
        let grammar = GrammarWorker::spawn();
        let delivery = DeliveryChain::new();

        let (event_tx, events) = crossbeam_channel::unbounded();
        let (overlay_tx, overlay_rx) = crossbeam_channel::unbounded();
        let (tray_tx, tray_rx) = crossbeam_channel::unbounded();
        let audio_meter = AudioLevelMeter::new();
        let running = Arc::new(AtomicBool::new(true));

        eprintln!("Squeak initializing (tray + hotkeys + overlay)...");
        hotkeys::spawn_hotkeys(event_tx.clone());
        tray::spawn(
            event_tx.clone(),
            tray_rx,
            Arc::clone(&running),
            tray::TrayInit::from_config(&config),
        )?;
        if let Err(err) = autostart::apply(config.autostart) {
            warn!("Could not sync autostart registry: {err}");
        }
        overlay::spawn(overlay_rx, Arc::clone(&running), Arc::clone(&audio_meter))?;

        Ok(Self {
            state: StateMachine::new(),
            config,
            events,
            asr,
            grammar,
            audio: None,
            delivery,
            running,
            overlay_tx,
            tray_tx,
            event_tx,
            audio_meter,
            mic_armed: false,
            injection_target: None,
            update_in_progress: AtomicBool::new(false),
            _single_instance: single_instance,
        })
    }

    pub fn run(mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.warm_audio_capture();
        let startup_model = self.config.asr_model();
        // A model that still has to be downloaded is fetched now, so the first
        // dictation is not rejected with "model is still downloading".
        let needs_download = !model_is_complete(startup_model, &model_dir(startup_model));
        if self.config.preload_on_startup || needs_download {
            eprintln!("Loading speech model in background (first launch may take a minute)...");
            self.asr
                .preload_in_background(startup_model, Some(self.event_tx.clone()));
            if self.config.grammar_enabled() {
                self.grammar
                    .preload_in_background(self.config.grammar_model());
            }
        } else {
            // `arm_recording` loads the model when the dictation hotkey is first pressed.
            eprintln!(
                "Speech model loads on first dictation (preload_on_startup = true in config.toml loads it at startup)."
            );
        }

        eprintln!("Hold Win+Ctrl to dictate. Shift+Alt+Z pastes last transcript. Purple pill in the taskbar = Squeak running.");
        let model = self.config.asr_model();
        eprintln!(
            "Using {} on {} ({} threads) — tray → Speech model to change.",
            model.tray_summary(),
            ort_accelerator_summary(model, self.config.directml, self.config.xnnpack),
            self.config.asr_thread_count()
        );
        if self.config.directml && !model.compatible_with_directml() {
            eprintln!(
                "Note: DirectML is not yet supported for bundled Squeak models (ONNX Slice ops fail on GPU). \
                 ASR runs on CPU — set directml = false in config.toml or keep it; behavior is the same today."
            );
        }
        info!("Squeak running — hold Win+Ctrl to dictate, Shift+Alt+Z to paste last");

        while self.running.load(Ordering::Relaxed) {
            match self.events.recv() {
                Ok(event) => {
                    if let Err(err) = self.handle_event(event) {
                        eprintln!("Squeak error: {err}");
                        warn!("event error: {err}");
                    }
                }
                Err(_) => break,
            }
        }

        self.running.store(false, Ordering::Relaxed);
        hotkeys::shutdown_hotkeys();
        overlay::shutdown();
        tray::shutdown();
        Ok(())
    }

    fn handle_event(&mut self, event: AppEvent) -> Result<(), RuntimeError> {
        if matches!(event, AppEvent::UserAction(UserAction::Exit)) {
            self.running.store(false, Ordering::Relaxed);
            self.sync_ui();
            return Ok(());
        }

        if matches!(event, AppEvent::UserAction(UserAction::CheckForUpdates)) {
            return self.handle_check_for_updates();
        }

        if matches!(event, AppEvent::UpdateNotNeeded) {
            return self.handle_update_not_needed();
        }

        if let AppEvent::UpdateAvailable {
            version,
            download_url,
        } = event
        {
            return self.handle_update_available(version, download_url);
        }

        if let AppEvent::UpdateReady { msi_path } = event {
            return self.handle_update_ready(msi_path);
        }

        if let AppEvent::UpdateFailed { message } = event {
            return self.handle_update_failed(message);
        }

        if matches!(event, AppEvent::UserAction(UserAction::PasteLast)) {
            return self.handle_paste_last();
        }

        if let AppEvent::UserAction(UserAction::SetAsrModel(key)) = &event {
            return self.handle_set_asr_model(key);
        }

        if let AppEvent::UserAction(UserAction::SetModelTier(tier_name)) = &event {
            return self.handle_set_asr_model(tier_name);
        }

        if let AppEvent::UserAction(UserAction::SetGrammarProfile(key)) = &event {
            return self.handle_set_grammar_profile(key);
        }

        if let AppEvent::UserAction(UserAction::SetAsrThreads(threads)) = event {
            return self.handle_set_asr_threads(threads);
        }

        if let AppEvent::UserAction(UserAction::ToggleDirectMl(enabled)) = event {
            return self.handle_toggle_directml(enabled);
        }

        if let AppEvent::UserAction(UserAction::ToggleXnnpack(enabled)) = event {
            return self.handle_toggle_xnnpack(enabled);
        }

        if let AppEvent::UserAction(UserAction::ToggleAutostart(enabled)) = event {
            return self.handle_toggle_autostart(enabled);
        }

        if matches!(event, AppEvent::UserAction(UserAction::OpenSettings)) {
            return self.handle_open_settings();
        }

        if matches!(event, AppEvent::ArmRecording) {
            return self.arm_recording();
        }

        if matches!(event, AppEvent::DisarmRecording) {
            return self.disarm_recording();
        }

        if matches!(event, AppEvent::AsrModelReady) {
            overlay::signal_asr_ready(&self.overlay_tx);
            return Ok(());
        }

        let prev = self.state.state();
        let next = self.state.apply(event).map_err(RuntimeError::State)?;
        self.sync_ui();

        match (prev, next) {
            (_, AppState::RecordingPtt | AppState::RecordingHandsFree) => {
                if prev == AppState::RecordingPtt || prev == AppState::RecordingHandsFree {
                    if let Some(audio) = self.audio.as_mut() {
                        let _ = audio.stop();
                    }
                }
                self.start_recording()?;
                info!("Recording ({next:?})");
            }
            (AppState::RecordingPtt | AppState::RecordingHandsFree, AppState::Processing) => {
                // The hotkey was released: without this the pill stays "armed" after
                // the dictation is delivered.
                self.mic_armed = false;
                let is_hands_free = prev == AppState::RecordingHandsFree;
                self.process_recording(is_hands_free)?;
            }
            (AppState::RecordingPtt | AppState::RecordingHandsFree, AppState::Idle) => {
                if let Some(audio) = self.audio.as_mut() {
                    let _ = audio.stop();
                }
                self.injection_target = None;
                self.mic_armed = false;
                self.sync_ui();
                info!("Recording cancelled");
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_set_asr_model(&mut self, key: &str) -> Result<(), RuntimeError> {
        let model = AsrModelId::parse(key)
            .ok_or_else(|| RuntimeError::Message(format!("unknown speech model: {key}")))?;

        if self.config.asr_model() == model {
            info!("Speech model already {}", model.config_key());
            return Ok(());
        }

        self.config.set_asr_model(model);
        self.config
            .save()
            .map_err(|e| RuntimeError::Message(e.to_string()))?;
        self.asr
            .reload(model)
            .map_err(|e| RuntimeError::Message(e.to_string()))?;
        self.asr
            .preload_in_background(model, Some(self.event_tx.clone()));
        eprintln!(
            "Speech model set to {}. Download/load may take a minute on first use.",
            model.tray_summary()
        );
        info!("Speech model changed to {}", model.config_key());
        Ok(())
    }

    fn handle_set_grammar_profile(&mut self, key: &str) -> Result<(), RuntimeError> {
        let key = key.trim().to_lowercase();
        if key == "off" {
            if !self.config.grammar_enabled() {
                return Ok(());
            }
            self.config.set_grammar_enabled(false);
            self.config
                .save()
                .map_err(|e| RuntimeError::Message(e.to_string()))?;
            eprintln!("Grammar correction disabled.");
            info!("Grammar correction disabled");
            return Ok(());
        }

        let model = GrammarModelId::parse(&key)
            .ok_or_else(|| RuntimeError::Message(format!("unknown grammar profile: {key}")))?;

        let unchanged = self.config.grammar_enabled() && self.config.grammar_model() == model;
        if unchanged {
            info!("Grammar profile already {}", model.config_key());
            return Ok(());
        }

        self.config.set_grammar_enabled(true);
        self.config.set_grammar_model(model);
        self.config
            .save()
            .map_err(|e| RuntimeError::Message(e.to_string()))?;
        self.grammar
            .reload(model)
            .map_err(|e| RuntimeError::Message(e.to_string()))?;
        self.grammar.preload_in_background(model);
        eprintln!(
            "Grammar correction set to {}. Download/load may take a minute on first use.",
            model.tray_summary()
        );
        info!("Grammar profile changed to {}", model.config_key());
        Ok(())
    }

    fn handle_set_asr_threads(&mut self, threads: usize) -> Result<(), RuntimeError> {
        if self.config.asr_threads == threads {
            return Ok(());
        }
        self.config.asr_threads = threads;
        self.save_config()?;
        let label = Config::format_asr_threads(threads);
        eprintln!("ASR CPU threads set to {label}. Reloading speech model…");
        info!("ASR threads set to {label}");
        self.reload_asr_runtime()
    }

    fn handle_toggle_directml(&mut self, enabled: bool) -> Result<(), RuntimeError> {
        if !self.update_bool_config(enabled, |c| c.directml, |c, v| c.directml = v)? {
            return Ok(());
        }
        let model = self.config.asr_model();
        if enabled && !model.compatible_with_directml() {
            eprintln!(
                "DirectML enabled, but {} does not support GPU acceleration yet; ASR stays on CPU.",
                model.tray_summary()
            );
        } else {
            eprintln!(
                "DirectML {}. Reloading speech model…",
                if enabled { "enabled" } else { "disabled" }
            );
        }
        info!("DirectML {}", if enabled { "enabled" } else { "disabled" });
        self.reload_asr_runtime()
    }

    fn handle_toggle_xnnpack(&mut self, enabled: bool) -> Result<(), RuntimeError> {
        if !self.update_bool_config(enabled, |c| c.xnnpack, |c, v| c.xnnpack = v)? {
            return Ok(());
        }
        if enabled && !crate::asr::xnnpack_available() {
            eprintln!(
                "XNNPACK enabled in config, but this ONNX Runtime build has no XNNPACK provider; using CPU."
            );
        } else {
            eprintln!(
                "XNNPACK {}. Reloading speech model…",
                if enabled { "enabled" } else { "disabled" }
            );
        }
        info!("XNNPACK {}", if enabled { "enabled" } else { "disabled" });
        self.reload_asr_runtime()
    }

    fn handle_toggle_autostart(&mut self, enabled: bool) -> Result<(), RuntimeError> {
        if !self.update_bool_config(enabled, |c| c.autostart, |c, v| c.autostart = v)? {
            return Ok(());
        }
        autostart::apply(enabled).map_err(runtime_io_err)?;
        eprintln!(
            "Start with Windows {}",
            if enabled { "enabled" } else { "disabled" }
        );
        info!("Autostart {}", if enabled { "enabled" } else { "disabled" });
        Ok(())
    }

    fn handle_open_settings(&self) -> Result<(), RuntimeError> {
        let path = crate::config::config_path();
        if !path.exists() {
            self.save_config()?;
        }
        autostart::open_in_shell(&path).map_err(runtime_io_err)?;
        Ok(())
    }

    fn save_config(&self) -> Result<(), RuntimeError> {
        self.config.save().map_err(runtime_io_err)
    }

    /// Persist a boolean config field when `enabled` differs. Returns `true` if saved.
    fn update_bool_config(
        &mut self,
        enabled: bool,
        get: fn(&Config) -> bool,
        set: fn(&mut Config, bool),
    ) -> Result<bool, RuntimeError> {
        if get(&self.config) == enabled {
            return Ok(false);
        }
        set(&mut self.config, enabled);
        self.save_config()?;
        Ok(true)
    }

    fn reload_asr_runtime(&mut self) -> Result<(), RuntimeError> {
        let ort = AsrWorkerConfig::from_app_config(&self.config);
        let model = self.config.asr_model();
        self.asr
            .apply_ort_config(ort, model)
            .map_err(|e| RuntimeError::Message(e.to_string()))?;
        self.asr
            .preload_in_background(model, Some(self.event_tx.clone()));
        Ok(())
    }

    fn handle_paste_last(&self) -> Result<(), RuntimeError> {
        if matches!(
            self.state.state(),
            AppState::RecordingPtt | AppState::RecordingHandsFree
        ) {
            return Ok(());
        }
        match self.delivery.paste_last() {
            Ok(outcome) => info!("Paste-last: {outcome:?}"),
            Err(DeliveryError::NoLastTranscript) => info!("Paste-last: no prior transcript"),
            Err(e) => warn!("Paste-last failed: {e}"),
        }
        Ok(())
    }

    fn warm_audio_capture(&mut self) {
        if self.audio.is_some() {
            return;
        }
        match AudioCapture::try_new_with_meter(Some(Arc::clone(&self.audio_meter))) {
            Ok(capture) => {
                self.audio = Some(capture);
                info!("Microphone pre-initialized");
            }
            Err(err) => warn!("Microphone pre-init failed (will retry on dictate): {err}"),
        }
    }

    fn sync_ui(&self) {
        let phase = ui_phase(self.state.state(), self.mic_armed);
        overlay::set_phase(&self.overlay_tx, phase);
        tray::set_phase(&self.tray_tx, phase);
    }

    fn arm_recording(&mut self) -> Result<(), RuntimeError> {
        if self.injection_target.is_none() {
            self.injection_target = FocusTarget::capture();
        }
        self.warm_audio_capture();
        self.audio
            .as_mut()
            .ok_or(RuntimeError::Message("microphone not available".into()))?
            .start()
            .map_err(RuntimeError::Audio)?;
        // Only once the microphone is actually running — a failed start must not
        // leave the "armed" pill on screen.
        self.mic_armed = true;
        self.asr
            .preload_in_background(self.config.asr_model(), Some(self.event_tx.clone()));
        self.sync_ui();
        // preload emits AsrModelReady (immediately if already loaded), which
        // drives the overlay grow-completion — no separate readiness probe needed.
        Ok(())
    }

    fn disarm_recording(&mut self) -> Result<(), RuntimeError> {
        if matches!(
            self.state.state(),
            AppState::RecordingPtt | AppState::RecordingHandsFree
        ) {
            return Ok(());
        }
        if let Some(audio) = self.audio.as_mut() {
            audio.disarm();
        }
        self.injection_target = None;
        self.mic_armed = false;
        self.sync_ui();
        Ok(())
    }

    fn start_recording(&mut self) -> Result<(), RuntimeError> {
        if self.injection_target.is_none() {
            self.injection_target = FocusTarget::capture();
        }
        if self.audio.is_none() {
            self.audio = Some(
                AudioCapture::try_new_with_meter(Some(Arc::clone(&self.audio_meter)))
                    .map_err(RuntimeError::Audio)?,
            );
        }
        self.audio
            .as_mut()
            .expect("audio just initialized")
            .start()
            .map_err(RuntimeError::Audio)
    }

    fn process_recording(&mut self, is_hands_free: bool) -> Result<(), RuntimeError> {
        let pipeline_start = Instant::now();
        let model = self.config.asr_model();

        // Every failure below must go through `fail_processing`: returning early
        // with `?` leaves the app in `Processing`, where it ignores all further
        // dictation until it is restarted.
        let stopped = match self.audio.as_mut() {
            Some(audio) => audio.stop().map_err(|e| e.to_string()),
            None => Err("microphone not available".to_string()),
        };
        let mut samples = match stopped {
            Ok(samples) => samples,
            Err(message) => return self.fail_processing(&message),
        };
        let capture_ms = pipeline_start.elapsed().as_millis();

        let prep_start = Instant::now();
        let stats = peak_normalize(&mut samples);
        log_audio_stats(stats);
        maybe_write_debug_wav(&samples);

        if samples.is_empty() {
            return self.fail_processing("empty audio");
        }

        if stats.peak < 0.001 {
            return self.fail_processing(
                "no speech detected (microphone level too quiet — check mic input or speak closer)",
            );
        }

        if stats.normalized_rms < 0.008 {
            return self.fail_processing(&format!(
                "no speech detected (mostly silence — hold Win+Ctrl, speak, then release; captured {} ms, raw rms {:.4}, norm rms {:.4})",
                stats.duration_ms, stats.rms, stats.normalized_rms
            ));
        }

        if !trim_leading_silence(&mut samples, 0.012, (TARGET_SAMPLE_RATE / 100) as usize) {
            return self.fail_processing(&format!(
                "no speech detected (only silence in recording — speak while holding Win+Ctrl; captured {} ms)",
                stats.duration_ms
            ));
        }

        trim_trailing_silence(&mut samples, 0.012, (TARGET_SAMPLE_RATE / 100) as usize);

        if samples.len() < 1280 {
            return self.fail_processing(&format!(
                "recording too short after trimming silence ({} ms) — hold Win+Ctrl longer while speaking",
                (samples.len() as u64 * 1000) / TARGET_SAMPLE_RATE as u64
            ));
        }

        if self.asr.is_downloading() {
            return self.fail_processing("model is still downloading");
        }
        let prep_ms = prep_start.elapsed().as_millis();
        let trimmed_audio_ms = (samples.len() as u64 * 1000) / TARGET_SAMPLE_RATE as u64;

        let asr_start = Instant::now();
        let raw = match self.asr.transcribe(model, samples) {
            Ok(raw) => raw,
            Err(err) => {
                let message = match err {
                    AsrError::EmptyAudio => "empty audio".to_string(),
                    AsrError::AudioTooShort { samples, min } => format!(
                        "recording too short ({samples} samples; hold Win+Ctrl longer and speak before release — need at least {min})"
                    ),
                    other => other.to_string(),
                };
                return self.fail_processing(&message);
            }
        };
        let asr_ms = asr_start.elapsed().as_millis();

        if raw.trim().is_empty() {
            return self.fail_processing(&format!(
                "no speech detected (recognizer returned empty — {trimmed_audio_ms} ms audio after trim; speak clearly before release)"
            ));
        }

        let context = foreground_process_name()
            .map(|name| postprocess::detect_context_from_process(&name))
            .unwrap_or(InputContext::Prose);
        let options = PostProcessOptions {
            context,
            grammar_enabled: self.config.grammar_enabled(),
        };
        let post_start = Instant::now();
        let text = postprocess::postprocess_with_worker(
            &raw,
            options,
            Some(&self.grammar),
            self.config.grammar_model(),
        );
        let post_ms = post_start.elapsed().as_millis();

        if text.is_empty() {
            return self
                .fail_processing(&format!("empty transcript after cleanup (raw was {raw:?})"));
        }

        info!("Transcript: {text:?}");

        self.state
            .apply(AppEvent::TranscriptReady {
                text: text.clone(),
                target: crate::app::DeliveryTarget::InjectAtCaret,
            })
            .map_err(RuntimeError::State)?;

        let captured = self.injection_target.take();
        let target = if is_hands_free {
            FocusTarget::capture().or(captured)
        } else {
            captured
        };
        let deliver_start = Instant::now();
        let outcome = self.delivery.deliver(&text, target);
        let deliver_ms = deliver_start.elapsed().as_millis();
        let total_ms = pipeline_start.elapsed().as_millis();
        info!(
            capture_ms,
            prep_ms, asr_ms, post_ms, deliver_ms, total_ms, "Dictation pipeline timing"
        );

        self.state
            .apply(AppEvent::DeliveryComplete)
            .map_err(RuntimeError::State)?;
        self.sync_ui();
        match outcome {
            DeliveryOutcome::Injected | DeliveryOutcome::PastedViaClipboard => {
                let rt_speedup = trimmed_audio_ms as f64 / asr_ms.max(1) as f64;
                eprintln!(
                    "Transcript pasted ({total_ms} ms: capture {capture_ms}, ASR {asr_ms} ({rt_speedup:.1}x RT), paste {deliver_ms}; audio {trimmed_audio_ms} ms)."
                );
            }
            DeliveryOutcome::CopiedToClipboard | DeliveryOutcome::SavedOnly => {}
        }
        info!("Delivery finished ({outcome:?})");
        Ok(())
    }

    fn fail_processing(&mut self, message: &str) -> Result<(), RuntimeError> {
        self.injection_target = None;
        eprintln!("Dictation failed: {message}");
        warn!("Processing failed: {message}");
        self.state
            .apply(AppEvent::ProcessingFailed {
                message: message.into(),
            })
            .map_err(RuntimeError::State)?;
        self.state
            .apply(AppEvent::DismissError)
            .map_err(RuntimeError::State)?;
        self.sync_ui();
        Ok(())
    }

    fn handle_check_for_updates(&mut self) -> Result<(), RuntimeError> {
        if self.update_in_progress.swap(true, Ordering::SeqCst) {
            info!("Update check already in progress");
            return Ok(());
        }

        if !crate::platform::win::update::is_msi_install() {
            self.update_in_progress.store(false, Ordering::SeqCst);
            eprintln!(
                "In-app updates require the MSI install (Program Files\\Squeak). \
                 Install from GitHub Releases or build with cargo for development."
            );
            return Ok(());
        }

        if is_update_blocked_state(self.state.state()) {
            self.update_in_progress.store(false, Ordering::SeqCst);
            eprintln!("Cannot check for updates while dictating or processing speech.");
            return Ok(());
        }

        let event_tx = self.event_tx.clone();
        let current = env!("CARGO_PKG_VERSION").to_string();
        std::thread::spawn(move || {
            match crate::platform::win::update::check_for_upgrade(&current) {
                Ok(Some(update)) => {
                    let _ = event_tx.send(AppEvent::UpdateAvailable {
                        version: update.version.to_string(),
                        download_url: update.msi_url,
                    });
                }
                Ok(None) => {
                    let _ = event_tx.send(AppEvent::UpdateNotNeeded);
                }
                Err(err) => {
                    let _ = event_tx.send(AppEvent::UpdateFailed {
                        message: err.to_string(),
                    });
                }
            }
        });
        eprintln!("Checking for updates…");
        Ok(())
    }

    fn handle_update_not_needed(&mut self) -> Result<(), RuntimeError> {
        self.update_in_progress.store(false, Ordering::SeqCst);
        eprintln!("Squeak {} is up to date.", env!("CARGO_PKG_VERSION"));
        Ok(())
    }

    fn handle_update_available(
        &mut self,
        version: String,
        download_url: String,
    ) -> Result<(), RuntimeError> {
        let current = env!("CARGO_PKG_VERSION");
        let parsed = semver::Version::parse(&version)
            .map_err(|err| RuntimeError::Message(err.to_string()))?;

        if !crate::platform::win::update::confirm_update_dialog(current, &parsed) {
            self.update_in_progress.store(false, Ordering::SeqCst);
            eprintln!("Update cancelled.");
            return Ok(());
        }

        eprintln!("Downloading Squeak {version}…");
        let event_tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let send_failure = |message: String| {
                let _ = event_tx.send(AppEvent::UpdateFailed { message });
            };
            let Ok(ver) = semver::Version::parse(&version) else {
                send_failure(format!("invalid version: {version}"));
                return;
            };
            match crate::platform::win::update::download_msi(&download_url, &ver) {
                Ok(path) => {
                    let _ = event_tx.send(AppEvent::UpdateReady {
                        msi_path: path.display().to_string(),
                    });
                }
                Err(err) => send_failure(err.to_string()),
            }
        });
        Ok(())
    }

    fn handle_update_ready(&mut self, msi_path: String) -> Result<(), RuntimeError> {
        crate::platform::win::update::launch_upgrade(Path::new(&msi_path))
            .map_err(runtime_io_err)?;
        eprintln!("Installing update — Squeak will restart.");
        self.update_in_progress.store(false, Ordering::SeqCst);
        self.running.store(false, Ordering::Relaxed);
        self.sync_ui();
        Ok(())
    }

    fn handle_update_failed(&mut self, message: String) -> Result<(), RuntimeError> {
        self.update_in_progress.store(false, Ordering::SeqCst);
        eprintln!("Update failed: {message}");
        warn!("update failed: {message}");
        Ok(())
    }
}

fn runtime_io_err(err: std::io::Error) -> RuntimeError {
    RuntimeError::Message(err.to_string())
}

#[derive(Debug, thiserror::Error)]
enum RuntimeError {
    #[error(transparent)]
    State(#[from] TransitionError),

    #[error(transparent)]
    Audio(#[from] AudioError),

    #[error(transparent)]
    Delivery(#[from] DeliveryError),

    #[error("{0}")]
    Message(String),
}
