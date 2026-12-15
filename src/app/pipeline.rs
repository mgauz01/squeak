//! The audio → text half of a dictation, free of Windows APIs so it can be
//! driven end to end in tests with a stand-in speech model.

use std::fmt;
use std::time::Instant;

use tracing::info;

use crate::asr::AsrError;
use crate::audio::{log_audio_stats, maybe_write_debug_wav, prepare_capture, CaptureRejection};

const SAMPLE_RATE: u64 = 16_000;

/// A finished transcription, ready to be delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    /// Cleaned-up text to paste.
    pub text: String,
    /// Length of the audio sent to the speech model, after trimming silence.
    pub audio_ms: u64,
    pub prep_ms: u128,
    pub asr_ms: u128,
    pub post_ms: u128,
}

/// Why a capture produced nothing to paste.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationFailure {
    Capture(CaptureRejection),
    Asr(String),
    NothingRecognized { audio_ms: u64 },
    EmptyAfterCleanup { raw: String },
}

impl fmt::Display for DictationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capture(rejection) => rejection.fmt(f),
            Self::Asr(message) => f.write_str(message),
            Self::NothingRecognized { audio_ms } => write!(
                f,
                "no speech detected (recognizer returned empty — {audio_ms} ms audio after trim; speak clearly before release)"
            ),
            Self::EmptyAfterCleanup { raw } => {
                write!(f, "empty transcript after cleanup (raw was {raw:?})")
            }
        }
    }
}

/// Turn one raw 16 kHz mono capture into text.
///
/// `transcribe` runs the speech model on the trimmed speech; `cleanup` is the
/// post-processing pass (punctuation, fillers, grammar).
pub fn transcribe_capture(
    samples: Vec<f32>,
    transcribe: impl FnOnce(Vec<f32>) -> Result<String, AsrError>,
    cleanup: impl FnOnce(&str) -> String,
) -> Result<Transcript, DictationFailure> {
    let prep_start = Instant::now();
    // The untouched capture, so a rejected dictation can be listened to.
    maybe_write_debug_wav(&samples);
    let prepared = prepare_capture(samples);
    log_audio_stats(prepared.stats);
    info!(
        speech_ms = prepared.speech_ms,
        "Level profile (dBFS per second): {:?}", prepared.level_profile_db
    );

    let speech = prepared.speech.map_err(DictationFailure::Capture)?;
    let audio_ms = speech.len() as u64 * 1000 / SAMPLE_RATE;
    let prep_ms = prep_start.elapsed().as_millis();

    let asr_start = Instant::now();
    let raw = transcribe(speech).map_err(|err| {
        DictationFailure::Asr(match err {
            AsrError::EmptyAudio => "empty audio".to_string(),
            AsrError::AudioTooShort { samples, min } => format!(
                "recording too short ({samples} samples; hold Win+Ctrl longer and speak before release — need at least {min})"
            ),
            other => other.to_string(),
        })
    })?;
    let asr_ms = asr_start.elapsed().as_millis();

    if raw.trim().is_empty() {
        return Err(DictationFailure::NothingRecognized { audio_ms });
    }

    let post_start = Instant::now();
    let text = cleanup(&raw);
    let post_ms = post_start.elapsed().as_millis();
    if text.is_empty() {
        return Err(DictationFailure::EmptyAfterCleanup { raw });
    }

    Ok(Transcript {
        text,
        audio_ms,
        prep_ms,
        asr_ms,
        post_ms,
    })
}
