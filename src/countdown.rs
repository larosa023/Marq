//! "Snip in 3 seconds": a small countdown near the top of the screen, then the snip.
//! Gives time to open a menu or hover something that disappears on a key press.
//! The countdown itself is left out of screen captures.

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{argb, Graphics};
use crate::overlay::Mode;
use crate::util::*;

const CLASS: &str = "MarqCountdown";
const TIMER_TICK: usize = 1;

struct Countdown {
    left: u32,
    mode: Mode,
    dpi: u32,
    font: HFONT,
}

impl Drop for Countdown {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.font.into());
        }
    }
}

pub fn register() {
    register_class(&WStr::new(CLASS), Some(wndproc), IDC_ARROW, WNDCLASS_STYLES(0));
}

/// Count down `seconds`, then open the snip overlay in `mode`.
pub fn start(seconds: u32, mode: Mode) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    let work = work_area_for_point(p.x, p.y);
    let dpi = dpi_for_point(p.x, p.y);
    let size = sc(84, dpi);
    let x = (work.left + work.right - size) / 2;
    let y = work.top + sc(48, dpi);
    let st = Box::new(Countdown { left: seconds.max(1), mode, dpi, font: ui_font(sc(44, dpi), 600) });
    unsafe {
        let cls = WStr::new(CLASS);
        let title = WStr::new("Marq");
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            cls.p(),
            title.p(),
            WS_POPUP,
            x,
            y,
            size,
            size,
            None,
            None,
            Some(hinstance()),
            None,
        ) else {
            crate::snip_now(mode);
            return;
        };
        set_state(hwnd, st);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 235, LWA_ALPHA);
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        modern_chrome(hwnd, true, true);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), TIMER_TICK, 1000, None);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(st) = get_state::<Countdown>(hwnd) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    match msg {
        WM_TIMER if wp.0 == TIMER_TICK => {
            st.left = st.left.saturating_sub(1);
            if st.left == 0 {
                let mode = st.mode;
                let _ = DestroyWindow(hwnd);
                crate::snip_now(mode);
            } else {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            if let Some(back) = Dib::new(rc.right, rc.bottom) {
                if let Some(g) = Graphics::from_hdc(back.dc) {
                    g.fill_round_rect(0.0, 0.0, rc.right as f32, rc.bottom as f32, 0.0, argb(255, 24, 24, 28));
                    let k = scf(3.0, st.dpi);
                    g.stroke_ellipse(rc.right as f32 / 2.0, rc.bottom as f32 / 2.0, rc.right as f32 / 2.0 - k * 2.0, k, argb(255, 0x8B, 0x6F, 0xFF));
                }
                draw_text(back.dc, &st.left.to_string(), rc, st.font, argb(255, 245, 245, 250), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                let _ = BitBlt(dc, 0, 0, rc.right, rc.bottom, Some(back.dc), 0, 0, SRCCOPY);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_TICK);
            drop(take_state::<Countdown>(hwnd));
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
