//! Pinned snips: a picture that floats above every window, so a detail, schedule or
//! dimension stays in view while you work in something else.
//!
//! Drag it anywhere. Scroll to resize it (Ctrl+scroll: see-through). Double-click or
//! Esc closes it; right-click for copy, open in the editor, size and opacity.

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{argb, Graphics};
use crate::util::*;

const CLASS: &str = "MarqPin";
const ID_COPY: usize = 1;
const ID_EDIT: usize = 2;
const ID_ACTUAL: usize = 3;
const ID_OPACITY_100: usize = 10;
const ID_OPACITY_75: usize = 11;
const ID_OPACITY_50: usize = 12;
const ID_CLOSE: usize = 20;

struct Pin {
    img: Dib,
    /// Screen pixels per image pixel.
    scale: f32,
    alpha: u8,
    dpi: u32,
    hot: bool,
}

pub fn register() {
    register_class(&WStr::new(CLASS), Some(wndproc), IDC_SIZEALL, WNDCLASS_STYLES(0));
}

/// Pin this picture near the pointer.
pub fn pin(img: &Image) {
    let Some(dib) = Dib::from_image(img) else { return };
    let (cx, cy) = cursor_pos();
    let work = work_area_for_point(cx, cy);
    let dpi = dpi_for_point(cx, cy);
    // At most half the screen each way, and never blown up past actual size.
    let scale = (rect_w(&work) as f32 * 0.5 / img.w as f32).min(rect_h(&work) as f32 * 0.5 / img.h as f32).min(1.0);
    let (w, h) = (((img.w as f32 * scale).round() as i32).max(24), ((img.h as f32 * scale).round() as i32).max(24));
    let x = (cx - w / 2).clamp(work.left, (work.right - w).max(work.left));
    let y = (cy - h / 2).clamp(work.top, (work.bottom - h).max(work.top));
    let st = Box::new(Pin { img: dib, scale, alpha: 255, dpi, hot: false });
    unsafe {
        let cls = WStr::new(CLASS);
        let title = WStr::new("Marq pin");
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            cls.p(),
            title.p(),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinstance()),
            None,
        ) else {
            return;
        };
        set_state(hwnd, st);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        modern_chrome(hwnd, true, true);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    r
}

/// Resize to `scale`, keeping the image point under (`ax`, `ay`) where it is.
fn resize(hwnd: HWND, st: &mut Pin, scale: f32, ax: i32, ay: i32) {
    let min = (48.0 / st.img.w.min(st.img.h).max(1) as f32).min(1.0);
    let scale = scale.clamp(min, 4.0);
    let r = window_rect(hwnd);
    let fx = (ax - r.left) as f32 / rect_w(&r).max(1) as f32;
    let fy = (ay - r.top) as f32 / rect_h(&r).max(1) as f32;
    let (w, h) = ((st.img.w as f32 * scale).round() as i32, (st.img.h as f32 * scale).round() as i32);
    let (x, y) = (ax - (fx * w as f32) as i32, ay - (fy * h as f32) as i32);
    st.scale = scale;
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w.max(24), h.max(24), SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn set_alpha(hwnd: HWND, st: &mut Pin, alpha: u8) {
    st.alpha = alpha.max(40);
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), st.alpha, LWA_ALPHA);
    }
}

fn image_of(st: &Pin) -> Image {
    Image { w: st.img.w, h: st.img.h, px: st.img.pixels_mut().to_vec() }
}

fn menu(hwnd: HWND, st: &mut Pin, x: i32, y: i32) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let add = |id: usize, text: &str, checked: bool| {
            let t = WStr::new(text);
            let flags = if checked { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(m, flags, id, t.p());
        };
        add(ID_COPY, "Copy\tCtrl+C", false);
        add(ID_EDIT, "Open in editor", false);
        add(ID_ACTUAL, "Actual size", (st.scale - 1.0).abs() < 0.01);
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        add(ID_OPACITY_100, "Opaque", st.alpha == 255);
        add(ID_OPACITY_75, "75% see-through", st.alpha == 191);
        add(ID_OPACITY_50, "50% see-through", st.alpha == 128);
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        add(ID_CLOSE, "Close\tEsc", false);
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, Some(0), hwnd, None);
        let _ = DestroyMenu(m);
        match cmd.0 as usize {
            ID_COPY => {
                let _ = copy_to_clipboard(hwnd, st.img.pixels_mut(), st.img.w, st.img.h);
            }
            ID_EDIT => crate::editor::open(image_of(st), None),
            ID_ACTUAL => {
                let r = window_rect(hwnd);
                resize(hwnd, st, 1.0, (r.left + r.right) / 2, (r.top + r.bottom) / 2);
            }
            ID_OPACITY_100 => set_alpha(hwnd, st, 255),
            ID_OPACITY_75 => set_alpha(hwnd, st, 191),
            ID_OPACITY_50 => set_alpha(hwnd, st, 128),
            ID_CLOSE => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(st) = get_state::<Pin>(hwnd) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    match msg {
        // Anywhere drags the window.
        WM_NCHITTEST => LRESULT(HTCAPTION as isize),
        WM_NCLBUTTONDOWN => {
            // Take the keyboard (Esc, Ctrl+C) before the drag starts.
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_NCLBUTTONDBLCLK => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_NCRBUTTONUP | WM_CONTEXTMENU => {
            let (x, y) = cursor_pos();
            menu(hwnd, st, x, y);
            LRESULT(0)
        }
        WM_NCMOUSEMOVE => {
            if !st.hot {
                st.hot = true;
                let mut t = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut t);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_NCMOUSELEAVE => {
            st.hot = false;
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let notches = ((wp.0 >> 16) as u16 as i16) as f32 / WHEEL_DELTA as f32;
            let (x, y) = lparam_point(lp); // screen coordinates
            if GetKeyState(VK_CONTROL.0 as i32) < 0 {
                let a = (st.alpha as f32 + notches * 25.0).clamp(40.0, 255.0) as u8;
                set_alpha(hwnd, st, a);
            } else {
                let s = st.scale * 1.12f32.powf(notches);
                resize(hwnd, st, s, x, y);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = VIRTUAL_KEY(wp.0 as u16);
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            if key == VK_ESCAPE {
                let _ = DestroyWindow(hwnd);
            } else if ctrl && key == VK_C {
                let _ = copy_to_clipboard(hwnd, st.img.pixels_mut(), st.img.w, st.img.h);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            SetStretchBltMode(dc, HALFTONE);
            let _ = SetBrushOrgEx(dc, 0, 0, None);
            let _ = StretchBlt(dc, 0, 0, rc.right, rc.bottom, Some(st.img.dc), 0, 0, st.img.w, st.img.h, SRCCOPY);
            if let Some(g) = Graphics::from_hdc(dc) {
                let k = scf(1.0, st.dpi);
                let c = if st.hot { argb(255, 0x8B, 0x6F, 0xFF) } else { argb(110, 255, 255, 255) };
                g.stroke_round_rect(k / 2.0, k / 2.0, rc.right as f32 - k, rc.bottom as f32 - k, scf(6.0, st.dpi), k, c);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            drop(take_state::<Pin>(hwnd));
            trim_memory();
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
