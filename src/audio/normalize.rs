//! Peak normalization and capture diagnostics before ASR.

#[cfg(windows)]
use std::path::Path;

use tracing::info;

pub const TARGET_PEAK: f32 = 0.7;
const QUIET_THRESHOLD: f32 = 0.05;
const HOT_THRESHOLD: f32 = 0.99;
const HOT_ATTENUATION: f32 = 0.95;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioStats {
    pub samples: usize,
    pub duration_ms: u64,
    pub peak: f32,
    pub rms: f32,
    pub normalized_peak: f32,
    pub normalized_rms: f32,
}

pub fn analyze(samples: &[f32]) -> AudioStats {
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f32;

    for &s in samples {
        let abs = s.abs();
        if abs > peak {
            peak = abs;
        }
        sum_sq += s * s;
    }

    let rms = if samples.is_empty() {
        0.0
    } else {
        (sum_sq / samples.len() as f32).sqrt()
    };
    let duration_ms = (samples.len() as u64 * 1000) / crate::audio::TARGET_SAMPLE_RATE as u64;

    AudioStats {
        samples: samples.len(),
        duration_ms,
        peak,
        rms,
        normalized_peak: peak,
        normalized_rms: rms,
    }
}

/// Scale quiet captures up and hot captures down toward `TARGET_PEAK`.
///
/// Consolidates analysis and gain application into fewer passes (2 passes total).
pub fn peak_normalize(samples: &mut [f32]) -> AudioStats {
    let mut stats = analyze(samples);
    if stats.samples == 0 || stats.peak <= 0.0 {
        return stats;
    }

    let gain = if stats.peak < QUIET_THRESHOLD {
        TARGET_PEAK / stats.peak
    } else if stats.peak > HOT_THRESHOLD {
        HOT_ATTENUATION / stats.peak
    } else {
        1.0
    };

    if (gain - 1.0).abs() > f32::EPSILON {
        for sample in samples.iter_mut() {
            *sample = (*sample * gain).clamp(-1.0, 1.0);
        }
        // Since TARGET_PEAK and HOT_ATTENUATION are <= 1.0, the new peak and RMS
        // scale linearly by `gain` (clamping doesn't alter them).
        stats.normalized_peak = stats.peak * gain;
        stats.normalized_rms = stats.rms * gain;
    }

    stats
}

/// Drop leading silence from mic pre-roll so ASR sees speech first.
pub fn trim_leading_silence(samples: &mut Vec<f32>, threshold: f32, hop: usize) -> bool {
    if samples.is_empty() {
        return false;
    }
    let hop = hop.max(1);
    let mut start = samples.len();
    for (i, chunk) in samples.chunks(hop).enumerate() {
        let peak = chunk.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        if peak >= threshold {
            start = i * hop;
            break;
        }
    }
    if start >= samples.len() {
        return false;
    }
    if start > 0 {
        samples.drain(..start);
    }
    true
}

/// Drop trailing silence so batch ASR does not process dead air after speech ends.
pub fn trim_trailing_silence(samples: &mut Vec<f32>, threshold: f32, hop: usize) {
    if samples.is_empty() {
        return;
    }
    let hop = hop.max(1);
    let mut end = 0usize;
    for (i, chunk) in samples.chunks(hop).enumerate().rev() {
        let peak = chunk.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        if peak >= threshold {
            end = (i + 1) * hop;
            break;
        }
    }
    end = end.min(samples.len());
    if end > 0 && end < samples.len() {
        samples.truncate(end);
    }
}

pub fn log_audio_stats(stats: AudioStats) {
    info!(
        samples = stats.samples,
        duration_ms = stats.duration_ms,
        peak = format!("{:.4}", stats.peak),
        rms = format!("{:.4}", stats.rms),
        normalized_peak = format!("{:.4}", stats.normalized_peak),
        normalized_rms = format!("{:.4}", stats.normalized_rms),
        "Audio capture stats"
    );
}

/// When `SQUEAK_DEBUG_WAV=1`, write 16 kHz mono float WAV for offline benching.
#[cfg(windows)]
pub fn maybe_write_debug_wav(samples: &[f32]) {
    if !debug_wav_enabled() {
        return;
    }

    let dir = crate::config::config_dir().join("debug");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("last.wav");
    if let Err(err) = write_wav_f32(&path, samples) {
        tracing::warn!("failed to write debug WAV: {err}");
        return;
    }
    info!("Debug WAV written to {}", path.display());
}

#[cfg(not(windows))]
pub fn maybe_write_debug_wav(_samples: &[f32]) {}

#[cfg(windows)]
fn debug_wav_enabled() -> bool {
    std::env::var("SQUEAK_DEBUG_WAV")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[cfg(windows)]
fn write_wav_f32(path: &Path, samples: &[f32]) -> Result<(), hound::Error> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: crate::audio::TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    for &sample in samples {
        writer.write_sample(sample)?;
    }
    writer.finalize()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_unchanged() {
        let mut samples = vec![0.0; 1600];
        let stats = peak_normalize(&mut samples);
        assert_eq!(stats.peak, 0.0);
        assert!(samples.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn quiet_signal_scaled_up() {
        let mut samples = vec![0.01, -0.01, 0.008];
        let stats = peak_normalize(&mut samples);
        assert!(stats.normalized_peak >= 0.5);
        assert!(stats.normalized_peak <= 0.8);
        assert!(stats.normalized_rms > stats.rms * 10.0);
    }

    #[test]
    fn hot_signal_attenuated() {
        let mut samples = vec![1.0, -0.99, 0.98];
        let stats = peak_normalize(&mut samples);
        assert!(stats.normalized_peak <= HOT_ATTENUATION + 0.01);
    }

    #[test]
    fn healthy_signal_unchanged() {
        let mut samples = vec![0.3, -0.25, 0.2];
        let before = samples.clone();
        peak_normalize(&mut samples);
        assert_eq!(samples, before);
    }

    #[test]
    fn trim_leading_silence_keeps_speech() {
        let mut samples = vec![0.0; 4800];
        samples[4000..].fill(0.2);
        assert!(trim_leading_silence(&mut samples, 0.012, 160));
        assert!(samples.len() < 4800);
        assert!(samples.iter().any(|&s| s.abs() > 0.1));
    }

    #[test]
    fn trim_leading_silence_all_silent_fails() {
        let mut samples = vec![0.0; 3200];
        assert!(!trim_leading_silence(&mut samples, 0.012, 160));
    }

    #[test]
    fn trim_trailing_silence_keeps_speech() {
        let mut samples = vec![0.2; 3200];
        samples.extend(std::iter::repeat_n(0.0, 4800));
        trim_trailing_silence(&mut samples, 0.012, 160);
        assert!(samples.len() < 8000);
        assert!(samples.iter().any(|&s| s.abs() > 0.1));
    }
}
