//! Decides whether a capture contains speech and cuts it down to the spoken part.
//!
//! Detection is relative to the recording's own noise floor, never to an
//! absolute loudness. A laptop mic behind Windows' noise suppression can hand
//! over speech with a whole-clip RMS under 0.008, and a long dictation is mostly
//! pauses — both used to be rejected as "mostly silence" by an average-level gate.

use std::fmt;

use super::normalize::{peak_normalize, AudioStats};

const SAMPLE_RATE: usize = 16_000;
/// Analysis frame: 10 ms.
const FRAME_SAMPLES: usize = SAMPLE_RATE / 100;
const FRAME_MS: u64 = 10;

/// A frame is speech when it is this many times louder than the noise floor.
const SPEECH_OVER_FLOOR: f32 = 3.0;
/// Frames quieter than this are never speech (about -66 dBFS), whatever the floor.
const SPEECH_MIN_RMS: f32 = 0.0005;
/// Shortest total speech worth transcribing; less is key clicks or a bump.
pub const MIN_SPEECH_MS: u64 = 150;
/// Silence kept before the first and after the last spoken frame, so soft
/// word onsets and trailing consonants survive the trim.
const TRIM_MARGIN_FRAMES: usize = 20;
/// Captures with a raw peak under this come from a muted or dead microphone.
const DEAD_MIC_PEAK: f32 = 0.001;
/// Shortest clip the speech models accept (one Moonshine frontend chunk).
const MIN_CLIP_SAMPLES: usize = 1280;

/// Why a capture was not sent to the speech model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureRejection {
    Empty,
    DeadMicrophone,
    NoSpeech { duration_ms: u64, speech_ms: u64 },
    TooShort { duration_ms: u64 },
}

impl fmt::Display for CaptureRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty audio"),
            Self::DeadMicrophone => write!(
                f,
                "no speech detected (microphone level too quiet — check mic input or speak closer)"
            ),
            Self::NoSpeech {
                duration_ms,
                speech_ms,
            } => write!(
                f,
                "no speech detected (found {speech_ms} ms of speech in {duration_ms} ms — hold Win+Ctrl, speak, then release)"
            ),
            Self::TooShort { duration_ms } => write!(
                f,
                "recording too short ({duration_ms} ms) — hold Win+Ctrl longer while speaking"
            ),
        }
    }
}

/// Result of [`prepare_capture`]: diagnostics plus either trimmed speech or the
/// reason there is nothing to transcribe.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCapture {
    pub stats: AudioStats,
    /// Total length of the frames classified as speech.
    pub speech_ms: u64,
    /// RMS level of each second of the capture in dBFS, for the log.
    pub level_profile_db: Vec<i32>,
    pub speech: Result<Vec<f32>, CaptureRejection>,
}

/// Normalize a raw 16 kHz mono capture, check it for speech and trim the
/// silence around it.
pub fn prepare_capture(mut samples: Vec<f32>) -> PreparedCapture {
    let stats = peak_normalize(&mut samples);
    let level_profile_db = level_profile_db(&samples);
    let frames = frame_rms(&samples);
    let speech_mask = speech_frames(&frames);
    let speech_ms = speech_mask.iter().filter(|&&s| s).count() as u64 * FRAME_MS;

    let speech = if samples.is_empty() {
        Err(CaptureRejection::Empty)
    } else if stats.peak < DEAD_MIC_PEAK {
        Err(CaptureRejection::DeadMicrophone)
    } else if speech_ms < MIN_SPEECH_MS {
        Err(CaptureRejection::NoSpeech {
            duration_ms: stats.duration_ms,
            speech_ms,
        })
    } else {
        trim_to_speech(&mut samples, &speech_mask);
        if samples.len() < MIN_CLIP_SAMPLES {
            Err(CaptureRejection::TooShort {
                duration_ms: (samples.len() * 1000 / SAMPLE_RATE) as u64,
            })
        } else {
            Ok(samples)
        }
    };

    PreparedCapture {
        stats,
        speech_ms,
        level_profile_db,
        speech,
    }
}

fn frame_rms(samples: &[f32]) -> Vec<f32> {
    samples
        .chunks(FRAME_SAMPLES)
        .map(|frame| (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt())
        .collect()
}

/// Noise floor of a capture: the level its quietest tenth of frames stays under.
fn noise_floor(frames: &[f32]) -> f32 {
    if frames.is_empty() {
        return 0.0;
    }
    let mut sorted = frames.to_vec();
    sorted.sort_by(f32::total_cmp);
    sorted[sorted.len() / 10]
}

/// Mark the frames that stand clear of the capture's own noise floor.
fn speech_frames(frames: &[f32]) -> Vec<bool> {
    let threshold = (noise_floor(frames) * SPEECH_OVER_FLOOR).max(SPEECH_MIN_RMS);
    frames.iter().map(|&rms| rms >= threshold).collect()
}

/// Keep the span from the first to the last speech frame, plus a margin.
fn trim_to_speech(samples: &mut Vec<f32>, speech_mask: &[bool]) {
    let (Some(first), Some(last)) = (
        speech_mask.iter().position(|&s| s),
        speech_mask.iter().rposition(|&s| s),
    ) else {
        return;
    };
    let start = first.saturating_sub(TRIM_MARGIN_FRAMES) * FRAME_SAMPLES;
    let end = ((last + 1 + TRIM_MARGIN_FRAMES) * FRAME_SAMPLES).min(samples.len());
    samples.truncate(end);
    samples.drain(..start);
}

/// RMS of each second of audio in dBFS (at most 30 values; longer captures use
/// wider buckets). Shows in the log whether the microphone signal itself fades
/// during a dictation.
pub fn level_profile_db(samples: &[f32]) -> Vec<i32> {
    const MAX_BUCKETS: usize = 30;
    if samples.is_empty() {
        return Vec::new();
    }
    let bucket = SAMPLE_RATE.max(samples.len().div_ceil(MAX_BUCKETS));
    samples
        .chunks(bucket)
        .map(|chunk| {
            let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32).sqrt();
            (20.0 * rms.max(1e-6).log10()).round() as i32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic noise in `-amplitude..=amplitude`.
    fn noise(len: usize, amplitude: f32, seed: u32) -> Vec<f32> {
        let mut state = seed.wrapping_mul(2_654_435_761).max(1);
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32 * 2.0 - 1.0) * amplitude
            })
            .collect()
    }

    /// Room noise with bursts of "speech": `(from_ms, to_ms, amplitude)`.
    fn clip(duration_ms: usize, room: f32, bursts: &[(usize, usize, f32)]) -> Vec<f32> {
        let mut samples = noise(duration_ms * SAMPLE_RATE / 1000, room, 7);
        for (i, &(from_ms, to_ms, amplitude)) in bursts.iter().enumerate() {
            let start = from_ms * SAMPLE_RATE / 1000;
            let end = (to_ms * SAMPLE_RATE / 1000).min(samples.len());
            let voice = noise(end - start, amplitude, 100 + i as u32);
            samples[start..end].copy_from_slice(&voice);
        }
        samples
    }

    #[test]
    fn long_quiet_dictation_with_pauses_is_kept() {
        // Shape of a real rejected capture from the log: 15.6 s, peak 0.24,
        // whole-clip RMS under 0.008 — a loud onset, then faint speech and pauses.
        let samples = clip(
            15_600,
            0.0008,
            &[
                (400, 430, 0.24),
                (2_000, 5_000, 0.012),
                (6_000, 9_500, 0.010),
                (10_500, 15_000, 0.008),
            ],
        );
        let prepared = prepare_capture(samples);
        // The old gate threw away every capture whose average level was this low.
        assert!(prepared.stats.normalized_rms < 0.008);
        let speech = prepared.speech.expect("faint long speech must be kept");
        // The faint tail must survive the trim.
        assert!(speech.len() > 14 * SAMPLE_RATE);
    }

    #[test]
    fn short_quiet_utterance_is_kept() {
        // 1.8 s hold with half a second of faint speech (log: RMS 0.0079, rejected).
        let samples = clip(1_800, 0.001, &[(700, 1_200, 0.02)]);
        let prepared = prepare_capture(samples);
        let speech = prepared.speech.expect("short utterance must be kept");
        assert!(speech.len() >= SAMPLE_RATE / 2);
        assert!(speech.len() < SAMPLE_RATE);
    }

    #[test]
    fn steady_room_noise_is_rejected() {
        let prepared = prepare_capture(noise(3 * SAMPLE_RATE, 0.02, 3));
        assert!(matches!(
            prepared.speech,
            Err(CaptureRejection::NoSpeech { .. })
        ));
    }

    #[test]
    fn key_clicks_alone_are_rejected() {
        // Press and release clicks, 20 ms each, around two silent seconds.
        let samples = clip(2_000, 0.001, &[(20, 40, 0.4), (1_900, 1_920, 0.3)]);
        let prepared = prepare_capture(samples);
        assert_eq!(prepared.speech_ms, 40);
        assert!(matches!(
            prepared.speech,
            Err(CaptureRejection::NoSpeech { .. })
        ));
    }

    #[test]
    fn empty_and_dead_microphone_are_rejected() {
        assert_eq!(
            prepare_capture(Vec::new()).speech,
            Err(CaptureRejection::Empty)
        );
        assert_eq!(
            prepare_capture(vec![0.0; SAMPLE_RATE]).speech,
            Err(CaptureRejection::DeadMicrophone)
        );
    }

    #[test]
    fn loud_capture_is_trimmed_to_the_spoken_part() {
        let samples = clip(6_000, 0.001, &[(2_000, 3_000, 0.3)]);
        let speech = prepare_capture(samples).speech.unwrap();
        // One second of speech plus 200 ms margin on each side.
        assert_eq!(
            speech.len(),
            SAMPLE_RATE + 2 * TRIM_MARGIN_FRAMES * FRAME_SAMPLES
        );
    }

    #[test]
    fn level_profile_reports_a_fading_signal() {
        let samples = clip(
            3_000,
            0.0,
            &[(0, 1_000, 0.3), (1_000, 2_000, 0.03), (2_000, 3_000, 0.003)],
        );
        let profile = level_profile_db(&samples);
        assert_eq!(profile.len(), 3);
        assert!(profile[0] > profile[1] + 15);
        assert!(profile[1] > profile[2] + 15);
    }

    #[test]
    fn level_profile_is_capped_for_long_captures() {
        assert_eq!(level_profile_db(&vec![0.1; 120 * SAMPLE_RATE]).len(), 30);
    }
}
