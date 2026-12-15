//! Key gesture → app events → state machine → transcript, the way the runtime
//! strings them together. Guards the app against getting stuck after a failed
//! dictation and against losing a dictation in either recording mode.

mod common;

use squeak::app::pipeline::transcribe_capture;
use squeak::app::{AppEvent, AppState, DeliveryTarget, StateMachine};
use squeak::asr::chunking::transcribe_chunked;
use squeak::asr::MockAsrEngine;
use squeak::hotkeys::gestures::{gesture_to_event, GestureFsm, GestureOutput};
use squeak::postprocess::{postprocess, PostProcessOptions};

/// The runtime's dictation loop without the microphone, model and clipboard.
struct Desk {
    keys: GestureFsm,
    state: StateMachine,
    engine: MockAsrEngine,
    /// What the microphone will have recorded when the next recording stops.
    next_capture: Vec<f32>,
    pasted: Vec<String>,
    failures: Vec<String>,
}

impl Desk {
    fn new(reply: &str) -> Self {
        Self {
            keys: GestureFsm::default(),
            state: StateMachine::new(),
            engine: MockAsrEngine::new(reply),
            next_capture: Vec::new(),
            pasted: Vec::new(),
            failures: Vec::new(),
        }
    }

    fn hold(&mut self, start_ms: u64, release_ms: u64, capture: Vec<f32>) {
        self.next_capture = capture;
        let gestures = self.keys.simulate_hold(start_ms, release_ms);
        self.run(gestures);
    }

    fn tap(&mut self, at_ms: u64) {
        let gestures = self.keys.simulate_tap(at_ms);
        self.run(gestures);
    }

    fn run(&mut self, gestures: Vec<GestureOutput>) {
        for event in gestures.into_iter().filter_map(gesture_to_event) {
            match event {
                // Microphone pre-roll; not a state change.
                AppEvent::ArmRecording | AppEvent::DisarmRecording => {}
                AppEvent::StopRecording => {
                    self.state.apply(AppEvent::StopRecording).unwrap();
                    self.process();
                }
                other => {
                    self.state.apply(other).unwrap();
                }
            }
        }
    }

    fn process(&mut self) {
        let engine = &mut self.engine;
        let result = transcribe_capture(
            std::mem::take(&mut self.next_capture),
            |speech| transcribe_chunked(engine, &speech),
            |raw| postprocess(raw, PostProcessOptions::default()),
        );
        match result {
            Ok(transcript) => {
                self.state
                    .apply(AppEvent::TranscriptReady {
                        text: transcript.text.clone(),
                        target: DeliveryTarget::InjectAtCaret,
                    })
                    .unwrap();
                self.pasted.push(transcript.text);
                self.state.apply(AppEvent::DeliveryComplete).unwrap();
            }
            Err(failure) => {
                self.state
                    .apply(AppEvent::ProcessingFailed {
                        message: failure.to_string(),
                    })
                    .unwrap();
                self.failures.push(failure.to_string());
                self.state.apply(AppEvent::DismissError).unwrap();
            }
        }
    }
}

#[test]
fn push_to_talk_pastes_a_faint_long_dictation() {
    let mut desk = Desk::new("the meeting moved to three");
    desk.hold(0, 15_600, common::faint_long_dictation());
    assert_eq!(desk.pasted, ["The meeting moved to three."]);
    assert_eq!(desk.state.state(), AppState::Idle);
}

#[test]
fn push_to_talk_pastes_a_short_dictation() {
    let mut desk = Desk::new("yes");
    desk.hold(0, 1_800, common::faint_short_dictation());
    assert_eq!(desk.pasted, ["Yes."]);
    assert_eq!(desk.state.state(), AppState::Idle);
}

#[test]
fn a_quick_tap_records_nothing() {
    let mut desk = Desk::new("never used");
    desk.tap(0);
    // Let the double-tap window lapse, then dictate normally.
    desk.hold(2_000, 4_000, common::faint_short_dictation());
    assert_eq!(desk.pasted.len(), 1);
    assert!(desk.failures.is_empty());
}

#[test]
fn hands_free_double_tap_records_until_the_next_double_tap() {
    let mut desk = Desk::new("hands free works");
    desk.tap(0);
    desk.tap(100);
    assert_eq!(desk.state.state(), AppState::RecordingHandsFree);

    // A long hold while hands-free is recording must not end the dictation.
    desk.hold(5_000, 6_000, Vec::new());
    assert_eq!(desk.state.state(), AppState::RecordingHandsFree);

    desk.next_capture = common::faint_dictation_of(40);
    desk.tap(40_000);
    desk.tap(40_100);
    assert_eq!(desk.pasted, ["Hands free works hands free works."]);
    assert_eq!(desk.state.state(), AppState::Idle);
}

#[test]
fn a_failed_dictation_does_not_block_the_next_one() {
    let mut desk = Desk::new("second try");
    desk.hold(0, 3_000, common::room_noise(3_000));
    assert!(desk.pasted.is_empty());
    assert_eq!(desk.failures.len(), 1);
    assert!(
        desk.failures[0].starts_with("no speech detected"),
        "{:?}",
        desk.failures
    );
    assert_eq!(desk.state.state(), AppState::Idle);

    desk.hold(10_000, 12_000, common::faint_short_dictation());
    assert_eq!(desk.pasted, ["Second try."]);
    assert_eq!(desk.state.state(), AppState::Idle);
}

#[test]
fn ten_dictations_in_a_row_all_paste() {
    let mut desk = Desk::new("again");
    for i in 0..10 {
        let start = i * 20_000;
        let capture = if i % 2 == 0 {
            common::faint_short_dictation()
        } else {
            common::faint_long_dictation()
        };
        desk.hold(start, start + 16_000, capture);
    }
    assert_eq!(desk.pasted.len(), 10);
    assert!(desk.failures.is_empty(), "{:?}", desk.failures);
}
