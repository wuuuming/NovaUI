//! Win32 host: one window with a custom title bar (the client area covers the whole window; DWM
//! keeps the shadow and snap), per-monitor DPI v2, a message pump that blocks when there is no
//! work, frame pacing on the swap chain's latency object, input translation, IME placement,
//! drag-and-drop, file dialogs and a cross-thread waker.

use super::{App, Options, OverlayOptions};
use crate::app::{NcHit, Ui};
use crate::input::{Input, Mods, MouseButton};
use crate::render::primitive::Backend;
use crate::runner::{self, Pacer};
use crate::style::Cursor;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::Controls::{
    SetWindowFeedbackSetting, FEEDBACK_TOUCH_CONTACTVISUALIZATION, FEEDBACK_TOUCH_DOUBLETAP,
    FEEDBACK_TOUCH_PRESSANDHOLD, FEEDBACK_TOUCH_RIGHTTAP, FEEDBACK_TOUCH_TAP,
};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::Ime::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::Pointer::{
    GetPointerInfo, GetPointerInfoHistory, GetPointerType, SkipPointerFrameMessages, POINTER_FLAG_CANCELED,
    POINTER_INFO,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[cfg(test)]
#[path = "win32_capture_tests.rs"]
mod capture_tests;
#[path = "win32_overlay.rs"]
mod overlay;
#[path = "win32_vblank.rs"]
pub(super) mod vblank;
#[path = "window_state.rs"]
mod window_state;
use window_state::{SizeUpdate, WindowState};

pub const WM_APP_WAKE: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_NCMOUSELEAVE: u32 = 0x02A2;

/// Wakes the host's loop from any thread. The app's own wakers (`Ui::waker`) call it.
#[derive(Clone)]
pub(crate) struct HostWake {
    hwnd: Arc<AtomicIsize>,
    pending: Arc<AtomicBool>,
}

impl HostWake {
    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let h = self.hwnd.load(Ordering::Acquire);
            if h != 0 {
                // SAFETY: a handle and plain values; PostMessageW is callable from any thread
                // and fails (ignored) on a window that is gone.
                unsafe {
                    let _ = PostMessageW(HWND(h as _), WM_APP_WAKE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

thread_local! {
    /// Minimum window client size, kept separate so sibling overlay code can set it directly.
    static MIN_SIZE: RefCell<(i32, i32)> = const { RefCell::new((320, 200)) };
    /// Pending window messages, kept separate so sibling capture tests can inspect/clear them.
    static QUEUE: RefCell<Vec<Msg>> = const { RefCell::new(Vec::new()) };
}

/// Per-thread window state: each window runs on a thread of its own (an overlay beside the main
/// window), and its procedure reads only its own.
struct WindowContext {
    /// The running app. The main loop and the window procedure both step it: during Win32's
    /// modal size/move loop only the window procedure runs, so it renders from WM_SIZE itself.
    /// Taken out across `Runner::step` so re-entrant messages never trip `RefCell` borrows.
    runner: Option<Runner>,
    releasing_capture: bool,
    /// Host start Instant paired with its QPC counter and QPC frequency (`pointer_time`).
    clock: Option<(Instant, i64, f64)>,
    /// The refresh thread while the modal size/move loop runs (`vblank`).
    vblank: Option<vblank::Vblank>,
    /// Inside Win32's modal size/move loop.
    in_sizemove: bool,
    /// The window is fullscreen (borderless over its monitor): no frame inset, no resize border.
    fullscreen: bool,
    /// The pointer's leaving is tracked (`TrackMouseEvent`), over the client and the caption.
    tracking: bool,
    nc_tracking: bool,
    /// High UTF-16 surrogate saved between paired `WM_CHAR` messages.
    high_surrogate: u16,
    cursor: Cursor,
    /// The window's UI Automation adapter and its activation handler: `wndproc` answers
    /// `WM_GETOBJECT` with them, the turn sends updates through them (`UiaAccess`).
    access: Option<(accesskit_windows::Adapter, crate::access::Handler)>,
    /// The window trimmed as it went down (`Msg::Size`); the loop measures its settled level.
    minimize_trimmed: bool,
}

impl WindowContext {
    const fn new() -> Self {
        Self {
            runner: None,
            releasing_capture: false,
            clock: None,
            vblank: None,
            in_sizemove: false,
            fullscreen: false,
            tracking: false,
            nc_tracking: false,
            high_surrogate: 0,
            cursor: Cursor::Arrow,
            access: None,
            minimize_trimmed: false,
        }
    }
}

thread_local! {
    static CTX: RefCell<WindowContext> = const { RefCell::new(WindowContext::new()) };
}

enum Msg {
    In(Input),
    Size(i32, i32, u32),
    Dpi,
    DisplayChanged,
    Paint,
    /// The modal size/move loop ended.
    SizeMoveEnd,
    /// The window moved.
    Moved,
    Wake,
    Quit,
}

fn push(m: Msg) {
    QUEUE.with(|q| q.borrow_mut().push(m));
}

fn queued() -> bool {
    QUEUE.with(|q| !q.borrow().is_empty())
}

/// Steps the app now, unless a step is already running (a message sent from inside it): then the
/// message stays queued for the running step's loop.
fn step_now() {
    struct Restore(Option<Runner>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(r) = self.0.take() {
                CTX.with(|c| {
                    let mut g = c.borrow_mut();
                    if g.runner.is_none() {
                        g.runner = Some(r);
                    }
                });
            }
        }
    }
    let runner = CTX.with(|c| c.try_borrow_mut().ok()?.runner.take());
    let mut guard = Restore(runner);
    if let Some(r) = guard.0.as_mut() {
        r.step();
    }
}

/// The window's system menu at screen `(x, y)`, its items enabled for the window's state, and
/// the chosen command carried out as Windows' own menu would.
fn show_system_menu(hwnd: HWND, x: i32, y: i32) {
    // SAFETY: handles and plain values on the window's thread; the system menu is the window's
    // own (not destroyed by us), and TrackPopupMenu takes no rectangle (None).
    unsafe {
        let menu = GetSystemMenu(hwnd, false);
        if menu.is_invalid() {
            return;
        }
        let (max, min) = (is_zoomed(hwnd), is_iconic(hwnd));
        let on = |b: bool| if b { MF_ENABLED } else { MF_GRAYED };
        for (item, enabled) in [
            (SC_RESTORE, max || min),
            (SC_MOVE, !max),
            (SC_SIZE, !max),
            (SC_MINIMIZE, !min),
            (SC_MAXIMIZE, !max),
            (SC_CLOSE, true),
        ] {
            let _ = EnableMenuItem(menu, item, MF_BYCOMMAND | on(enabled));
        }
        let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_TOPALIGN;
        let cmd = TrackPopupMenu(menu, flags, x, y, 0, hwnd, None);
        if cmd.0 != 0 {
            let _ = PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(cmd.0 as usize), LPARAM(0));
        }
    }
}

/// Turns off what Windows draws and does for a touch on `hwnd` by itself (the contact's circle,
/// the tap's and the double tap's marks, the press-and-hold ring and its secondary press): `Ui`
/// follows the contact and makes of it what it is (`touch.rs`).
pub(super) fn disable_touch_feedback(hwnd: HWND) {
    let off = FALSE;
    let sz = std::mem::size_of::<BOOL>() as u32;
    for fb in [
        FEEDBACK_TOUCH_CONTACTVISUALIZATION,
        FEEDBACK_TOUCH_TAP,
        FEEDBACK_TOUCH_DOUBLETAP,
        FEEDBACK_TOUCH_PRESSANDHOLD,
        FEEDBACK_TOUCH_RIGHTTAP,
    ] {
        // SAFETY: `hwnd` is our window on this thread and `off` is a live 4-byte `BOOL`.
        unsafe {
            let _ = SetWindowFeedbackSetting(hwnd, fb, 0, sz, Some(&off as *const BOOL as *const _));
        }
    }
}

fn init_clock(t0: Instant) {
    let (mut qpc, mut freq) = (0i64, 0i64);
    // SAFETY: live stack `i64`s written by the kernel's QPC queries.
    unsafe {
        let _ = QueryPerformanceCounter(&mut qpc);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    CTX.with(|c| c.borrow_mut().clock = Some((t0, qpc, freq.max(1) as f64)));
}

fn is_touch_pointer(pointer_id: u32) -> bool {
    let mut ty = POINTER_INPUT_TYPE::default();
    // SAFETY: `ty` is a live local written by `GetPointerType`.
    unsafe { GetPointerType(pointer_id, &mut ty) }.is_ok() && ty == PT_TOUCH
}

fn pointer_client_xy(hwnd: HWND, pi: &POINTER_INFO) -> (f32, f32) {
    let raw = pi.ptPixelLocationRaw;
    let mut pt = if raw.x != 0 || raw.y != 0 || (pi.ptPixelLocation.x == 0 && pi.ptPixelLocation.y == 0) {
        raw
    } else {
        pi.ptPixelLocation
    };
    // SAFETY: `hwnd` is this window and `pt` is a live local POINT.
    let _ = unsafe { ScreenToClient(hwnd, &mut pt) };
    (pt.x as f32, pt.y as f32)
}

fn pointer_time(pi: &POINTER_INFO) -> f64 {
    CTX.with(|c| match c.borrow().clock {
        Some((_, qpc0, freq)) if pi.PerformanceCount != 0 && freq > 0.0 => {
            (pi.PerformanceCount as i64 - qpc0).max(0) as f64 / freq
        }
        Some((t0, ..)) => t0.elapsed().as_secs_f64(),
        None => 0.0,
    })
}

fn handle_touch_pointer(hwnd: HWND, msg: u32, pointer_id: u32) {
    let id = u64::from(pointer_id);
    if msg == WM_POINTERCAPTURECHANGED {
        push(Msg::In(Input::TouchCancel { id }));
        return;
    }
    let mut pi = POINTER_INFO::default();
    // SAFETY: `pi` is a live local written by `GetPointerInfo`.
    if unsafe { GetPointerInfo(pointer_id, &mut pi) }.is_err() {
        return;
    }
    if (pi.pointerFlags & POINTER_FLAG_CANCELED).0 != 0 {
        push(Msg::In(Input::TouchCancel { id }));
        return;
    }
    match msg {
        WM_POINTERDOWN => {
            let (x, y) = pointer_client_xy(hwnd, &pi);
            let at = pointer_time(&pi);
            push(Msg::In(Input::Mods(mods())));
            push(Msg::In(Input::TouchDown { id, x, y, at }));
        }
        WM_POINTERUPDATE => {
            let mut buf = [POINTER_INFO::default(); 16];
            let mut count = (pi.historyCount as usize).clamp(1, 16) as u32;
            // SAFETY: `buf` has 16 `POINTER_INFO` slots and `count <= 16`.
            let got =
                unsafe { GetPointerInfoHistory(pointer_id, &mut count, Some(buf.as_mut_ptr())) }.is_ok() && count >= 1;
            if got {
                let n = (count as usize).min(16);
                // The moves this message stands for, newest first: sent oldest first.
                for p in buf[..n].iter().rev() {
                    let (x, y) = pointer_client_xy(hwnd, p);
                    push(Msg::In(Input::TouchMove { id, x, y, at: pointer_time(p) }));
                }
            } else {
                let (x, y) = pointer_client_xy(hwnd, &pi);
                push(Msg::In(Input::TouchMove { id, x, y, at: pointer_time(&pi) }));
            }
            // SAFETY: discards stale queued frame messages for this pointer in kernel space.
            let _ = unsafe { SkipPointerFrameMessages(pointer_id) };
        }
        WM_POINTERUP => {
            let (x, y) = pointer_client_xy(hwnd, &pi);
            let at = pointer_time(&pi);
            push(Msg::In(Input::TouchUp { id, x, y, at }));
        }
        _ => {}
    }
}

/// Asks for the pointer's leave message (`flags`: the client's or the caption's).
fn track_leave(hwnd: HWND, flags: TRACKMOUSEEVENT_FLAGS) {
    let mut t = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: flags,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: `t` is a live local with its size set; Windows copies it.
    let _ = unsafe { TrackMouseEvent(&mut t) };
}

fn mods() -> Mods {
    // SAFETY: plain values; reads this thread's keyboard state.
    unsafe {
        Mods {
            ctrl: GetKeyState(VK_CONTROL.0 as i32) < 0,
            shift: GetKeyState(VK_SHIFT.0 as i32) < 0,
            alt: GetKeyState(VK_MENU.0 as i32) < 0,
        }
    }
}

fn xy(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32)
}

/// DWM accepted the Windows 11 corner and border attributes.
static WIN11: AtomicBool = AtomicBool::new(false);

// ---- Win32 calls that need nothing but a window handle ---------------------------------------
//
// windows-rs marks every Win32 function `unsafe`. These take a handle and plain values: Win32
// checks the handle itself (a stale one fails the call; it is not undefined behaviour) and keeps
// no pointer past the call, so they are safe to call from the window's thread.

fn is_zoomed(hwnd: HWND) -> bool {
    // SAFETY: a handle and no pointers (see above).
    unsafe { IsZoomed(hwnd) }.as_bool()
}

fn is_iconic(hwnd: HWND) -> bool {
    // SAFETY: a handle and no pointers (see above).
    unsafe { IsIconic(hwnd) }.as_bool()
}

/// The window's DPI, at least 96 (a failed call returns 0).
fn dpi_of(hwnd: HWND) -> u32 {
    // SAFETY: a handle and no pointers (see above).
    unsafe { GetDpiForWindow(hwnd) }.max(96)
}

/// The resize border's thickness at the window's DPI: sizing frame plus padded border.
fn frame_thickness(hwnd: HWND) -> i32 {
    let dpi = dpi_of(hwnd);
    // SAFETY: plain values (see above).
    unsafe { GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) }
}

/// The screen point packed in a mouse message's `lParam`, in the window's client coordinates.
fn to_client(hwnd: HWND, lp: LPARAM) -> POINT {
    let (x, y) = xy(lp);
    let mut pt = POINT { x, y };
    // SAFETY: `pt` is a live local for the call; a stale handle only fails it (see above).
    let _ = unsafe { ScreenToClient(hwnd, &mut pt) };
    pt
}

/// Windows' default handling of a message.
fn default_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: the message is passed on exactly as Windows delivered it to `wndproc`, so any
    // pointer in `wp` / `lp` is still the one Windows made valid for this call.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// The window procedure. Windows calls it on the window's thread with a live `hwnd`; a pointer
/// carried in `lp` points at the structure its message documents, valid until it returns.
extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCALCSIZE if wp.0 != 0 => {
            // The client area is the whole window. When maximised, Windows positions the
            // window beyond the monitor by the frame thickness: inset by it.
            // Fullscreen covers the monitor exactly (rcMonitor): nothing lies off it.
            if is_zoomed(hwnd) && !CTX.with(|c| c.borrow().fullscreen) {
                let f = frame_thickness(hwnd);
                // SAFETY: with wParam TRUE, `lp` points at Windows' NCCALCSIZE_PARAMS for this
                // call, ours to change until we return; no other reference to it exists.
                let p = unsafe { &mut *(lp.0 as *mut NCCALCSIZE_PARAMS) };
                p.rgrc[0].left += f;
                p.rgrc[0].right -= f;
                p.rgrc[0].top += f;
                p.rgrc[0].bottom -= f;
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let pt = to_client(hwnd, lp);
            let mut rc = RECT::default();
            // SAFETY: `rc` is a live local for the call.
            let _ = unsafe { GetClientRect(hwnd, &mut rc) };
            let (hit, fullscreen) = CTX.with(|c| {
                let Ok(g) = c.try_borrow() else { return (NcHit::Client, false) };
                let h = g.runner.as_ref().map(|r| r.app.nc_hit(&r.ui, pt.x, pt.y)).unwrap_or(NcHit::Client);
                (h, g.fullscreen)
            });
            if hit == NcHit::ClientControl {
                return LRESULT(HTCLIENT as isize);
            }
            let b = frame_thickness(hwnd);
            let bordered = !is_zoomed(hwnd) && !fullscreen && !overlay::OVERLAY.with(std::cell::Cell::get);
            if bordered {
                use super::FrameBorder as B;
                if let Some(part) = B::at(pt.x, pt.y, rc.right, rc.bottom, b) {
                    let code = match part {
                        B::TopLeft => HTTOPLEFT,
                        B::Top => HTTOP,
                        B::TopRight => HTTOPRIGHT,
                        B::Right => HTRIGHT,
                        B::BottomRight => HTBOTTOMRIGHT,
                        B::Bottom => HTBOTTOM,
                        B::BottomLeft => HTBOTTOMLEFT,
                        B::Left => HTLEFT,
                    };
                    return LRESULT(code as isize);
                }
            }
            return LRESULT(match hit {
                NcHit::Client | NcHit::ClientControl => HTCLIENT,
                NcHit::Caption => HTCAPTION,
                // Caption buttons are the app's (drawn and clicked in the client); HTMAXBUTTON
                // makes Windows 11 show the snap layouts flyout on hover.
                NcHit::Maximize => HTMAXBUTTON,
                NcHit::Minimize | NcHit::Close => HTCLIENT,
            } as isize);
        }
        // Over the caption the pointer moves as over the rest (hover), as on the Linux hosts.
        WM_NCMOUSEMOVE if wp.0 == HTMAXBUTTON as usize || wp.0 == HTCAPTION as usize => {
            if !CTX.with(|c| std::mem::replace(&mut c.borrow_mut().nc_tracking, true)) {
                track_leave(hwnd, TME_LEAVE | TME_NONCLIENT);
            }
            let pt = to_client(hwnd, lp);
            push(Msg::In(Input::Move(pt.x, pt.y)));
            if wp.0 == HTMAXBUTTON as usize {
                return LRESULT(0);
            }
        }
        WM_NCLBUTTONDOWN if wp.0 == HTMAXBUTTON as usize => {
            let pt = to_client(hwnd, lp);
            push(Msg::In(Input::Mods(mods())));
            push(Msg::In(Input::Down(pt.x, pt.y, MouseButton::Left)));
            return LRESULT(0);
        }
        WM_NCLBUTTONUP if wp.0 == HTMAXBUTTON as usize => {
            let pt = to_client(hwnd, lp);
            push(Msg::In(Input::Up(pt.x, pt.y, MouseButton::Left)));
            return LRESULT(0);
        }
        WM_NCMOUSELEAVE => {
            CTX.with(|c| c.borrow_mut().nc_tracking = false);
            // From the caption into the client the pointer has not left.
            if !overlay::pointer_inside(hwnd) {
                push(Msg::In(Input::Leave));
            }
        }
        // An overlay is never activated, not even by a press or touch.
        WM_MOUSEACTIVATE if overlay::OVERLAY.with(std::cell::Cell::get) => return LRESULT(MA_NOACTIVATE as isize),
        WM_POINTERACTIVATE if overlay::OVERLAY.with(std::cell::Cell::get) => return LRESULT(PA_NOACTIVATE as isize),
        WM_NCPOINTERDOWN | WM_NCPOINTERUPDATE | WM_NCPOINTERUP => {
            let pointer_id = (wp.0 & 0xffff) as u32;
            let ht = ((wp.0 >> 16) & 0xffff) as u32;
            if is_touch_pointer(pointer_id) {
                if ht == HTMAXBUTTON {
                    let mapped = match msg {
                        WM_NCPOINTERDOWN => WM_POINTERDOWN,
                        WM_NCPOINTERUPDATE => WM_POINTERUPDATE,
                        _ => WM_POINTERUP,
                    };
                    handle_touch_pointer(hwnd, mapped, pointer_id);
                    return LRESULT(0);
                }
                if msg == WM_NCPOINTERDOWN && ht == HTCAPTION {
                    let mut pi = POINTER_INFO::default();
                    // SAFETY: `pi` is a live local written by `GetPointerInfo`.
                    if unsafe { GetPointerInfo(pointer_id, &mut pi) }.is_ok() {
                        let (x, y) = pointer_client_xy(hwnd, &pi);
                        let id = u64::from(pointer_id);
                        push(Msg::In(Input::Mods(mods())));
                        push(Msg::In(Input::TouchDown { id, x, y, at: pointer_time(&pi) }));
                        push(Msg::In(Input::TouchCancel { id }));
                        step_now();
                    }
                }
            }
        }
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERCAPTURECHANGED => {
            let pointer_id = (wp.0 & 0xffff) as u32;
            if is_touch_pointer(pointer_id) {
                handle_touch_pointer(hwnd, msg, pointer_id);
                return LRESULT(0);
            }
        }
        // A press on the caption is the app's first, an ordinary press (it closes a flyout,
        // drops focus), and is handled before Windows' move loop, which is modal and returns
        // on the release: a drag (snap included) or a plain click. The release is the app's
        // too, where the press went down. The second press of a double click comes as
        // WM_NCLBUTTONDBLCLK: the app's press and release, then Windows' maximize toggle.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wp.0 == HTCAPTION as usize => {
            let pt = to_client(hwnd, lp);
            push(Msg::In(Input::Mods(mods())));
            push(Msg::In(Input::Down(pt.x, pt.y, MouseButton::Left)));
            step_now();
            let r = default_proc(hwnd, msg, wp, lp);
            push(Msg::In(Input::Up(pt.x, pt.y, MouseButton::Left)));
            step_now();
            return r;
        }
        // A right press on the caption is the app's too; its release opens the system menu
        // (modal, so what the press closed is gone before it opens). Ours to open: with the
        // frame drawn by the app, DefWindowProc opens none, as Chromium also finds.
        WM_NCRBUTTONDOWN | WM_NCRBUTTONUP if wp.0 == HTCAPTION as usize => {
            let pt = to_client(hwnd, lp);
            let down = msg == WM_NCRBUTTONDOWN;
            if down {
                push(Msg::In(Input::Mods(mods())));
            }
            push(Msg::In(if down {
                Input::Down(pt.x, pt.y, MouseButton::Right)
            } else {
                Input::Up(pt.x, pt.y, MouseButton::Right)
            }));
            step_now();
            if !down && !overlay::OVERLAY.with(std::cell::Cell::get) {
                let (sx, sy) = xy(lp);
                show_system_menu(hwnd, sx, sy);
            }
            return LRESULT(0);
        }
        WM_GETMINMAXINFO => {
            let dpi = dpi_of(hwnd) as i32;
            let (w, h) = MIN_SIZE.with(|m| *m.borrow());
            // SAFETY: `lp` points at Windows' MINMAXINFO for this call, ours to change until we
            // return; no other reference to it exists.
            let mi = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
            mi.ptMinTrackSize = POINT { x: w * dpi / 96, y: h * dpi / 96 };
            return LRESULT(0);
        }
        WM_SIZE => {
            let (w, h) = xy(lp);
            push(Msg::Size(w & 0xffff, h & 0xffff, wp.0 as u32));
            // Present the new size before returning: while the user drags the border the
            // window grows with its content, not ahead of it.
            step_now();
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE => push(Msg::DisplayChanged),
        WM_DPICHANGED => {
            // SAFETY: `lp` points at the suggested window RECT Windows keeps for this call.
            let r = unsafe { *(lp.0 as *const RECT) };
            push(Msg::Dpi);
            // SAFETY: a handle and plain values.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            return LRESULT(0);
        }
        // Inside the modal size/move loop our own loop does not run: a turn per display
        // refresh keeps animations, playback and wakes going (`vblank`; a window timer would
        // tick on the system's ~15.6 ms clock instead).
        WM_ENTERSIZEMOVE => {
            let period = CTX.with(|c| {
                let mut g = c.borrow_mut();
                g.in_sizemove = true;
                g.runner.as_ref().map(|r| r.pacer.period).unwrap_or(1.0 / 60.0)
            });
            let thread = vblank::Vblank::start(hwnd, monitor_of(hwnd), period);
            let old = CTX.with(|c| c.borrow_mut().vblank.replace(thread));
            drop(old);
        }
        WM_EXITSIZEMOVE => {
            let old = CTX.with(|c| {
                let mut g = c.borrow_mut();
                g.in_sizemove = false;
                g.vblank.take()
            });
            drop(old);
            push(Msg::SizeMoveEnd);
        }
        vblank::WM_APP_VBLANK => {
            let in_sizemove = CTX.with(|c| {
                let g = c.borrow();
                if let Some(v) = g.vblank.as_ref() {
                    v.handled();
                }
                g.in_sizemove
            });
            if in_sizemove {
                step_now();
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            if !CTX.with(|c| std::mem::replace(&mut c.borrow_mut().tracking, true)) {
                track_leave(hwnd, TME_LEAVE);
            }
            let (x, y) = xy(lp);
            push(Msg::In(Input::Move(x, y)));
        }
        // Another window took the mouse (Alt+Tab, a system menu): a drag in progress is off.
        WM_CAPTURECHANGED if lp.0 != hwnd.0 as isize => {
            // ReleaseCapture itself sends this synchronously. Mouse capture is not keyboard
            // focus, and our own release must not cancel the Up that commits a drag.
            if !CTX.with(|c| c.borrow().releasing_capture) {
                push(Msg::In(Input::CaptureLost));
            }
        }
        WM_MOUSELEAVE => {
            CTX.with(|c| c.borrow_mut().tracking = false);
            // From the client onto the caption the pointer has not left.
            if !overlay::pointer_inside(hwnd) {
                push(Msg::In(Input::Leave));
            }
        }
        WM_MOVE => push(Msg::Moved),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let (x, y) = xy(lp);
            // SAFETY: a handle, on the window's thread.
            unsafe { SetCapture(hwnd) };
            push(Msg::In(Input::Mods(mods())));
            push(Msg::In(Input::Down(
                x,
                y,
                match msg {
                    WM_LBUTTONDOWN => MouseButton::Left,
                    WM_RBUTTONDOWN => MouseButton::Right,
                    _ => MouseButton::Middle,
                },
            )));
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = xy(lp);
            // SAFETY: a handle, on the window's thread.
            unsafe { SetCapture(hwnd) };
            push(Msg::In(Input::DoubleClick(x, y)));
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
            let (x, y) = xy(lp);
            // The capture stays while another button is still down (a right press during a
            // left drag must not drop the drag's pointer outside the window).
            let held = (wp.0 & (0x0001 | 0x0002 | 0x0010)) != 0; // MK_LBUTTON | MK_RBUTTON | MK_MBUTTON
            push(Msg::In(Input::Up(
                x,
                y,
                match msg {
                    WM_LBUTTONUP => MouseButton::Left,
                    WM_RBUTTONUP => MouseButton::Right,
                    _ => MouseButton::Middle,
                },
            )));
            // SAFETY: no arguments; reads this thread's capture.
            if !held && unsafe { GetCapture() } == hwnd {
                let previous = CTX.with(|c| std::mem::replace(&mut c.borrow_mut().releasing_capture, true));
                // SAFETY: no arguments; releases this thread's capture (sends WM_CAPTURECHANGED
                // synchronously, so `CTX` is not borrowed across this call).
                let _ = unsafe { ReleaseCapture() };
                CTX.with(|c| c.borrow_mut().releasing_capture = previous);
            }
        }
        WM_XBUTTONUP => {
            // Mouse "back" button → Browser Back key.
            if (wp.0 >> 16) & 0xffff == 1 {
                push(Msg::In(Input::Key(crate::input::key::BROWSER_BACK, Mods::default())));
            }
            return LRESULT(1);
        }
        WM_MOUSEWHEEL => {
            let p = to_client(hwnd, lp);
            let d = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
            push(Msg::In(Input::Wheel(p.x, p.y, d)));
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wp.0 as u32;
            // Alt+F4 and system keys keep their default handling.
            if !(msg == WM_SYSKEYDOWN && vk == VK_F4.0 as u32) {
                push(Msg::In(Input::Key(vk, mods())));
                if msg == WM_SYSKEYDOWN && vk != VK_MENU.0 as u32 {
                    return LRESULT(0);
                }
            }
        }
        // Inline composition (WinUI TextBox behaviour): the IME's own composition window is
        // turned off; its string is drawn in the field, its candidates placed under it.
        WM_IME_SETCONTEXT => {
            // Only flag bits change: `lp` of WM_IME_SETCONTEXT carries no pointer.
            let lp2 = LPARAM(lp.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize));
            return default_proc(hwnd, msg, wp, lp2);
        }
        WM_IME_STARTCOMPOSITION => return LRESULT(0),
        WM_IME_COMPOSITION => {
            ime_composition(hwnd, lp.0 as u32);
            step_now();
            return LRESULT(0);
        }
        WM_IME_ENDCOMPOSITION => {
            push(Msg::In(Input::Preedit(String::new(), 0)));
            step_now();
            return LRESULT(0);
        }
        WM_CHAR => {
            let c = wp.0 as u32;
            if let Some(ch) = char::from_u32(c) {
                push(Msg::In(Input::Char(ch)));
            } else if (0xD800..0xDC00).contains(&c) {
                CTX.with(|ctx| ctx.borrow_mut().high_surrogate = c as u16);
            } else if (0xDC00..0xE000).contains(&c) {
                let hi = CTX.with(|ctx| ctx.borrow().high_surrogate);
                if let Some(Ok(ch)) = char::decode_utf16([hi, c as u16]).next() {
                    push(Msg::In(Input::Char(ch)));
                }
            }
            return LRESULT(0);
        }
        WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
            let c = CTX.with(|ctx| ctx.borrow().cursor);
            // SAFETY: cached process-wide system cursor handle.
            unsafe { SetCursor(system_cursor(c)) };
            return LRESULT(1);
        }
        WM_DROPFILES => {
            push(Msg::In(Input::Files(dropped_files(HDROP(wp.0 as _)))));
            return LRESULT(0);
        }
        WM_SETFOCUS => push(Msg::In(Input::Focus(true))),
        WM_KILLFOCUS => push(Msg::In(Input::Focus(false))),
        WM_GETOBJECT => {
            if let Some(r) = access_getobject(wp, lp) {
                return r;
            }
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: `ps` is a live local, filled by BeginPaint and handed back to EndPaint.
            unsafe {
                BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            push(Msg::Paint);
            step_now();
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_APP_WAKE => push(Msg::Wake),
        WM_CLOSE => {
            push(Msg::Quit);
            return LRESULT(0);
        }
        // SAFETY: a plain value; posts WM_QUIT to this thread's queue.
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => {}
    }
    default_proc(hwnd, msg, wp, lp)
}

/// WM_IME_COMPOSITION: the committed string and the composition (with its caret) as inputs.
/// `flags` is the message's `lParam`: which strings changed.
fn ime_composition(hwnd: HWND, flags: u32) {
    // SAFETY: a handle; the context is released below.
    let imc = unsafe { ImmGetContext(hwnd) };
    if imc.is_invalid() {
        return;
    }
    let get = |kind: IME_COMPOSITION_STRING| -> String {
        // SAFETY: `imc` is the context taken above; a null buffer asks for the size in bytes.
        let n = unsafe { ImmGetCompositionStringW(imc, kind, None, 0) };
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize / 2];
        // SAFETY: `buf` holds `n` bytes, the size just reported; the IME writes no more.
        unsafe { ImmGetCompositionStringW(imc, kind, Some(buf.as_mut_ptr() as _), n as u32) };
        String::from_utf16_lossy(&buf)
    };
    if flags & GCS_RESULTSTR.0 != 0 {
        let r = get(GCS_RESULTSTR);
        if !r.is_empty() {
            push(Msg::In(Input::Commit(r)));
        }
    }
    if flags & GCS_COMPSTR.0 != 0 {
        let c = get(GCS_COMPSTR);
        // SAFETY: `imc` is the context taken above; GCS_CURSORPOS returns a value, no buffer.
        let cur = unsafe { ImmGetCompositionStringW(imc, GCS_CURSORPOS, None, 0) }.max(0) as usize;
        // GCS_CURSORPOS counts UTF-16 units: back to chars.
        let units: Vec<u16> = c.encode_utf16().collect();
        let cur = String::from_utf16_lossy(&units[..cur.min(units.len())]).chars().count();
        push(Msg::In(Input::Preedit(c, cur)));
    } else if flags & GCS_RESULTSTR.0 != 0 {
        push(Msg::In(Input::Preedit(String::new(), 0)));
    }
    // SAFETY: the context taken above, released once.
    let _ = unsafe { ImmReleaseContext(hwnd, imc) };
}

/// The paths of a WM_DROPFILES drop; the drop's memory is freed.
fn dropped_files(h: HDROP) -> Vec<PathBuf> {
    // SAFETY: `h` is the HDROP Windows passed with WM_DROPFILES, live until DragFinish below;
    // each buffer is sized from DragQueryFileW's own count plus the NUL it writes.
    unsafe {
        let n = DragQueryFileW(h, 0xFFFF_FFFF, None);
        let mut files = Vec::new();
        for i in 0..n {
            let len = DragQueryFileW(h, i, None);
            let mut buf = vec![0u16; len as usize + 1];
            DragQueryFileW(h, i, Some(&mut buf));
            files.push(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
        }
        DragFinish(h);
        files
    }
}

pub struct Host {
    pub hwnd: HWND,
    be: Box<dyn Backend>,
    backend: super::BackendKind,
    /// The window was made for DirectComposition (`composed`): a rebuilt backend composes too.
    composition: bool,
    t0: Instant,
    pending: Arc<AtomicBool>,
    placement: Option<WINDOWPLACEMENT>,
    refresh_monitor: HMONITOR,
    /// The app asked to close: the window is destroyed, no turn runs again.
    closing: bool,
    window_state: WindowState,
    /// This turn's events changed the window's size or scale: its frame follows the border.
    resizing: bool,
    /// The output the window is on (`win32_hdr`), HDR or SDR, as the backend was last told.
    outputs: super::win32_hdr::Outputs,
    hdr: Option<crate::render::primitive::HdrOutput>,
    /// The output is asked about again in the next turn (the first, a move, a display change).
    output_check: bool,
    /// The window's accessibility tree (UI Automation through `ACCESS`), when the app asked for it.
    access: Option<crate::access::Bridge>,
    /// Last IME caret position sent to IMM32, to avoid redundant kernel calls every frame.
    last_ime_at: Option<(i32, i32, i32)>,
    /// Last focused IME target element, so switching fields resets composition.
    last_ime_target: Option<Option<crate::Id>>,
    /// The window is an overlay (`OverlayOptions`): it is sized by the app, keeps its place, can
    /// let the pointer through, and draws SDR with alpha.
    overlay: bool,
}

impl Drop for Host {
    fn drop(&mut self) {
        // Release thread-local window state outside the `CTX` borrow so exiting a window/overlay
        // leaves no stale adapters or refresh threads behind and Drop impls never re-enter `CTX`.
        let (vblank, access) = CTX.with(|c| {
            let mut g = c.borrow_mut();
            g.in_sizemove = false;
            g.fullscreen = false;
            g.tracking = false;
            g.nc_tracking = false;
            g.minimize_trimmed = false;
            g.releasing_capture = false;
            g.high_surrogate = 0;
            g.cursor = Cursor::Arrow;
            (g.vblank.take(), g.access.take())
        });
        drop(vblank);
        drop(access);
    }
}

/// `WM_GETOBJECT`: UI Automation asks for the window's provider. The first ask only notes that
/// a client wants the tree (built in the next turn); the answer's call into UIA is made outside
/// the `CTX` borrow, as it can send a nested `WM_GETOBJECT`.
fn access_getobject(wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let answer = CTX.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let (adapter, handler) = g.access.as_mut()?;
        adapter.handle_wm_getobject(accesskit_windows::WPARAM(wp.0), accesskit_windows::LPARAM(lp.0), handler)
    })?;
    let r: accesskit_windows::LRESULT = answer.into();
    Some(LRESULT(r.0))
}

/// The turn's side of the adapter in `CTX`. Its events are raised outside the borrow: a
/// client may call back into the window procedure.
struct UiaAccess;

impl crate::access::Adapter for UiaAccess {
    fn update(&mut self, make: &mut dyn FnMut() -> accesskit::TreeUpdate) {
        let events = CTX.with(|c| c.try_borrow_mut().ok()?.access.as_mut()?.0.update_if_active(make));
        if let Some(e) = events {
            e.raise();
        }
    }

    fn window_focus(&mut self, on: bool) {
        let events = CTX.with(|c| c.try_borrow_mut().ok()?.access.as_mut()?.0.update_window_focus_state(on));
        if let Some(e) = events {
            e.raise();
        }
    }
}

fn client(hwnd: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    // SAFETY: `r` is a live local for the call; a stale handle only fails it.
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// A D3D11 backend presenting through DirectComposition, made before its window: the window's
/// style depends on it (`WS_EX_NOREDIRECTIONBITMAP`, fixed at creation). This is the fastest way
/// to the screen (a live drag reallocates nothing per step; `D3d11::compose`); `None` sends the
/// window to a swap chain of its own. Probed by trying, never by OS version, so RDP, VMs and
/// broken drivers fall back too. `NOVAUI_PRESENT=flip` forces the fallback,
/// `NOVAUI_PRESENT=composition` (the default) asks for this.
fn composed(kind: super::BackendKind, transparent: bool) -> Option<crate::render::d3d11::D3d11> {
    match std::env::var("NOVAUI_PRESENT").ok().as_deref() {
        None | Some("") | Some("composition") => {}
        Some("flip") => return None,
        Some(other) => eprintln!("novaui: NOVAUI_PRESENT={other}: not a present mode (composition, flip)"),
    }
    if !matches!(kind, super::BackendKind::Default | super::BackendKind::D3d11) {
        return None;
    }
    let mut d = crate::render::d3d11::D3d11::new(1, 1).ok()?;
    match d.compose(transparent) {
        Ok(()) => Some(d),
        Err(e) => {
            eprintln!("novaui: no DirectComposition ({e}); presenting through the window");
            None
        }
    }
}

/// The window's backend: `composed` shown in it when there is one, else `kind`'s, falling back to
/// D3D11 and then software.
fn make_backend(
    kind: super::BackendKind,
    hwnd: HWND,
    w: i32,
    h: i32,
    composed: Option<crate::render::d3d11::D3d11>,
) -> Box<dyn Backend> {
    if let Some(mut d) = composed {
        match d.compose_into(hwnd, w, h) {
            Ok(()) => return Box::new(d),
            Err(e) => eprintln!("novaui: DirectComposition target: {e}; presenting through the window"),
        }
    }
    if kind != super::BackendKind::Software {
        use crate::render::d3d11::D3d11;
        for create in [D3d11::new, D3d11::warp] {
            if let Ok(mut d) = create(w, h) {
                if d.attach(hwnd, w, h).is_ok() {
                    return Box::new(d);
                }
            }
        }
    }
    let mut s = crate::render::software::Software::new(w, h);
    s.hwnd = Some(hwnd);
    Box::new(s)
}

impl Host {
    /// Borderless fullscreen over the window's monitor, after Raymond Chen ("How do I switch a
    /// window between normal and fullscreen?") and Chromium's `FullscreenHandler`: the caption and
    /// sizing frame off, the window over `rcMonitor`, the taskbar told (`MarkFullscreenWindow`).
    /// A maximised window first leaves its maximised state (else Windows keeps treating it as
    /// zoomed: the frame inset stays and the size is the work area's), and goes back to it after.
    /// Windows 11 rounds no corner of it (DWMWCP_DONOTROUND) while it covers the monitor.
    fn set_fullscreen(&mut self, on: bool) {
        // SAFETY: Win32 calls on the window's thread with its live handle; every structure passed
        // is a local with its size field set, every attribute pointer a local of the size given.
        unsafe {
            let hwnd = self.hwnd;
            if on && self.placement.is_none() {
                let mut p =
                    WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(hwnd, &mut p);
                self.placement = Some(p);
                let mon = monitor_of(hwnd);
                let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(mon, &mut mi);
                CTX.with(|c| c.borrow_mut().fullscreen = true);
                let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
                // WS_MAXIMIZE off with the frame: the window is now a plain popup-sized one.
                SetWindowLongW(hwnd, GWL_STYLE, (style.0 & !(WS_OVERLAPPEDWINDOW.0 | WS_MAXIMIZE.0)) as i32);
                set_corners(hwnd, 1); // DWMWCP_DONOTROUND
                let r = mi.rcMonitor;
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
                mark_fullscreen(hwnd, true);
            } else if !on {
                if let Some(p) = self.placement.take() {
                    // Returning from fullscreen is one viewport transition, not a fresh maximize
                    // from rcNormalPosition. Suppress that intermediate DWM zoom animation.
                    let disabled: i32 = 1;
                    let suppress_zoom = p.showCmd == SW_SHOWMAXIMIZED.0 as u32
                        && DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, &disabled as *const _ as _, 4)
                            .is_ok();
                    CTX.with(|c| c.borrow_mut().fullscreen = false);
                    mark_fullscreen(hwnd, false);
                    let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
                    SetWindowLongW(hwnd, GWL_STYLE, (style.0 | WS_OVERLAPPEDWINDOW.0) as i32);
                    set_corners(hwnd, 2); // DWMWCP_ROUND
                                          // SetWindowPlacement restores the normal rect and, for a window that was
                                          // maximised, maximises it again (showCmd SW_SHOWMAXIMIZED), as Windows' own
                                          // maximise does: the zoomed state is Windows', not a copied size.
                    let _ = SetWindowPlacement(hwnd, &p);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                    if suppress_zoom {
                        // Commit the final placement before allowing ordinary window animations
                        // again; otherwise the compositor can observe only the re-enabled state.
                        let _ = DwmFlush();
                        let enabled: i32 = 0;
                        let _ =
                            DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, &enabled as *const _ as _, 4);
                    }
                }
            }
        }
    }
}

/// Tells the shell the window is fullscreen (the taskbar goes under it while it is active) or
/// no longer is (the shell's own detection takes over).
fn mark_fullscreen(hwnd: HWND, on: bool) {
    // SAFETY: COM is initialised on this thread (`run`); the taskbar object is used and released
    // here; the window handle is a plain value to it.
    unsafe {
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        if let Ok(tb) = CoCreateInstance::<_, ITaskbarList2>(&TaskbarList, None, CLSCTX_INPROC_SERVER) {
            if tb.HrInit().is_ok() {
                let _ = tb.MarkFullscreenWindow(hwnd, on);
            }
        }
    }
}

/// Opens the window and runs `app` until the window closes. `Err` when no window could be had,
/// or no font loads.
pub fn run(opts: Options, make: impl FnMut(&mut Ui) -> Box<dyn App>) -> Result<(), crate::Error> {
    // The device's programs compile beside the font check and the driver's start.
    if matches!(opts.backend, super::BackendKind::Default | super::BackendKind::D3d11) {
        crate::render::d3d11::warm();
    }
    // The fonts are found (their own threads read the font folders) while the device is made:
    // neither waits for the other; no window opens without a font.
    let (fonts, pre) = std::thread::scope(|s| {
        let fonts = std::thread::Builder::new()
            .name("novaui-fonts".into())
            .spawn_scoped(s, crate::text::check_fonts)
            .map_err(|_| ());
        let pre = composed(opts.backend, false);
        let fonts = match fonts {
            Ok(h) => h.join().unwrap_or_else(|_| crate::text::check_fonts()),
            Err(()) => crate::text::check_fonts(),
        };
        (fonts, pre)
    });
    fonts?;
    let composition = pre.is_some();
    let hwnd = open_window(&opts, composition).map_err(crate::Error::Platform)?;
    let bounds = opts.bounds.filter(reachable);
    let accessibility = opts.accessibility.then_some(opts.title);
    host_loop(Made { hwnd, pre, backend: opts.backend, accessibility, place: None, bounds }, make)
}

/// Opens an overlay (`OverlayOptions`) and runs `app` in it on this thread until it closes.
/// `Err` when it could not be had (it needs DirectComposition to be transparent), or no font
/// loads.
pub fn run_overlay(opts: OverlayOptions, make: impl FnOnce(&mut Ui) -> Box<dyn App>) -> Result<(), crate::Error> {
    crate::text::check_fonts()?;
    let no_alpha = || crate::Error::Platform("an overlay needs DirectComposition (a transparent window)".into());
    let pre = composed(opts.backend, true).ok_or_else(no_alpha)?;
    let (hwnd, place) = overlay::open(&opts).map_err(crate::Error::Platform)?;
    let made =
        Made { hwnd, pre: Some(pre), backend: opts.backend, accessibility: None, place: Some(place), bounds: None };
    let result = host_loop(made, make);
    overlay::unhook();
    result
}

/// A window made and what its host is to be: its backend made beforehand, the title its
/// accessibility tree is named by (none: no tree), an overlay's place.
struct Made {
    hwnd: HWND,
    pre: Option<crate::render::d3d11::D3d11>,
    backend: super::BackendKind,
    accessibility: Option<String>,
    place: Option<super::Place>,
    /// The bounds it was made at (`Options::bounds`, when reachable): a window made maximized
    /// has them as the rectangle it restores to.
    bounds: Option<super::Bounds>,
}

/// Runs the app in a window made (`run`, `run_overlay`) until it closes.
fn host_loop(made: Made, make: impl FnOnce(&mut Ui) -> Box<dyn App>) -> Result<(), crate::Error> {
    let Made { hwnd, pre, backend, accessibility, place, bounds: made_bounds } = made;
    let overlay = place.is_some();
    let composition = pre.is_some();
    let (cw, ch) = client(hwnd);
    let scale = scale_of(hwnd);

    let be = make_backend(backend, hwnd, cw, ch, pre);
    let pending = Arc::new(AtomicBool::new(false));
    let waker = HostWake { hwnd: Arc::new(AtomicIsize::new(hwnd.0 as isize)), pending: pending.clone() };
    let task_waker = waker.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || task_waker.wake());
    // UI Automation is set up before the window can be asked for it (never inside
    // `WM_GETOBJECT`, AccessKit's rule); no tree is built until a client asks.
    let access = accessibility.map(|title| {
        let shared = crate::access::Shared::new(wake.clone());
        let hwnd = accesskit_windows::HWND(hwnd.0);
        let adapter = accesskit_windows::Adapter::new(hwnd, false, crate::access::Handler(shared.clone()));
        CTX.with(|c| c.borrow_mut().access = Some((adapter, crate::access::Handler(shared.clone()))));
        crate::access::Bridge::new(shared, Box::new(UiaAccess), title)
    });
    let t0 = Instant::now();
    init_clock(t0);
    let mut host = Host {
        hwnd,
        be,
        backend,
        composition,
        t0,
        pending,
        placement: None,
        refresh_monitor: monitor_of(hwnd),
        closing: false,
        window_state: WindowState::default(),
        resizing: false,
        outputs: Default::default(),
        hdr: None,
        // An overlay draws SDR: its alpha is the composition's.
        output_check: !overlay,
        access,
        last_ime_at: None,
        last_ime_target: None,
        overlay,
    };
    let mut ui = Ui::new(cw, ch, scale);
    ui.window.handle = hwnd.0 as isize;
    ui.window.place = place;
    if !overlay {
        ui.window.maximized = is_zoomed(hwnd);
        ui.window.bounds = bounds_of(hwnd, made_bounds);
    }
    ui.window.work_area = overlay::work_area(hwnd);
    ui.set_task_wake(wake);

    let mut app = make(&mut ui);
    // First frame before showing: no white flash.
    runner::start(&mut host, &mut ui, app.as_mut());

    if overlay {
        overlay::show(hwnd);
    } else {
        // SAFETY: a handle and a plain value.
        let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
    }
    CTX.with(|c| c.borrow_mut().runner = Some(Runner { host, ui, app, pacer: Pacer::new(refresh_hz(hwnd)) }));

    let mut quit = false;
    let sleep = LoopSleep::new();
    // What starting touched once (the app's files read, fonts parsed, the first images) stays in
    // the working set while nothing asks the system for memory: about as much again as a running
    // window needs. Once started, at the first wait after `STARTED`, it goes back (`trim_working_set`);
    // what the window and the app use comes back as they touch it. Minimised, the window trims
    // as it goes down (`Msg::Size`), and again `SETTLED` after the app's work grew it by `GREW`
    // (a player's next song: its picture decoded, its lines built, the list saved), so a window
    // left minimised for hours keeps only what goes on running.
    const STARTED: std::time::Duration = std::time::Duration::from_secs(8);
    const SETTLED: std::time::Duration = std::time::Duration::from_secs(2);
    const GREW: usize = 4 << 20;
    let mut start_trim = (!overlay).then(|| Instant::now() + STARTED);
    // What the window keeps touching comes back after a trim: the level `SETTLED` after it (an
    // overlay still drawing, the sound) is what growth is measured from, or every few seconds
    // would trim the same pages again.
    let mut settled = usize::MAX;
    let mut settle_at: Option<Instant> = None;
    while !quit {
        let mut timeout = CTX.with(|c| {
            let g = c.borrow();
            let r = g.runner.as_ref().expect("the runner is installed before this loop and taken after it");
            // Pending paint is retained while minimized, but is not runnable work.
            let can_draw = runner::Host::visible(&r.host);
            r.pacer.timeout(&r.ui, runner::Host::now(&r.host), can_draw, queued())
        });
        if let Some(at) = start_trim {
            let left = at.saturating_duration_since(Instant::now()).as_secs_f64();
            if left <= 0.0 && timeout != Some(0.0) {
                trim_working_set();
                settle_at = Some(Instant::now() + SETTLED);
                start_trim = None;
            } else {
                timeout = Some(timeout.map_or(left, |t| t.min(left)));
            }
        }
        if timeout != Some(0.0) {
            sleep.until_message(timeout);
        }
        let mut msg = MSG::default();
        // SAFETY: `msg` is a live local, filled by PeekMessageW and read back by the dispatch;
        // dispatching runs `wndproc` on this thread.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    quit = true;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if quit {
            break;
        }
        step_now();
        if !overlay && start_trim.is_none() && is_iconic(hwnd) {
            let (now, ws) = (Instant::now(), working_set());
            if CTX.with(|c| std::mem::take(&mut c.borrow_mut().minimize_trimmed)) {
                settle_at = Some(now + SETTLED);
            } else if settle_at.is_some_and(|t| now >= t) {
                settle_at = None;
                settled = ws;
            } else if settle_at.is_none() && ws > settled.saturating_add(GREW) {
                start_trim = Some(now + SETTLED);
            }
        }
    }
    let r = CTX.with(|c| c.borrow_mut().runner.take());
    if let Some(r) = r {
        drop(r);
    }
    Ok(())
}
/// A string as Win32 takes it: UTF-16, NUL-terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// A dialog's file types as COMDLG_FILTERSPECs: `specs` point into `names`, wide strings this
/// value owns (their buffers stay put when it moves).
struct FilterSpecs {
    #[allow(dead_code)]
    names: Vec<(Vec<u16>, Vec<u16>)>,
    specs: Vec<windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC>,
}

impl FilterSpecs {
    fn of(filters: &[(String, String)]) -> Self {
        let names: Vec<(Vec<u16>, Vec<u16>)> = filters.iter().map(|(n, p)| (wide(n), wide(p))).collect();
        let specs = names
            .iter()
            .map(|(n, p)| windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC {
                pszName: PCWSTR(n.as_ptr()),
                pszSpec: PCWSTR(p.as_ptr()),
            })
            .collect();
        FilterSpecs { names, specs }
    }
}

/// The window's scale: its DPI over 96.
fn scale_of(hwnd: HWND) -> f32 {
    dpi_of(hwnd) as f32 / 96.0
}

/// A new viewport (a size or a DPI) is still queued.
fn viewport_queued() -> bool {
    QUEUE.with(|q| q.borrow().iter().any(|m| matches!(m, Msg::Size(..) | Msg::Dpi)))
}

/// The window's DWM corner preference (`DWMWA_WINDOW_CORNER_PREFERENCE`); `false` where the
/// system has none (before Windows 11).
fn set_corners(hwnd: HWND, preference: i32) -> bool {
    // SAFETY: our window; the value is a live local of the 4 bytes the attribute takes.
    unsafe { DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(33), &preference as *const _ as _, 4) }.is_ok()
}

/// The monitor the window is mostly on (the nearest when it is on none).
pub(super) fn monitor_of(hwnd: HWND) -> HMONITOR {
    // SAFETY: a handle and a plain value.
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
}

/// The process's working set, bytes.
fn working_set() -> usize {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut m =
        PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: the pseudo-handle of this process and a live local of the size given.
    let _ = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut m, m.cb) };
    m.WorkingSetSize
}

/// Hands the process's working set back to the system (its pages stay committed and come back
/// on first touch, from the standby list).
fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    // SAFETY: the pseudo-handle of this process, and the (-1, -1) pair the call documents for
    // emptying the working set.
    let _ = unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
}

/// Kept bounds a window can open at: its top strip (where it is dragged from) lies on a
/// display's work area by at least 120 × 32 pixels, and it is no bigger than that display.
fn reachable(b: &super::Bounds) -> bool {
    let r = RECT { left: b.x, top: b.y, right: b.x + b.width, bottom: b.y + b.height };
    // SAFETY: a live local rectangle and structure with its size set.
    unsafe {
        let mon = MonitorFromRect(&r, MONITOR_DEFAULTTONULL);
        if mon.is_invalid() {
            return false;
        }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let wa = mi.rcWork;
        let strip = RECT { left: r.left, top: r.top, right: r.right, bottom: r.top + 32 };
        let (l, t) = (strip.left.max(wa.left), strip.top.max(wa.top));
        let (rr, bb) = (strip.right.min(wa.right), strip.bottom.min(wa.bottom));
        let m = mi.rcMonitor;
        rr - l >= 120 && bb - t >= 16 && b.width <= m.right - m.left && b.height <= m.bottom - m.top
    }
}

/// The window's bounds now (`Window::bounds`): its rectangle while neither maximized nor
/// minimized, else the one it had (`was`), with whether it is maximized.
fn bounds_of(hwnd: HWND, was: Option<super::Bounds>) -> Option<super::Bounds> {
    let maximized = is_zoomed(hwnd);
    if is_iconic(hwnd) || CTX.with(|c| c.borrow().fullscreen) {
        return was;
    }
    if maximized {
        return was.map(|b| super::Bounds { maximized: true, ..b });
    }
    let mut r = RECT::default();
    // SAFETY: a handle and a live local rectangle.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(super::Bounds { x: r.left, y: r.top, width: r.right - r.left, height: r.bottom - r.top, maximized: false })
}

/// Registers the window class and creates the (hidden) window: per-monitor DPI, COM on this
/// thread, dark caption, Windows 11 corners and edge, DWM's shadow, file drops.
fn open_window(opts: &Options, composition: bool) -> Result<HWND, String> {
    // SAFETY: process and thread setup, then Win32 calls with the new window's handle on this
    // thread; every structure and attribute passed is a live local (the title's UTF-16 buffer
    // outlives CreateWindowExW, which copies it); `wndproc` is the class's procedure for the
    // life of the process.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let _ =
            windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);

        let hi: HINSTANCE = GetModuleHandleW(None).map_err(|e| format!("module handle: {e}"))?.into();
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hi,
            hCursor: system_cursor(Cursor::Arrow),
            hIcon: LoadIconW(hi, PCWSTR(1 as _)).unwrap_or_default(),
            lpszClassName: w!("NovaUI"),
            ..Default::default()
        };
        RegisterClassW(&wc);
        MIN_SIZE.with(|m| *m.borrow_mut() = (opts.min_width, opts.min_height));
        let title = wide(&opts.title);
        // Where it last stood, made there (so on that display, at its DPI: no WM_DPICHANGED
        // rescales it), maximized if it was; else the size in dips at the primary monitor's DPI,
        // where the system puts a new window (WM_DPICHANGED corrects it on another monitor).
        let (style, (x, y, w, h)) = match opts.bounds.filter(reachable) {
            Some(b) => {
                let max = if b.maximized { WS_MAXIMIZE } else { WINDOW_STYLE(0) };
                (WS_OVERLAPPEDWINDOW | max, (b.x, b.y, b.width, b.height))
            }
            None => {
                let dpi = GetDpiForSystem().max(96);
                let (w, h) = (opts.width * dpi as i32 / 96, opts.height * dpi as i32 / 96);
                (WS_OVERLAPPEDWINDOW, (CW_USEDEFAULT, CW_USEDEFAULT, w, h))
            }
        };
        // A composited window has no redirection surface: DirectComposition draws all of it.
        let ex = if composition { WS_EX_NOREDIRECTIONBITMAP } else { WINDOW_EX_STYLE(0) };
        let hwnd = CreateWindowExW(ex, w!("NovaUI"), PCWSTR(title.as_ptr()), style, x, y, w, h, None, None, hi, None)
            .map_err(|e| format!("window: {e}"))?;

        // Dark caption colours for the (invisible) native frame and the snap previews.
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        // Windows 11 (build 22000+): rounded corners and DWM's 1-px edge in WinUI's dark stroke
        // (both dropped by DWM itself while maximized or snapped full). Earlier systems refuse
        // the attributes; the edge is then drawn by the tree (`set_frame_stroke`).
        let rounded = set_corners(hwnd, 2); // DWMWCP_ROUND
        let stroke: u32 = 0x00_3A3A3A; // COLORREF 0x00BBGGRR
        let stroked = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(34), &stroke as *const _ as _, 4).is_ok();
        WIN11.store(rounded && stroked, Ordering::Relaxed);
        // A 1-px top margin keeps DWM's shadow on a borderless client-area window.
        let m = windows::Win32::UI::Controls::MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &m);
        disable_touch_feedback(hwnd);
        DragAcceptFiles(hwnd, true);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
        Ok(hwnd)
    }
}

struct Runner {
    host: Host,
    ui: Ui,
    app: Box<dyn App>,
    /// When the next turn runs (the refresh deadline, `runner::Pacer`).
    pacer: Pacer,
}

impl Runner {
    /// One turn (`runner::turn`), unless the window is gone.
    fn step(&mut self) {
        if !self.host.closing {
            runner::turn(&mut self.host, &mut self.ui, self.app.as_mut(), &mut self.pacer);
        }
    }
}

impl runner::Host for Host {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    /// A size step is drawn at once, in step with the border; so is every frame inside the modal
    /// size/move loop (waiting there would hold the border), and a minimised window's.
    fn live(&self) -> bool {
        let sizing = viewport_queued();
        sizing || CTX.with(|c| c.borrow().in_sizemove) || is_iconic(self.hwnd)
    }

    fn events(&mut self, ui: &mut Ui, _app: &mut dyn App, pacer: &mut Pacer) {
        let hwnd = self.hwnd;
        let msgs = QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()));
        let mut resized = None;
        let mut instant_layout = false;
        let mut display_changed = false;
        let mut moved = false;
        let mut minimized_now = false;
        for msg in msgs {
            match msg {
                Msg::In(i) => {
                    // Activated: the SDR white may have changed meanwhile (Settings sends nothing).
                    self.output_check |= !self.overlay && matches!(i, Input::Focus(true));
                    ui.input(i)
                }
                Msg::Size(w, h, kind) => match self.window_state.resize(kind, w, h) {
                    SizeUpdate::Ignore => {}
                    SizeUpdate::Minimized => {
                        resized = None;
                        minimized_now = true;
                    }
                    SizeUpdate::Apply { width, height, maximized, instant } => {
                        resized = Some((width, height));
                        ui.window.maximized = maximized;
                        instant_layout |= instant;
                    }
                },
                Msg::Dpi => {
                    resized = Some(client(hwnd));
                    display_changed = true;
                }
                Msg::DisplayChanged => display_changed = true,
                Msg::Paint => ui.tree.expose(),
                Msg::SizeMoveEnd => ui.tree.resize_ended(runner::Host::now(self)),
                Msg::Moved => {
                    if self.overlay {
                        let place = Some(overlay::place(hwnd));
                        if place != ui.window.place {
                            ui.window.place = place;
                            ui.events.push(crate::Event::Moved);
                        }
                    } else {
                        moved = true;
                    }
                }
                Msg::Wake => {
                    super::woken(&self.pending, ui);
                }
                Msg::Quit => {
                    ui.window.req.close = true;
                }
            }
        }
        // Minimized, nothing is drawn until it comes back, and a player plays on for hours so:
        // the driver lets go of what it keeps for drawing (`trim`: its pools, `IDXGIDevice3::Trim`)
        // and the process's pages go back to the system (only what keeps running comes back,
        // the sound's). Windows trimmed a minimized window by itself once; Windows 11 does not.
        if minimized_now && !self.overlay {
            self.be.trim();
            trim_working_set();
            CTX.with(|c| c.borrow_mut().minimize_trimmed = true);
        }
        // An ordinary window's bounds, for the app to keep (`Window::bounds`).
        if !self.overlay && (moved || resized.is_some()) {
            let bounds = bounds_of(hwnd, ui.window.bounds);
            if bounds != ui.window.bounds {
                ui.window.bounds = bounds;
                ui.events.push(crate::Event::Moved);
            }
        }
        self.resizing = false;
        if let Some((w, h)) = resized {
            if w > 0 && h > 0 && !self.window_state.minimized && !is_iconic(hwnd) {
                let scale = scale_of(hwnd);
                self.resizing = (w, h) != ui.tree.window_size() || scale != ui.tree.scale();
                if instant_layout {
                    ui.snap_layout();
                }
                if self.resizing {
                    ui.resize(w, h, scale);
                }
            }
        }
        // Enumerating display modes is configuration work, not per-turn frame work.
        // Monitor changes are cheap to detect; refresh only on those or display/DPI events.
        let monitor = monitor_of(hwnd);
        if display_changed || monitor != self.refresh_monitor {
            pacer.set_hz(refresh_hz(hwnd));
            self.refresh_monitor = monitor;
            self.output_check = !self.overlay;
            ui.window.work_area = overlay::work_area(hwnd);
        }
        // HDR or SDR: the backend draws for the output the window is on now.
        if std::mem::take(&mut self.output_check) || self.outputs.stale() {
            let hdr = self.outputs.of(hwnd);
            if hdr != self.hdr {
                match hdr {
                    Some(o) => eprintln!("novaui: HDR output (SDR white {} nits, peak {} nits)", o.sdr_white, o.peak),
                    None if self.hdr.is_some() => eprintln!("novaui: SDR output"),
                    None => {}
                }
            }
            self.hdr = hdr;
            if self.be.set_output(self.hdr) {
                ui.tree.invalidate_all();
            }
        }
    }

    fn requests(&mut self, ui: &mut Ui, req: super::Requests) {
        let hwnd = self.hwnd;
        if req.minimize {
            // SAFETY: a handle and a plain value.
            let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        }
        if req.toggle_maximize {
            let show = if is_zoomed(hwnd) { SW_RESTORE } else { SW_MAXIMIZE };
            // SAFETY: a handle and a plain value.
            let _ = unsafe { ShowWindow(hwnd, show) };
        }
        if let Some(f) = req.fullscreen {
            self.set_fullscreen(f);
            ui.window.fullscreen = f;
        }
        if let (Some((w, h)), true) = (req.size, self.overlay) {
            let k = scale_of(hwnd);
            overlay::set_size(hwnd, (w * k).round() as i32, (h * k).round() as i32);
        }
        if let (Some(on), true) = (req.click_through, self.overlay) {
            overlay::set_click_through(hwnd, on);
        }
        if let Some(t) = req.title {
            if let Some(a) = &mut self.access {
                a.set_title(t.clone());
            }
            let t = wide(&t);
            // SAFETY: `t` is NUL-terminated and outlives the call, which copies it.
            let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(t.as_ptr())) };
        }
    }

    fn access(&mut self) -> Option<&mut crate::access::Bridge> {
        self.access.as_mut()
    }

    fn close(&mut self) {
        self.closing = true;
        // SAFETY: the window's own handle on its thread; nothing uses it after this turn.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }

    fn cursor_and_ime(&mut self, ui: &Ui) {
        let hwnd = self.hwnd;
        CTX.with(|c| c.borrow_mut().cursor = ui.effective_cursor());
        // The IME composes only into a text field: elsewhere its context is detached, so keys
        // reach the app's shortcuts (Space, arrows) instead of the IME.
        if let Some(id) = ui.ime_target() {
            // Re-enabling or switching focus between fields cancels any stale composition.
            if self.last_ime_target != Some(Some(id)) {
                ime_enable(hwnd, false);
                ime_enable(hwnd, true);
                self.last_ime_target = Some(Some(id));
                self.last_ime_at = None;
            }
        } else if self.last_ime_target != Some(None) {
            ime_enable(hwnd, false);
            self.last_ime_target = Some(None);
            self.last_ime_at = None;
        }
        if ui.io.ime_at != self.last_ime_at {
            self.last_ime_at = ui.io.ime_at;
            if let Some((x, y, h)) = ui.io.ime_at {
                // The candidate window stands under the caret and never covers its line.
                let cf = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: POINT { x, y }, rcArea: RECT::default() };
                let cand = CANDIDATEFORM {
                    dwIndex: 0,
                    dwStyle: CFS_EXCLUDE,
                    ptCurrentPos: POINT { x, y: y + h },
                    rcArea: RECT { left: x, top: y, right: x + 1, bottom: y + h },
                };
                // SAFETY: the window's input context, taken and released here; the forms are live
                // locals the IME copies.
                unsafe {
                    let imc = ImmGetContext(hwnd);
                    if !imc.is_invalid() {
                        let _ = ImmSetCompositionWindow(imc, &cf);
                        let _ = ImmSetCandidateWindow(imc, &cand);
                        let _ = ImmReleaseContext(hwnd, imc);
                    }
                }
            }
        }
    }

    fn clipboard_out(&mut self, text: String) {
        set_clipboard_text(self.hwnd, &text);
    }

    fn clipboard_in(&mut self) -> Option<String> {
        clipboard_text()
    }

    fn picks(&mut self, ui: &mut Ui) {
        serve_picks(self.hwnd, ui);
    }

    /// Windows 10 draws no edge on a frameless window; Windows 11 draws its own (DWM).
    fn edge(&self, ui: &Ui) -> Option<crate::geom::Color> {
        let edge = !WIN11.load(Ordering::Relaxed) && ui.window.framed();
        edge.then_some(super::FRAME_EDGE)
    }

    fn may_draw(&mut self, ui: &Ui, pacer: &mut Pacer) -> bool {
        // Inside the modal loop, frames that are not the border's own (the refresh thread's:
        // playback, animations) go only when the GPU has retired the last present. Unthrottled,
        // they queued faster than the GPU drained and the driver's queue grew by ~100 MB.
        // They are also held to one per refresh: a timer plus every WM_PAINT once drove ~1700
        // immediate presents a second during a drag. A turn more than half a refresh after the
        // last present is a new refresh (the refresh thread's turns come one period apart, a
        // frame's own drawing time after it; a whole period here would skip every other one).
        let in_sizemove = CTX.with(|c| c.borrow().in_sizemove);
        let pending_viewport = viewport_queued();
        let modal_tick = !self.resizing && in_sizemove;
        let next_refresh = pacer.last_frame_at + pacer.period;
        let early = modal_tick && ui.now < next_refresh - 0.5 * pacer.period;
        let gated = modal_tick && (early || !self.be.frame_ready());
        pacer.hold = gated.then_some(next_refresh);
        // ShowWindow/fullscreen requests can synchronously enqueue another size while
        // this runner is borrowed. Process that final viewport before drawing, not an old
        // layout into a window whose native bounds have already changed.
        if is_iconic(self.hwnd) || gated || pending_viewport {
            return false;
        }
        // A resize frame is synchronous with the border: it is drawn before WM_SIZE returns. It
        // first waits until the last present retired, though: a border moved faster than the
        // display refreshes otherwise queued frame after frame, and what the compositor showed
        // fell that many refreshes behind the window's edge (a strip of desktop inside it).
        // Holding WM_SIZE that long lets the modal loop gather the moves meanwhile: the next
        // frame is of the newest size.
        if self.resizing && !self.be.frame_ready() {
            self.be.wait_frame();
        }
        self.be.set_immediate(self.resizing || in_sizemove);
        true
    }

    fn backend(&mut self) -> &mut dyn Backend {
        self.be.as_mut()
    }

    fn renew_backend(&mut self) -> bool {
        let (w, h) = client(self.hwnd);
        // Its composition target holds the window, which takes one.
        runner::replace_backend(&mut self.be, || {
            let pre = if self.composition { composed(self.backend, self.overlay) } else { None };
            Some(make_backend(self.backend, self.hwnd, w, h, pre))
        });
        // The new backend starts SDR; sync `self.hdr` if HDR could not be re-enabled on it.
        if !self.be.set_output(self.hdr) && self.hdr.is_some() {
            self.hdr = None;
        }
        true
    }

    fn visible(&self) -> bool {
        !self.window_state.minimized
    }
}

fn refresh_hz(hwnd: HWND) -> f64 {
    use windows::Win32::Graphics::Gdi::*;
    // SAFETY: the structures are live locals with their size fields set; MONITORINFOEXW begins
    // with MONITORINFO, as GetMonitorInfoW expects when cbSize says EX; the device name it
    // writes is NUL-terminated and read before `mi` goes.
    unsafe {
        let mon = monitor_of(hwnd);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if GetMonitorInfoW(mon, &mut mi as *mut _ as *mut MONITORINFO).as_bool()
            && EnumDisplaySettingsW(PCWSTR(mi.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool()
        {
            return super::refresh_or_60(Some(dm.dmDisplayFrequency as f64));
        }
    }
    60.0
}

/// The loop's sleep: until a message comes or `secs` pass, to the microsecond. A timeout given to
/// `MsgWaitForMultipleObjectsEx` is whole milliseconds served on the system's timer tick (15.6 ms
/// unless something raised the resolution): a wait for the next refresh (4.2 ms at 240 Hz) slept
/// 15 ms, three refreshes dropped at every wheel notch. A high-resolution waitable timer (Windows
/// 10 1803 and later) wakes on time without raising the tick for the whole system; without one
/// the wait falls back to milliseconds.
struct LoopSleep(Option<HANDLE>);

impl LoopSleep {
    fn new() -> LoopSleep {
        use windows::Win32::System::Threading::*;
        // SAFETY: no attributes or name; the handle is ours and closed in `Drop`.
        let h =
            unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) };
        LoopSleep(h.ok().filter(|h| !h.is_invalid()))
    }

    fn until_message(&self, secs: Option<f64>) {
        use windows::Win32::System::Threading::*;
        let (Some(timer), Some(s)) = (self.0, secs) else {
            let ms = secs.map_or(INFINITE, |s| (s * 1000.0).ceil() as u32);
            // SAFETY: no handles (None); waits on this thread's message queue.
            unsafe { MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            return;
        };
        // Relative due time in 100 ns units (negative: relative).
        let due = -((s * 1e7).round() as i64).max(1);
        // SAFETY: our timer handle; `due` a live local; no completion routine.
        if unsafe { SetWaitableTimer(timer, &due, 0, None, None, false) }.is_err() {
            // SAFETY: as above, without the timer.
            unsafe { MsgWaitForMultipleObjectsEx(None, (s * 1000.0).ceil() as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            return;
        }
        // SAFETY: one live handle of ours; waits on it and this thread's message queue.
        unsafe { MsgWaitForMultipleObjectsEx(Some(&[timer]), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    }
}

impl Drop for LoopSleep {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            // SAFETY: our own handle, closed once.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(h) };
        }
    }
}

/// `platform::open` on its thread: the shell's "open" verb.
pub(super) fn open_now(target: &std::ffi::OsStr) -> Result<(), String> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::ShellExecuteW;
    let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(target).chain([0]).collect();
    // SAFETY: COM is set up for this thread and torn down once; the target is a NUL-terminated
    // string alive for the call, the verb a static one; no window is passed.
    let r = unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let r = ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL);
        if com {
            CoUninitialize();
        }
        r
    };
    // ShellExecute's answer above 32 is success; at or below it, an error code.
    if r.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecute error {}", r.0 as isize))
    }
}

/// Opens the pickers the app asked for (`Ui::pick`), each modal to the window as the system's
/// pickers are, and queues their answers as the app's messages.
fn serve_picks(hwnd: HWND, ui: &mut Ui) {
    for (pick, done, _site) in std::mem::take(&mut ui.io.picks) {
        let paths = pick.answer(|d, m, f| open_dialog(hwnd, d, m, f), |n, f| save_dialog(hwnd, n, f));
        ui.events.push(crate::Event::Message(done(paths)));
    }
}

/// Modal file-open dialog (folders instead of files when `folders`; several when `multi`): the
/// chosen paths, none when cancelled.
fn open_dialog(owner: HWND, folders: bool, multi: bool, filters: &[(String, String)]) -> Vec<PathBuf> {
    use windows::Win32::System::Com::*;
    // SAFETY: COM is initialised on this (the UI) thread; the filter strings (`wide`) are
    // NUL-terminated and outlive `specs` and the dialog's use of them; every string the dialog
    // returns is read, then freed once with CoTaskMemFree.
    unsafe {
        let Ok(d): windows::core::Result<IFileOpenDialog> =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
        else {
            return Vec::new();
        };
        let mut o = d.GetOptions().unwrap_or_default();
        o |= FOS_FORCEFILESYSTEM;
        if folders {
            o |= FOS_PICKFOLDERS;
        }
        if multi {
            o |= FOS_ALLOWMULTISELECT;
        }
        let _ = d.SetOptions(o);
        let filter_specs = FilterSpecs::of(filters);
        let specs = &filter_specs.specs;
        if !specs.is_empty() && !folders {
            let _ = d.SetFileTypes(specs);
        }
        if d.Show(owner).is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Ok(items) = d.GetResults() {
            let n = items.GetCount().unwrap_or(0);
            for i in 0..n {
                if let Ok(it) = items.GetItemAt(i) {
                    if let Ok(p) = it.GetDisplayName(SIGDN_FILESYSPATH) {
                        out.push(PathBuf::from(p.to_string().unwrap_or_default()));
                        CoTaskMemFree(Some(p.0 as _));
                    }
                }
            }
        }
        out
    }
}

/// Modal file-save dialog; a name typed without an extension takes the first filter's.
fn save_dialog(owner: HWND, name: &str, filters: &[(String, String)]) -> Option<PathBuf> {
    use windows::Win32::System::Com::*;
    // SAFETY: as `open_dialog`: COM on this thread, NUL-terminated strings that outlive the
    // dialog's use, the returned name freed once.
    unsafe {
        let d: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let filter_specs = FilterSpecs::of(filters);
        let specs = &filter_specs.specs;
        if !specs.is_empty() {
            let _ = d.SetFileTypes(specs);
        }
        // `*.m3u8;*.m3u` → `m3u8`.
        if let Some(ext) = crate::app::FilePick::save_extension(filters) {
            let e = wide(ext);
            let _ = d.SetDefaultExtension(PCWSTR(e.as_ptr()));
        }
        let n = wide(name);
        let _ = d.SetFileName(PCWSTR(n.as_ptr()));
        d.Show(owner).ok()?;
        let it = d.GetResult().ok()?;
        let p = it.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(PathBuf::from)
    }
}

fn system_cursor(c: Cursor) -> HCURSOR {
    use std::sync::OnceLock;
    static CURSORS: OnceLock<[isize; 5]> = OnceLock::new();
    let handles = CURSORS.get_or_init(|| {
        // SAFETY: system cursor identifiers (`None` module), valid for the life of the process.
        unsafe {
            [IDC_ARROW, IDC_HAND, IDC_IBEAM, IDC_SIZEALL, IDC_SIZENS]
                .map(|id| LoadCursorW(None, id).unwrap_or_default().0 as isize)
        }
    });
    let idx = match c {
        Cursor::Arrow => 0,
        Cursor::Hand => 1,
        Cursor::Text => 2,
        Cursor::Grab | Cursor::Grabbing => 3,
        Cursor::ScrollNS => 4,
    };
    HCURSOR(handles[idx] as _)
}

/// Attaches the window's default input context (a field has the focus) or cancels any active
/// composition and detaches it.
fn ime_enable(hwnd: HWND, on: bool) {
    if !on {
        // SAFETY: a handle; the context is released immediately after cancelling composition.
        unsafe {
            let imc = ImmGetContext(hwnd);
            if !imc.is_invalid() {
                let _ = ImmNotifyIME(imc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                let _ = ImmReleaseContext(hwnd, imc);
            }
        }
    }
    let flags = if on { IACE_DEFAULT } else { 0 };
    // SAFETY: a handle, a null context and flags; Windows keeps the window's default context.
    let _ = unsafe { ImmAssociateContextEx(hwnd, HIMC::default(), flags) };
}

pub fn set_clipboard_text(hwnd: HWND, s: &str) {
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    let w = wide(s);
    // SAFETY: the clipboard is opened and closed here; the block is allocated with room for
    // `w` (its NUL included) and written only while locked; once SetClipboardData takes it, the
    // clipboard owns it and we touch it no more.
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
            let p = GlobalLock(h) as *mut u16;
            if p.is_null() {
                let _ = GlobalFree(h);
            } else {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(h);
                // The clipboard owns the memory only when SetClipboardData succeeds.
                if SetClipboardData(13, HANDLE(h.0 as _)).is_err() {
                    let _ = GlobalFree(h);
                }
            }
        }
        let _ = CloseClipboard();
    }
}

/// The user's display language as a BCP 47 tag (`zh-CN`, `en-US`); empty if unknown.
pub fn locale() -> String {
    use windows::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};
    let mut buf = [0u16; 85];
    // SAFETY: `buf` is LOCALE_NAME_MAX_LENGTH (85) units, the most the call writes.
    let n = unsafe { LCIDToLocaleName(GetUserDefaultUILanguage() as u32, Some(&mut buf), 0) };
    String::from_utf16_lossy(&buf[..(n.max(1) as usize - 1)])
}

fn clipboard_text() -> Option<String> {
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    // SAFETY: the clipboard is opened and closed here; its block is read only while locked and
    // no further than GlobalSize says it holds, then unlocked once.
    unsafe {
        OpenClipboard(None).ok()?;
        let r = (|| {
            let h = GetClipboardData(13).ok()?; // CF_UNICODETEXT
            let block = HGLOBAL(h.0 as _);
            let p = GlobalLock(block) as *const u16;
            if p.is_null() {
                return None;
            }
            // The block is the other application's: read no further than its size, whether or
            // not it ends the text with a NUL.
            let s = unicode_text(std::slice::from_raw_parts(p, GlobalSize(block) / 2));
            let _ = GlobalUnlock(block);
            Some(s)
        })();
        let _ = CloseClipboard();
        r
    }
}

/// The text of a `CF_UNICODETEXT` block: up to its first NUL, or all of it when its writer left
/// none.
fn unicode_text(units: &[u16]) -> String {
    let n = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..n])
}

#[cfg(test)]
mod clipboard_tests {
    /// Regression: the read scanned for a NUL with no bound, so a foreign block
    /// without one was read past its end.
    #[test]
    fn unicode_text_stops_at_the_nul_or_the_end_of_the_block() {
        let text: Vec<u16> = "\u{6B4C}\u{8BCD} lyric".encode_utf16().collect();
        assert_eq!(super::unicode_text(&text), "\u{6B4C}\u{8BCD} lyric");
        let mut ended = text.clone();
        ended.extend([0, 'x' as u16]);
        assert_eq!(super::unicode_text(&ended), "\u{6B4C}\u{8BCD} lyric");
        assert_eq!(super::unicode_text(&[]), "");
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::super::Bounds;

    /// Kept bounds open the window only where it can be reached: on a display (a display
    /// since unplugged, or a rectangle above every one, is not).
    #[test]
    fn kept_bounds_open_only_on_a_display() {
        let primary = Bounds { x: 100, y: 100, width: 800, height: 600, maximized: false };
        assert!(super::reachable(&primary), "on the primary display");
        assert!(!super::reachable(&Bounds { x: 100_000, ..primary }), "where no display is");
        assert!(!super::reachable(&Bounds { y: -5_000, ..primary }), "its top strip off every display");
        assert!(!super::reachable(&Bounds { width: 100_000, ..primary }), "bigger than the display");
    }
}

#[cfg(test)]
mod loop_tests {
    /// The loop sleeps to the refresh, not to the system's timer tick: a 2 ms wait (a refresh at
    /// 480 Hz) ends near 2 ms. On the 15.6 ms default tick it took ~15 ms, and at every wheel
    /// notch the queue's glide lost three refreshes at 240 Hz.
    #[test]
    fn the_loop_sleeps_to_the_microsecond() {
        let sleep = super::LoopSleep::new();
        let mut took: Vec<f64> = (0..15)
            .map(|_| {
                let t = std::time::Instant::now();
                sleep.until_message(Some(0.002));
                t.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        took.sort_by(f64::total_cmp);
        let median = took[took.len() / 2];
        assert!(median < 5.0, "a 2 ms sleep took {median:.2} ms (median of {took:?})");
    }
}
