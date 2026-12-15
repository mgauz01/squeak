//! Shared dictation UI phase and pill palette (testable without Win32).

use crate::app::AppState;
use crate::timing;

/// User-visible dictation phase — mirrors runtime + mic-arm state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiPhase {
    Hidden,
    /// Win+Ctrl held, mic pre-roll, before 300 ms PTT threshold.
    Armed,
    RecordingPtt,
    RecordingHandsFree,
    Processing,
    /// The last dictation produced nothing to paste; the pill turns red for
    /// [`FAILURE_FLASH_MS`] and then hides on its own.
    Failed,
}

/// How long the pill stays red after a failed dictation.
pub const FAILURE_FLASH_MS: u64 = 1400;

/// Phase the pill shows when the app asks for `requested`. A failure flash is
/// held until `failure_until_ms` even though the app is already idle again, but
/// gives way at once to a new dictation.
pub fn overlay_phase_after(
    current: UiPhase,
    requested: UiPhase,
    now_ms: u64,
    failure_until_ms: u64,
) -> UiPhase {
    let flash_running = current == UiPhase::Failed && now_ms < failure_until_ms;
    if flash_running && requested == UiPhase::Hidden {
        UiPhase::Failed
    } else {
        requested
    }
}

/// Tray icon affordance (coarser than overlay — no PTT vs hands-free split).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconState {
    Idle,
    Armed,
    Recording,
    Processing,
}

/// Pill plasma palette (matches overlay `plasma_rgb` mid/high tones).
pub const PILL_RING: (u8, u8, u8) = (98, 10, 82);
pub const PILL_RING_BRIGHT: (u8, u8, u8) = (150, 40, 118);
pub const PILL_RING_DIM: (u8, u8, u8) = (48, 0, 58);
pub const PILL_CORE: (u8, u8, u8) = (14, 0, 22);

pub fn ui_phase(app: AppState, mic_armed: bool) -> UiPhase {
    match app {
        AppState::RecordingPtt => UiPhase::RecordingPtt,
        AppState::RecordingHandsFree => UiPhase::RecordingHandsFree,
        AppState::Processing | AppState::Injecting => UiPhase::Processing,
        _ if mic_armed => UiPhase::Armed,
        _ => UiPhase::Hidden,
    }
}

pub fn tray_icon_state(phase: UiPhase) -> TrayIconState {
    match phase {
        UiPhase::Hidden | UiPhase::Failed => TrayIconState::Idle,
        UiPhase::Armed => TrayIconState::Armed,
        UiPhase::RecordingPtt | UiPhase::RecordingHandsFree => TrayIconState::Recording,
        UiPhase::Processing => TrayIconState::Processing,
    }
}

/// 0..=1 progress toward PTT threshold while armed.
pub fn ptt_hold_fraction(arm_start_ms: u64, now_ms: u64) -> f32 {
    let elapsed = now_ms.saturating_sub(arm_start_ms);
    (elapsed as f32 / timing::PTT_MIN_HOLD_MS as f32).clamp(0.0, 1.0)
}

pub fn phase_uses_grow_animation(phase: UiPhase) -> bool {
    matches!(
        phase,
        UiPhase::Armed | UiPhase::RecordingPtt | UiPhase::RecordingHandsFree
    )
}

/// Armed / waiting: 40% smaller than active recording or processing.
pub const PILL_INACTIVE_SCALE: f32 = 0.6;

/// Visual scale for the bottom-center pill (width + height).
pub fn phase_display_scale(phase: UiPhase) -> f32 {
    if matches!(phase, UiPhase::Armed) {
        PILL_INACTIVE_SCALE
    } else {
        1.0
    }
}

/// Colour of the pill's moving interior at `(x, y)` in `0..=1` and time `t`
/// seconds: purple → magenta → muted pink, or dark → bright red after a failure.
pub fn plasma_rgb(x: f32, y: f32, t: f32, phase: UiPhase) -> (u8, u8, u8) {
    let speed = match phase {
        UiPhase::Processing => 0.35,
        UiPhase::Armed => 0.45,
        _ => 0.75,
    };
    let brightness = match phase {
        UiPhase::Armed => 0.55,
        UiPhase::RecordingHandsFree => 1.1,
        UiPhase::Processing => 0.88,
        _ => 1.0,
    };
    let stops: [(u8, u8, u8); 4] = if phase == UiPhase::Failed {
        [(30, 0, 6), (96, 8, 16), (164, 26, 30), (214, 66, 58)]
    } else {
        [PILL_CORE, PILL_RING_DIM, PILL_RING, PILL_RING_BRIGHT]
    };
    let tt = t * speed;
    let v = (x * 4.8 + tt).sin() + (y * 3.6 - tt * 0.7).sin() + ((x + y) * 3.0 + tt * 0.45).sin();
    let v = ((v + 2.4) / 4.8).clamp(0.0, 1.0);
    let v = v * 0.72 + 0.08;

    let base = if v < 0.4 {
        lerp_rgb(stops[0], stops[1], v / 0.4)
    } else if v < 0.72 {
        lerp_rgb(stops[1], stops[2], (v - 0.4) / 0.32)
    } else {
        lerp_rgb(stops[2], stops[3], ((v - 0.72) / 0.28).min(1.0))
    };
    scale_rgb(base, brightness)
}

/// Bars in the pill's level meter.
pub const VOLUME_BAR_COUNT: usize = 10;
/// Light lavender, readable on every tone of the purple plasma.
pub const VOLUME_BAR_RGB: (u8, u8, u8) = (232, 206, 240);
/// Mic level (0..=1) below which the meter rests as a row of dots, so room
/// noise does not make it twitch.
const VOLUME_NOISE_FLOOR: f32 = 0.06;

/// Bar heights in px driven by a 10-bin live audio history.
///
/// `levels` are already noise-gated and auto-gained to `0..=1` by
/// `AudioLevelMeter`, so even quiet laptop mics drive bold, clear bar motion
/// while pauses drop cleanly back to dots.
pub fn volume_bar_heights_from_levels(
    levels: [f32; VOLUME_BAR_COUNT],
    time_ms: u64,
    dot: i32,
    max_height: i32,
) -> [i32; VOLUME_BAR_COUNT] {
    const HISTORY_FLOOR: f32 = 0.02;
    let span = (max_height - dot).max(0) as f32;
    let t = time_ms as f64 / 1000.0;
    let mid = (VOLUME_BAR_COUNT - 1) as f32 / 2.0;

    std::array::from_fn(|i| {
        let voice = ((levels[i] - HISTORY_FLOOR) / (1.0 - HISTORY_FLOOR)).clamp(0.0, 1.0);
        let x = (i as f32 - mid) / mid;
        let envelope = 1.0 - 0.28 * x * x;
        let rate = 5.0 + 1.7 * (i % 4) as f64;
        let sway = 0.5 + 0.5 * (t * rate + i as f64 * 1.9).sin() as f32;
        let gain = envelope * (0.78 + 0.22 * sway);
        dot + (voice * gain * span).round() as i32
    })
}

/// Bar heights in px for the recording pill's level meter.
///
/// At rest every bar is a `dot`-sized square, so the meter reads as a dotted
/// line. With voice the dots stretch into bars — tallest mid-pill, each swaying
/// on its own rhythm so the row moves like a waveform instead of one block.
pub fn volume_bar_heights(
    level: f32,
    time_ms: u64,
    dot: i32,
    max_height: i32,
) -> [i32; VOLUME_BAR_COUNT] {
    let voice = ((level - VOLUME_NOISE_FLOOR) / (1.0 - VOLUME_NOISE_FLOOR))
        .clamp(0.0, 1.0)
        .sqrt();
    let span = (max_height - dot).max(0) as f32;
    let t = time_ms as f64 / 1000.0;
    let mid = (VOLUME_BAR_COUNT - 1) as f32 / 2.0;

    std::array::from_fn(|i| {
        let x = (i as f32 - mid) / mid;
        let envelope = 1.0 - 0.45 * x * x;
        let rate = 5.0 + 1.7 * (i % 4) as f64;
        let sway = 0.5 + 0.5 * (t * rate + i as f64 * 1.9).sin() as f32;
        let gain = envelope * (0.55 + 0.45 * sway);
        dot + (voice * gain * span).round() as i32
    })
}

/// Bar heights while transcribing: a soft pulse travelling along the dots.
pub fn processing_bar_heights(time_ms: u64, dot: i32, max_height: i32) -> [i32; VOLUME_BAR_COUNT] {
    const SWEEP_MS: u64 = 900;
    const PULSE_HALF_WIDTH: f32 = 1.8;

    let span = (max_height - dot).max(0) as f32 * 0.45;
    let progress = (time_ms % SWEEP_MS) as f32 / SWEEP_MS as f32;
    // Start and end just outside the row so the pulse slides in and out.
    let travel = VOLUME_BAR_COUNT as f32 - 1.0 + 2.0 * PULSE_HALF_WIDTH;
    let centre = progress * travel - PULSE_HALF_WIDTH;

    std::array::from_fn(|i| {
        let lift = (1.0 - (i as f32 - centre).abs() / PULSE_HALF_WIDTH).max(0.0);
        dot + (lift * span).round() as i32
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t) as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t) as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t) as u8,
    )
}

pub(crate) fn scale_rgb((r, g, b): (u8, u8, u8), factor: f32) -> (u8, u8, u8) {
    (
        (r as f32 * factor).min(255.0) as u8,
        (g as f32 * factor).min(255.0) as u8,
        (b as f32 * factor).min(255.0) as u8,
    )
}

/// 16×16 RGBA tray icon pixels (pill purple tones).
pub fn tray_icon_rgba(state: TrayIconState, size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let center = size as f32 / 2.0 - 0.5;
    let outer = center - 0.5;
    let inner = outer * 0.62;

    let (outer_rgb, inner_rgb, core_rgb) = match state {
        TrayIconState::Idle => (PILL_RING, PILL_RING_DIM, PILL_CORE),
        TrayIconState::Armed => (
            scale_rgb(PILL_RING, 0.72),
            scale_rgb(PILL_RING_DIM, 0.85),
            PILL_CORE,
        ),
        TrayIconState::Recording => (PILL_RING_BRIGHT, PILL_RING, PILL_CORE),
        TrayIconState::Processing => (
            PILL_RING,
            scale_rgb(PILL_RING_BRIGHT, 0.75),
            scale_rgb(PILL_RING_DIM, 0.9),
        ),
    };

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - center;
            let dy = y as f32 + 0.5 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let i = ((y * size + x) * 4) as usize;
            let (r, g, b) = if dist <= inner {
                core_rgb
            } else if dist <= outer {
                inner_rgb
            } else if dist <= outer + 1.2 {
                outer_rgb
            } else {
                continue;
            };
            rgba[i] = r;
            rgba[i + 1] = g;
            rgba[i + 2] = b;
            rgba[i + 3] = 0xFF;
        }
    }

    rgba
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppState;

    #[test]
    fn armed_when_mic_armed_and_idle() {
        assert_eq!(ui_phase(AppState::Idle, true), UiPhase::Armed);
    }

    #[test]
    fn recording_overrides_armed_flag() {
        assert_eq!(
            ui_phase(AppState::RecordingPtt, true),
            UiPhase::RecordingPtt
        );
    }

    #[test]
    fn tray_maps_phases() {
        assert_eq!(tray_icon_state(UiPhase::Armed), TrayIconState::Armed);
        assert_eq!(
            tray_icon_state(UiPhase::RecordingHandsFree),
            TrayIconState::Recording
        );
    }

    #[test]
    fn ptt_hold_reaches_one_at_threshold() {
        let frac = ptt_hold_fraction(0, timing::PTT_MIN_HOLD_MS);
        assert!((frac - 1.0).abs() < 0.01);
    }

    #[test]
    fn armed_uses_inactive_scale() {
        assert!((phase_display_scale(UiPhase::Armed) - PILL_INACTIVE_SCALE).abs() < f32::EPSILON);
        assert!((phase_display_scale(UiPhase::RecordingPtt) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn failure_flash_outlasts_the_return_to_idle() {
        // The app is idle again the moment a dictation fails; the red pill stays.
        let shown = overlay_phase_after(UiPhase::Failed, UiPhase::Hidden, 1_000, 2_400);
        assert_eq!(shown, UiPhase::Failed);
        // ... until its time is up.
        let shown = overlay_phase_after(UiPhase::Failed, UiPhase::Hidden, 2_400, 2_400);
        assert_eq!(shown, UiPhase::Hidden);
    }

    #[test]
    fn a_new_dictation_replaces_the_failure_flash_at_once() {
        for next in [
            UiPhase::Armed,
            UiPhase::RecordingPtt,
            UiPhase::RecordingHandsFree,
        ] {
            assert_eq!(
                overlay_phase_after(UiPhase::Failed, next, 1_000, 2_400),
                next
            );
        }
    }

    #[test]
    fn hiding_is_immediate_when_nothing_failed() {
        for current in [UiPhase::Armed, UiPhase::RecordingPtt, UiPhase::Processing] {
            let shown = overlay_phase_after(current, UiPhase::Hidden, 1_000, 2_400);
            assert_eq!(shown, UiPhase::Hidden);
        }
    }

    #[test]
    fn failed_pill_is_red_and_every_other_phase_is_purple() {
        for step in 0..200 {
            let (x, t) = (step as f32 / 200.0, step as f32 * 0.37);
            let (r, g, b) = plasma_rgb(x, 0.5, t, UiPhase::Failed);
            assert!(
                r > 2 * b && r > 2 * g,
                "failed pill not red: {:?}",
                (r, g, b)
            );
            for phase in [UiPhase::Armed, UiPhase::RecordingPtt, UiPhase::Processing] {
                let (r, g, b) = plasma_rgb(x, 0.5, t, phase);
                assert!(
                    2 * b > r && b > g,
                    "{phase:?} pill not purple: {:?}",
                    (r, g, b)
                );
            }
        }
    }

    #[test]
    fn failure_does_not_change_the_tray_icon() {
        assert_eq!(tray_icon_state(UiPhase::Failed), TrayIconState::Idle);
    }

    #[test]
    fn meter_rests_as_dots_when_quiet() {
        assert_eq!(volume_bar_heights(0.0, 1234, 3, 18), [3; VOLUME_BAR_COUNT]);
        // Room noise below the floor must not move the dots.
        assert_eq!(volume_bar_heights(0.05, 1234, 3, 18), [3; VOLUME_BAR_COUNT]);
    }

    #[test]
    fn meter_bars_grow_with_voice_and_stay_in_bounds() {
        for time_ms in (0..3_000).step_by(50) {
            let quiet = volume_bar_heights(0.2, time_ms, 3, 18);
            let loud = volume_bar_heights(1.0, time_ms, 3, 18);
            for i in 0..VOLUME_BAR_COUNT {
                assert!((3..=18).contains(&loud[i]), "bar {i} = {}", loud[i]);
                assert!(loud[i] >= quiet[i]);
                assert!(loud[i] > 3, "bar {i} stayed a dot at full level");
            }
        }
    }

    #[test]
    fn meter_bars_move_independently() {
        let heights = volume_bar_heights(1.0, 500, 3, 18);
        let distinct: std::collections::HashSet<i32> = heights.into_iter().collect();
        assert!(distinct.len() >= 4, "bars moved as one block: {heights:?}");
    }

    #[test]
    fn processing_pulse_travels_along_the_dots() {
        let peak_at = |time_ms| {
            let heights = processing_bar_heights(time_ms, 3, 18);
            assert!(heights.iter().all(|h| (3..=18).contains(h)));
            (0..VOLUME_BAR_COUNT).max_by_key(|&i| heights[i]).unwrap()
        };
        assert!(peak_at(200) < peak_at(450));
        assert!(peak_at(450) < peak_at(700));
    }

    #[test]
    fn tray_icon_has_opaque_ring_pixels() {
        let px = tray_icon_rgba(TrayIconState::Idle, 16);
        let colored = px.chunks(4).filter(|p| p[3] > 0).count();
        assert!(colored > 20);
    }

    #[test]
    fn lerp_rgb_endpoints() {
        assert_eq!(lerp_rgb((0, 0, 0), (100, 200, 50), 0.0), (0, 0, 0));
        assert_eq!(lerp_rgb((0, 0, 0), (100, 200, 50), 1.0), (100, 200, 50));
    }

    #[test]
    fn scale_rgb_clamps_to_byte_max() {
        assert_eq!(scale_rgb((200, 200, 200), 2.0), (255, 255, 255));
    }
}
