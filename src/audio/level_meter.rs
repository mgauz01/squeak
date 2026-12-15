use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

const BAR_COUNT: usize = 5;
pub const HISTORY_BAR_COUNT: usize = 10;
/// Push a new scrolling bar sample every 40 ms at 16 kHz (640 samples).
const HISTORY_HOP_SAMPLES: u32 = 640;

/// Live mic levels for the recording overlay (updated from the cpal callback).
pub struct AudioLevelMeter {
    bars: [AtomicU32; BAR_COUNT],
    /// Rolling 40 ms RMS energy history (oldest -> newest) for live waveform bars.
    history: [AtomicU32; HISTORY_BAR_COUNT],
    /// Accumulated squared-sample sum and sample count for the current 40 ms hop.
    hop_sq_sum: AtomicU32,
    hop_samples: AtomicU32,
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

    /// Soft-compressed RMS levels per band from the latest input chunk (0..1).
    ///
    /// Using RMS with a soft-knee curve keeps loud continuous speech responsive
    /// instead of pinning flat at 1.0.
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
            let scaled = compress_rms(rms);
            let prev = load_f32(bar);
            let next = smooth_level(prev, scaled);
            store_f32(bar, next);
        }

        // Accumulate into 40 ms hops so the 10-bar waveform scrolls at a steady
        // rate regardless of the WASAPI callback chunk size.
        let acc_sq = load_f32(&self.hop_sq_sum) + total_sq;
        let acc_n = self.hop_samples.load(Ordering::Relaxed) + samples.len() as u32;
        if acc_n >= HISTORY_HOP_SAMPLES {
            let rms = (acc_sq / acc_n as f32).sqrt();
            self.push_history(compress_rms(rms));
            store_f32(&self.hop_sq_sum, 0.0);
            self.hop_samples.store(0, Ordering::Relaxed);
        } else {
            store_f32(&self.hop_sq_sum, acc_sq);
            self.hop_samples.store(acc_n, Ordering::Relaxed);
        }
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
        self.push_history(newest * 0.72);
    }
}

/// Soft-knee RMS compression into 0..1 so quiet speech is visible while loud
/// continuous speech keeps dynamic headroom instead of clipping flat at 1.0.
fn compress_rms(rms: f32) -> f32 {
    let r = rms.max(0.0);
    ((r * 3.2) / (1.0 + r * 2.5)).clamp(0.0, 1.0)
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
        let quiet = vec![0.01_f32; 500];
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
    fn sustained_speech_preserves_dynamic_contrast_in_history() {
        let meter = AudioLevelMeter::new();
        // Alternate loud syllables and quieter syllables across 2 seconds.
        for step in 0..50 {
            let amp = if step % 2 == 0 { 0.45_f32 } else { 0.08_f32 };
            let chunk = vec![amp; 640];
            meter.update_from_chunk(&chunk);
        }
        let hist = meter.history_levels();
        let min = hist.iter().copied().fold(f32::MAX, f32::min);
        let max = hist.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            max - min > 0.25,
            "expected live syllable contrast in history, got {hist:?}"
        );
    }
}
