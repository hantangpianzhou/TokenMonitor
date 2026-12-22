use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};

pub mod autostart;
pub use autostart::{autostart_enabled, set_autostart};

pub mod single_instance;
pub use single_instance::{acquire_single_instance, activate_running_instance};

pub mod tray;

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: isize,
        dw_attribute: u32,
        pv_attribute: *const c_int,
        cb_attribute: u32,
    ) -> i32;
}

// Native window helpers for the floating usage ball. These manipulate the
// window by its `HWND` (captured at creation) so they work independently of
// GPUI's window API, which this revision does not expose for always-on-top,
// show/hide, frameless dragging, or circular clipping.
#[link(name = "user32")]
unsafe extern "system" {
    fn SetWindowPos(
        hwnd: isize,
        insert_after: isize,
        x: c_int,
        y: c_int,
        cx: c_int,
        cy: c_int,
        flags: u32,
    ) -> i32;
    fn ShowWindow(hwnd: isize, n_cmd_show: c_int) -> i32;
    /// Brings a window to the foreground (used by one-click credential
    /// reminders to focus an already-open credentials window).
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn GetClientRect(hwnd: isize, lprect: *mut Rect) -> i32;
    /// The client area's top-left in **screen** px. Together with `GetWindowRect`
    /// it gives the client's origin *inside the window* — the space dock snapping
    /// and the drag maths work in.
    fn ClientToScreen(hwnd: isize, lppoint: *mut Point) -> i32;
    fn GetDpiForWindow(hwnd: isize) -> u32;
    fn GetTickCount() -> u32;
    /// Reads a window's style words — used for `GWL_EXSTYLE` to see which band
    /// (`TOPMOST`/`NOTOPMOST`) the window currently sits in.
    fn GetWindowLongW(hwnd: isize, n_index: c_int) -> c_int;
    /// Writes a window's style word — `GWL_STYLE` chrome stripping (see
    /// [`make_frameless`]).
    fn SetWindowLongW(hwnd: isize, n_index: c_int, dw_new_long: c_int) -> c_int;
    /// Marks the whole client rect invalid so the next frame's present cannot
    /// be reduced to a damage sub-rect (see [`invalidate_whole_window`]).
    fn InvalidateRect(hwnd: isize, lprect: *const Rect, berase: i32) -> i32;
}

#[repr(C)]
struct Rect {
    left: c_int,
    top: c_int,
    right: c_int,
    bottom: c_int,
}

const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOSIZE: u32 = 0x0001;
/// `GetWindowLongW` index of the extended style word.
const GWL_EXSTYLE: c_int = -20;
/// `GetWindowLongW` index of the ordinary style word.
const GWL_STYLE: c_int = -16;
/// Style bits that draw the non-client chrome: the caption bar (`WS_CAPTION`)
/// and the resizable frame (`WS_THICKFRAME`). gpui's `PopUp` window carries
/// both — which is why the floating window's client origin sat at `(8, 31)`
/// inside its rect — and DWM paints their backdrop, the white base and the
/// dark caption strip the fixed window exposed (see §9.34).
const WS_CAPTION: c_int = 0x00C0_0000;
const WS_THICKFRAME: c_int = 0x0004_0000;
const WS_SYSMENU: c_int = 0x0008_0000;
const WS_MINIMIZEBOX: c_int = 0x0002_0000;
const WS_MAXIMIZEBOX: c_int = 0x0001_0000;
/// `WM_NCCALCSIZE`: the OS asks how the window rect maps onto the client rect.
/// Answering `0` (with `wparam` set) makes the client **the whole window** —
/// the frame gets no pixels to draw into.
const WM_NCCALCSIZE: u32 = 0x0083;
/// `DWMWA_NCRENDERING_POLICY` / `DWMNCRP_DISABLED`: tells DWM to stop drawing
/// the non-client area (the caption strip and frame base) entirely.
const DWMWA_NCRENDERING_POLICY: u32 = 2;
const DWMNCRP_DISABLED: c_int = 2;
/// Extended-style bit marking a window as living in the topmost band.
const WS_EX_TOPMOST: c_int = 0x0008;
/// `SetWindowPos` flag that reruns the frame path — the nudge that makes DWM
/// recomposite a window whose composition queue it has dropped (see
/// [`nudge_dwm_recomposition`]).
const SWP_FRAMECHANGED: u32 = 0x0020;
const HWND_TOPMOST: isize = -1;
const HWND_NOTOPMOST: isize = -2;
const SW_SHOW: c_int = 5;
const SW_HIDE: c_int = 0;
/// Restore (un-minimize / un-hide) a window before focusing it.
const SW_RESTORE: c_int = 9;
/// `GetSystemMetrics` index for the system double-click width (px). Used as the
/// distance tolerance when timing the ball's two presses into a double-click.
const SM_CXDOUBLECLK: c_int = 36;

/// Pin a window above all others (used for the always-on-top floating ball).
pub fn set_always_on_top(hwnd: isize, on_top: bool) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST },
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
    }
}

/// Show or hide a window by its native handle (Win32 `ShowWindow`).
pub fn show_window(hwnd: isize, visible: bool) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
    }
}

/// Restore a hidden/minimized window and bring it to the foreground. Used by
/// the one-click credit reminder to focus an already-open credentials window
/// (a bare `ShowWindow(SW_SHOW)` leaves it behind the main window).
pub fn activate_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
    }
}

/// Logical-px size of a window's client area, or `None` if it is not laid out
/// yet.
///
/// Anything drawn inside the window must be laid out against this same
/// rectangle — otherwise the ball and the window it sits in are centred on two
/// different rectangles. That mismatch is invisible in the arithmetic but very
/// visible on screen: the window edge then shaves one side of the ball (a hard,
/// aliased rim) and eats the glow on exactly that side.
///
/// GPUI's `Window::viewport_size()` is *not* a safe substitute. It reports the
/// size GPUI believes the window has, which can disagree with the real client
/// area (DPI rounding, a popup the OS sized differently). Deriving the ball from
/// the viewport instead of the client rect is what produced the one-sided cut.
pub fn client_size_logical(hwnd: isize, scale: f32) -> Option<(f32, f32)> {
    if hwnd == 0 || !(scale > 0.0) {
        return None;
    }
    let mut rc = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetClientRect(hwnd, &mut rc);
    }
    let w = (rc.right - rc.left) as f32;
    let h = (rc.bottom - rc.top) as f32;
    if w <= 0.0 || h <= 0.0 {
        None
    } else {
        Some((w / scale, h / scale))
    }
}

/// The client rect's size in **device px**. `None` when there is no
/// believable client area to measure (the handle is gone, or the window has
/// not been laid out yet).
///
/// The view compares this against the size a frame asked for, so a client rect
/// that changed size behind the app's back — a DPI change resizing the window
/// when the ball is dragged across monitors, an OS-clamped resize — is visible
/// as a mismatch rather than as a silently wrong layout.
pub fn client_size_device(hwnd: isize) -> Option<(i32, i32)> {
    if hwnd == 0 {
        return None;
    }
    let mut rc = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetClientRect(hwnd, &mut rc);
    }
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    (w > 0 && h > 0).then_some((w, h))
}

// ── Custom drag via Win32 subclass ───────────────────────────────────────────
//
// The ball is dragged by a Win32 subclass on the ball HWND. The subclass owns the
// whole interaction, so it does not depend on GPUI's `WindowControlArea::Drag` or
// on the ball's client area being hit-testable:
//
// 1. `WM_NCHITTEST` → the subclass answers `HTCAPTION` on the ball and
//    `HTTRANSPARENT` everywhere else. `HTTRANSPARENT` is what makes clicks
//    outside the ball fall through to whatever is underneath (the 360 / Thunder
//    look) without any Win32 region; `HTCAPTION` forces the OS to route a press
//    as a **non-client** `WM_NCLBUTTONDOWN` instead of a client
//    `WM_LBUTTONDOWN`. That non-client path is the one we could prove reaches
//    the window on this transparent popup; the client path is not relied on.
// 2. On `WM_NCLBUTTONDOWN` (or the client `WM_LBUTTONDOWN` fallback) the subclass
//    calls `SetCapture`, records the cursor→window offset, and **swallows** the
//    message (`return 0`). Swallowing is what stops `DefWindowProc` from starting
//    the OS caption-move loop — that loop, on a transparent frameless window with
//    no visible caption, is what flashed the black square.
// 3. From then on the OS delivers move messages to the captured window — as
//    `WM_NCMOUSEMOVE` while it stays in non-client mode, or `WM_MOUSEMOVE` once it
//    crosses into the client area. The subclass handles **both** and relocates the
//    window with `SetWindowPos`, so the ball follows the cursor. (Handling only one
//    of the two is what made earlier attempts look "stuck": the drag began on the
//    non-client path, so every move arrived as `WM_NCMOUSEMOVE`.)
// 4. `WM_NCLBUTTONUP` / `WM_LBUTTONUP` release the capture.
// 5. A double-click opens the main window: the first press starts a drag, and
//    the second press (still within `GetDoubleClickTime` and the same spot) is
//    detected either by timing the two presses in `WM_NCLBUTTONDOWN` or by the
//    OS `WM_*BUTTONDBLCLK` message — both call `show_main_window` (the same
//    path the tray's left-click uses) and cancel the in-progress drag so the
//    ball never moves. So a quick double-click brings the app forward while a
//    press-and-drag repositions the ball.
//
// `SetWindowSubclass` (not `SetWindowLongPtrW`) composes with GPUI's own window
// proc instead of replacing it, so the window keeps receiving every other
// message (hover, show/hide, paint) and stays responsive. Clicks outside the
// ball's circle pass through to the desktop via the subclass's `WM_NCHITTEST`
// (`HTTRANSPARENT` beyond the ball) + the transparent window style (the
// 360 / Thunder look).

#[link(name = "user32")]
unsafe extern "system" {
    fn GetWindowRect(hwnd: isize, lprect: *mut Rect) -> i32;
    fn IsWindow(hwnd: isize) -> i32;
    fn GetCursorPos(lp_point: *mut Point) -> i32;
    fn SetCapture(hwnd: isize) -> isize;
    fn ReleaseCapture() -> i32;
    // Double-click detection for the floating ball: time the two presses
    // ourselves (robust whether or not the window class carries CS_DBLCLKS).
    fn GetMessageTime() -> i32;
    fn GetDoubleClickTime() -> u32;
    fn GetSystemMetrics(n_index: c_int) -> c_int;
}

#[link(name = "comctl32")]
unsafe extern "system" {
    fn InitCommonControls();
    fn SetWindowSubclass(
        hwnd: isize,
        pfn: *const (),
        u_id_subclass: usize,
        dw_ref_data: usize,
    ) -> i32;
    fn DefSubclassProc(hwnd: isize, msg: u32, wparam: usize, l_param: isize) -> isize;
}

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

const WM_NCHITTEST: u32 = 0x0084;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_NCLBUTTONDOWN: u32 = 0x00A1;
const WM_NCLBUTTONUP: u32 = 0x00A2;
const WM_NCMOUSEMOVE: u32 = 0x00A0;
// Double-click messages (the OS synthesises these when the window class carries
// `CS_DBLCLKS`; otherwise we detect the double-click by timing two presses).
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_NCLBUTTONDBLCLK: u32 = 0x00A3;
// Right-button messages. `WM_NCHITTEST` answers `HTCAPTION` on the ball, so a
// right press arrives on the *non-client* forms (`WM_NCRBUTTONDOWN`/`UP`); the
// client forms and `WM_CONTEXTMENU` (the keyboard path — Shift+F10 / the menu
// key — which skips the button messages entirely) cover every other route a
// context menu can take.
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_NCRBUTTONDOWN: u32 = 0x00A4;
const WM_NCRBUTTONUP: u32 = 0x00A5;
const WM_CONTEXTMENU: u32 = 0x007B;
const WM_COMMAND: u32 = 0x0111;
/// `HTCAPTION` (2): the hit-test answer that makes the OS treat a press as a
/// non-client caption press, delivering `WM_NCLBUTTONDOWN`.
const HTCAPTION: isize = 2;
/// `HTTRANSPARENT` (-1): the hit-test answer that makes the OS hand the mouse
/// message to whatever is underneath the point — the click-through half of the
/// ball's shape, now that no `SetWindowRgn` carves the window.
const HTTRANSPARENT: isize = -1;
/// Slack (logical px) the hit-test circle keeps beyond the card's own radius,
/// so the clickable area matches the visible halo rather than just the solid
/// disc — the same generosity the old region's glow room gave.
const HIT_SLACK: f32 = 12.0;
/// `SWP_NOZORDER` is `0x0004`. Note `0x0002` is **`SWP_NOMOVE`** — using the
/// wrong value here silently turns the drag into a no-op: `SetWindowPos` still
/// succeeds and returns non-zero, but with `SWP_NOMOVE` set it ignores the x/y
/// and the window never moves. That exact mistake is what made several earlier
/// "the messages all arrive but the ball won't budge" attempts fail.
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
/// Unique id for this subclass (arbitrary; just must not collide with GPUI's
/// own subclass ids).
const DRAG_SUBCLASS_ID: usize = 0xF10A;

/// `(offset_x, offset_y)` = cursor minus window origin captured at drag start.
static DRAG_OFFSET: OnceLock<Mutex<(i32, i32)>> = OnceLock::new();

/// Whether a left-button drag is in progress (the captured window is following
/// the cursor).
static DRAGGING: OnceLock<Mutex<bool>> = OnceLock::new();

/// `(message_time, cursor_x, cursor_y)` of the previous left-button press on the
/// ball. Used to detect a double-click by comparing the current press against it
/// (time within `GetDoubleClickTime`, position within `SM_CXDOUBLECLK`). `None`
/// until the first press.
static LAST_CLICK: OnceLock<Mutex<Option<(i32, i32, i32)>>> = OnceLock::new();

/// Hit-rect (logical px, relative to the ball window's client rect, top-left
/// origin) of the refresh icon. Written by `FloatingView` on every render and
/// read by `ball_drag_subclass` so a press on the icon routes to a refresh
/// (via `TrayCommand::Refresh`) instead of a drag or a double-click-open. `None`
/// until the first render.
static FLOATING_REFRESH_HIT: OnceLock<Mutex<Option<(f32, f32, f32, f32)>>> = OnceLock::new();

/// Publish the refresh icon's hit-rect (see [`FLOATING_REFRESH_HIT`]) so the
/// ball's Win32 subclass can tell a click on the icon apart from a drag. Called
/// from `FloatingView`'s render.
pub fn set_floating_refresh_hit(rect: Option<(f32, f32, f32, f32)>) {
    *FLOATING_REFRESH_HIT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = rect;
}

/// `InitCommonControls` must run once before `SetWindowSubclass` is usable
/// (comctl32 subclasses are uninitialised until then on some Windows builds).
static COMCTL_INIT: OnceLock<()> = OnceLock::new();

/// Window-geometry messages worth a line in the frame log. These are the only
/// witnesses to the OS resizing or moving the window **behind the app's back** —
/// `WM_DPICHANGED` (dragged across the monitor boundary) rewrites the window rect
/// with the system's suggested size, and `WM_SIZE` is what GPUI re-syncs its
/// viewport and swap chain from. When the ball comes back sliced by a sharp
/// rectangle, the question is always "what did the client rect do between the
/// frame that laid the ball out and the frame that cut the region", and only
/// these messages can answer it.
const WM_MOVE: u32 = 0x0003;
const WM_SIZE: u32 = 0x0005;
const WM_WINDOWPOSCHANGING: u32 = 0x0046;
const WM_WINDOWPOSCHANGED: u32 = 0x0047;
const WM_DPICHANGED: u32 = 0x02E0;

unsafe extern "system" fn ball_drag_subclass(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    _u_id_subclass: usize,
    _dw_ref_data: usize,
) -> isize {
    match msg {
        WM_NCHITTEST => {
            // **The shape is the hit test.** There is no `SetWindowRgn` any
            // more, so the subclass draws the boundary itself: the drag path
            // (`HTCAPTION`) on the ball's own circle, `HTTRANSPARENT` beyond
            // it — which is what makes clicks outside the ball reach whatever
            // is underneath, the 360 / Thunder look, without any region.
            // This stays the reliable way to make a press reach the window on
            // this transparent popup; it does not depend on GPUI's control
            // areas.
            if let Some(hit) = ball_hit_test(hwnd, lparam) {
                return hit;
            }
            // No believable geometry yet (first frames, DPI churn): keep the
            // whole window on the drag path rather than dropping presses.
            return HTCAPTION;
        }
        WM_NCLBUTTONDOWN | WM_LBUTTONDOWN => {
            // Double-click → open the main window. We time the two presses
            // ourselves so this works whether or not the window class carries
            // `CS_DBLCLKS`; the `WM_*BUTTONDBLCLK` branch below handles the case
            // where the OS *does* synthesise that message. Every unsafe fn call
            // here is in the `unsafe extern fn` body (not a closure), so it is a
            // valid unsafe context.
            let now = GetMessageTime();
            let mut cur = Point { x: 0, y: 0 };
            let have_pos = GetCursorPos(&mut cur) != 0;
            // Refresh-icon hit-test takes priority over both the drag and the
            // double-click-open: a press on the icon must refresh, never move or
            // open the window. `FLOATING_REFRESH_HIT` is the icon's rect in the
            // window's logical px (written by `FloatingView`); we map the press
            // from screen px into that same space via the window rect and the
            // client size, so the hit stays aligned at any DPI / window size.
            if have_pos {
                if let Some((rl, rt, rr, rb)) =
                    FLOATING_REFRESH_HIT.get().and_then(|m| *m.lock().unwrap())
                {
                    let dpi = GetDpiForWindow(hwnd);
                    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
                    if let Some((lw, lh)) = client_size_logical(hwnd, scale) {
                        let mut wrc = Rect {
                            left: 0,
                            top: 0,
                            right: 0,
                            bottom: 0,
                        };
                        if GetWindowRect(hwnd, &mut wrc) != 0 {
                            let pw = (wrc.right - wrc.left) as f32;
                            let ph = (wrc.bottom - wrc.top) as f32;
                            if pw > 0.0 && ph > 0.0 {
                                let lx = (cur.x - wrc.left) as f32 / pw * lw;
                                let ly = (cur.y - wrc.top) as f32 / ph * lh;
                                if lx >= rl && lx <= rr && ly >= rt && ly <= rb {
                                    crate::platform::windows::tray::send_tray_command(
                                        crate::platform::windows::tray::TrayCommand::Refresh,
                                    );
                                    return 0;
                                }
                            }
                        }
                    }
                }
            }
            let tol = GetSystemMetrics(SM_CXDOUBLECLK).max(1);
            let dbl_time = GetDoubleClickTime();
            let is_double = have_pos && {
                let mut last = LAST_CLICK.get_or_init(|| Mutex::new(None)).lock().unwrap();
                let hit = match *last {
                    Some((t, x, y))
                        if now.abs_diff(t) <= dbl_time
                            && (cur.x - x).abs() <= tol
                            && (cur.y - y).abs() <= tol =>
                    {
                        true
                    }
                    _ => false,
                };
                *last = Some((now, cur.x, cur.y));
                hit
            };
            if is_double {
                // Cancel the drag the first press of the pair started, then open
                // the main window. Swallow so the OS caption loop never runs.
                *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap() = false;
                ReleaseCapture();
                crate::platform::windows::tray::show_main_window();
                return 0;
            }
            // Begin a drag. `WM_NCLBUTTONDOWN` is the normal path (we answered
            // `HTCAPTION` above); the client `WM_LBUTTONDOWN` is kept as a
            // fallback. Capture the pointer so every later move message
            // (`WM_NCMOUSEMOVE` or `WM_MOUSEMOVE`) is routed to this window even
            // after the cursor leaves the ball, and record the grab offset so the
            // ball does not jump under the cursor.
            let mut pt = Point { x: 0, y: 0 };
            let mut rc = Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetCursorPos(&mut pt) != 0 && GetWindowRect(hwnd, &mut rc) != 0 {
                *DRAG_OFFSET
                    .get_or_init(|| Mutex::new((0, 0)))
                    .lock()
                    .unwrap() = (pt.x - rc.left, pt.y - rc.top);
                *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap() = true;
                SetCapture(hwnd);
            }
            // Swallow the press so `DefWindowProc` never starts the OS caption
            // move loop (the black square). Clients never see it either.
            return 0;
        }
        WM_MOUSEMOVE | WM_NCMOUSEMOVE => {
            if *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap() {
                let mut pt = Point { x: 0, y: 0 };
                if GetCursorPos(&mut pt) != 0 {
                    let (ox, oy) = *DRAG_OFFSET
                        .get_or_init(|| Mutex::new((0, 0)))
                        .lock()
                        .unwrap();
                    // Move the whole window so the cursor stays on the same point
                    // of the ball. `SWP_NOSIZE` keeps the size, `SWP_NOACTIVATE`
                    // avoids stealing focus mid-drag. `SWP_NOZORDER` keeps
                    // always-on-top — and its value must be `0x0004`: `0x0002`
                    // is `SWP_NOMOVE`, which would make this call a silent no-op.
                    SetWindowPos(
                        hwnd,
                        0,
                        pt.x - ox,
                        pt.y - oy,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
        WM_LBUTTONUP | WM_NCLBUTTONUP => {
            if *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap() {
                *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap() = false;
                ReleaseCapture();
                // The drop decides the form. Released against a screen edge →
                // snap the card flush and dock (GPUI morphs the ball into its
                // square); anywhere else → free again (the circle comes back).
                // The snap is done here, in the message that ends the drag, so
                // the ball is never left visibly off the edge for a frame;
                // only the shape decision crosses into GPUI.
                let edge = dock_and_snap(hwnd);
                crate::platform::windows::tray::send_tray_command(
                    crate::platform::windows::tray::TrayCommand::Dock(edge),
                );
                // Swallow the release so the OS caption loop (if any) is closed.
                return 0;
            }
        }
        WM_MOVE | WM_SIZE | WM_WINDOWPOSCHANGING | WM_WINDOWPOSCHANGED | WM_DPICHANGED => {
            // Log only (never swallow): the geometry messages still have to reach
            // GPUI's own window proc through `DefSubclassProc` below.
            frame_log(&format!(
                "msg={msg:#06x} dragging={} window={:?} client={:?}",
                *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap(),
                window_rect(hwnd),
                client_size_device(hwnd),
            ));
        }
        WM_NCCALCSIZE if wparam != 0 => {
            // **The client is the whole window.** The OS computes the client
            // rect by subtracting the non-client chrome from the window rect;
            // answering 0 keeps every pixel of the window rect for the client,
            // so no frame area is left for DWM to paint the caption strip and
            // the white base into (the visible box §9.34 caught). gpui lays
            // out from the client rect, so this changes nothing on its side —
            // and the drag still works, because the caption drag loop keys off
            // the `WM_NCHITTEST` answer, not off the `WS_CAPTION` bit.
            return 0;
        }
        WM_LBUTTONDBLCLK | WM_NCLBUTTONDBLCLK => {
            // The OS synthesised a double-click (window class has `CS_DBLCLKS`):
            // open the main window directly. Cancel any drag the first press
            // started and swallow, so the caption double-click is never treated
            // as maximise/restore of this frameless popup.
            *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap() = false;
            ReleaseCapture();
            crate::platform::windows::tray::show_main_window();
            return 0;
        }
        // ── Right-click: the ball carries the tray's context menu ──────────
        //
        // The press is swallowed before `DefWindowProc` sees it: a caption
        // right-click is exactly what makes `DefWindowProc` open the *system*
        // menu (还原/移动/关闭…), and on this frameless popup that menu is a
        // pile of no-ops plus a working 关闭 — not what a right-click should
        // do here. The release shows the tray's menu instead
        // (`show_ball_context_menu`): the same three items, the same dynamic
        // labels, the same command routing as the tray icon's own menu, so the
        // ball and the tray offer one menu from two places.
        WM_NCRBUTTONDOWN | WM_RBUTTONDOWN => {
            return 0;
        }
        WM_NCRBUTTONUP | WM_RBUTTONUP | WM_CONTEXTMENU => {
            crate::platform::windows::tray::show_ball_context_menu(hwnd);
            return 0;
        }
        WM_COMMAND => {
            // A selection from the ball's own context menu arrives here, the
            // menu's owner being the ball (see `show_ball_context_menu`).
            // Ours are handled; any other WM_COMMAND traffic — GPUI's — keeps
            // flowing through `DefSubclassProc` below.
            if crate::platform::windows::tray::handle_ball_menu_command(wparam) {
                return 0;
            }
        }
        _ => {}
    }
    // Chain to GPUI (and any other subclass) through `DefSubclassProc`. This is
    // the correct forwarder for `SetWindowSubclass`: it preserves GPUI's own
    // WndProc and any subclass GPUI installed, so hover, click-through and
    // show/hide keep flowing. Replacing the wndproc with `SetWindowLongPtrW`
    // (tried earlier) clobbered GPUI's WndProc on the first show/hide cycle and
    // froze the window — that is why we use `SetWindowSubclass`.
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/// Strip the non-client chrome from the floating window: drop the
/// `WS_CAPTION` / `WS_THICKFRAME` style bits, tell DWM to stop rendering the
/// non-client area entirely, and rerun the frame path so both take effect now.
///
/// gpui's `PopUp` window carries the caption + thickframe bits — the client
/// origin sat at `(8, 31)` inside the window rect — and DWM painted their
/// backdrop: the white base and the dark caption strip that the fixed window
/// of §9.33 exposed as a visible box around the ball (2026-10-20, see plan
/// §9.34). The style strip and the subclass's `WM_NCCALCSIZE` answer together
/// make the window genuinely frameless; the DWM attribute is the belt to that
/// suspenders, silencing the compositor's non-client painting even where a
/// style bit survives a theme override.
///
/// `logical_side` is the client side the app opened the window for
/// (`FLOAT_WIN`): with the frame gone the window rect **is** the client rect,
/// so the one `SetWindowPos` here also shrinks the window from the
/// chrome-inflated rect (the `PopUp` chrome pads `logical_side` with a caption
/// strip + thickframe) down to the intended square. This runs once, at
/// creation, before the first frame — it is not the per-frame resize machinery
/// that §9.33 retired.
pub fn make_frameless(hwnd: isize, logical_side: f32) {
    if hwnd == 0 || !(logical_side > 0.0) {
        return;
    }
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        let stripped =
            style & !(WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX);
        SetWindowLongW(hwnd, GWL_STYLE, stripped);
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &DWMNCRP_DISABLED,
            std::mem::size_of::<c_int>() as u32,
        );
        // Resize onto the intended client (the frame path rerun is included in
        // the same call via `SWP_FRAMECHANGED`) and keep the origin the
        // creation put the window at.
        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let side = (logical_side * scale).round() as i32;
        SetWindowPos(
            hwnd,
            0,
            0,
            0,
            side,
            side,
            SWP_NOMOVE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// Subclass the floating ball HWND so it can be dragged with the native pointer
/// (see the module note above). Idempotent per hwnd. Call once at creation,
/// right after the window handle is known.
///
/// Uses `SetWindowSubclass` (not `SetWindowLongPtrW`) on purpose: it composes
/// with GPUI's own window proc instead of replacing it, so the window stays
/// responsive and the subclass survives show/hide cycles.
pub fn install_ball_drag(hwnd: isize, logical_side: f32) {
    if hwnd == 0 {
        return;
    }
    COMCTL_INIT.get_or_init(|| unsafe { InitCommonControls() });
    unsafe {
        SetWindowSubclass(hwnd, ball_drag_subclass as *const (), DRAG_SUBCLASS_ID, 0);
    }
    // After the subclass, so the `WM_NCCALCSIZE` rerun below is answered by
    // the arm that keeps the client = the whole window (see [`make_frameless`]).
    make_frameless(hwnd, logical_side);
}

// ── Docking against a screen edge ────────────────────────────────────────────
//
// Dropping the ball against the **left / right** edge of the screen docks it:
// the window is snapped so the *card* — not the window, which carries the card's
// glow room on each side, plus the non-client frame of its own, and is merely
// centred on it — comes to rest `DOCK_GAP` px inside that edge, and the view
// morphs into its square form. Dropping it anywhere else un-docks, and the circle
// comes back.
//
// Two things make this work without asking GPUI first:
//
// 1. The card's size is **published** by the view as a fraction of the **client
//    area** (`FLOATING_CARD_FRAC`, the same trick as the refresh icon's
//    hit-rect), so the Win32 side can translate "the card's own edge" into screen
//    px on its own — adding the client's own origin inside the window, since that
//    is what separates the drawn card from the window rect. The window is the
//    card plus its glow's room, so snapping on the *window* rect would leave the
//    card sitting that room inland from the edge.
// 2. The snap happens *here*, in the button-up that ends the drag, so there is
//    no frame in which the ball is visibly off the edge. Only the shape
//    decision (square vs circle) crosses into GPUI, as `TrayCommand::Dock`.

/// The screen edge a dropped ball docked against. Only the left and right edges
/// dock: the ball is a card, and a card docked to a side reads as a widget,
/// while one pinned under the taskbar would read as a clipped window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockEdge {
    Left,
    Right,
}

/// Gap (px at 100% DPI) the docked card keeps from the screen edge.
pub const DOCK_GAP: f32 = 10.0;
/// How close (px at 100% DPI) the card's own edge has to come to a screen edge
/// for the drop to dock.
const DOCK_THRESHOLD: f32 = 32.0;

/// Which edge a card occupying `card_left..card_right` is docked against inside
/// the work area `work_left..work_right`, with `threshold` px of slack; `None`
/// means it was dropped free and the ball stays a circle.
///
/// The distances are signed, so a card dragged *past* an edge — its own edge
/// already outside the work area — is simply a more negative distance and still
/// docks. When both edges are within reach (a work area narrower than the card)
/// the nearer one wins, which is what `<=` on both comparisons buys.
pub fn dock_edge_for(
    card_left: f32,
    card_right: f32,
    work_left: f32,
    work_right: f32,
    threshold: f32,
) -> Option<DockEdge> {
    let threshold = threshold.max(0.0);
    let from_left = card_left - work_left;
    let from_right = work_right - card_right;
    if from_left <= threshold && from_left <= from_right {
        Some(DockEdge::Left)
    } else if from_right <= threshold {
        Some(DockEdge::Right)
    } else {
        None
    }
}

/// Window x (device px) that leaves a card of `card` px — centred in a window
/// carrying `margin` px on each side of it — `gap` px inside `edge`.
pub fn dock_window_x(
    edge: DockEdge,
    work_left: f32,
    work_right: f32,
    card: f32,
    margin: f32,
    gap: f32,
) -> i32 {
    match edge {
        DockEdge::Left => (work_left + gap - margin).round() as i32,
        DockEdge::Right => (work_right - gap - card - margin).round() as i32,
    }
}

/// Size of the drawn card (the circle, or the docked square) as a fraction of
/// the window's smaller side, published by `FloatingView` on every render.
///
/// The published value is deliberately the **resting** card, not the hovered
/// one: the snap would otherwise depend on whether the pointer happened to be
/// over the ball at the moment it was dropped.
static FLOATING_CARD_FRAC: OnceLock<Mutex<f32>> = OnceLock::new();

/// Publish the card's size as a fraction of the window (see
/// [`FLOATING_CARD_FRAC`]). Called from `FloatingView`'s render.
pub fn set_floating_card_frac(frac: f32) {
    *FLOATING_CARD_FRAC
        .get_or_init(|| Mutex::new(0.5))
        .lock()
        .unwrap() = frac.clamp(0.0, 1.0);
}

/// The published card fraction, floored to something sane: a 0 (or a NaN) would
/// make "the card's edge" degenerate back into the window's edge and dock the
/// card a hundred pixels inland.
fn floating_card_frac() -> f32 {
    let frac = FLOATING_CARD_FRAC
        .get()
        .map(|m| *m.lock().unwrap())
        .unwrap_or(0.5);
    if frac.is_finite() {
        frac.clamp(0.05, 1.0)
    } else {
        0.5
    }
}

/// The hit-test half of the ball's shape: `Some(HTCAPTION)` on the ball's own
/// circle, `Some(HTTRANSPARENT)` beyond it, `None` when no believable geometry
/// exists yet.
///
/// The circle is the **card** (the published [`FLOATING_CARD_FRAC`] of the
/// smaller client side) plus a [`HIT_SLACK`] of halo, centred on the client
/// rect — the same rectangle the card is drawn in, so the two can never drift
/// apart at any DPI. `lparam` carries the query point in **screen** px; it is
/// mapped through the window rect into client space before the distance test.
///
/// # Safety
/// `hwnd` must be a live window handle; the Win32 calls are ordinary.
unsafe fn ball_hit_test(hwnd: isize, lparam: isize) -> Option<isize> {
    let x = (lparam & 0xFFFF) as u16 as i32 as f32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i32 as f32;
    // Screen-negative coordinates (a monitor left of / above the primary)
    // arrive sign-extended; the u16→i32 round trip above keeps them negative.
    let x = if x > 32767.0 { x - 65536.0 } else { x };
    let y = if y > 32767.0 { y - 65536.0 } else { y };

    let mut wr = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(hwnd, &mut wr) == 0 || wr.right <= wr.left || wr.bottom <= wr.top {
        return None;
    }
    let dpi = GetDpiForWindow(hwnd);
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    let (lw, lh) = client_size_logical(hwnd, scale)?;
    // The card's radius, in logical px, from the fraction the last render
    // published — plus the halo slack, so the clickable circle matches what is
    // visible rather than just the solid disc.
    let card = lw.min(lh) * floating_card_frac();
    let r = card / 2.0 + HIT_SLACK;
    // The press point in window px → logical client px. The client's origin
    // inside the window (`client_origin_in_window`) converts between the two;
    // the card is centred on the client, so the centre is client/2.
    let (ox, oy) = client_origin_in_window(hwnd);
    let px_logical = (x - wr.left as f32 - ox as f32) / scale;
    let py_logical = (y - wr.top as f32 - oy as f32) / scale;
    let cx = lw / 2.0;
    let cy = lh / 2.0;
    let dx = px_logical - cx;
    let dy = py_logical - cy;
    Some(if dx * dx + dy * dy <= r * r {
        HTCAPTION
    } else {
        HTTRANSPARENT
    })
}

#[link(name = "user32")]
unsafe extern "system" {
    fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
    fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
}

/// `MONITORINFO` — `rc_work` is the part of the monitor the shell leaves to
/// applications, i.e. the taskbar / dock is already excluded from it.
#[repr(C)]
struct MonitorInfo {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
}

/// `MONITOR_DEFAULTTONEAREST`: the monitor the window is closest to, which is
/// the one whose work area it has to dock inside.
const MONITOR_DEFAULTTONEAREST: u32 = 2;

/// Work area of the monitor nearest to the window, in **device** px:
/// `(left, top, right, bottom)`.
pub fn monitor_work_area(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    if hwnd == 0 {
        return None;
    }
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor == 0 {
            return None;
        }
        let mut info: MonitorInfo = std::mem::zeroed();
        info.cb_size = std::mem::size_of::<MonitorInfo>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        Some((
            info.rc_work.left,
            info.rc_work.top,
            info.rc_work.right,
            info.rc_work.bottom,
        ))
    }
}

/// The window's rectangle in device px: `(left, top, right, bottom)`.
pub fn window_rect(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    if hwnd == 0 {
        return None;
    }
    let mut rc = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetWindowRect(hwnd, &mut rc) } == 0 {
        return None;
    }
    Some((rc.left, rc.top, rc.right, rc.bottom))
}

/// Move the window to `(x, y)` in device px. Size, z-order and focus all stay
/// as they are — including always-on-top, which is what `SWP_NOZORDER` is for
/// (and why its value has to be `0x0004`; see the drag code).
pub fn move_window(hwnd: isize, x: i32, y: i32) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            0,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Slide the window sideways by `dx` px — size, z-order and activation all
/// untouched — keeping an in-flight drag's grab offset in sync, exactly as
/// [`fit_floating_card_window`] does.
///
/// This is what puts a just-landed morph back on its snap: the morph freezes the
/// window (see `ui::floating::morph_envelope`), so the card is drawn centred and
/// its outer edge drifts off the snapped position by half the card's own size
/// change. One slide at the landing frame restores it, where the per-frame
/// resize used to pay fifteen `SetWindowPos` calls for the same guarantee.
pub fn shift_floating_window(hwnd: isize, dx: i32) {
    if hwnd == 0 || dx == 0 {
        return;
    }
    let Some((rect_l, rect_t, _rect_r, _rect_b)) = window_rect(hwnd) else {
        return;
    };
    unsafe {
        SetWindowPos(
            hwnd,
            0,
            rect_l + dx,
            rect_t,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    // The origin just moved, and an in-flight drag holds a grab offset measured
    // from it — so move the offset by the same amount, or the ball would jump
    // under the cursor the moment the drag's next move resizes the window.
    if *DRAGGING.get_or_init(|| Mutex::new(false)).lock().unwrap() {
        let mut offset = DRAG_OFFSET
            .get_or_init(|| Mutex::new((0, 0)))
            .lock()
            .unwrap();
        offset.0 -= dx;
    }
}

/// Where the client area's origin sits **inside the window**, in device px.
///
/// This window is not frameless — it carries a caption and a sizing border — so
/// the client rect is not the window rect. `GetClientRect` always reports its
/// origin as `0,0`, which is why the offset has to come from `ClientToScreen`
/// minus `GetWindowRect` instead.
///
/// The distinction matters because the ball is laid out in **client** px while
/// window moves (`SetWindowPos`) are measured from the **window's** top-left:
/// any screen-space maths that mixes the two has to cancel this offset first.
pub fn client_origin_in_window(hwnd: isize) -> (i32, i32) {
    if hwnd == 0 {
        return (0, 0);
    }
    let mut origin = Point { x: 0, y: 0 };
    let mut wr = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        if ClientToScreen(hwnd, &mut origin) == 0 || GetWindowRect(hwnd, &mut wr) == 0 {
            return (0, 0);
        }
    }
    (origin.x - wr.left, origin.y - wr.top)
}

/// Force a **full-window** repaint on the next pass: the whole client rect is
/// marked invalid, so the next frame's present cannot be reduced to a damage
/// sub-rect. A window whose surface shows a stale *partial* frame only
/// recovers when the entire surface is re-fetched, which is exactly what a
/// full invalidation asks of the compositor.
pub fn invalidate_whole_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        // `None` = the whole client rect; `false` = no WM_ERASEBKGND (the
        // surface is GPUI-owned, an erase would flash black).
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// Whether the ball drag is in flight (the subclass holds capture and follows
/// the cursor). Read by the heartbeat's recomposition nudge, which must not
/// jiggle z-order while the drag is issuing its own `SetWindowPos`es.
fn is_ball_dragging() -> bool {
    DRAGGING
        .get_or_init(|| Mutex::new(false))
        .lock()
        .unwrap()
        .clone()
}

/// Whether the ball's context menu is currently tracking — the modal
/// `TrackPopupMenu` loop in `tray::show_ball_context_menu` is running. Read by
/// the heartbeat's recomposition nudge, which must not flip the ball's
/// z-band while the menu is open: the menu's duration deliberately demotes
/// the ball below the menu window (menus are not topmost, so a topmost owner
/// occludes its own menu), and a nudge mid-menu promotes the ball right back
/// on top of it — then the next beat demotes it again, and the occlusion
/// flapped every 800 ms — "一下遮挡一下不遮挡像是在刷新" (2026-10-21). Same
/// shape as the drag's skip below: the band switch fights whoever else is
/// arranging the window's z-order.
static BALL_MENU_TRACKING: AtomicBool = AtomicBool::new(false);

/// Mark the ball's context menu as opened / closed (see [`BALL_MENU_TRACKING`]).
/// Set by `tray::show_ball_context_menu` around its modal `TrackPopupMenu`.
pub(crate) fn set_ball_menu_tracking(tracking: bool) {
    BALL_MENU_TRACKING.store(tracking, Relaxed);
}

fn is_ball_menu_tracking() -> bool {
    BALL_MENU_TRACKING.load(Relaxed)
}

/// Force DWM to re-attach the window's visual: an **alternating topmost band
/// switch**, driven by the window's actual style.
///
/// Why this exists: a frame the app draws and presents is not necessarily a
/// frame the compositor shows. A background, always-on-top, transparent window
/// (this ball) can have its DirectComposition visual dropped from DWM's
/// recomposition queue — the frame log then shows correct content presented
/// every heartbeat while the screen keeps the old pixels, until some
/// activation change (a click anywhere — *including a click that passes
/// through the ball's window and never reaches the app*, which is how the user
/// found the "click outside to heal" workaround) shames the compositor into
/// catching up. The heal is 100% compositor-side.
///
/// What actually un-drops the visual is **moving the window between z-bands**:
/// DWM must unhook the visual from the composition tree and re-hook it. The
/// 2026-10-20 13:2x build fired the two `SetWindowPos` calls (demote, promote)
/// back-to-back with no message pump in between — DWM coalesced the pair into
/// a net-zero change and never rebuilt the visual, which is why that attempt
/// still froze. This version alternates: read the window's actual ex-style,
/// and step it **towards the other band** (`TOPMOST` → `NOTOPMOST`, then back
/// on the next beat). Every beat therefore moves the visual for real, and a
/// full demote→promote cycle completes every two heartbeats (1.6 s) with a
/// whole message pump between the halves.
///
/// **Safe at rest, dangerous mid-transition.** With the region retired the
/// window is at every instant a plain transparent rectangle — there is no
/// bracket, no transient open-region-over-black-backbuffer state for the
/// recomposition to sample (that is exactly how an earlier mid-render nudge
/// froze a black window onto the screen, 2026-10-20, see plan §9.28). Skipped
/// while a drag is in flight — the band switch jiggles z-order and would
/// fight the drag's own `SetWindowPos`es — and while the ball's context menu
/// is tracking, where the ball is deliberately held **below** the menu and a
/// beat would promote it on top of the menu and back again every 800 ms
/// (see [`BALL_MENU_TRACKING`]).
pub fn nudge_dwm_recomposition(hwnd: isize) {
    if hwnd == 0 || is_ball_dragging() || is_ball_menu_tracking() {
        return;
    }
    unsafe {
        let topmost = GetWindowLongW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST != 0;
        SetWindowPos(
            hwnd,
            if topmost {
                HWND_NOTOPMOST
            } else {
                HWND_TOPMOST
            },
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// Append one timestamped line to `%TEMP%\tm-frame.log` **while
/// `%TEMP%\tm-frame.on` exists`**.
///
/// The flag file is the switch, not an environment variable: reproducing the
/// drag-out slice needs no relaunch gymnastics and no rebuild — create the file,
/// drag the ball out of its dock once, delete the file, and the log holds every
/// frame's geometry and every window message the OS sent in between. That is
/// the difference between guessing at a desync (the layout box and the client
/// rect disagreeing) and watching it happen: a static ball paints nothing, so
/// only the message side of the log sees the moment the OS resizes the window
/// behind the app's back.
pub fn frame_log(msg: &str) {
    let dir = std::env::temp_dir();
    if !dir.join("tm-frame.on").exists() {
        return;
    }
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("tm-frame.log"))
    {
        let _ = writeln!(file, "{} {msg}", unsafe { GetTickCount() });
    }
}

/// Append one line to `%TEMP%\tokenmonitor-dock-debug.log` when
/// `TOKENMONITOR_FLOAT_DEBUG` is set, and do nothing otherwise.
///
/// The drop decision mixes three coordinate spaces — the window rect, the client
/// rect and the card's own fraction of the client — and a mistake in any of them
/// is indistinguishable from the outside (the ball just does not dock). Getting
/// the numbers out beats inferring them, the same way the `(8, 31)` client-origin
/// offset had to be measured rather than reasoned about.
fn dock_debug(msg: &str) {
    if std::env::var_os("TOKENMONITOR_FLOAT_DEBUG").is_none() {
        return;
    }
    use std::io::Write as _;
    let path = std::env::temp_dir().join("tokenmonitor-dock-debug.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{msg}");
    }
}

/// The window's DPI scale (`1.0` when the OS cannot say).
pub fn window_scale(hwnd: isize) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

/// The published card's on-screen geometry, as the dock/snap math needs it:
/// `(frac, card, margin, scale)` — the fraction the view currently publishes,
/// the card's device-px size, and the distance from the window's left edge to
/// the card's left edge (client origin + centring inset).
///
/// One source for both readers — the drop-time edge decision
/// ([`dock_and_snap`]) and the post-landing re-snap
/// ([`snap_floating_window_to_edge`]) — so the two cannot grow two different
/// opinions about where the card's edge is.
fn dock_card_geometry(hwnd: isize) -> Option<(f32, f32, f32, f32)> {
    let scale = window_scale(hwnd);
    let (client_w, client_h) = client_size_logical(hwnd, scale)?;
    let side = client_w.min(client_h);
    if !(side > 0.0) {
        return None;
    }
    // The card is centred in the **client** area (`ui::floating::ball_box`), and
    // `floating_card_frac` is the card's share of that same rectangle — so each
    // of the card's edges sits `margin` px inside the corresponding *client*
    // edge, and the client in turn starts `client_origin_in_window` px inside
    // the window. Measuring against the window rect instead would place the
    // phantom card a frame's worth inward of the real one, and the snap would
    // then leave that much more than `DOCK_GAP` against the screen edge.
    let frac = floating_card_frac();
    let card = side * frac * scale;
    let (origin_x, _) = client_origin_in_window(hwnd);
    let margin = origin_x as f32 + (client_w - side * frac) / 2.0 * scale;
    Some((frac, card, margin, scale))
}

/// Snap the window so its card comes to rest inside the nearest dockable screen
/// edge, and report which edge that was — or `None` when the card was dropped
/// free. Called from the drag subclass's button-up, so the snap lands in the
/// same message that ends the drag.
fn dock_and_snap(hwnd: isize) -> Option<DockEdge> {
    let (area_l, _area_t, area_r, _area_b) = monitor_work_area(hwnd)?;
    let (rect_l, rect_t, _rect_r, _rect_b) = window_rect(hwnd)?;
    let Some((frac, card, margin, scale)) = dock_card_geometry(hwnd) else {
        dock_debug("drop: no client rect");
        return None;
    };
    let card_left = rect_l as f32 + margin;
    let card_right = card_left + card;
    let edge = dock_edge_for(
        card_left,
        card_right,
        area_l as f32,
        area_r as f32,
        DOCK_THRESHOLD * scale,
    );
    dock_debug(&format!(
        "drop: window=({rect_l},{rect_t}) frac={frac:.4} card={card:.1} margin={margin:.1} \
         card_x={card_left:.1}..{card_right:.1} work_x=({area_l}..{area_r}) edge={edge:?}"
    ));
    let edge = edge?;
    snap_floating_window_to_edge(hwnd, edge);
    Some(edge)
}

/// Move the floating window (position only — never resized) so the card, as
/// measured from the fraction the view publishes **right now**, comes to rest
/// `DOCK_GAP` device px inside `edge`'s work-area boundary.
///
/// Two callers, one job:
///
/// * the drag subclass's button-up, via [`dock_and_snap`] — the snap at the
///   moment of the drop; and
/// * the view's first frame **after** a docking morph lands
///   (`ui::floating`'s `pending_snap`) — the re-snap with the card the morph
///   actually landed on.
///
/// The second caller is the point. The drop-time snap has to estimate the card
/// from the pre-morph fraction, while the landed card is `DOCK_SIDE_RATIO` of
/// that estimate — knowingly too big, which is what left the rest gap ~7 px
/// wide of `DOCK_GAP` (measured, 2026-10-12). Re-snapping once the published
/// fraction describes the settled card measures the card that is really on
/// screen, and the edge lands on the gap by construction.
///
/// A position-only move is safe at **any** instant, including between a resize
/// and the frame that repaints for it: the region and the drawn content both
/// travel with the window, so their intersection with the client area is
/// unchanged — there is no intermediate state for the compositor to catch.
pub fn snap_floating_window_to_edge(hwnd: isize, edge: DockEdge) -> bool {
    let Some((area_l, _area_t, area_r, _area_b)) = monitor_work_area(hwnd) else {
        return false;
    };
    let Some((rect_l, rect_t, _rect_r, _rect_b)) = window_rect(hwnd) else {
        return false;
    };
    let Some((frac, card, margin, scale)) = dock_card_geometry(hwnd) else {
        return false;
    };
    let x = dock_window_x(
        edge,
        area_l as f32,
        area_r as f32,
        card,
        margin,
        DOCK_GAP * scale,
    );
    dock_debug(&format!(
        "snap: edge={edge:?} frac={frac:.4} card={card:.1} margin={margin:.1} \
         x={x} (was {rect_l})"
    ));
    move_window(hwnd, x, rect_t);
    true
}

/// Whether `hwnd` still refers to a live window. Used by the show/hide toggle so
/// a window that GPUI has since destroyed is re-created instead of left pointing
/// at a dead handle (which would make the toggle do nothing).
pub fn is_window_alive(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe { IsWindow(hwnd) != 0 }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(
        lp_enum_func: Option<unsafe extern "system" fn(isize, isize) -> i32>,
        l_param: isize,
    ) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
}

/// TokenMonitor's own data directory (`%APPDATA%\TokenMonitor`).
pub fn app_data_dir() -> Result<PathBuf> {
    let dir = dirs::data_dir()
        .map(|p| p.join("TokenMonitor"))
        .context("resolve OS data directory")?;
    Ok(dir)
}

/// Legacy `rToken` data directory (`%APPDATA%\rToken`) from before the rename.
/// Consulted only for the one-time database migration in
/// `storage::migrate_legacy_db`.
pub fn legacy_data_dir() -> Result<PathBuf> {
    dirs::data_dir()
        .map(|p| p.join("rToken"))
        .context("resolve OS data directory")
}

pub fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().context("resolve home directory")
}

/// Whether the app is running from a portable (免安装) layout rather than an
/// MSI install. The portable zip ships a `.portable` marker and `README.md`
/// next to the exe; the MSI installs only the exe into `bin\`.
pub fn is_portable() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    dir.join(".portable").is_file() || dir.join("README.md").is_file()
}

/// Open a path in Windows Explorer.
pub fn open_path_in_explorer(path: &Path) -> Result<()> {
    std::process::Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .context("spawn explorer.exe")?;
    Ok(())
}

/// Launch a downloaded Windows installer (an `.msi`) through the Windows
/// Installer wizard. Spawns and returns immediately so the app can quit.
pub fn launch_installer(path: &Path) -> Result<()> {
    std::process::Command::new("msiexec.exe")
        .arg("/i")
        .arg(path)
        .spawn()
        .context("spawn msiexec")?;
    Ok(())
}

/// Force the native titlebar into dark mode so it matches TokenMonitor's dark panels
/// regardless of the OS theme. GPUI sizes the titlebar by the system
/// appearance; this overrides it with `DWMWA_USE_IMMERSIVE_DARK_MODE`.
pub fn apply_dark_titlebar() {
    unsafe {
        EnumWindows(
            Some(apply_dark_to_process_window),
            std::process::id() as isize,
        );
    }
}

unsafe extern "system" fn apply_dark_to_process_window(hwnd: isize, l_param: isize) -> i32 {
    let mut window_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut window_pid);
        if window_pid == l_param as u32 {
            set_immersive_dark_mode(hwnd);
        }
    }
    1 // keep enumerating
}

unsafe fn set_immersive_dark_mode(hwnd: isize) {
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    // Windows 10 before 20H1 used attribute 19 for the same toggle.
    const DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY: u32 = 19;
    let enabled: c_int = 1;
    let size = std::mem::size_of::<c_int>() as u32;
    unsafe {
        if DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &enabled, size) != 0 {
            DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY, &enabled, size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1920-wide work area, the everyday case (`rcWork` starts at 0 because
    /// the taskbar is at the bottom).
    const WORK: (f32, f32) = (0.0, 1920.0);

    /// Docking is decided by the **card's own** edge. The window is ~2.7x the
    /// card, so a card sitting mid-screen must not dock just because the window
    /// behind it has already crossed the screen edge — which is exactly what
    /// snapping on the window rect would have done.
    #[test]
    fn docking_is_decided_by_the_card_edge_not_the_window() {
        let (left, right) = WORK;
        // Card just inside the left edge, and dragged straight past it.
        assert_eq!(
            dock_edge_for(5.0, 130.0, left, right, 32.0),
            Some(DockEdge::Left)
        );
        assert_eq!(
            dock_edge_for(-80.0, 45.0, left, right, 32.0),
            Some(DockEdge::Left)
        );
        // Just inside the right edge.
        assert_eq!(
            dock_edge_for(1780.0, 1905.0, left, right, 32.0),
            Some(DockEdge::Right)
        );
        // Inland by more than the threshold: dropped free, the circle stays.
        assert_eq!(dock_edge_for(200.0, 325.0, left, right, 32.0), None);
        assert_eq!(dock_edge_for(1500.0, 1625.0, left, right, 32.0), None);
    }

    /// With both edges in reach (a work area narrower than the card) the nearer
    /// edge wins, so the snap never flings the ball across the screen.
    #[test]
    fn the_nearer_edge_wins_when_both_are_in_reach() {
        // Work area 0..100, card 20..145: 20 px from the left, -45 from the right.
        assert_eq!(
            dock_edge_for(20.0, 145.0, 0.0, 100.0, 32.0),
            Some(DockEdge::Right)
        );
        assert_eq!(
            dock_edge_for(-45.0, 60.0, 0.0, 100.0, 32.0),
            Some(DockEdge::Left)
        );
    }

    /// The snap puts the **card** a gap inside the edge; the window — the card
    /// plus the room its glow needs, merely centred on it — therefore ends up
    /// hanging off the screen by exactly that room.
    #[test]
    fn snap_leaves_the_card_a_gap_inside_the_edge() {
        // A 170 px window with a 130 px card: 20 px of window each side.
        let (card, margin, gap) = (130.0, 20.0, 10.0);
        let left = dock_window_x(DockEdge::Left, 0.0, 1920.0, card, margin, gap);
        assert_eq!(left as f32 + margin, 10.0, "card starts 10 px in");
        assert_eq!(left, -10);
        let right = dock_window_x(DockEdge::Right, 0.0, 1920.0, card, margin, gap);
        assert_eq!(right as f32 + margin + card, 1910.0, "card ends 10 px in");
    }

    /// The published fraction is what turns "the card's edge" into screen px,
    /// so a degenerate value must not survive: 0 would collapse it back onto
    /// the window edge and dock the card a hundred pixels inland.
    #[test]
    fn published_card_fraction_is_always_sane() {
        set_floating_card_frac(0.0);
        assert_eq!(floating_card_frac(), 0.05);
        set_floating_card_frac(f32::NAN);
        assert_eq!(
            floating_card_frac(),
            0.5,
            "NaN must fall back, not propagate"
        );
        set_floating_card_frac(0.42);
        assert!((floating_card_frac() - 0.42).abs() < 1e-6);
    }
}
