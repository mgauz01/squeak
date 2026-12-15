use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

const BAR_COUNT: usize = 5;
pub const HISTORY_BAR_COUNT: usize = 10;
/// Push a new scrolling bar sample every 30 ms at 16 kHz (480 samples).
const HISTORY_HOP_SAMPLES: u32 = 480;

/// Initial adaptive room-noise floor (un-normalized 16-bit/f32 laptop mic).
const INIT_NOISE_FLOOR: f32 = 0.0025;
/// Initial speech RMS reference — low enough that quiet laptop mics move the
/// bars immediately, while louder mics smoothly auto-gain upward.
const INIT_SPEECH_REF: f32 = 0.030;
const MIN_SPEECH_REF: f32 = 0.022;

/// Live mic levels for the recording overlay (updated from the cpal callback).
pub struct AudioLevelMeter {
    bars: [AtomicU32; BAR_COUNT],
    /// Rolling 30 ms adaptive-gain RMS history (oldest -> newest) for waveform bars.
    history: [AtomicU32; HISTORY_BAR_COUNT],
    /// Accumulated squared-sample sum and sample count for the current hop.
    hop_sq_sum: AtomicU32,
    hop_samples: AtomicU32,
    /// Adaptive noise floor & speech-reference trackers (f32 bits).
    noise_floor: AtomicU32,
    speech_ref: AtomicU32,
    /// Monotonic counter incremented on every audio callback so the UI can detect stalls.
    update_seq: AtomicU64,
}

impl AudioLevelMeter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            bars: std::array::from_fn(|_| AtomicU32::new(0)),
            history: std::array::from_fn(|_| AtomicU32::new(0)),
            hop_sq_sum: AtomicU32::new(0),
            hop_samples: AtomicU32::new(0),
            noise_floor: AtomicU32::new(INIT_NOISE_FLOOR.to_bits()),
            speech_ref: AtomicU32::new(INIT_SPEECH_REF.to_bits()),
            update_seq: AtomicU64::new(0),
        })
    }

    pub fn reset(&self) {
        for bar in &self.bars {
            bar.store(0, Ordering::Relaxed);
        }
        for slot in &self.history {
            slot.store(0, Ordering::Relaxed);
        }
        self.hop_sq_sum.store(0, Ordering::Relaxed);
        self.hop_samples.store(0, Ordering::Relaxed);
        store_f32(&self.noise_floor, INIT_NOISE_FLOOR);
        store_f32(&self.speech_ref, INIT_SPEECH_REF);
        self.update_seq.store(0, Ordering::Relaxed);
    }

    pub fn bar_levels(&self) -> [f32; BAR_COUNT] {
        std::array::from_fn(|i| load_f32(&self.bars[i]))
    }

    /// 10-bar rolling speech-energy profile (0..1) for the pill waveform meter.
    pub fn history_levels(&self) -> [f32; HISTORY_BAR_COUNT] {
        std::array::from_fn(|i| load_f32(&self.history[i]))
    }

    /// Monotonic sequence number bumped whenever audio arrives.
    pub fn update_seq(&self) -> u64 {
        self.update_seq.load(Ordering::Relaxed)
    }

    /// Gently decay levels when no audio callback has arrived (e.g. muted/stalled mic).
    pub fn decay_stale(&self) {
        self.decay_all();
    }

    /// Update live mic levels from the latest 16 kHz mono input chunk.
    ///
    /// Uses an adaptive noise floor + slow-attack automatic gain reference so
    /// quiet built-in laptop mics produce bold, responsive bars while loud mics
    /// keep dynamic contrast instead of pinning flat at 1.0.
    pub fn update_from_chunk(&self, samples: &[f32]) {
        if samples.is_empty() {
            self.decay_all();
            return;
        }

        self.update_seq.fetch_add(1, Ordering::Relaxed);

        let seg_len = (samples.len() / BAR_COUNT).max(1);
        let mut total_sq = 0.0_f32;

        for (i, bar) in self.bars.iter().enumerate() {
            let start = i * seg_len;
            if start >= samples.len() {
                let prev = load_f32(bar);
                store_f32(bar, prev * 0.82);
                continue;
            }
            let end = if i == BAR_COUNT - 1 {
                samples.len()
            } else {
                (start + seg_len).min(samples.len())
            };
            let slice = &samples[start..end];
            let sq_sum: f32 = slice.iter().map(|&s| s * s).sum();
            total_sq += sq_sum;
            let rms = (sq_sum / slice.len() as f32).sqrt();
            let scaled = self.normalize_rms(rms, false);
            let prev = load_f32(bar);
            let next = smooth_level(prev, scaled);
            store_f32(bar, next);
        }

        // Accumulate into 30 ms hops so the 10-bar waveform scrolls at a steady
        // rate regardless of the WASAPI callback chunk size.
        let acc_sq = load_f32(&self.hop_sq_sum) + total_sq;
        let acc_n = self.hop_samples.load(Ordering::Relaxed) + samples.len() as u32;
        if acc_n >= HISTORY_HOP_SAMPLES {
            let rms = (acc_sq / acc_n as f32).sqrt();
            let level = self.normalize_rms(rms, true);
            self.push_history(level);
            store_f32(&self.hop_sq_sum, 0.0);
            self.hop_samples.store(0, Ordering::Relaxed);
        } else {
            store_f32(&self.hop_sq_sum, acc_sq);
            self.hop_samples.store(acc_n, Ordering::Relaxed);
        }
    }

    /// Map raw chunk RMS into a responsive 0..1 bar height using adaptive gain.
    fn normalize_rms(&self, rms: f32, update_trackers: bool) -> f32 {
        let rms = rms.max(0.0);
        let mut noise = load_f32(&self.noise_floor);
        let mut speech = load_f32(&self.speech_ref);

        if update_trackers {
            // Track room noise down quickly; only drift up very slowly when near floor.
            if rms < noise {
                noise += (rms - noise) * 0.25;
            } else if rms < noise * 2.2 {
                noise += (rms - noise) * 0.008;
            }
            noise = noise.clamp(0.0004, 0.015);
            store_f32(&self.noise_floor, noise);

            // Slow-ish attack prevents a single key-click from desensitizing speech;
            // ~2 s decay keeps quiet passages lively even after a loud burst.
            if rms > speech {
                speech += (rms - speech) * 0.16;
            } else {
                speech = (speech * 0.985).max(MIN_SPEECH_REF);
            }
            store_f32(&self.speech_ref, speech);
        }

        let floor = noise * 1.6 + 0.0015;
        let span = (speech - floor).max(0.015);
        let norm = ((rms - floor) / span).clamp(0.0, 1.0);
        norm.powf(0.65)
    }

    fn push_history(&self, level: f32) {
        for i in 0..HISTORY_BAR_COUNT - 1 {
            let next = self.history[i + 1].load(Ordering::Relaxed);
            self.history[i].store(next, Ordering::Relaxed);
        }
        store_f32(&self.history[HISTORY_BAR_COUNT - 1], level);
    }

    fn decay_all(&self) {
        for bar in &self.bars {
            let prev = load_f32(bar);
            store_f32(bar, prev * 0.82);
        }
        let newest = load_f32(&self.history[HISTORY_BAR_COUNT - 1]);
        self.push_history(newest * 0.70);
    }
}

fn smooth_level(current: f32, target: f32) -> f32 {
    let rate = if target > current { 0.65 } else { 0.35 };
    current + (target - current) * rate
}

fn store_f32(atom: &AtomicU32, v: f32) {
    atom.store(v.to_bits(), Ordering::Relaxed);
}

fn load_f32(atom: &AtomicU32) -> f32 {
    f32::from_bits(atom.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_updates_bar_levels() {
        let meter = AudioLevelMeter::new();
        let loud = vec![0.8_f32; 500];
        meter.update_from_chunk(&loud);
        let levels = meter.bar_levels();
        assert!(levels.iter().all(|&l| l > 0.4));

        meter.reset();
        let quiet = vec![0.002_f32; 500];
        meter.update_from_chunk(&quiet);
        let levels = meter.bar_levels();
        assert!(levels.iter().all(|&l| l < 0.2));
    }

    #[test]
    fn empty_chunk_decays_levels() {
        let meter = AudioLevelMeter::new();
        meter.update_from_chunk(&[0.9; 100]);
        let before = meter.bar_levels()[0];
        assert!(before >= 0.5);
        meter.update_from_chunk(&[]);
        assert!(meter.bar_levels()[0] < before);
    }

    #[test]
    fn quiet_laptop_mic_stays_responsive_after_initial_key_click() {
        let meter = AudioLevelMeter::new();
        // Loud initial Win+Ctrl key click (1 hop).
        meter.update_from_chunk(&[0.25_f32; 480]);
        // Followed by 3 seconds of quiet laptop-mic speech (~0.018 RMS) with pauses (~0.002).
        for step in 0..100 {
            let amp = if step % 3 == 0 { 0.002_f32 } else { 0.018_f32 };
            meter.update_from_chunk(&vec![amp; 480]);
        }
        let hist = meter.history_levels();
        let min = hist.iter().copied().fold(f32::MAX, f32::min);
        let max = hist.iter().copied().fold(0.0_f32, f32::max);
        assert!(min < 0.05, "pauses should drop to dots, got {hist:?}");
        assert!(
            max > 0.5,
            "quiet laptop mic speech should strongly move bars, got {hist:?}"
        );
    }

    #[test]
    fn sustained_speech_preserves_dynamic_contrast_in_history() {
        let meter = AudioLevelMeter::new();
        // Alternate loud syllables and quieter syllables across 2 seconds.
        for step in 0..70 {
            let amp = if step % 2 == 0 { 0.35_f32 } else { 0.04_f32 };
            let chunk = vec![amp; 480];
            meter.update_from_chunk(&chunk);
        }
        let hist = meter.history_levels();
        let min = hist.iter().copied().fold(f32::MAX, f32::min);
        let max = hist.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            max - min > 0.35,
            "expected live syllable contrast in history, got {hist:?}"
        );
    }
}
