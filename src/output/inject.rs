use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_V,
};

const MODIFIER_WAIT_MAX_MS: u64 = 300;
const MODIFIER_POLL_MS: u64 = 10;
const PASTE_CHORD_SETTLE_MS: u64 = 12;

#[derive(Debug, Error)]
pub enum InjectError {
    #[error("SendInput rejected input (UIPI or focus issue)")]
    Rejected,

    #[error("SendInput failed: {0}")]
    Win32(String),
}

pub fn inject_unicode(text: &str) -> Result<(), InjectError> {
    if text.is_empty() {
        return Ok(());
    }

    wait_for_modifiers_released(Duration::from_millis(MODIFIER_WAIT_MAX_MS));

    let inputs: Vec<INPUT> = text
        .chars()
        .flat_map(|ch| {
            [
                make_unicode_key(ch, KEYEVENTF_UNICODE),
                make_unicode_key(ch, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
            ]
        })
        .collect();

    send_inputs(&inputs)
}

/// Simulate Ctrl+V to paste from the clipboard into the focused control.
///
/// Waits briefly for physical hotkey modifiers (`Win`, `Ctrl`, `Shift`, `Alt`)
/// to be released so fast transcriptions or `Shift+Alt+Z` do not arrive as
/// `Win+Ctrl+V` or `Ctrl+Shift+Alt+V`.
pub fn inject_paste() -> Result<(), InjectError> {
    wait_for_modifiers_released(Duration::from_millis(MODIFIER_WAIT_MAX_MS));

    let ctrl_down = [make_vk_key(VK_LCONTROL, Default::default())];
    let v_tap = [
        make_vk_key(VK_V, Default::default()),
        make_vk_key(VK_V, KEYEVENTF_KEYUP),
    ];
    let ctrl_up = [make_vk_key(VK_LCONTROL, KEYEVENTF_KEYUP)];

    send_inputs(&ctrl_down)?;
    thread::sleep(Duration::from_millis(PASTE_CHORD_SETTLE_MS));
    let tap_res = send_inputs(&v_tap);
    thread::sleep(Duration::from_millis(PASTE_CHORD_SETTLE_MS));
    let up_res = send_inputs(&ctrl_up);

    tap_res.and(up_res)
}

fn wait_for_modifiers_released(max_wait: Duration) {
    const MODIFIERS: &[VIRTUAL_KEY] = &[
        VK_LWIN,
        VK_RWIN,
        VK_CONTROL,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_SHIFT,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_MENU,
        VK_LMENU,
        VK_RMENU,
    ];

    let start = Instant::now();
    while start.elapsed() < max_wait {
        let any_down = MODIFIERS
            .iter()
            .any(|&vk| unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 });
        if !any_down {
            return;
        }
        thread::sleep(Duration::from_millis(MODIFIER_POLL_MS));
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), InjectError> {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(InjectError::Rejected);
    }
    Ok(())
}

fn make_vk_key(
    vk: VIRTUAL_KEY,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS,
) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16 };
    INPUT {
        r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn make_unicode_key(
    ch: char,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS,
) -> INPUT {
    INPUT {
        r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(0),
                wScan: ch as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
