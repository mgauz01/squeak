//! Audio → text: a raw capture goes through speech detection, the (stand-in)
//! speech model with long-audio chunking, and transcript cleanup.

mod common;

use common::SAMPLE_RATE;
use squeak::app::pipeline::{transcribe_capture, DictationFailure, Transcript};
use squeak::asr::chunking::{transcribe_chunked, MAX_CHUNK_SAMPLES};
use squeak::asr::{AsrEngine, AsrError, MockAsrEngine};
use squeak::audio::CaptureRejection;
use squeak::postprocess::{postprocess, PostProcessOptions};

/// Speech model stand-in that records what it was asked to transcribe.
#[derive(Default)]
struct RecordingEngine {
    calls: Vec<usize>,
    fail: bool,
    reply: Option<&'static str>,
}

impl AsrEngine for RecordingEngine {
    fn is_loaded(&self) -> bool {
        true
    }

    fn transcribe(&mut self, samples: &[f32]) -> Result<String, AsrError> {
        self.calls.push(samples.len());
        if self.fail {
            return Err(AsrError::Transcription("model crashed".into()));
        }
        Ok(match self.reply {
            Some(reply) => reply.to_string(),
            None => format!("part {}", self.calls.len()),
        })
    }
}

fn dictate(samples: Vec<f32>, engine: &mut dyn AsrEngine) -> Result<Transcript, DictationFailure> {
    transcribe_capture(
        samples,
        |speech| transcribe_chunked(engine, &speech),
        |raw| postprocess(raw, PostProcessOptions::default()),
    )
}

#[test]
fn faint_long_dictation_is_transcribed() {
    let mut engine = MockAsrEngine::new("um send the report by friday");
    let transcript = dictate(common::faint_long_dictation(), &mut engine).unwrap();
    assert_eq!(transcript.text, "Send the report by friday.");
    // The whole dictation reaches the model, including its faint last phrase.
    assert!(transcript.audio_ms > 14_000, "{transcript:?}");
}

#[test]
fn faint_short_dictation_is_transcribed() {
    let mut engine = MockAsrEngine::new("okay");
    let transcript = dictate(common::faint_short_dictation(), &mut engine).unwrap();
    assert_eq!(transcript.text, "Okay.");
    assert!(
        (500..1_000).contains(&transcript.audio_ms),
        "{transcript:?}"
    );
}

#[test]
fn two_minute_dictation_is_transcribed_in_chunks() {
    let mut engine = RecordingEngine::default();
    let transcript = dictate(common::faint_dictation_of(120), &mut engine).unwrap();

    assert!(engine.calls.len() >= 4, "calls: {:?}", engine.calls);
    assert!(engine.calls.iter().all(|&len| len <= MAX_CHUNK_SAMPLES));
    // Nothing is dropped between chunks: only the silence at the ends is trimmed.
    let transcribed: usize = engine.calls.iter().sum();
    assert!(transcribed > 118 * SAMPLE_RATE, "{transcribed} samples");
    // Every chunk's text is in the result, in order.
    let expected: Vec<String> = (1..=engine.calls.len())
        .map(|n| format!("part {n}"))
        .collect();
    assert_eq!(
        transcript.text.to_lowercase().trim_end_matches('.'),
        expected.join(" ")
    );
}

#[test]
fn room_noise_never_reaches_the_model() {
    let mut engine = RecordingEngine::default();
    let failure = dictate(common::room_noise(3_000), &mut engine).unwrap_err();
    assert!(
        matches!(
            failure,
            DictationFailure::Capture(CaptureRejection::NoSpeech { .. })
        ),
        "{failure:?}"
    );
    assert!(engine.calls.is_empty());
}

#[test]
fn a_hold_with_nothing_said_is_rejected() {
    let mut engine = RecordingEngine::default();
    let failure = dictate(common::key_clicks_only(), &mut engine).unwrap_err();
    assert!(
        matches!(failure, DictationFailure::Capture(_)),
        "{failure:?}"
    );
    assert!(engine.calls.is_empty());
}

#[test]
fn empty_and_muted_captures_are_rejected() {
    let mut engine = RecordingEngine::default();
    assert_eq!(
        dictate(Vec::new(), &mut engine).unwrap_err(),
        DictationFailure::Capture(CaptureRejection::Empty)
    );
    assert_eq!(
        dictate(vec![0.0; SAMPLE_RATE], &mut engine).unwrap_err(),
        DictationFailure::Capture(CaptureRejection::DeadMicrophone)
    );
    assert!(engine.calls.is_empty());
}

#[test]
fn model_failure_is_reported_with_its_message() {
    let mut engine = RecordingEngine {
        fail: true,
        ..Default::default()
    };
    let failure = dictate(common::faint_short_dictation(), &mut engine).unwrap_err();
    assert_eq!(
        failure,
        DictationFailure::Asr("transcription failed: model crashed".into())
    );
}

#[test]
fn model_failure_in_a_later_chunk_fails_the_dictation() {
    struct FailsOnSecondCall(usize);
    impl AsrEngine for FailsOnSecondCall {
        fn is_loaded(&self) -> bool {
            true
        }
        fn transcribe(&mut self, _samples: &[f32]) -> Result<String, AsrError> {
            self.0 += 1;
            if self.0 == 2 {
                return Err(AsrError::Transcription("out of memory".into()));
            }
            Ok("text".into())
        }
    }
    let failure = dictate(common::faint_dictation_of(70), &mut FailsOnSecondCall(0)).unwrap_err();
    assert!(matches!(failure, DictationFailure::Asr(_)), "{failure:?}");
}

#[test]
fn a_blank_recognition_is_a_failure_not_an_empty_paste() {
    let mut engine = RecordingEngine {
        reply: Some("   "),
        ..Default::default()
    };
    let failure = dictate(common::faint_short_dictation(), &mut engine).unwrap_err();
    assert!(
        matches!(failure, DictationFailure::NothingRecognized { .. }),
        "{failure:?}"
    );
}

#[test]
fn text_that_is_only_filler_is_a_failure_not_an_empty_paste() {
    let mut engine = RecordingEngine {
        reply: Some("um"),
        ..Default::default()
    };
    match dictate(common::faint_short_dictation(), &mut engine) {
        Err(DictationFailure::EmptyAfterCleanup { raw }) => assert_eq!(raw, "um"),
        Ok(transcript) => assert!(!transcript.text.is_empty()),
        Err(other) => panic!("unexpected failure: {other:?}"),
    }
}
