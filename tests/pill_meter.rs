//! Microphone level meter → pill bar heights in pixels: what the user sees
//! while recording.

use squeak::audio::AudioLevelMeter;
use squeak::ui_visual::{volume_bar_heights_from_levels, VOLUME_BAR_COUNT};

const DOT: i32 = 4;
const MAX_HEIGHT: i32 = 20;
const ROOM: f32 = 0.0006;

/// Feed 30 ms of audio at the given level in 10 ms callbacks.
fn feed(meter: &AudioLevelMeter, rms: f32) {
    for _ in 0..3 {
        meter.update_from_chunk(&[rms; 160]);
    }
}

fn bars(meter: &AudioLevelMeter) -> [i32; VOLUME_BAR_COUNT] {
    volume_bar_heights_from_levels(meter.history_levels(), 0, DOT, MAX_HEIGHT)
}

/// One word (180 ms) at the given level, then look at the pill.
fn tallest_bar_while_speaking(meter: &AudioLevelMeter, rms: f32) -> i32 {
    for _ in 0..6 {
        feed(meter, rms);
    }
    bars(meter).into_iter().max().unwrap()
}

fn pause(meter: &AudioLevelMeter, hops: usize) {
    for _ in 0..hops {
        feed(meter, ROOM);
    }
}

#[test]
fn bars_stay_tall_from_the_first_word_to_the_last() {
    let meter = AudioLevelMeter::new();
    let mut tallest = Vec::new();
    // A minute of dictation while the microphone signal sinks from 0.03 to
    // 0.002: one word, a short gap, repeat.
    let words = 200;
    for word in 0..words {
        let level = 0.03 * (0.002_f32 / 0.03).powf(word as f32 / words as f32);
        tallest.push(tallest_bar_while_speaking(&meter, level));
        pause(&meter, 4);
    }
    let floor = DOT + (MAX_HEIGHT - DOT) / 2;
    for (word, &height) in tallest.iter().enumerate() {
        assert!(
            height > floor,
            "word {word}: tallest bar {height} px of {MAX_HEIGHT}"
        );
    }
}

#[test]
fn pauses_rest_as_a_row_of_dots() {
    let meter = AudioLevelMeter::new();
    for _ in 0..5 {
        tallest_bar_while_speaking(&meter, 0.02);
        pause(&meter, 4);
    }
    pause(&meter, 20);
    assert_eq!(bars(&meter), [DOT; VOLUME_BAR_COUNT]);
}

#[test]
fn a_new_recording_starts_from_dots() {
    let meter = AudioLevelMeter::new();
    tallest_bar_while_speaking(&meter, 0.2);
    meter.reset();
    assert_eq!(bars(&meter), [DOT; VOLUME_BAR_COUNT]);
    // ... and is as sensitive as the first one, even to a much fainter voice.
    pause(&meter, 2);
    assert!(tallest_bar_while_speaking(&meter, 0.004) > DOT + (MAX_HEIGHT - DOT) / 2);
}

#[test]
fn a_stalled_microphone_lets_the_bars_fall() {
    let meter = AudioLevelMeter::new();
    tallest_bar_while_speaking(&meter, 0.02);
    for _ in 0..20 {
        meter.decay_stale();
    }
    assert_eq!(bars(&meter), [DOT; VOLUME_BAR_COUNT]);
}
