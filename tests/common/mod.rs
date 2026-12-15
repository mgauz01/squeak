//! Synthetic 16 kHz captures shared by the integration tests.
#![allow(dead_code)]

pub const SAMPLE_RATE: usize = 16_000;

/// Deterministic noise in `-amplitude..=amplitude`.
pub fn noise(len: usize, amplitude: f32, seed: u32) -> Vec<f32> {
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
pub fn capture(duration_ms: usize, room: f32, bursts: &[(usize, usize, f32)]) -> Vec<f32> {
    let mut samples = noise(duration_ms * SAMPLE_RATE / 1000, room, 7);
    for (i, &(from_ms, to_ms, amplitude)) in bursts.iter().enumerate() {
        let start = from_ms * SAMPLE_RATE / 1000;
        let end = (to_ms * SAMPLE_RATE / 1000).min(samples.len());
        let voice = noise(end - start, amplitude, 100 + i as u32);
        samples[start..end].copy_from_slice(&voice);
    }
    samples
}

/// The capture that used to be thrown away as "mostly silence": 15.6 s from a
/// faint laptop microphone, one loud onset, then quiet speech with pauses.
pub fn faint_long_dictation() -> Vec<f32> {
    capture(
        15_600,
        0.0008,
        &[
            (400, 430, 0.24),
            (2_000, 5_000, 0.012),
            (6_000, 9_500, 0.010),
            (10_500, 15_000, 0.008),
        ],
    )
}

/// A quick 1.8 s hold with half a second of faint speech.
pub fn faint_short_dictation() -> Vec<f32> {
    capture(1_800, 0.001, &[(700, 1_200, 0.02)])
}

/// `seconds` of faint speech in 3 s phrases separated by 1 s pauses.
pub fn faint_dictation_of(seconds: usize) -> Vec<f32> {
    let bursts: Vec<(usize, usize, f32)> = (0..seconds / 4)
        .map(|i| (i * 4_000 + 500, i * 4_000 + 3_500, 0.01))
        .collect();
    capture(seconds * 1000, 0.0008, &bursts)
}

/// Nothing but the room.
pub fn room_noise(duration_ms: usize) -> Vec<f32> {
    noise(duration_ms * SAMPLE_RATE / 1000, 0.004, 3)
}

/// Key press and release clicks around silence — a hold with nothing said.
pub fn key_clicks_only() -> Vec<f32> {
    capture(2_000, 0.001, &[(20, 40, 0.4), (1_900, 1_920, 0.3)])
}
