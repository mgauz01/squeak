//! Live microphone levels for the recording pill.
//!
//! Bar heights are relative to the recording itself: how far the current level
//! stands above the capture's own noise floor, measured against how loud the
//! voice has recently been. Nothing here assumes an absolute loudness, so the
//! bars stay lively on a faint microphone and when Windows' voice effects turn
//! the signal down partway through a dictation.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const BAR_COUNT: usize = 5;
pub const HISTORY_BAR_COUNT: usize = 10;
/// Push a new scrolling bar sample every 30 ms at 16 kHz (480 samples).
const HISTORY_HOP_SAMPLES: u32 = 480;

/// Hops remembered for the noise-floor estimate (about 3.8 s).
const FLOOR_WINDOW_HOPS: usize = 128;
/// Until this many hops have been heard, the floor may not sit above
/// [`PRIOR_FLOOR_DB`]: someone who starts talking the instant they press the
/// keys must not have their first word mistaken for the room.
const WARMUP_HOPS: usize = 16;
const PRIOR_FLOOR_DB: f32 = -56.0;
const SILENCE_DB: f32 = -90.0;
/// A level must clear the noise floor by this much to lift a bar.
const GATE_OVER_FLOOR_DB: f32 = 6.0;
/// Below this nothing is shown, however quiet the floor (about RMS 0.0005).
const MIN_GATE_DB: f32 = -66.0;
/// Full bar height is never closer than this to the gate, so noise just over
/// the gate draws a short bar, not a full one.
const MIN_RANGE_DB: f32 = 8.0;
/// Levels this far below the recent voice level rest as dots.
const DISPLAY_RANGE_DB: f32 = 24.0;
/// The voice reference climbs at most this much per hop: a key click cannot
/// yank it up, a real word gets there within a few hops.
const REFERENCE_RISE_DB: f32 = 3.0;
/// ... and falls this much per hop (about 8 dB a second) to follow a fading voice.
const REFERENCE_FALL_DB: f32 = 0.25;

/// Live mic levels for the recording overlay (updated from the cpal callback).
pub struct AudioLevelMeter {
    bars: [AtomicU32; BAR_COUNT],
    /// Rolling 30 ms level history (oldest -> newest) for the waveform bars.
    history: [AtomicU32; HISTORY_BAR_COUNT],
    /// Written only by the audio callback (and `reset`); the UI never locks it.
    tracker: Mutex<Tracker>,
    /// Monotonic counter incremented on every audio callback so the UI can detect stalls.
    update_seq: AtomicU64,
}

/// Noise-floor and voice-level estimates of the current recording.
struct Tracker {
    hop_sq_sum: f32,
    hop_samples: u32,
    /// Ring of the most recent hop levels in dBFS.
    recent_db: [f32; FLOOR_WINDOW_HOPS],
    recent_len: usize,
    recent_next: usize,
    floor_db: f32,
    reference_db: f32,
}

impl Tracker {
    fn new() -> Self {
        let mut tracker = Self {
            hop_sq_sum: 0.0,
            hop_samples: 0,
            recent_db: [SILENCE_DB; FLOOR_WINDOW_HOPS],
            recent_len: 0,
            recent_next: 0,
            floor_db: PRIOR_FLOOR_DB,
            reference_db: SILENCE_DB,
        };
        tracker.reference_db = tracker.min_reference_db();
        tracker
    }

    fn gate_db(&self) -> f32 {
        (self.floor_db + GATE_OVER_FLOOR_DB).max(MIN_GATE_DB)
    }

    fn min_reference_db(&self) -> f32 {
        self.gate_db() + MIN_RANGE_DB
    }

    /// Bar height `0..=1` for a level, on a dB scale from the gate (or the
    /// bottom of the display range) up to the recent voice level.
    fn level(&self, rms: f32) -> f32 {
        let top = self.reference_db;
        let bottom = self.gate_db().max(top - DISPLAY_RANGE_DB);
        ((to_db(rms) - bottom) / (top - bottom)).clamp(0.0, 1.0)
    }

    /// Fold one finished hop into the floor and voice estimates.
    fn push_hop(&mut self, rms: f32) {
        let db = to_db(rms);
        self.recent_db[self.recent_next] = db;
        self.recent_next = (self.recent_next + 1) % FLOOR_WINDOW_HOPS;
        self.recent_len = (self.recent_len + 1).min(FLOOR_WINDOW_HOPS);

        // Noise floor: the level the quietest tenth of recent hops stays under.
        // The gaps between words keep it at the room's level even when the
        // talking never stops, and stray silent buffers cannot drag it down.
        let mut sorted = self.recent_db;
        let heard = &mut sorted[..self.recent_len];
        heard.sort_unstable_by(f32::total_cmp);
        let observed = heard[heard.len() / 10];
        self.floor_db = if self.recent_len < WARMUP_HOPS {
            observed.min(PRIOR_FLOOR_DB)
        } else {
            observed
        };

        self.reference_db = if db > self.reference_db {
            db.min(self.reference_db + REFERENCE_RISE_DB)
        } else {
            self.reference_db - REFERENCE_FALL_DB
        }
        .max(self.min_reference_db());
    }
}

fn to_db(rms: f32) -> f32 {
    (20.0 * rms.max(1e-9).log10()).max(SILENCE_DB)
}

impl AudioLevelMeter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            bars: std::array::from_fn(|_| AtomicU32::new(0)),
            history: std::array::from_fn(|_| AtomicU32::new(0)),
            tracker: Mutex::new(Tracker::new()),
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
        *self.tracker() = Tracker::new();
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
    pub fn update_from_chunk(&self, samples: &[f32]) {
        if samples.is_empty() {
            self.decay_all();
            return;
        }

        self.update_seq.fetch_add(1, Ordering::Relaxed);
        let mut tracker = self.tracker();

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
            let prev = load_f32(bar);
            store_f32(bar, smooth_level(prev, tracker.level(rms)));
        }

        // Accumulate into 30 ms hops so the 10-bar waveform scrolls at a steady
        // rate regardless of the WASAPI callback chunk size.
        tracker.hop_sq_sum += total_sq;
        tracker.hop_samples += samples.len() as u32;
        if tracker.hop_samples >= HISTORY_HOP_SAMPLES {
            let rms = (tracker.hop_sq_sum / tracker.hop_samples as f32).sqrt();
            tracker.hop_sq_sum = 0.0;
            tracker.hop_samples = 0;
            tracker.push_hop(rms);
            let level = tracker.level(rms);
            drop(tracker);
            self.push_history(level);
        }
    }

    fn tracker(&self) -> MutexGuard<'_, Tracker> {
        self.tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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

    const HOP: usize = 480;
    const ROOM: f32 = 0.0006;

    /// Feed one 30 ms hop of the given level and return the newest history bar.
    fn hop(meter: &AudioLevelMeter, rms: f32) -> f32 {
        // 10 ms callbacks, as WASAPI delivers them.
        for _ in 0..3 {
            meter.update_from_chunk(&[rms; HOP / 3]);
        }
        meter.history_levels()[HISTORY_BAR_COUNT - 1]
    }

    /// Speech-like rhythm: six voiced hops, then a two-hop gap between words.
    fn talk(meter: &AudioLevelMeter, hops: usize, mut voice: impl FnMut(usize) -> f32) -> Vec<f32> {
        (0..hops)
            .map(|i| {
                let rms = if i % 8 < 6 { voice(i) } else { ROOM };
                hop(meter, rms)
            })
            .collect()
    }

    fn peak(levels: &[f32]) -> f32 {
        levels.iter().copied().fold(0.0, f32::max)
    }

    fn trough(levels: &[f32]) -> f32 {
        levels.iter().copied().fold(f32::MAX, f32::min)
    }

    #[test]
    fn fading_voice_keeps_moving_the_bars() {
        // The microphone signal drops 20 dB over twelve seconds of talking
        // (Windows voice effects do this); the bars must stay just as lively.
        let meter = AudioLevelMeter::new();
        let total = 400;
        let levels = talk(&meter, total, |i| {
            0.03 * 10f32.powf(-(i as f32 / total as f32))
        });
        for (second, window) in levels.chunks(33).enumerate().skip(1) {
            assert!(
                peak(window) > 0.6,
                "bars went flat in second {second}: peak {}",
                peak(window)
            );
            assert!(trough(window) < 0.05, "gaps must fall back to dots");
        }
    }

    #[test]
    fn long_quiet_dictation_stays_as_lively_as_it_started() {
        // Half a minute of faint speech (hop RMS 0.004..0.009 over room noise
        // at 0.002) without a real pause must not teach the meter that speech
        // is background noise.
        let meter = AudioLevelMeter::new();
        let mut levels = Vec::new();
        for i in 0..1000 {
            let rms = match i % 8 {
                7 => 0.002,
                n => 0.004 + 0.001 * n as f32,
            };
            levels.push(hop(&meter, rms));
        }
        let early = peak(&levels[33..100]);
        let late = peak(&levels[900..]);
        assert!(
            early > 0.6,
            "faint speech should move the bars, got {early}"
        );
        assert!(
            late > 0.6,
            "bars lost sensitivity over time: early {early}, late {late}"
        );
    }

    #[test]
    fn steady_room_noise_rests_as_dots() {
        let meter = AudioLevelMeter::new();
        let mut state = 0x9E37_79B9_u32;
        let mut levels = Vec::new();
        for _ in 0..300 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let jitter = 0.8 + 0.4 * (state as f32 / u32::MAX as f32);
            levels.push(hop(&meter, 0.006 * jitter));
        }
        // Allow the first second for the meter to learn the room.
        assert!(
            peak(&levels[33..]) < 0.05,
            "fan noise must not draw bars, got {}",
            peak(&levels[33..])
        );
    }

    #[test]
    fn loud_click_does_not_deafen_the_meter() {
        let meter = AudioLevelMeter::new();
        // Two hops of key-press thump, 30 dB above the speech that follows.
        hop(&meter, 0.3);
        hop(&meter, 0.3);
        let levels = talk(&meter, 66, |_| 0.01);
        assert!(
            peak(&levels[..33]) > 0.6,
            "speech right after a click must show, got {}",
            peak(&levels[..33])
        );
    }

    #[test]
    fn voice_after_a_long_pause_still_registers() {
        let meter = AudioLevelMeter::new();
        talk(&meter, 100, |_| 0.02);
        for _ in 0..200 {
            assert!(hop(&meter, ROOM) < 0.05, "a pause must rest as dots");
        }
        let levels = talk(&meter, 33, |_| 0.02);
        assert!(peak(&levels) > 0.6);
    }

    #[test]
    fn silence_then_first_word_shows_immediately() {
        let meter = AudioLevelMeter::new();
        // WASAPI often starts a stream with a few buffers of digital silence.
        for _ in 0..5 {
            hop(&meter, 0.0);
        }
        let levels = talk(&meter, 16, |_| 0.008);
        assert!(peak(&levels) > 0.6, "got {}", peak(&levels));
    }
}
