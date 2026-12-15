//! Primary-monitor recording/processing pill overlay (U9).

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::thread;

use crossbeam_channel::{Receiver, Sender};
use tracing::info;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateDIBSection, CreateRoundRectRgn, CreateSolidBrush,
    DeleteDC, DeleteObject, EndPaint, FillRect, GdiFlush, GetDC, GetMonitorInfoW, MonitorFromPoint,
    ReleaseDC, SelectClipRgn, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBRUSH, HRGN, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowRect, KillTimer, PostMessageW, RegisterClassW, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow,
    GWLP_USERDATA, HWND_TOPMOST, MSG, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_QUIT,
    WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::app::AppState;
use crate::audio::AudioLevelMeter;
use crate::overlay_grow::{
    animated_scale, display_width, recording_width_fraction, scaled_dimension, OVERLAY_HEIGHT,
    OVERLAY_WIDTH, PILL_CORNER, PILL_MIN_WIDTH,
};
use crate::overlay_raster::{apply_coverage_mask, pill_coverage_mask};
use crate::ui_visual::{
    lerp_rgb, overlay_phase_after, phase_display_scale, phase_uses_grow_animation, plasma_rgb,
    processing_bar_heights, ptt_hold_fraction, ui_phase, volume_bar_heights,
    volume_bar_heights_from_levels, UiPhase, FAILURE_FLASH_MS, VOLUME_BAR_COUNT, VOLUME_BAR_RGB,
};

const WM_APP_OVERLAY_CMD: u32 = WM_APP + 1;
static OVERLAY_HWND: AtomicIsize = AtomicIsize::new(0);

const LAYERED_BLEND: BLENDFUNCTION = BLENDFUNCTION {
    BlendOp: AC_SRC_OVER as u8,
    BlendFlags: 0,
    SourceConstantAlpha: 255,
    AlphaFormat: AC_SRC_ALPHA as u8,
};

const PILL_INSET: i32 = 5;
/// Gap above the taskbar within the monitor work area (Wispr Flow–style bottom dock).
const OVERLAY_BOTTOM_MARGIN: i32 = 16;
const ANIM_TIMER_ID: usize = 1;
const ANIM_MS: u32 = 33;
const PLASMA_STRIPS: i32 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayCommand {
    SetPhase(UiPhase),
    AsrReady,
    /// The dictation just ended without anything to paste.
    Failure,
}

struct OverlayWindowState {
    phase: UiPhase,
    meter: Arc<AudioLevelMeter>,
    anchor_center_x: i32,
    /// Bottom edge of the pill sits this many px above `rcWork.bottom`.
    anchor_bottom_y: i32,
    grow_start_ms: u64,
    asr_ready: bool,
    asr_ready_ms: Option<u64>,
    scale_from: f32,
    scale_to: f32,
    scale_start_ms: u64,
    current_width: i32,
    current_height: i32,
    /// Cached brushes/regions to reduce GDI overhead in the render loop.
    cached_shell_brushes: Vec<HBRUSH>,
    cached_gloss_brushes: Vec<HBRUSH>,
    cached_shade_brush: HBRUSH,
    cached_volume_bar_brush: HBRUSH,
    cached_inner_clip: HRGN,
    /// Cached plasma brushes — recreated at most every 100 ms (10 fps visual).
    cached_plasma_brushes: Vec<HBRUSH>,
    last_plasma_update: u64,
    /// Cached per-pixel coverage mask (keyed by width/height).
    cached_coverage: Option<Vec<u8>>,
    cached_coverage_size: (i32, i32),
    /// Reusable layered bitmap (DIB section + DC) — avoids allocation on every frame.
    cached_layer: Option<LayeredBitmap>,
    cached_layer_size: (i32, i32),
    /// Skip repaint when visual state is unchanged between timer ticks.
    last_paint_fp: Option<OverlayPaintFp>,
    /// Track whether the animation timer is currently armed (off when hidden).
    timer_active: bool,
    /// Last observed audio callback sequence number, for stale-level decay.
    last_meter_seq: u64,
    stale_meter_ticks: u32,
    /// Tick count at which a failure flash ends and the pill hides itself.
    failure_until_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OverlayPaintFp {
    phase: UiPhase,
    width: i32,
    height: i32,
    plasma_bucket: u64,
    bars: [i32; VOLUME_BAR_COUNT],
    ptt_milli: u16,
}

fn overlay_paint_fp(state: &OverlayWindowState, now: u64) -> OverlayPaintFp {
    let bars = meter_bar_heights(state, now);
    let ptt_milli = if state.phase == UiPhase::Armed {
        (ptt_hold_fraction(state.grow_start_ms, now) * 1000.0).round() as u16
    } else {
        0
    };
    let plasma_bucket = if state.phase != UiPhase::Hidden {
        now / 100
    } else {
        0
    };
    OverlayPaintFp {
        phase: state.phase,
        width: state.current_width,
        height: state.current_height,
        plasma_bucket,
        bars,
        ptt_milli,
    }
}

/// Level-meter dot size and tallest bar (px) for a pill of `pill_height`.
fn meter_bar_metrics(pill_height: i32) -> (i32, i32) {
    let inner_h = pill_height - 2 * pill_inset_for_height(pill_height);
    let dot = (inner_h / 8).clamp(2, 4);
    (dot, (inner_h - 8).max(dot))
}

/// Current height of every level-meter bar: live scrolling speech history while
/// recording, a travelling pulse while transcribing, resting dots otherwise.
fn meter_bar_heights(state: &OverlayWindowState, now_ms: u64) -> [i32; VOLUME_BAR_COUNT] {
    let (dot, max_height) = meter_bar_metrics(state.current_height);
    match state.phase {
        UiPhase::RecordingPtt | UiPhase::RecordingHandsFree => {
            let history = state.meter.history_levels();
            let live_max = state.meter.bar_levels().into_iter().fold(0.0, f32::max);
            // If history hasn't accumulated its first 30 ms hop yet, show live bars immediately.
            if history.iter().any(|&v| v > 0.001) {
                let mut combined = history;
                combined[VOLUME_BAR_COUNT - 1] = combined[VOLUME_BAR_COUNT - 1].max(live_max);
                volume_bar_heights_from_levels(combined, now_ms, dot, max_height)
            } else {
                volume_bar_heights(live_max, now_ms, dot, max_height)
            }
        }
        UiPhase::Processing => processing_bar_heights(now_ms, dot, max_height),
        UiPhase::Hidden | UiPhase::Armed | UiPhase::Failed => [dot; VOLUME_BAR_COUNT],
    }
}

pub fn spawn(
    cmd_rx: Receiver<OverlayCommand>,
    running: Arc<AtomicBool>,
    meter: Arc<AudioLevelMeter>,
) -> Result<(), Box<dyn std::error::Error>> {
    thread::Builder::new()
        .name("squeak-overlay".into())
        .spawn(move || {
            if let Err(err) = unsafe { run_overlay(cmd_rx, running, meter) } {
                tracing::error!("overlay thread failed: {err}");
                eprintln!("Squeak overlay failed: {err}");
            }
        })?;
    Ok(())
}

pub fn sync(tx: &Sender<OverlayCommand>, app: AppState, mic_armed: bool) {
    set_phase(tx, ui_phase(app, mic_armed));
}

/// Push overlay phase directly (e.g. show pill as soon as Win+Ctrl is pressed).
pub fn set_phase(tx: &Sender<OverlayCommand>, phase: UiPhase) {
    let _ = tx.send(OverlayCommand::SetPhase(phase));
    wake_overlay();
}

/// ASR finished loading — complete the horizontal grow-in animation.
/// Turn the pill red for a moment: the dictation produced nothing to paste.
pub fn flash_failure(tx: &Sender<OverlayCommand>) {
    let _ = tx.send(OverlayCommand::Failure);
    wake_overlay();
}

pub fn signal_asr_ready(tx: &Sender<OverlayCommand>) {
    let _ = tx.send(OverlayCommand::AsrReady);
    wake_overlay();
}

/// Wake the blocking overlay message loop so it exits cleanly on shutdown.
pub fn shutdown() {
    let raw = OVERLAY_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn wake_overlay() {
    let raw = OVERLAY_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(raw as *mut _),
                WM_APP_OVERLAY_CMD,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

unsafe fn run_overlay(
    cmd_rx: Receiver<OverlayCommand>,
    running: Arc<AtomicBool>,
    meter: Arc<AudioLevelMeter>,
) -> Result<(), Box<dyn std::error::Error>> {
    let class_name: Vec<u16> = "SqueakOverlay\0".encode_utf16().collect();
    let wc = WNDCLASSW {
        lpfnWndProc: Some(overlay_wnd_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    RegisterClassW(&wc);

    let (anchor_center_x, anchor_bottom_y) = primary_monitor_anchor();
    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        PCWSTR(class_name.as_ptr()),
        PCWSTR::null(),
        WS_POPUP,
        anchor_center_x - PILL_MIN_WIDTH / 2,
        anchor_bottom_y - OVERLAY_HEIGHT,
        PILL_MIN_WIDTH,
        OVERLAY_HEIGHT,
        HWND::default(),
        None,
        None,
        None,
    )?;

    let state = Box::new(OverlayWindowState {
        phase: UiPhase::Hidden,
        meter,
        anchor_center_x,
        anchor_bottom_y,
        grow_start_ms: 0,
        asr_ready: false,
        asr_ready_ms: None,
        scale_from: 1.0,
        scale_to: 1.0,
        scale_start_ms: 0,
        current_width: PILL_MIN_WIDTH,
        current_height: OVERLAY_HEIGHT,
        cached_shell_brushes: Vec::new(),
        cached_gloss_brushes: Vec::new(),
        cached_shade_brush: HBRUSH::default(),
        cached_volume_bar_brush: HBRUSH::default(),
        cached_inner_clip: HRGN::default(),
        cached_plasma_brushes: Vec::new(),
        last_plasma_update: 0,
        cached_coverage: None,
        cached_coverage_size: (0, 0),
        cached_layer: None,
        cached_layer_size: (0, 0),
        last_paint_fp: None,
        timer_active: false,
        last_meter_seq: 0,
        stale_meter_ticks: 0,
        failure_until_ms: 0,
    });
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
    OVERLAY_HWND.store(hwnd.0 as isize, Ordering::Release);

    let _ = ShowWindow(hwnd, SW_HIDE);

    info!("Recording overlay ready");
    eprintln!("When you dictate, a pill indicator appears at the bottom center of your screen.");

    // Drain any commands queued before OVERLAY_HWND was published.
    drain_overlay_commands(hwnd, &cmd_rx);

    let mut msg = MSG::default();
    while running.load(Ordering::Relaxed) && GetMessageW(&mut msg, None, 0, 0).into() {
        if msg.message == WM_APP_OVERLAY_CMD {
            drain_overlay_commands(hwnd, &cmd_rx);
            continue;
        }
        if msg.message == WM_DESTROY {
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    OVERLAY_HWND.store(0, Ordering::Release);
    free_overlay_state(hwnd);
    Ok(())
}

unsafe fn drain_overlay_commands(hwnd: HWND, cmd_rx: &Receiver<OverlayCommand>) {
    for cmd in cmd_rx.try_iter() {
        match cmd {
            OverlayCommand::SetPhase(phase) => apply_overlay_phase(hwnd, phase),
            OverlayCommand::AsrReady => apply_asr_ready(hwnd),
            OverlayCommand::Failure => {
                if let Some(state) = overlay_state_mut(hwnd) {
                    state.failure_until_ms = GetTickCount64() + FAILURE_FLASH_MS;
                }
                apply_overlay_phase(hwnd, UiPhase::Failed);
            }
        }
    }
}

fn pill_corner_for_size(width: i32, height: i32) -> i32 {
    PILL_CORNER.min(width.max(1)).min(height.max(1))
}

fn base_pill_width(state: &OverlayWindowState, now_ms: u64) -> i32 {
    match state.phase {
        UiPhase::Hidden => PILL_MIN_WIDTH,
        UiPhase::Processing | UiPhase::Failed => OVERLAY_WIDTH,
        UiPhase::Armed | UiPhase::RecordingPtt | UiPhase::RecordingHandsFree => {
            let allow_full_grow = !matches!(state.phase, UiPhase::Armed);
            let frac = recording_width_fraction(
                state.grow_start_ms,
                now_ms,
                state.asr_ready,
                state.asr_ready_ms,
                allow_full_grow,
            );
            display_width(frac)
        }
    }
}

fn current_display_scale(state: &OverlayWindowState, now_ms: u64) -> f32 {
    animated_scale(
        state.scale_from,
        state.scale_to,
        state.scale_start_ms,
        now_ms,
    )
}

fn scale_animation_active(state: &OverlayWindowState, now_ms: u64) -> bool {
    state.scale_start_ms != 0 && current_display_scale(state, now_ms) != state.scale_to
}

fn begin_scale_transition(state: &mut OverlayWindowState, target: f32, now_ms: u64) {
    let current = current_display_scale(state, now_ms);
    if (current - target).abs() < f32::EPSILON {
        state.scale_from = target;
        state.scale_to = target;
        state.scale_start_ms = 0;
        return;
    }
    state.scale_from = current;
    state.scale_to = target;
    state.scale_start_ms = now_ms;
}

unsafe fn update_pill_geometry(hwnd: HWND, state: &mut OverlayWindowState) {
    if state.phase == UiPhase::Hidden {
        return;
    }

    let now = GetTickCount64();
    let scale = current_display_scale(state, now);
    let base_w = base_pill_width(state, now);
    let width = scaled_dimension(base_w, scale).max(scaled_dimension(PILL_MIN_WIDTH, scale));
    let height = scaled_dimension(OVERLAY_HEIGHT, scale).max(8);

    if width != state.current_width || height != state.current_height {
        state.current_width = width;
        state.current_height = height;

        // Invalidate cached region on resize
        if !state.cached_inner_clip.is_invalid() {
            let _ = DeleteObject(state.cached_inner_clip);
            state.cached_inner_clip = HRGN::default();
        }

        let x = state.anchor_center_x - width / 2;
        let y = state.anchor_bottom_y - height;
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        present_layered_overlay(hwnd, state);
    }
}

unsafe fn reset_recording_grow(state: &mut OverlayWindowState) {
    state.grow_start_ms = GetTickCount64();
    state.asr_ready = false;
    state.asr_ready_ms = None;
    state.current_width = PILL_MIN_WIDTH;
}

unsafe fn apply_overlay_phase(hwnd: HWND, phase: UiPhase) {
    let Some(state) = overlay_state_mut(hwnd) else {
        return;
    };
    let now = GetTickCount64();
    let phase = overlay_phase_after(state.phase, phase, now, state.failure_until_ms);
    if state.phase == phase {
        return;
    }
    let prev = state.phase;
    state.phase = phase;
    // The interior colour depends on the phase: repaint it now, not at the
    // next 100 ms refresh.
    state.last_plasma_update = 0;
    begin_scale_transition(state, phase_display_scale(phase), now);

    match phase {
        UiPhase::Hidden => {
            state.last_paint_fp = None;
            state.stale_meter_ticks = 0;
            if state.timer_active {
                let _ = KillTimer(hwnd, ANIM_TIMER_ID);
                state.timer_active = false;
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        UiPhase::Armed
        | UiPhase::RecordingPtt
        | UiPhase::RecordingHandsFree
        | UiPhase::Processing
        | UiPhase::Failed => {
            if prev == UiPhase::Hidden && phase_uses_grow_animation(phase) {
                reset_recording_grow(state);
            }
            if !state.timer_active && SetTimer(hwnd, ANIM_TIMER_ID, ANIM_MS, None) != 0 {
                state.timer_active = true;
            }
            state.last_meter_seq = state.meter.update_seq();
            state.stale_meter_ticks = 0;
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            update_pill_geometry(hwnd, state);
            present_layered_overlay(hwnd, state);
        }
    }
}

unsafe fn apply_asr_ready(hwnd: HWND) {
    let Some(state) = overlay_state_mut(hwnd) else {
        return;
    };
    if !phase_uses_grow_animation(state.phase) || state.asr_ready {
        return;
    }
    state.asr_ready = true;
    state.asr_ready_ms = Some(GetTickCount64());
    update_pill_geometry(hwnd, state);
    present_layered_overlay(hwnd, state);
}

unsafe fn primary_monitor_anchor() -> (i32, i32) {
    let pt = POINT { x: 0, y: 0 };
    let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(monitor, &mut info).0 != 0 {
        let work = info.rcWork;
        let center_x = work.left + (work.right - work.left) / 2;
        let bottom_y = work.bottom - OVERLAY_BOTTOM_MARGIN;
        return (center_x, bottom_y);
    }

    let screen_w = GetSystemMetrics(SM_CXSCREEN);
    let screen_h = GetSystemMetrics(SM_CYSCREEN);
    (screen_w / 2, screen_h - OVERLAY_BOTTOM_MARGIN)
}

unsafe fn overlay_state_mut(hwnd: HWND) -> Option<&'static mut OverlayWindowState> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayWindowState;
    if ptr.is_null() {
        None
    } else {
        Some(&mut *ptr)
    }
}

unsafe fn free_overlay_state(hwnd: HWND) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayWindowState;
    if !ptr.is_null() {
        let mut state = Box::from_raw(ptr);
        for brush in state.cached_shell_brushes.drain(..) {
            let _ = DeleteObject(brush);
        }
        for brush in state.cached_gloss_brushes.drain(..) {
            let _ = DeleteObject(brush);
        }
        for brush in state.cached_plasma_brushes.drain(..) {
            if !brush.is_invalid() {
                let _ = DeleteObject(brush);
            }
        }
        if !state.cached_shade_brush.is_invalid() {
            let _ = DeleteObject(state.cached_shade_brush);
        }
        if !state.cached_volume_bar_brush.is_invalid() {
            let _ = DeleteObject(state.cached_volume_bar_brush);
        }
        if !state.cached_inner_clip.is_invalid() {
            let _ = DeleteObject(state.cached_inner_clip);
        }
        // Drop cached layer (will run its Drop impl)
        state.cached_layer = None;
        state.cached_coverage = None;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            if let Some(state) = overlay_state_mut(hwnd) {
                present_layered_overlay(hwnd, state);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == ANIM_TIMER_ID => {
            let now = GetTickCount64();
            let flash_over = overlay_state_mut(hwnd).is_some_and(|state| {
                state.phase == UiPhase::Failed && now >= state.failure_until_ms
            });
            if flash_over {
                apply_overlay_phase(hwnd, UiPhase::Hidden);
            }
            if let Some(state) = overlay_state_mut(hwnd) {
                if matches!(
                    state.phase,
                    UiPhase::RecordingPtt | UiPhase::RecordingHandsFree
                ) {
                    let seq = state.meter.update_seq();
                    if seq == state.last_meter_seq {
                        state.stale_meter_ticks = state.stale_meter_ticks.saturating_add(1);
                        if state.stale_meter_ticks >= 3 {
                            state.meter.decay_stale();
                        }
                    } else {
                        state.last_meter_seq = seq;
                        state.stale_meter_ticks = 0;
                    }
                }
                if phase_uses_grow_animation(state.phase) || scale_animation_active(state, now) {
                    update_pill_geometry(hwnd, state);
                }
                if state.phase != UiPhase::Hidden {
                    let fp = overlay_paint_fp(state, now);
                    if state.last_paint_fp != Some(fp) {
                        present_layered_overlay(hwnd, state);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            free_overlay_state(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct LayeredBitmap {
    screen_dc: windows::Win32::Graphics::Gdi::HDC,
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    old_bitmap: windows::Win32::Graphics::Gdi::HGDIOBJ,
    dib: windows::Win32::Graphics::Gdi::HBITMAP,
    bits: *mut std::ffi::c_void,
    byte_len: usize,
}

impl Drop for LayeredBitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_bitmap);
            let _ = DeleteObject(self.dib);
            let _ = DeleteDC(self.mem_dc);
            let _ = ReleaseDC(HWND::default(), self.screen_dc);
        }
    }
}

unsafe fn present_layered_overlay(hwnd: HWND, state: &mut OverlayWindowState) {
    if state.phase == UiPhase::Hidden {
        return;
    }
    let (width, height) = (state.current_width, state.current_height);
    if width <= 0 || height <= 0 {
        return;
    }

    // Reuse or create the layered bitmap (DIB section + DC) to avoid per-frame allocation.
    let need_new_layer = state.cached_layer.is_none() || state.cached_layer_size != (width, height);
    if need_new_layer {
        // Clean up old layer
        state.cached_layer = None;

        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return;
        }

        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) => bitmap,
            Err(_) => {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return;
            }
        };

        let byte_len = (width * height * 4) as usize;
        let layer = LayeredBitmap {
            screen_dc,
            mem_dc,
            old_bitmap: SelectObject(mem_dc, dib),
            dib,
            bits,
            byte_len,
        };
        state.cached_layer = Some(layer);
        state.cached_layer_size = (width, height);
    }

    let (mem_dc, bits, byte_len) = {
        let layer = state.cached_layer.as_ref().unwrap();
        (layer.mem_dc, layer.bits, layer.byte_len)
    };

    if !bits.is_null() {
        std::ptr::write_bytes(bits.cast::<u8>(), 0, byte_len);
    }

    paint_overlay(state, mem_dc, width, height);
    let _ = GdiFlush();

    if state.cached_coverage.is_none() || state.cached_coverage_size != (width, height) {
        state.cached_coverage = Some(pill_coverage_mask(width, height));
        state.cached_coverage_size = (width, height);
    }

    if !bits.is_null() {
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), byte_len);
        apply_coverage_mask(
            pixels,
            state.cached_coverage.as_ref().unwrap(),
            width,
            height,
        );
    }

    let mut window_rect = RECT::default();
    if GetWindowRect(hwnd, &mut window_rect).is_err() {
        return;
    }

    let _ = UpdateLayeredWindow(
        hwnd,
        None,
        Some(&POINT {
            x: window_rect.left,
            y: window_rect.top,
        }),
        Some(&SIZE {
            cx: width,
            cy: height,
        }),
        mem_dc,
        Some(&POINT { x: 0, y: 0 }),
        COLORREF(0),
        Some(&LAYERED_BLEND),
        ULW_ALPHA,
    );

    let now = GetTickCount64();
    state.last_paint_fp = Some(overlay_paint_fp(state, now));
}

fn pill_inset_for_height(height: i32) -> i32 {
    let inset = (PILL_INSET as f32 * (height as f32 / OVERLAY_HEIGHT as f32)).round() as i32;
    inset.clamp(2, height / 3)
}

fn inner_pill_geometry(width: i32, height: i32) -> (RECT, i32) {
    let inset = pill_inset_for_height(height);
    let inner = RECT {
        left: inset,
        top: inset,
        right: width - inset,
        bottom: height - inset,
    };
    let inner_r = (pill_corner_for_size(width, height) - inset).max(4);
    (inner, inner_r)
}

unsafe fn paint_overlay(
    state: &mut OverlayWindowState,
    hdc: windows::Win32::Graphics::Gdi::HDC,
    width: i32,
    height: i32,
) {
    use windows::Win32::Foundation::RECT;

    if state.phase == UiPhase::Hidden {
        return;
    }

    let now_ms = GetTickCount64();
    let tick_s = now_ms as f64 / 1000.0;
    let (inner, inner_r) = inner_pill_geometry(width, height);

    // Convex dome: lighter crown, darker base. Silhouette AA is applied after paint.
    const SHELL_BANDS: i32 = 10;
    if state.cached_shell_brushes.is_empty() {
        for band in 0..SHELL_BANDS {
            let t = band as f32 / (SHELL_BANDS - 1) as f32;
            let (r, g, b) = lerp_rgb((8, 0, 14), (72, 18, 88), 1.0 - t);
            state
                .cached_shell_brushes
                .push(CreateSolidBrush(colorref(r, g, b)));
        }
    }

    let band_h = (height + SHELL_BANDS - 1) / SHELL_BANDS;
    for (band, &brush) in state.cached_shell_brushes.iter().enumerate() {
        let y0 = band as i32 * band_h;
        let y1 = (y0 + band_h).min(height);
        let strip = RECT {
            left: 0,
            top: y0,
            right: width,
            bottom: y1,
        };
        let _ = FillRect(hdc, &strip, brush);
    }

    if state.cached_inner_clip.is_invalid() {
        state.cached_inner_clip = CreateRoundRectRgn(
            inner.left,
            inner.top,
            inner.right,
            inner.bottom,
            inner_r,
            inner_r,
        );
    }
    let _ = SelectClipRgn(hdc, state.cached_inner_clip);

    // Plasma brushes: update at most every 100 ms (10 fps) instead of every frame.
    const PLASMA_UPDATE_MS: u64 = 100;
    let need_plasma_update = state.cached_plasma_brushes.is_empty()
        || now_ms.saturating_sub(state.last_plasma_update) >= PLASMA_UPDATE_MS;
    if need_plasma_update {
        // Clean up old brushes
        for &brush in &state.cached_plasma_brushes {
            if !brush.is_invalid() {
                let _ = DeleteObject(brush);
            }
        }
        state.cached_plasma_brushes.clear();

        for i in 0..PLASMA_STRIPS {
            let x_norm = (i as f32 + 0.5) / PLASMA_STRIPS as f32;
            let (r, g, b) = plasma_rgb(x_norm, 0.5, tick_s as f32, state.phase);
            state
                .cached_plasma_brushes
                .push(CreateSolidBrush(colorref(r, g, b)));
        }
        state.last_plasma_update = now_ms;
    }

    let inner_w = inner.right - inner.left;
    let strip_w = (inner_w + PLASMA_STRIPS - 1) / PLASMA_STRIPS;
    for i in 0..PLASMA_STRIPS {
        let x0 = inner.left + i * strip_w;
        let x1 = (x0 + strip_w).min(inner.right);
        let brush = state.cached_plasma_brushes[i as usize];
        let strip = RECT {
            left: x0,
            top: inner.top,
            right: x1,
            bottom: inner.bottom,
        };
        let _ = FillRect(hdc, &strip, brush);
    }

    // Subtle top gloss (3D dome highlight) + bottom ambient shade. The gloss is
    // lavender, so it is left off the red failure pill.
    if state.phase != UiPhase::Failed {
        paint_gloss(hdc, inner, state);
    }

    let shade_h = 3;
    if state.cached_shade_brush.is_invalid() {
        state.cached_shade_brush = CreateSolidBrush(colorref(12, 0, 18));
    }
    let _ = FillRect(
        hdc,
        &RECT {
            left: inner.left,
            top: inner.bottom - shade_h,
            right: inner.right,
            bottom: inner.bottom,
        },
        state.cached_shade_brush,
    );

    if state.phase == UiPhase::Armed {
        paint_ptt_hold_bar(hdc, inner, state.grow_start_ms);
    } else {
        paint_volume_bars(hdc, inner, state);
    }

    let _ = SelectClipRgn(hdc, HRGN::default());
}

/// Bottom-edge fill showing Win+Ctrl hold progress toward PTT (armed only).
unsafe fn paint_ptt_hold_bar(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    inner: windows::Win32::Foundation::RECT,
    arm_start_ms: u64,
) {
    use windows::Win32::Foundation::RECT;

    let frac = ptt_hold_fraction(arm_start_ms, GetTickCount64());
    let inner_w = inner.right - inner.left;
    let fill_w = ((inner_w as f32 - 4.0) * frac).max(0.0) as i32;
    if fill_w <= 0 {
        return;
    }
    let bar_h = 3;
    let (r, g, b) = lerp_rgb((168, 98, 178), (210, 120, 185), frac);
    let brush = CreateSolidBrush(colorref(r, g, b));
    let bar = RECT {
        left: inner.left + 2,
        top: inner.bottom - bar_h - 1,
        right: inner.left + 2 + fill_w,
        bottom: inner.bottom - 1,
    };
    let _ = FillRect(hdc, &bar, brush);
    let _ = DeleteObject(brush);
}

/// Soft crown highlight — tapered width follows the pill curve.
unsafe fn paint_gloss(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    inner: windows::Win32::Foundation::RECT,
    state: &mut OverlayWindowState,
) {
    use windows::Win32::Foundation::RECT;

    const GLOSS_ROWS: i32 = 4;
    if state.cached_gloss_brushes.is_empty() {
        for row in 0..GLOSS_ROWS {
            let t = row as f32 / (GLOSS_ROWS - 1) as f32;
            let (r, g, b) = lerp_rgb((168, 98, 178), (105, 42, 118), t);
            state
                .cached_gloss_brushes
                .push(CreateSolidBrush(colorref(r, g, b)));
        }
    }

    let row_h = 1.max((inner.bottom - inner.top) / 12);
    let inner_w = inner.right - inner.left;

    for (row, &brush) in state.cached_gloss_brushes.iter().enumerate() {
        let row = row as i32;
        // Narrower at the top row to suggest a curved reflective surface.
        let side_inset = (4 + row * 5).min(inner_w / 3);
        let band = RECT {
            left: inner.left + side_inset,
            top: inner.top + row * row_h,
            right: inner.right - side_inset,
            bottom: inner.top + (row + 1) * row_h,
        };
        let _ = FillRect(hdc, &band, brush);
    }
}

/// Level meter: a centred row of dots that stretch into bars with the voice.
unsafe fn paint_volume_bars(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    inner: windows::Win32::Foundation::RECT,
    state: &mut OverlayWindowState,
) {
    use windows::Win32::Foundation::RECT;

    if state.cached_volume_bar_brush.is_invalid() {
        let (r, g, b) = VOLUME_BAR_RGB;
        state.cached_volume_bar_brush = CreateSolidBrush(colorref(r, g, b));
    }

    let (dot, _) = meter_bar_metrics(state.current_height);
    let gap = dot + 1;
    let bar_count = VOLUME_BAR_COUNT as i32;
    let total_w = dot * bar_count + gap * (bar_count - 1);
    let start_x = inner.left + (inner.right - inner.left - total_w) / 2;
    let center_y = (inner.top + inner.bottom) / 2;

    let heights = meter_bar_heights(state, GetTickCount64());
    for (i, height) in heights.into_iter().enumerate() {
        let x = start_x + i as i32 * (dot + gap);
        let top = center_y - height / 2;
        let bar = RECT {
            left: x,
            top,
            right: x + dot,
            bottom: top + height,
        };
        let _ = FillRect(hdc, &bar, state.cached_volume_bar_brush);
    }
}

fn colorref(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}
