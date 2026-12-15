//! End-to-end checks against the real speech model. They need the model on
//! disk (it is downloaded on first use) and take a few seconds each, so they
//! only run on request:
//!
//! ```powershell
//! cargo test --test real_model -- --ignored
//! ```
#![cfg(windows)]

mod common;

use std::path::Path;

use squeak::app::pipeline::{transcribe_capture, Transcript};
use squeak::asr::{AsrWorker, AsrWorkerConfig};
use squeak::config::Config;
use squeak::postprocess::{postprocess, PostProcessOptions};

const SAMPLE_RATE: usize = common::SAMPLE_RATE;

/// "Please send the report to the team by Friday afternoon." (synthetic voice).
fn sentence() -> Vec<f32> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/speech_16k_mono.wav");
    let mut reader = hound::WavReader::open(path).expect("speech fixture");
    assert_eq!(reader.spec().sample_rate as usize, SAMPLE_RATE);
    reader
        .samples::<i16>()
        .map(|s| s.unwrap() as f32 / i16::MAX as f32)
        .collect()
}

/// The sentence as a faint laptop microphone would deliver it: peak 0.06,
/// repeated `times` with `gap_ms` of room noise before, between and after.
fn faint_dictation(times: usize, gap_ms: usize) -> Vec<f32> {
    let voice = sentence();
    let peak = voice.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
    let gap = gap_ms * SAMPLE_RATE / 1000;
    let mut samples = common::noise(gap + times * (voice.len() + gap), 0.0005, 11);
    for i in 0..times {
        let at = gap + i * (voice.len() + gap);
        for (slot, s) in samples[at..at + voice.len()].iter_mut().zip(&voice) {
            *slot += s * 0.06 / peak;
        }
    }
    samples
}

fn dictate(samples: Vec<f32>) -> Transcript {
    let config = Config::load();
    let model = config.asr_model();
    let worker = AsrWorker::spawn(AsrWorkerConfig::from_app_config(&config));
    transcribe_capture(
        samples,
        |speech| worker.transcribe(model, speech),
        |raw| postprocess(raw, PostProcessOptions::default()),
    )
    .expect("dictation should produce text")
}

fn count(text: &str, word: &str) -> usize {
    text.to_lowercase().matches(word).count()
}

#[test]
#[ignore = "needs the speech model on disk"]
fn short_faint_sentence_is_transcribed() {
    let transcript = dictate(faint_dictation(1, 400));
    println!("{transcript:?}");
    assert_eq!(count(&transcript.text, "report"), 1, "{}", transcript.text);
    assert_eq!(count(&transcript.text, "friday"), 1, "{}", transcript.text);
}

#[test]
#[ignore = "needs the speech model on disk"]
fn long_faint_dictation_with_pauses_is_transcribed_to_the_end() {
    // Eight sentences with 6 s pauses: about 80 s, mostly silence, so it is
    // both chunked and far below the old average-loudness gate.
    let samples = faint_dictation(8, 6_000);
    let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
    assert!(
        rms < 0.008,
        "capture should be as faint as the real ones: {rms}"
    );

    let transcript = dictate(samples);
    println!("{transcript:?}");
    assert_eq!(count(&transcript.text, "report"), 8, "{}", transcript.text);
    assert_eq!(count(&transcript.text, "friday"), 8, "{}", transcript.text);
}
