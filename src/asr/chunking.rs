//! Long-recording support: split audio at natural pauses so every model call
//! stays inside the model's context limits.
//!
//! Moonshine Streaming rejects anything past 4096 encoder frames (~82 s) with an
//! ONNX broadcast error, and every backend gets slower on minute-long single
//! passes. Recordings longer than [`MAX_CHUNK_SAMPLES`] are therefore transcribed
//! in pieces and the texts re-joined.

use tracing::info;

use crate::asr::engine::{AsrEngine, AsrError};

const SAMPLE_RATE: usize = 16_000;

/// Longest stretch of audio handed to a model in one call (30 s).
pub const MAX_CHUNK_SAMPLES: usize = 30 * SAMPLE_RATE;
/// Earliest point a chunk may end; the split lands on the quietest spot between
/// here and [`MAX_CHUNK_SAMPLES`].
const MIN_CHUNK_SAMPLES: usize = 20 * SAMPLE_RATE;
/// Never leave a final chunk shorter than this — models do poorly on slivers.
const MIN_TAIL_SAMPLES: usize = 5 * SAMPLE_RATE;
/// A pause is the quietest 100 ms window, searched in 10 ms steps.
const PAUSE_WINDOW_SAMPLES: usize = SAMPLE_RATE / 10;
const PAUSE_STEP_SAMPLES: usize = SAMPLE_RATE / 100;

/// Transcribe `samples` (16 kHz mono), splitting long recordings at pauses.
///
/// Recordings up to [`MAX_CHUNK_SAMPLES`] take the same single-pass path as before.
pub fn transcribe_chunked(engine: &mut dyn AsrEngine, samples: &[f32]) -> Result<String, AsrError> {
    if samples.len() <= MAX_CHUNK_SAMPLES {
        return engine.transcribe(samples);
    }

    let chunks = split_at_pauses(samples);
    info!(
        "Long recording ({} s): transcribing in {} chunks",
        samples.len() / SAMPLE_RATE,
        chunks.len()
    );

    let mut parts: Vec<String> = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let text = engine.transcribe(chunk)?;
        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }
    Ok(parts.join(" "))
}

/// Cut `samples` into consecutive chunks of at most [`MAX_CHUNK_SAMPLES`], each
/// ending at the quietest point of its last 10 seconds.
pub fn split_at_pauses(samples: &[f32]) -> Vec<&[f32]> {
    let mut chunks = Vec::new();
    let mut rest = samples;
    while rest.len() > MAX_CHUNK_SAMPLES {
        let latest = MAX_CHUNK_SAMPLES.min(rest.len() - MIN_TAIL_SAMPLES);
        let split = quietest_point(rest, MIN_CHUNK_SAMPLES, latest);
        let (head, tail) = rest.split_at(split);
        chunks.push(head);
        rest = tail;
    }
    chunks.push(rest);
    chunks
}

/// Centre of the lowest-energy [`PAUSE_WINDOW_SAMPLES`] window inside `from..to`
/// (the latest one on ties, so chunks run as long as allowed).
///
/// Uses a sliding sum over [`PAUSE_STEP_SAMPLES`] blocks so each sample in
/// `from..to` is visited once instead of `PAUSE_WINDOW_SAMPLES / PAUSE_STEP_SAMPLES` times.
fn quietest_point(samples: &[f32], from: usize, to: usize) -> usize {
    const WINDOW_STEPS: usize = PAUSE_WINDOW_SAMPLES / PAUSE_STEP_SAMPLES;

    if from + PAUSE_WINDOW_SAMPLES > to {
        return to;
    }

    let step_count = (to - from) / PAUSE_STEP_SAMPLES;
    let mut step_energies = Vec::with_capacity(step_count);
    for k in 0..step_count {
        let s = from + k * PAUSE_STEP_SAMPLES;
        let energy: f64 = samples[s..s + PAUSE_STEP_SAMPLES]
            .iter()
            .map(|&v| {
                let x = v as f64;
                x * x
            })
            .sum();
        step_energies.push(energy);
    }

    let mut window_energy: f64 = step_energies[..WINDOW_STEPS].iter().sum();
    let mut best_energy = window_energy;
    let mut best_split = from + PAUSE_WINDOW_SAMPLES / 2;

    for w in 1..=(step_count - WINDOW_STEPS) {
        window_energy += step_energies[w + WINDOW_STEPS - 1] - step_energies[w - 1];
        if window_energy <= best_energy {
            best_energy = window_energy;
            best_split = from + w * PAUSE_STEP_SAMPLES + PAUSE_WINDOW_SAMPLES / 2;
        }
    }

    best_split
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records the length of every chunk it is asked to transcribe.
    struct RecordingEngine {
        chunk_lens: Vec<usize>,
        replies: Vec<Result<String, AsrError>>,
    }

    impl RecordingEngine {
        fn replying(replies: Vec<Result<String, AsrError>>) -> Self {
            Self {
                chunk_lens: Vec::new(),
                replies,
            }
        }
    }

    impl AsrEngine for RecordingEngine {
        fn is_loaded(&self) -> bool {
            true
        }

        fn transcribe(&mut self, samples: &[f32]) -> Result<String, AsrError> {
            self.chunk_lens.push(samples.len());
            if self.replies.is_empty() {
                Ok("word".into())
            } else {
                self.replies.remove(0)
            }
        }
    }

    /// Constant-amplitude "speech" so only deliberate gaps are quiet.
    fn speech(seconds: usize) -> Vec<f32> {
        (0..seconds * SAMPLE_RATE)
            .map(|i| if i % 2 == 0 { 0.5 } else { -0.5 })
            .collect()
    }

    #[test]
    fn short_recording_is_a_single_pass() {
        let mut engine = RecordingEngine::replying(vec![]);
        let samples = speech(30);
        assert_eq!(transcribe_chunked(&mut engine, &samples).unwrap(), "word");
        assert_eq!(engine.chunk_lens, vec![samples.len()]);
    }

    #[test]
    fn long_recording_is_chunked_within_model_limits() {
        let mut engine = RecordingEngine::replying(vec![]);
        // 5 minutes — far past Moonshine's ~82 s single-pass ceiling.
        let samples = speech(300);
        let text = transcribe_chunked(&mut engine, &samples).unwrap();

        assert!(engine.chunk_lens.len() >= 10);
        assert_eq!(engine.chunk_lens.iter().sum::<usize>(), samples.len());
        for &len in &engine.chunk_lens {
            assert!(len <= MAX_CHUNK_SAMPLES, "chunk of {len} samples too long");
            assert!(len >= MIN_TAIL_SAMPLES, "chunk of {len} samples too short");
        }
        assert_eq!(text.split(' ').count(), engine.chunk_lens.len());
    }

    #[test]
    fn splits_land_inside_a_pause() {
        let mut samples = speech(45);
        let pause = 24 * SAMPLE_RATE..24 * SAMPLE_RATE + SAMPLE_RATE / 2;
        samples[pause.clone()].fill(0.0);

        let chunks = split_at_pauses(&samples);
        assert_eq!(chunks.len(), 2);
        assert!(pause.contains(&chunks[0].len()));
    }

    #[test]
    fn recording_just_over_the_limit_keeps_a_usable_tail() {
        let samples = speech(31);
        let chunks = split_at_pauses(&samples);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[1].len() >= MIN_TAIL_SAMPLES);
    }

    #[test]
    fn silent_chunks_are_dropped_from_the_joined_text() {
        let mut engine = RecordingEngine::replying(vec![
            Ok("first part.".into()),
            Ok("  ".into()),
            Ok("last part.".into()),
        ]);
        let text = transcribe_chunked(&mut engine, &speech(80)).unwrap();
        assert_eq!(text, "first part. last part.");
    }

    #[test]
    fn chunk_failure_is_reported() {
        let mut engine = RecordingEngine::replying(vec![
            Ok("first part.".into()),
            Err(AsrError::Transcription("boom".into())),
        ]);
        let err = transcribe_chunked(&mut engine, &speech(80)).unwrap_err();
        assert!(matches!(err, AsrError::Transcription(_)));
    }
}
