//! Markup editor: pen, marker, arrow, curved arrow, box, circle, text, numbers,
//! measure, zoom callout, blur and crop; five colors, three thicknesses, undo.
//! Every change re-copies the image to the clipboard (and the Gallery file) automatically.
//!
//! Smoothness: the image is pre-scaled once into a display buffer, the stroke in
//! progress is drawn at paint time (never baked into a full-size copy), and each
//! mouse move only repaints the pixels that actually changed.

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{argb, dist, line_dist, simplify, Graphics};
use crate::measure::{self, Scale};
use crate::util::*;

const CLASS: &str = "MarqEditor";
const TIMER_STATUS: usize = 1;
const TIMER_COPY: usize = 2;
/// Copy shortly after the last change, so quick strokes don't each land in Win+V history.
const COPY_DELAY_MS: u32 = 600;
/// From the text box: wParam 1 = keep the text, 0 = discard it.
const WM_APP_TEXT_DONE: u32 = WM_APP + 30;
const EM_SETMARGINS: u32 = 0x00D3;
const EM_SETCUEBANNER: u32 = 0x1501;
const ACCENT: u32 = argb(255, 0x8B, 0x6F, 0xFF);
const BG: u32 = argb(255, 24, 24, 27);
const BAR: u32 = argb(255, 32, 32, 36);
const MUTED: u32 = argb(255, 150, 150, 162);
const BAR_H: i32 = 52;
const MARGIN: i32 = 12;
/// Thin / medium / thick.
const SIZE_MULT: [f32; 3] = [0.6, 1.0, 1.7];
/// Text label size on screen per thickness, in 96-DPI pixels.
const TEXT_PX: [i32; 3] = [16, 22, 32];
/// How much bigger the zoom callout shows its detail.
const ZOOM: f32 = 2.0;

const COLORS: [u32; 5] = [
    argb(255, 0xFF, 0x3B, 0x30), // red
    argb(255, 0xFF, 0xCC, 0x00), // yellow
    argb(255, 0x0A, 0x84, 0xFF), // blue
    argb(255, 0x34, 0xC7, 0x59), // green
    argb(255, 0x11, 0x11, 0x11), // black
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Select,
    Pen,
    Highlighter,
    Arrow,
    Curve,
    Rect,
    Ellipse,
    Text,
    Number,
    Measure,
    Area,
    Zoom,
    Blur,
    Redact,
    Crop,
}

/// Toolbar order, name, and shortcut key.
const TOOLS: [(Tool, &str, char); 15] = [
    (Tool::Select, "Select & move", 'S'),
    (Tool::Pen, "Pen", 'P'),
    (Tool::Highlighter, "Marker", 'H'),
    (Tool::Arrow, "Arrow", 'A'),
    (Tool::Curve, "Curved arrow", 'V'),
    (Tool::Rect, "Box", 'R'),
    (Tool::Ellipse, "Circle", 'O'),
    (Tool::Text, "Text", 'T'),
    (Tool::Number, "Number", 'N'),
    (Tool::Measure, "Measure", 'M'),
    (Tool::Area, "Area (square footage)", 'Q'),
    (Tool::Zoom, "Zoom", 'Z'),
    (Tool::Blur, "Blur", 'B'),
    (Tool::Redact, "Redact", 'X'),
    (Tool::Crop, "Crop", 'C'),
];

impl Tool {
    /// Tools you drag corner-to-corner (or end-to-end).
    fn two_point(self) -> bool {
        matches!(self, Tool::Rect | Tool::Ellipse | Tool::Measure | Tool::Zoom | Tool::Blur | Tool::Redact | Tool::Crop)
    }

    fn name(self) -> &'static str {
        TOOLS.iter().find(|t| t.0 == self).map_or("", |t| t.1)
    }

    fn key(self) -> char {
        TOOLS.iter().find(|t| t.0 == self).map_or(' ', |t| t.2)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn {
    Tool(Tool),
    Color(usize),
    Size,
    Undo,
    Copy,
    Pin,
}

#[derive(Clone)]
struct Stroke {
    tool: Tool,
    color: u32,
    width: f32, // line width, text size, badge radius or blur block size, in image pixels
    pts: Vec<(f32, f32)>,
    text: String, // text label, badge number, or measured length
}

impl Stroke {
    /// How far ink can reach beyond the points.
    fn reach(&self) -> f32 {
        match self.tool {
            Tool::Arrow | Tool::Curve => self.width * 4.0 + 2.0,
            Tool::Measure => self.width * 8.0 + 30.0, // end ticks + label
            Tool::Area => self.width * 8.0 + 30.0,
            Tool::Blur | Tool::Redact | Tool::Crop | Tool::Zoom => 3.0,
            _ => self.width / 2.0 + 2.0,
        }
    }

    /// Normalized box between the first and last point.
    fn bounds(&self) -> (f32, f32, f32, f32) {
        let a = self.pts[0];
        let b = self.pts[self.pts.len() - 1];
        (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
    }
}

/// Image space → where it's drawn: p * k + (ox, oy).
#[derive(Clone, Copy)]
struct Map {
    ox: f32,
    oy: f32,
    k: f32,
}

impl Map {
    const IDENTITY: Map = Map { ox: 0.0, oy: 0.0, k: 1.0 };
    fn p(&self, p: (f32, f32)) -> (f32, f32) {
        (self.ox + p.0 * self.k, self.oy + p.1 * self.k)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Label,
    Scale, // typing the real length of the line just drawn
}

/// A text box being typed into.
struct TextEntry {
    edit: HWND,
    at: (f32, f32), // image-space top-left
    color: u32,
    purpose: Purpose,
    /// Editing an existing label: where it was and what it was (restored on Esc).
    replacing: Option<(usize, Stroke)>,
}

/// Which part of a mark is being moved: all of it, or one half of a zoom callout.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    All,
    ZoomDetail,  // the outlined detail (points 0 and 1)
    ZoomCallout, // the magnified copy (point 2)
}

/// One undoable change.
enum Edit {
    Add, // a mark added at the end
    Move { idx: usize, part: Part, d: (f32, f32) },
    Delete { idx: usize, stroke: Stroke },
    Replace { idx: usize, old: Stroke }, // text edited, recolored
    Crop,
}

/// A mark being dragged with the Select tool.
struct Moving {
    idx: usize,
    part: Part,
    stroke: Stroke,          // taken out of `strokes` while it moves
    orig: Vec<(f32, f32)>,
    start: (f32, f32),       // image point where the drag began
    d: (f32, f32),
}

/// A zoom callout whose detail has been picked and is now following the mouse.
struct ZoomPlacing {
    src: (f32, f32, f32, f32),
    at: (f32, f32),
    color: u32,
    width: f32,
}

struct Editor {
    base: Dib,              // current starting image (original snip, or the latest crop)
    committed: Dib,         // base + finished strokes, full resolution
    display: Option<Dib>,   // committed scaled to the view (None when scale == 1)
    back: Option<Dib>,      // persistent client-sized back buffer
    strokes: Vec<Stroke>,
    crops: Vec<(Dib, Vec<Stroke>)>, // what each crop replaced, for undo
    history: Vec<Edit>,     // undo steps, newest last
    sel: Option<(usize, Part)>, // selected mark (Select tool)
    press: Option<(i32, i32, usize, Part, bool)>, // mouse down on a mark: where, which, was it already selected
    moving: Option<Moving>,
    poly: Option<Stroke>,          // an area being outlined, corner by corner
    poly_hover: Option<(f32, f32)>, // where the next corner would go
    nudging: bool,          // arrow keys held: one undo step for the slide
    current: Option<Stroke>,
    current_dirty: RECT,    // screen-space bounds the current stroke has painted
    entry: Option<TextEntry>,
    pending_measure: Option<Stroke>, // waiting for its real length to be typed
    zoom: Option<ZoomPlacing>,
    cal: Option<Scale>,     // drawing scale for Measure
    recalibrate: bool,      // next Measure line sets a new scale
    note: Option<String>,   // one-off message in the toolbar
    edit_font: HFONT,
    edit_brush: HBRUSH,
    edit_brush_light: HBRUSH, // behind dark text colors, so black text stays readable
    tool: Tool,
    color: usize,
    size: usize,
    dpi: u32,
    font: HFONT,
    view: RECT,             // where the whole image is drawn (can run past the window when zoomed)
    scale: f32,             // screen pixels per image pixel
    fit: f32,               // scale that fits the window (never above 1)
    mag: f32,               // Ctrl+wheel zoom on top of `fit` (1 = fit the window)
    panning: Option<(i32, i32)>, // middle-button drag: last pointer position
    buttons: Vec<(Btn, RECT)>,
    bar_w: i32,
    hot: Option<usize>,
    copied: bool,
    copy_pending: bool,
    saved: Option<std::path::PathBuf>, // gallery file to keep in sync with the markup
    save_dirty: bool,
}

impl Drop for Editor {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.edit_font.into());
            let _ = DeleteObject(self.edit_brush.into());
            let _ = DeleteObject(self.edit_brush_light.into());
        }
    }
}

pub fn register() {
    register_class(&WStr::new(CLASS), Some(wndproc), IDC_ARROW, WNDCLASS_STYLES(0));
}

pub fn open(img: Image, saved: Option<std::path::PathBuf>) {
    let Some(base) = Dib::from_image(&img) else { return };
    let Some(committed) = Dib::from_image(&img) else { return };
    drop(img);

    let (cx, cy) = cursor_pos();
    let dpi = dpi_for_point(cx, cy);
    let work_area = work_area_for_point(cx, cy);
    let font = ui_font(sc(13, dpi), 500);
    let (buttons, bar_w) = build_buttons(font, dpi);

    // Size the window so the image fits in ~85% of the screen, never upscaled.
    let bar = sc(BAR_H, dpi);
    let margin = sc(MARGIN, dpi);
    let max_w = (rect_w(&work_area) as f32 * 0.85) as i32;
    let max_h = (rect_h(&work_area) as f32 * 0.85) as i32;
    let s = ((max_w - margin * 2) as f32 / base.w as f32)
        .min((max_h - bar - margin * 2) as f32 / base.h as f32)
        .clamp(0.05, 1.0);
    // Leave room for the hint text after the buttons when the image is small.
    let cw = ((base.w as f32 * s) as i32 + margin * 2).max(bar_w + sc(220, dpi));
    let ch = ((base.h as f32 * s) as i32 + bar + margin * 2).max(sc(240, dpi));

    let st = Box::new(Editor {
        base,
        committed,
        display: None,
        back: None,
        strokes: Vec::new(),
        crops: Vec::new(),
        history: Vec::new(),
        sel: None,
        press: None,
        moving: None,
        poly: None,
        poly_hover: None,
        nudging: false,
        current: None,
        current_dirty: RECT::default(),
        entry: None,
        pending_measure: None,
        zoom: None,
        cal: None,
        recalibrate: false,
        note: None,
        edit_font: font_px(sc(TEXT_PX[1], dpi), 600),
        edit_brush: unsafe { CreateSolidBrush(rgb_from_argb(argb(255, 44, 44, 50))) },
        edit_brush_light: unsafe { CreateSolidBrush(rgb_from_argb(argb(255, 236, 236, 240))) },
        tool: Tool::Pen,
        color: 0,
        size: 1,
        dpi,
        font,
        view: RECT::default(),
        scale: 1.0,
        fit: 1.0,
        mag: 1.0,
        panning: None,
        buttons,
        bar_w,
        hot: None,
        copied: false,
        copy_pending: false,
        saved,
        save_dirty: false,
    });

    unsafe {
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let mut wr = rect(0, 0, cw, ch);
        let _ = AdjustWindowRectExForDpi(&mut wr, style, false, WINDOW_EX_STYLE(0), dpi);
        let ww = rect_w(&wr).min(rect_w(&work_area));
        let wh = rect_h(&wr).min(rect_h(&work_area));
        let x = work_area.left + (rect_w(&work_area) - ww) / 2;
        let y = work_area.top + (rect_h(&work_area) - wh) / 2;

        let cls = WStr::new(CLASS);
        let title = WStr::new("Marq");
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls.p(),
            title.p(),
            style,
            x,
            y,
            ww,
            wh,
            None,
            None,
            Some(hinstance()),
            None,
        ) else {
            return;
        };
        set_state(hwnd, st);
        modern_chrome(hwnd, true, false);
        if let Some(st) = get_state::<Editor>(hwnd) {
            layout(hwnd, st);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        force_foreground(hwnd);
    }
}

/// Screen-pixel size of a tool at 96 DPI, before thickness and zoom are applied.
fn base_width(tool: Tool) -> f32 {
    match tool {
        Tool::Pen | Tool::Rect | Tool::Ellipse => 4.0,
        Tool::Highlighter => 22.0,
        Tool::Arrow | Tool::Curve => 5.0,
        Tool::Measure | Tool::Area => 2.5,
        Tool::Number => 13.0, // badge radius
        Tool::Text => TEXT_PX[1] as f32,
        Tool::Zoom => 3.0,
        Tool::Blur => 12.0, // mosaic block size
        Tool::Redact => 1.0,
        Tool::Crop | Tool::Select => 1.5,
    }
}

fn stroke_width(st: &Editor, tool: Tool) -> f32 {
    let w = match tool {
        Tool::Text => TEXT_PX[st.size] as f32,
        Tool::Crop => base_width(tool),
        _ => base_width(tool) * SIZE_MULT[st.size],
    };
    scf(w, st.dpi) / st.fit
}

/// Smoothly anti-aliased font (no ClearType color fringes, since text gets baked into
/// the image).
fn font_px(px: i32, weight: i32) -> HFONT {
    let face = WStr::new("Segoe UI");
    unsafe {
        CreateFontW(
            -px.max(6), 0, 0, 0, weight, 0, 0, 0,
            DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY, (DEFAULT_PITCH.0 | FF_SWISS.0) as u32, face.p(),
        )
    }
}

/// GDI text with a throwaway font of the given pixel size.
fn gdi_text(dc: HDC, text: &str, r: RECT, px: f32, weight: i32, color: u32, flags: DRAW_TEXT_FORMAT) {
    if text.is_empty() {
        return; // see util::draw_text
    }
    let font = font_px(px.round() as i32, weight);
    unsafe {
        let old = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, rgb_from_argb(color));
        let mut w: Vec<u16> = text.encode_utf16().collect();
        let mut rr = r;
        DrawTextW(dc, &mut w, &mut rr, flags | DT_NOPREFIX);
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
    }
}

fn text_size(dc: HDC, text: &str, px: f32, weight: i32) -> (i32, i32) {
    if text.is_empty() {
        return (0, 0);
    }
    let font = font_px(px.round() as i32, weight);
    unsafe {
        let old = SelectObject(dc, font.into());
        let w: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &w, &mut sz);
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
        (sz.cx, sz.cy)
    }
}

/// Snap the end of a line to the nearest 45°.
fn snap45(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt();
    let step = std::f32::consts::FRAC_PI_4;
    let ang = (dy.atan2(dx) / step).round() * step;
    (a.0 + len * ang.cos(), a.1 + len * ang.sin())
}

/// The points an arrow is drawn through: straight if the drag was nearly straight,
/// otherwise a simplified version of the path (which then draws as a smooth curve).
fn arrow_points(pts: &[(f32, f32)], width: f32) -> Vec<(f32, f32)> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let (a, b) = (pts[0], pts[pts.len() - 1]);
    let bend = pts.iter().map(|&p| line_dist(p, a, b)).fold(0.0, f32::max);
    if bend < width * 2.5 {
        return vec![a, b];
    }
    let mut eps = width * 0.8;
    let mut out = simplify(pts, eps);
    while out.len() > 24 {
        eps *= 1.5;
        out = simplify(pts, eps);
    }
    out
}

/// Text on a badge: white, or near-black on light colors like yellow.
fn ink_on(color: u32) -> u32 {
    let (r, g, b) = ((color >> 16) & 0xFF, (color >> 8) & 0xFF, color & 0xFF);
    if (r * 299 + g * 587 + b * 114) / 1000 > 170 { argb(255, 20, 20, 20) } else { argb(255, 255, 255, 255) }
}

/// Draw a vector stroke (everything except blur, crop and zoom, which work on pixels).
fn render(dc: HDC, s: &Stroke, m: Map) {
    let w = s.width * m.k;
    match s.tool {
        Tool::Pen | Tool::Highlighter | Tool::Arrow | Tool::Curve | Tool::Rect | Tool::Ellipse => {
            let Some(g) = Graphics::from_hdc(dc) else { return };
            match s.tool {
                Tool::Pen => {
                    let pts: Vec<_> = s.pts.iter().map(|&p| m.p(p)).collect();
                    g.polyline(&pts, w, s.color, false);
                }
                Tool::Highlighter => {
                    let pts: Vec<_> = s.pts.iter().map(|&p| m.p(p)).collect();
                    g.polyline(&pts, w, (s.color & 0x00FF_FFFF) | (0x70 << 24), true);
                }
                Tool::Arrow | Tool::Curve => {
                    let pts: Vec<_> = arrow_points(&s.pts, s.width).iter().map(|&p| m.p(p)).collect();
                    g.arrow_path(&pts, w, s.color);
                }
                Tool::Rect | Tool::Ellipse => {
                    let (x0, y0, x1, y1) = s.bounds();
                    let (a, b) = (m.p((x0, y0)), m.p((x1, y1)));
                    if s.tool == Tool::Rect {
                        g.stroke_round_rect(a.0, a.1, b.0 - a.0, b.1 - a.1, w * 0.6, w, s.color);
                    } else {
                        g.stroke_ellipse_box(a.0, a.1, b.0 - a.0, b.1 - a.1, w, s.color);
                    }
                }
                _ => {}
            }
        }
        Tool::Text => {
            let (x, y) = m.p(s.pts[0]);
            let r = rect(x.round() as i32, y.round() as i32, x as i32 + 20000, y as i32 + 20000);
            gdi_text(dc, &s.text, r, w, 600, s.color, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOCLIP);
        }
        Tool::Number => {
            let (cx, cy) = m.p(s.pts[0]);
            if let Some(g) = Graphics::from_hdc(dc) {
                g.fill_ellipse(cx, cy, w, s.color);
                g.stroke_ellipse(cx, cy, w, (w * 0.12).max(1.0), argb(220, 255, 255, 255));
            }
            let r = rect((cx - w) as i32, (cy - w) as i32, (cx + w).ceil() as i32 + 1, (cy + w).ceil() as i32 + 1);
            let px = if s.text.len() > 1 { w * 1.05 } else { w * 1.25 };
            gdi_text(dc, &s.text, r, px, 700, ink_on(s.color), DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP);
        }
        Tool::Measure => render_measure(dc, s, m),
        Tool::Area => render_area(dc, s, m),
        Tool::Redact => {
            // Solid black out to whole pixels: no soft edge with anything showing through.
            let (x0, y0, x1, y1) = s.bounds();
            let (a, b) = (m.p((x0.floor(), y0.floor())), m.p((x1.ceil(), y1.ceil())));
            let r = rect(a.0.floor() as i32, a.1.floor() as i32, b.0.ceil() as i32, b.1.ceil() as i32);
            unsafe {
                let brush = CreateSolidBrush(COLORREF(0));
                FillRect(dc, &r, brush);
                let _ = DeleteObject(brush.into());
            }
        }
        Tool::Zoom | Tool::Blur | Tool::Crop | Tool::Select => {}
    }
}

/// Dimension line: the line, perpendicular end ticks, and the length in a small pill.
fn render_measure(dc: HDC, s: &Stroke, m: Map) {
    let (a, b) = (m.p(s.pts[0]), m.p(s.pts[s.pts.len() - 1]));
    let w = (s.width * m.k).max(1.0);
    let len = dist(a, b).max(1e-3);
    let (ux, uy) = ((b.0 - a.0) / len, (b.1 - a.1) / len);
    let (nx, ny) = (-uy, ux);
    let tick = w * 4.0;
    if let Some(g) = Graphics::from_hdc(dc) {
        g.line(a.0, a.1, b.0, b.1, w, s.color);
        for p in [a, b] {
            g.line(p.0 - nx * tick, p.1 - ny * tick, p.0 + nx * tick, p.1 + ny * tick, w, s.color);
        }
    }
    if s.text.is_empty() {
        return;
    }
    let px = (w * 5.2).max(11.0);
    let (tw, th) = text_size(dc, &s.text, px, 600);
    let (mx, my) = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let (pw, ph) = (tw as f32 + px * 0.9, th as f32 + px * 0.35);
    let (lx, ly) = (mx - pw / 2.0, my - ph / 2.0);
    if let Some(g) = Graphics::from_hdc(dc) {
        g.fill_round_rect(lx, ly, pw, ph, ph / 2.0, argb(235, 24, 24, 28));
        g.stroke_round_rect(lx, ly, pw, ph, ph / 2.0, (w * 0.5).max(1.0), s.color);
    }
    let r = rect(lx as i32, ly as i32, (lx + pw).ceil() as i32, (ly + ph).ceil() as i32);
    gdi_text(dc, &s.text, r, px, 600, argb(255, 245, 245, 250), DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP);
}

/// Where an area's label goes: the polygon's centroid (its vertex average if flat).
fn centroid(pts: &[(f32, f32)]) -> (f32, f32) {
    let n = pts.len().max(1) as f32;
    let avg = (pts.iter().map(|p| p.0).sum::<f32>() / n, pts.iter().map(|p| p.1).sum::<f32>() / n);
    let (mut a2, mut cx, mut cy) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..pts.len() {
        let (p, q) = (pts[i], pts[(i + 1) % pts.len()]);
        let cross = p.0 * q.1 - q.0 * p.1;
        a2 += cross;
        cx += (p.0 + q.0) * cross;
        cy += (p.1 + q.1) * cross;
    }
    if a2.abs() < 1e-3 {
        avg
    } else {
        (cx / (3.0 * a2), cy / (3.0 * a2))
    }
}

/// An area takeoff: tinted shape, outline, and its square footage in the middle.
fn render_area(dc: HDC, s: &Stroke, m: Map) {
    let pts: Vec<(f32, f32)> = s.pts.iter().map(|&p| m.p(p)).collect();
    let w = (s.width * m.k).max(1.0);
    if let Some(g) = Graphics::from_hdc(dc) {
        if pts.len() >= 3 {
            g.fill_polygon(&pts, (s.color & 0x00FF_FFFF) | 0x3C00_0000);
            g.stroke_polygon(&pts, w, s.color);
        } else {
            g.polyline(&pts, w, s.color, false);
        }
    }
    if s.text.is_empty() || pts.len() < 3 {
        return;
    }
    let px = (w * 5.2).max(11.0);
    let (tw, th) = text_size(dc, &s.text, px, 600);
    let (mx, my) = centroid(&pts);
    let (pw, ph) = (tw as f32 + px * 0.9, th as f32 + px * 0.35);
    let (lx, ly) = (mx - pw / 2.0, my - ph / 2.0);
    if let Some(g) = Graphics::from_hdc(dc) {
        g.fill_round_rect(lx, ly, pw, ph, ph / 2.0, argb(235, 24, 24, 28));
        g.stroke_round_rect(lx, ly, pw, ph, ph / 2.0, (w * 0.5).max(1.0), s.color);
    }
    let r = rect(lx as i32, ly as i32, (lx + pw).ceil() as i32, (ly + ph).ceil() as i32);
    gdi_text(dc, &s.text, r, px, 600, argb(255, 245, 245, 250), DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP);
}

/// Is `p` inside the polygon (even-odd rule)?
fn in_polygon(p: (f32, f32), pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = pts.len().wrapping_sub(1);
    for i in 0..pts.len() {
        let (a, b) = (pts[i], pts[j]);
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Apply a finished stroke to an image buffer.
fn apply_stroke(dib: &Dib, s: &Stroke) {
    match s.tool {
        Tool::Blur => pixelate(dib, s),
        Tool::Zoom => apply_zoom(dib, s),
        _ => render(dib.dc, s, Map::IDENTITY),
    }
    unsafe {
        let _ = GdiFlush();
    }
}

/// Mosaic the area: unreadable, and it can't be undone from the saved image.
fn pixelate(dib: &Dib, s: &Stroke) {
    unsafe {
        let _ = GdiFlush();
    }
    let (fx0, fy0, fx1, fy1) = s.bounds();
    let x0 = (fx0.floor() as i32).clamp(0, dib.w);
    let y0 = (fy0.floor() as i32).clamp(0, dib.h);
    let x1 = (fx1.ceil() as i32).clamp(0, dib.w);
    let y1 = (fy1.ceil() as i32).clamp(0, dib.h);
    let block = (s.width.round() as i32).max(4);
    let w = dib.w as usize;
    let px = dib.pixels_mut();
    let mut by = y0;
    while by < y1 {
        let by1 = (by + block).min(y1);
        let mut bx = x0;
        while bx < x1 {
            let bx1 = (bx + block).min(x1);
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            for y in by..by1 {
                for x in bx..bx1 {
                    let c = px[y as usize * w + x as usize];
                    r += (c >> 16) & 0xFF;
                    g += (c >> 8) & 0xFF;
                    b += c & 0xFF;
                    n += 1;
                }
            }
            if n > 0 {
                let avg = 0xFF00_0000 | ((r / n) << 16) | ((g / n) << 8) | (b / n);
                for y in by..by1 {
                    for x in bx..bx1 {
                        px[y as usize * w + x as usize] = avg;
                    }
                }
            }
            bx = bx1;
        }
        by = by1;
    }
}

/// Where a zoom callout's magnified copy goes, in image space (kept inside the image).
fn zoom_dest(src: (f32, f32, f32, f32), at: (f32, f32), img_w: f32, img_h: f32) -> (f32, f32, f32, f32) {
    let (sw, sh) = ((src.2 - src.0).max(1.0), (src.3 - src.1).max(1.0));
    let f = ZOOM.min(img_w * 0.95 / sw).min(img_h * 0.95 / sh).max(1.0);
    let (dw, dh) = (sw * f, sh * f);
    let x = (at.0 - dw / 2.0).clamp(0.0, (img_w - dw).max(0.0));
    let y = (at.1 - dh / 2.0).clamp(0.0, (img_h - dh).max(0.0));
    (x, y, x + dw, y + dh)
}

/// Callout outline and connector, mapped (shared by the preview and the final image).
fn zoom_frame(dc: HDC, src: (f32, f32, f32, f32), dst: (f32, f32, f32, f32), color: u32, width: f32, m: Map) {
    let (s0, s1) = (m.p((src.0, src.1)), m.p((src.2, src.3)));
    let (d0, d1) = (m.p((dst.0, dst.1)), m.p((dst.2, dst.3)));
    let w = width * m.k;
    if let Some(g) = Graphics::from_hdc(dc) {
        let sc_ = ((s0.0 + s1.0) / 2.0, (s0.1 + s1.1) / 2.0);
        let dc_ = ((d0.0 + d1.0) / 2.0, (d0.1 + d1.1) / 2.0);
        g.line(sc_.0, sc_.1, dc_.0, dc_.1, (w * 0.6).max(1.0), color);
        g.stroke_round_rect(s0.0, s0.1, s1.0 - s0.0, s1.1 - s0.1, 0.0, (w * 0.6).max(1.0), color);
    }
}

fn zoom_border(dc: HDC, dst: (f32, f32, f32, f32), color: u32, width: f32, m: Map) {
    let (d0, d1) = (m.p((dst.0, dst.1)), m.p((dst.2, dst.3)));
    if let Some(g) = Graphics::from_hdc(dc) {
        g.stroke_round_rect(d0.0, d0.1, d1.0 - d0.0, d1.1 - d0.1, 0.0, (width * m.k).max(1.0), color);
    }
}

fn apply_zoom(dib: &Dib, s: &Stroke) {
    if s.pts.len() < 3 {
        return;
    }
    let src = (s.pts[0].0, s.pts[0].1, s.pts[1].0, s.pts[1].1);
    let dst = zoom_dest(src, s.pts[2], dib.w as f32, dib.h as f32);
    unsafe {
        let _ = GdiFlush();
    }
    // Copy the detail first: the connector line may cross it.
    let r = rect(src.0.round() as i32, src.1.round() as i32, src.2.round() as i32, src.3.round() as i32);
    let detail = crop(dib.pixels_mut(), dib.w, dib.h, r);
    let Some(tmp) = Dib::from_image(&detail) else { return };
    zoom_frame(dib.dc, src, dst, s.color, s.width, Map::IDENTITY);
    unsafe {
        SetStretchBltMode(dib.dc, HALFTONE);
        let _ = SetBrushOrgEx(dib.dc, 0, 0, None);
        let _ = StretchBlt(
            dib.dc,
            dst.0.round() as i32,
            dst.1.round() as i32,
            (dst.2 - dst.0).round() as i32,
            (dst.3 - dst.1).round() as i32,
            Some(tmp.dc),
            0,
            0,
            tmp.w,
            tmp.h,
            SRCCOPY,
        );
        let _ = GdiFlush();
    }
    zoom_border(dib.dc, dst, s.color, s.width, Map::IDENTITY);
}

// ---------------------------------------------------------------------------
// Toolbar
// ---------------------------------------------------------------------------

/// Toolbar buttons and the width they need.
fn build_buttons(font: HFONT, dpi: u32) -> (Vec<(Btn, RECT)>, i32) {
    let mut v = Vec::new();
    let bar = sc(BAR_H, dpi);
    let bh = sc(32, dpi);
    let y = (bar - bh) / 2;
    let mut x = sc(10, dpi);
    let gap = sc(2, dpi);
    let pad = sc(11, dpi);
    let iw = sc(34, dpi);
    for (t, _, _) in TOOLS {
        v.push((Btn::Tool(t), rect(x, y, x + iw, y + bh)));
        x += iw + gap;
    }
    x += sc(10, dpi);
    for i in 0..COLORS.len() {
        v.push((Btn::Color(i), rect(x, y, x + bh, y + bh)));
        x += bh + gap;
    }
    v.push((Btn::Size, rect(x, y, x + bh, y + bh)));
    x += bh + sc(10, dpi);
    let undo_w = text_w(font, "Undo") + pad * 2;
    v.push((Btn::Undo, rect(x, y, x + undo_w, y + bh)));
    x += undo_w + gap;
    let copy_w = text_w(font, "Copy").max(text_w(font, "Copied \u{2713}")) + pad * 2;
    v.push((Btn::Copy, rect(x, y, x + copy_w, y + bh)));
    x += copy_w + gap;
    let pin_w = text_w(font, "Pin") + pad * 2;
    v.push((Btn::Pin, rect(x, y, x + pin_w, y + bh)));
    x += pin_w + sc(10, dpi);
    (v, x)
}

fn text_w(font: HFONT, t: &str) -> i32 {
    unsafe {
        let dc = GetDC(None);
        let w = text_width(dc, t, font);
        ReleaseDC(None, dc);
        w
    }
}

/// Little line-art icon for each tool, centered in its button.
fn draw_icon(g: &Graphics, t: Tool, cx: f32, cy: f32, dpi: u32, c: u32) {
    let u = |v: f32| scf(v, dpi);
    let lw = u(1.7);
    match t {
        Tool::Select => {
            // A mouse pointer.
            let p = |x: f32, y: f32| (cx + u(x), cy + u(y));
            g.polyline(
                &[p(-4.5, -7.5), p(-4.5, 6.0), p(-1.2, 2.8), p(1.5, 8.0), p(3.6, 7.0), p(1.0, 2.0), p(5.5, 1.6), p(-4.5, -7.5)],
                u(1.5),
                c,
                false,
            );
        }
        Tool::Pen => {
            g.line(cx - u(6.0), cy + u(6.0), cx + u(5.0), cy - u(5.0), u(2.2), c);
            g.fill_ellipse(cx - u(6.5), cy + u(6.5), u(1.4), c);
        }
        Tool::Highlighter => {
            g.polyline(&[(cx - u(5.5), cy + u(3.5)), (cx + u(5.5), cy - u(3.5))], u(6.0), (c & 0x00FF_FFFF) | (0x99 << 24), true);
        }
        Tool::Arrow => g.arrow_path(&[(cx - u(6.5), cy + u(6.5)), (cx + u(6.5), cy - u(6.5))], u(1.8), c),
        Tool::Curve => {
            // A hump: up from the lower left, over, and down into the head.
            let pts: Vec<_> = (0..=8)
                .map(|i| {
                    let t = i as f32 / 8.0 * 2.0 - 1.0;
                    (cx + u(7.0) * t, cy + u(5.0) - u(10.0) * (1.0 - t * t))
                })
                .collect();
            g.arrow_path(&pts, u(1.6), c);
        }
        Tool::Rect => g.stroke_round_rect(cx - u(7.0), cy - u(5.5), u(14.0), u(11.0), u(1.5), lw, c),
        Tool::Ellipse => g.stroke_ellipse_box(cx - u(7.5), cy - u(5.5), u(15.0), u(11.0), lw, c),
        Tool::Text => {
            g.line(cx - u(6.0), cy - u(6.0), cx + u(6.0), cy - u(6.0), u(2.2), c);
            g.line(cx, cy - u(6.0), cx, cy + u(7.0), u(2.2), c);
        }
        Tool::Number => {
            g.stroke_ellipse(cx, cy, u(7.5), lw, c);
            g.line(cx + u(0.5), cy - u(4.0), cx + u(0.5), cy + u(4.0), lw, c);
            g.line(cx + u(0.5), cy - u(4.0), cx - u(2.0), cy - u(1.8), lw, c);
        }
        Tool::Measure => {
            g.stroke_round_rect(cx - u(8.5), cy - u(4.0), u(17.0), u(8.0), u(1.0), lw, c);
            for (i, x) in [-5.0f32, -1.7, 1.7, 5.0].iter().enumerate() {
                let len = if i % 2 == 0 { 3.5 } else { 2.0 };
                g.line(cx + u(*x), cy - u(4.0), cx + u(*x), cy - u(4.0 - len), u(1.3), c);
            }
        }
        Tool::Area => {
            let p = |x: f32, y: f32| (cx + u(x), cy + u(y));
            let shape = [p(-7.5, -5.5), p(3.0, -7.0), p(7.5, 1.0), p(1.0, 7.0), p(-6.5, 5.0)];
            g.fill_polygon(&shape, (c & 0x00FF_FFFF) | 0x5000_0000);
            g.stroke_polygon(&shape, lw, c);
        }
        Tool::Zoom => {
            g.stroke_ellipse(cx - u(1.5), cy - u(1.5), u(5.5), lw, c);
            g.line(cx + u(2.6), cy + u(2.6), cx + u(7.0), cy + u(7.0), u(2.4), c);
            g.line(cx - u(4.0), cy - u(1.5), cx + u(1.0), cy - u(1.5), u(1.4), c);
            g.line(cx - u(1.5), cy - u(4.0), cx - u(1.5), cy + u(1.0), u(1.4), c);
        }
        Tool::Blur => {
            let cell = u(4.0);
            for row in 0..3 {
                for col in 0..3 {
                    let a = [255u32, 110, 200, 140, 255, 90, 210, 120, 255][row * 3 + col];
                    let color = (c & 0x00FF_FFFF) | (a << 24);
                    let x = cx - u(6.5) + col as f32 * (cell + u(0.5));
                    let y = cy - u(6.5) + row as f32 * (cell + u(0.5));
                    g.fill_round_rect(x, y, cell, cell, u(0.8), color);
                }
            }
        }
        Tool::Redact => {
            g.line(cx - u(8.0), cy - u(5.5), cx + u(8.0), cy - u(5.5), u(1.4), c);
            g.fill_round_rect(cx - u(8.0), cy - u(2.5), u(16.0), u(5.0), u(1.0), c);
            g.line(cx - u(8.0), cy + u(5.5), cx + u(3.0), cy + u(5.5), u(1.4), c);
        }
        Tool::Crop => {
            g.polyline(&[(cx - u(4.0), cy - u(8.0)), (cx - u(4.0), cy + u(4.0)), (cx + u(8.0), cy + u(4.0))], lw, c, false);
            g.polyline(&[(cx - u(8.0), cy - u(4.0)), (cx + u(4.0), cy - u(4.0)), (cx + u(4.0), cy + u(8.0))], lw, c, false);
        }
    }
}

/// What the toolbar's hint area says: the hovered button, or how to use the current tool.
fn hint(st: &Editor) -> String {
    let h = hint_text(st);
    if st.mag > 1.0 && st.note.is_none() && st.hot.is_none() {
        return format!("{:.0}% \u{00B7} Ctrl+0 to fit \u{00B7} {h}", st.scale * 100.0);
    }
    h
}

fn hint_text(st: &Editor) -> String {
    if let Some(n) = &st.note {
        return n.clone();
    }
    if let Some((b, _)) = st.hot.and_then(|i| st.buttons.get(i)) {
        return match b {
            Btn::Tool(t) => format!("{} ({})", t.name(), t.key()),
            Btn::Color(i) => format!("Color ({})", i + 1),
            Btn::Size => format!("Thickness: {} ([ and ])", ["thin", "medium", "thick"][st.size]),
            Btn::Undo => "Undo (Ctrl+Z)".into(),
            Btn::Copy => "Copy again (Ctrl+C)".into(),
            Btn::Pin => "Pin to screen: keep it floating on top (Ctrl+T)".into(),
        };
    }
    if st.zoom.is_some() {
        return "Click where the zoomed copy goes \u{00B7} Esc cancels".into();
    }
    match st.tool {
        Tool::Select => match st.sel.and_then(|(i, _)| st.strokes.get(i)) {
            Some(s) if s.tool == Tool::Text => {
                "Drag to move \u{00B7} click again to edit the words \u{00B7} Delete removes \u{00B7} arrows nudge".into()
            }
            Some(s) if matches!(s.tool, Tool::Blur | Tool::Redact) => {
                "Drag to move \u{00B7} Delete removes \u{00B7} arrows nudge".into()
            }
            Some(_) => "Drag to move \u{00B7} Delete removes \u{00B7} arrows nudge \u{00B7} pick a color to recolor".into(),
            None => "Click any mark to select it, then drag it where you want".into(),
        },
        Tool::Arrow => "Drag from tail to tip \u{00B7} Shift = snap to 45\u{00B0}".into(),
        Tool::Curve => "Draw the path the arrow should follow".into(),
        Tool::Rect => "Shift = perfect square".into(),
        Tool::Ellipse => "Stretch for an oval \u{00B7} Shift = perfect circle".into(),
        Tool::Text => "Click, type, press Enter \u{00B7} click a label to edit it".into(),
        Tool::Number => format!("Click to place {}", count_numbers(st) + 1),
        Tool::Measure if st.cal.is_none() || st.recalibrate => {
            "Draw along a known length to set the scale".into()
        }
        Tool::Measure => "Shift = straight \u{00B7} click Measure again to reset the scale".into(),
        Tool::Area if st.poly.is_some() => {
            "Click the first corner (or press Enter) to finish \u{00B7} Backspace removes a corner \u{00B7} Esc cancels".into()
        }
        Tool::Area if st.cal.is_none() => "Click each corner \u{00B7} set a scale with Measure first to get square feet".into(),
        Tool::Area => "Click each corner of the room, slab or area".into(),
        Tool::Zoom => "Drag around a small detail to magnify it".into(),
        Tool::Blur => "Drag over anything private".into(),
        Tool::Redact => "Drag to black out prices, names, anything private".into(),
        Tool::Crop => "Drag the area to keep".into(),
        _ => String::new(),
    }
}

/// Badges already placed, including ones baked in before a crop.
fn count_numbers(st: &Editor) -> usize {
    st.strokes
        .iter()
        .chain(st.crops.iter().flat_map(|(_, v)| v))
        .filter(|s| s.tool == Tool::Number)
        .count()
}

fn layout(hwnd: HWND, st: &mut Editor) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    if rc.right <= 0 || rc.bottom <= 0 {
        return; // minimized
    }
    let dpi = st.dpi;
    let bar = sc(BAR_H, dpi);
    let margin = sc(MARGIN, dpi);

    // Fit image under the toolbar, then apply any zoom, keeping the same spot centered.
    let aw = (rc.right - margin * 2).max(1) as f32;
    let ah = (rc.bottom - bar - margin * 2).max(1) as f32;
    st.fit = (aw / st.base.w as f32).min(ah / st.base.h as f32).min(1.0).max(0.01);
    let center = ((rc.right / 2) as i32, ((bar + rc.bottom) / 2) as i32);
    let keep = (st.view.right > st.view.left).then(|| (center, to_image_space(st, center.0, center.1)));
    place_view(st, rc, keep);
    // Back buffer follows the client size.
    let need_back = match &st.back {
        Some(b) => b.w != rc.right || b.h != rc.bottom,
        None => true,
    };
    if need_back {
        st.back = None; // free the old one first
        st.back = Dib::new(rc.right, rc.bottom);
    }
    let (buttons, bar_w) = build_buttons(st.font, dpi);
    st.buttons = buttons;
    st.bar_w = bar_w;
}

/// Most an image pixel is blown up to.
const MAX_SCALE: f32 = 16.0;

/// Size and place the image for the current zoom. `anchor`: a screen point and the image
/// point that should stay under it (the pointer when zooming); None centers the image.
fn place_view(st: &mut Editor, rc: RECT, anchor: Option<((i32, i32), (f32, f32))>) {
    let bar = sc(BAR_H, st.dpi);
    let margin = sc(MARGIN, st.dpi);
    let max_mag = (MAX_SCALE / st.fit).max(1.0);
    st.mag = st.mag.clamp(1.0, max_mag);
    let s = st.fit * st.mag;
    let w = ((st.base.w as f32 * s).round() as i32).max(1);
    let h = ((st.base.h as f32 * s).round() as i32).max(1);
    st.scale = if w == st.base.w && h == st.base.h { 1.0 } else { s };
    let (aw, ah) = (rc.right - margin * 2, rc.bottom - bar - margin * 2);
    let (mut left, mut top) = match anchor {
        Some(((sx, sy), (ix, iy))) => ((sx as f32 - ix * s).round() as i32, (sy as f32 - iy * s).round() as i32),
        None => (0, 0),
    };
    // Fits: centered, as before. Bigger than the window: never leave a gap at an edge.
    left = if w <= aw || anchor.is_none() && w <= rc.right { (rc.right - w) / 2 } else { left.clamp((rc.right - w).min(0), 0) };
    top = if h <= ah || anchor.is_none() && h <= rc.bottom - bar {
        bar + margin + ((ah - h) / 2).max(0)
    } else {
        top.clamp((rc.bottom - h).min(bar), bar)
    };
    st.view = rect(left, top, left + w, top + h);
    rebuild_display(st);
}

/// Zoom by `factor` keeping the image point under (`sx`, `sy`) in place.
fn zoom_at(hwnd: HWND, st: &mut Editor, factor: f32, sx: i32, sy: i32) {
    if st.current.is_some() {
        return; // not mid-stroke
    }
    end_text(hwnd, st, true, false);
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let (sx, sy) = if pt_in(&st.view, sx, sy) { (sx, sy) } else { (rc.right / 2, (sc(BAR_H, st.dpi) + rc.bottom) / 2) };
    let at = to_image_space(st, sx, sy);
    st.mag = if factor == 0.0 { 1.0 } else { st.mag * factor };
    if (st.mag - 1.0).abs() < 0.02 {
        st.mag = 1.0;
    }
    place_view(st, rc, (st.mag > 1.0).then_some(((sx, sy), at)));
    invalidate_all(hwnd);
}

/// Move a zoomed-in image by (`dx`, `dy`) screen pixels.
fn pan(hwnd: HWND, st: &mut Editor, dx: i32, dy: i32) {
    if st.mag <= 1.0 || st.current.is_some() || (dx == 0 && dy == 0) {
        return;
    }
    end_text(hwnd, st, true, false);
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let (sx, sy) = (st.view.left + dx, st.view.top + dy);
    place_view(st, rc, Some(((sx, sy), (0.0, 0.0))));
    invalidate_all(hwnd);
}

/// Re-create the scaled display copy of `committed` (only needed when scaled down to
/// fit; zoomed views are drawn straight from `committed`, just the part that shows).
fn rebuild_display(st: &mut Editor) {
    if st.scale >= 1.0 || st.mag > 1.0 {
        st.display = None;
        return;
    }
    let (w, h) = (rect_w(&st.view), rect_h(&st.view));
    let reuse = matches!(&st.display, Some(d) if d.w == w && d.h == h);
    if !reuse {
        st.display = None;
        st.display = Dib::new(w, h);
    }
    if let Some(d) = &st.display {
        unsafe {
            SetStretchBltMode(d.dc, HALFTONE);
            let _ = SetBrushOrgEx(d.dc, 0, 0, None);
            let _ = StretchBlt(
                d.dc, 0, 0, w, h,
                Some(st.committed.dc), 0, 0, st.committed.w, st.committed.h, SRCCOPY,
            );
        }
    }
}

fn bar_rect(hwnd: HWND, st: &Editor) -> RECT {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    rc.bottom = sc(BAR_H, st.dpi);
    rc
}

fn rebuild_committed(st: &mut Editor) {
    if st.committed.w != st.base.w || st.committed.h != st.base.h {
        match Dib::new(st.base.w, st.base.h) {
            Some(d) => st.committed = d,
            None => return,
        }
    }
    st.committed.copy_from(&st.base);
    for s in &st.strokes {
        apply_stroke(&st.committed, s);
    }
}

/// Update the Gallery copy with the current markup (in the background).
fn save_now(st: &mut Editor) {
    if !st.save_dirty {
        return;
    }
    st.save_dirty = false;
    if let Some(p) = &st.saved {
        unsafe {
            let _ = GdiFlush();
        }
        crate::gallery::save_async(st.committed.pixels_mut().to_vec(), st.committed.w, st.committed.h, p.clone());
    }
}

/// Float the picture (with its markup) on top of everything.
fn pin_now(st: &Editor) {
    unsafe {
        let _ = GdiFlush();
    }
    let (w, h) = (st.committed.w, st.committed.h);
    crate::pin::pin(&Image { w, h, px: st.committed.pixels_mut().iter().map(|p| p | 0xFF00_0000).collect() });
}

fn copy_now(hwnd: HWND, st: &mut Editor) {
    st.copy_pending = false;
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_COPY);
        let _ = GdiFlush();
    }
    save_now(st);
    if copy_to_clipboard(hwnd, st.committed.pixels_mut(), st.committed.w, st.committed.h) {
        st.copied = true;
        unsafe {
            SetTimer(Some(hwnd), TIMER_STATUS, 1400, None);
        }
    }
    let r = bar_rect(hwnd, st);
    invalidate(hwnd, r);
}

fn to_image_space(st: &Editor, x: i32, y: i32) -> (f32, f32) {
    (
        (x - st.view.left) as f32 / st.scale,
        (y - st.view.top) as f32 / st.scale,
    )
}

fn clamp_to_image(st: &Editor, p: (f32, f32)) -> (f32, f32) {
    (p.0.clamp(0.0, st.base.w as f32), p.1.clamp(0.0, st.base.h as f32))
}

fn view_map(st: &Editor) -> Map {
    Map { ox: st.view.left as f32, oy: st.view.top as f32, k: st.scale }
}

/// Screen-space bounds of some image-space points, padded for ink width.
fn screen_bounds(st: &Editor, pts: &[(f32, f32)], reach: f32) -> RECT {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    let s = st.scale;
    let r = reach * s + 2.0;
    rect(
        (st.view.left as f32 + x0 * s - r).floor() as i32,
        (st.view.top as f32 + y0 * s - r).floor() as i32,
        (st.view.left as f32 + x1 * s + r).ceil() as i32,
        (st.view.top as f32 + y1 * s + r).ceil() as i32,
    )
}

fn invalidate(hwnd: HWND, r: RECT) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), Some(&r), false);
    }
}

fn invalidate_all(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// Committed changed: refresh the scaled copy, repaint the image, schedule a re-copy.
fn committed_changed(hwnd: HWND, st: &mut Editor) {
    unsafe {
        let _ = GdiFlush();
    }
    rebuild_display(st);
    invalidate(hwnd, st.view);
    invalidate(hwnd, bar_rect(hwnd, st)); // e.g. "Click to place 3"
    st.copy_pending = true;
    st.save_dirty = true;
    unsafe {
        SetTimer(Some(hwnd), TIMER_COPY, COPY_DELAY_MS, None);
    }
}

fn commit(hwnd: HWND, st: &mut Editor, s: Stroke) {
    apply_stroke(&st.committed, &s);
    st.strokes.push(s);
    st.history.push(Edit::Add);
    st.sel = None;
    committed_changed(hwnd, st);
}

fn busy(st: &Editor) -> bool {
    st.current.is_some() || st.entry.is_some() || st.zoom.is_some() || st.moving.is_some() || st.poly.is_some()
}

// ---------------------------------------------------------------------------
// Area: click round a room or slab; it fills in and shows its square footage
// (and perimeter) at the scale set with Measure.
// ---------------------------------------------------------------------------

fn area_label_for(st: &Editor, pts: &[(f32, f32)]) -> String {
    let cal = if st.recalibrate { None } else { st.cal };
    measure::area_label(measure::polygon_area(pts), measure::polygon_perimeter(pts), cal)
}

fn area_click(hwnd: HWND, st: &mut Editor, x: i32, y: i32) {
    let p = clamp_to_image(st, to_image_space(st, x, y));
    let m = view_map(st);
    let close_px = scf(9.0, st.dpi);
    let near = |a: (f32, f32), b: (f32, f32)| dist(m.p(a), m.p(b)) <= close_px;
    match st.poly.as_mut() {
        None => {
            let (color, width) = (COLORS[st.color], stroke_width(st, Tool::Area));
            st.poly = Some(Stroke { tool: Tool::Area, color, width, pts: vec![p], text: String::new() });
        }
        Some(poly) => {
            let n = poly.pts.len();
            // Back on the first corner, or a double-click: done.
            if n >= 3 && (near(p, poly.pts[0]) || near(p, poly.pts[n - 1])) {
                finish_area(hwnd, st);
                return;
            }
            if near(p, poly.pts[n - 1]) {
                return;
            }
            poly.pts.push(p);
        }
    }
    invalidate(hwnd, st.view);
    invalidate(hwnd, bar_rect(hwnd, st));
}

fn finish_area(hwnd: HWND, st: &mut Editor) {
    st.poly_hover = None;
    let Some(mut s) = st.poly.take() else { return };
    invalidate(hwnd, st.view);
    invalidate(hwnd, bar_rect(hwnd, st));
    if s.pts.len() < 3 || measure::polygon_area(&s.pts) < 1.0 {
        return;
    }
    s.text = area_label_for(st, &s.pts);
    commit(hwnd, st, s);
}

fn cancel_area(hwnd: HWND, st: &mut Editor) {
    st.poly = None;
    st.poly_hover = None;
    invalidate(hwnd, st.view);
    invalidate(hwnd, bar_rect(hwnd, st));
}

/// The area in progress, with a live reading as the pointer moves.
fn draw_area_preview(dc: HDC, st: &Editor) {
    let Some(poly) = &st.poly else { return };
    let mut s = poly.clone();
    if let Some(h) = st.poly_hover {
        s.pts.push(h);
    }
    if s.pts.len() >= 3 {
        s.text = area_label_for(st, &s.pts);
    }
    let m = view_map(st);
    render_area(dc, &s, m);
    let Some(g) = Graphics::from_hdc(dc) else { return };
    let r = scf(3.5, st.dpi);
    for (i, &p) in poly.pts.iter().enumerate() {
        let q = m.p(p);
        let closing = i == 0 && poly.pts.len() >= 3 && st.poly_hover.is_some_and(|h| dist(m.p(h), q) <= scf(9.0, st.dpi));
        let rr = if closing { r * 2.0 } else { r };
        g.fill_ellipse(q.0, q.1, rr, argb(255, 255, 255, 255));
        g.stroke_ellipse(q.0, q.1, rr, scf(1.5, st.dpi), poly.color);
    }
}

fn undo(hwnd: HWND, st: &mut Editor) {
    if busy(st) {
        return;
    }
    let Some(e) = st.history.pop() else { return };
    st.sel = None;
    match e {
        Edit::Add => {
            st.strokes.pop();
        }
        Edit::Move { idx, part, d } => {
            if let Some(s) = st.strokes.get_mut(idx) {
                translate(s, part, (-d.0, -d.1));
            }
        }
        Edit::Delete { idx, stroke } => {
            let idx = idx.min(st.strokes.len());
            st.strokes.insert(idx, stroke);
        }
        Edit::Replace { idx, old } => {
            if let Some(s) = st.strokes.get_mut(idx) {
                *s = old;
            }
        }
        Edit::Crop => {
            let Some((base, strokes)) = st.crops.pop() else { return };
            st.base = base;
            st.strokes = strokes;
            rebuild_committed(st);
            st.mag = 1.0;
            st.view = RECT::default();
            layout(hwnd, st);
            invalidate_all(hwnd);
            committed_changed(hwnd, st);
            return;
        }
    }
    rebuild_committed(st);
    committed_changed(hwnd, st);
}

// ---------------------------------------------------------------------------
// Select & move: pick up any mark and drag it somewhere else, nudge it with the
// arrow keys, recolor it, delete it, or (text) click it again to edit the words.
// ---------------------------------------------------------------------------

/// Shortest distance from `p` to the segment a–b.
fn seg_dist(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-6 {
        return dist(p, a);
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0);
    dist(p, (a.0 + dx * t, a.1 + dy * t))
}

fn poly_dist(p: (f32, f32), pts: &[(f32, f32)]) -> f32 {
    if pts.len() == 1 {
        return dist(p, pts[0]);
    }
    pts.windows(2).map(|w| seg_dist(p, w[0], w[1])).fold(f32::MAX, f32::min)
}

type Box4 = (f32, f32, f32, f32);

fn bbox(pts: &[(f32, f32)], pad: f32) -> Box4 {
    let b = pts.iter().fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |b, p| {
        (b.0.min(p.0), b.1.min(p.1), b.2.max(p.0), b.3.max(p.1))
    });
    (b.0 - pad, b.1 - pad, b.2 + pad, b.3 + pad)
}

fn box_union(a: Box4, b: Box4) -> Box4 {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

fn in_box(p: (f32, f32), b: Box4, pad: f32) -> bool {
    p.0 >= b.0 - pad && p.0 <= b.2 + pad && p.1 >= b.1 - pad && p.1 <= b.3 + pad
}

/// A text label's box, in image pixels.
fn text_box(st: &Editor, s: &Stroke) -> Box4 {
    let (w, h) = text_size(st.committed.dc, &s.text, s.width, 600);
    let (x, y) = s.pts[0];
    (x, y, x + w as f32, y + h as f32)
}

/// A measure line's length label, in image pixels (as `render_measure` draws it).
fn measure_pill(st: &Editor, s: &Stroke) -> Option<Box4> {
    if s.text.is_empty() {
        return None;
    }
    let px = (s.width.max(1.0) * 5.2).max(11.0);
    let (tw, th) = text_size(st.committed.dc, &s.text, px, 600);
    let (a, b) = (s.pts[0], s.pts[s.pts.len() - 1]);
    let (mx, my) = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let (pw, ph) = (tw as f32 + px * 0.9, th as f32 + px * 0.35);
    Some((mx - pw / 2.0, my - ph / 2.0, mx + pw / 2.0, my + ph / 2.0))
}

/// A zoom callout's detail and magnified copy, in image pixels.
fn zoom_boxes(st: &Editor, s: &Stroke) -> Option<(Box4, Box4)> {
    if s.pts.len() < 3 {
        return None;
    }
    let src = (s.pts[0].0, s.pts[0].1, s.pts[1].0, s.pts[1].1);
    Some((src, zoom_dest(src, s.pts[2], st.base.w as f32, st.base.h as f32)))
}

/// What the selection outline goes around.
fn item_bounds(st: &Editor, s: &Stroke, part: Part) -> Box4 {
    match s.tool {
        Tool::Text => text_box(st, s),
        Tool::Number => {
            let (c, w) = (s.pts[0], s.width);
            (c.0 - w, c.1 - w, c.0 + w, c.1 + w)
        }
        Tool::Zoom => match (zoom_boxes(st, s), part) {
            (Some((src, _)), Part::ZoomDetail) => src,
            (Some((_, dst)), Part::ZoomCallout) => dst,
            (Some((src, dst)), Part::All) => box_union(src, dst),
            (None, _) => bbox(&s.pts, 0.0),
        },
        Tool::Measure => {
            let line = bbox(&s.pts, s.width * 4.0);
            measure_pill(st, s).map_or(line, |p| box_union(line, p))
        }
        Tool::Blur | Tool::Redact => bbox(&s.pts, 0.0),
        Tool::Area => bbox(&s.pts, s.width),
        Tool::Arrow | Tool::Curve => bbox(&s.pts, s.width * 2.5),
        _ => bbox(&s.pts, s.width / 2.0),
    }
}

/// Does `p` (image pixels) land on this mark? `inside`: the second, looser pass that
/// also counts the inside of hollow boxes and circles.
fn hit(st: &Editor, s: &Stroke, p: (f32, f32), slop: f32, inside: bool) -> Option<Part> {
    let near = |ok: bool| (ok && !inside).then_some(Part::All);
    match s.tool {
        Tool::Pen | Tool::Highlighter => near(poly_dist(p, &s.pts) <= s.width / 2.0 + slop),
        Tool::Arrow | Tool::Curve => near(poly_dist(p, &s.pts) <= s.width * 1.5 + slop),
        Tool::Measure => near(
            poly_dist(p, &s.pts) <= s.width / 2.0 + slop || measure_pill(st, s).is_some_and(|b| in_box(p, b, slop)),
        ),
        Tool::Area => {
            let mut ring = s.pts.clone();
            if let Some(&first) = s.pts.first() {
                ring.push(first);
            }
            near(poly_dist(p, &ring) <= s.width / 2.0 + slop || in_polygon(p, &s.pts))
        }
        Tool::Rect => {
            let b = s.bounds();
            if inside {
                return in_box(p, b, 0.0).then_some(Part::All);
            }
            let pad = s.width / 2.0 + slop;
            let deep = p.0 > b.0 + pad && p.0 < b.2 - pad && p.1 > b.1 + pad && p.1 < b.3 - pad;
            near(in_box(p, b, pad) && !deep)
        }
        Tool::Ellipse => {
            let (x0, y0, x1, y1) = s.bounds();
            let (rx, ry) = (((x1 - x0) / 2.0).max(1.0), ((y1 - y0) / 2.0).max(1.0));
            let (dx, dy) = ((p.0 - (x0 + x1) / 2.0) / rx, (p.1 - (y0 + y1) / 2.0) / ry);
            let nd = (dx * dx + dy * dy).sqrt();
            if inside {
                return (nd <= 1.0).then_some(Part::All);
            }
            near((nd - 1.0).abs() * rx.min(ry) <= s.width / 2.0 + slop)
        }
        Tool::Text => near(in_box(p, text_box(st, s), slop)),
        Tool::Number => near(dist(p, s.pts[0]) <= s.width + slop),
        Tool::Blur | Tool::Redact => near(in_box(p, s.bounds(), slop)),
        Tool::Zoom => {
            let (src, dst) = zoom_boxes(st, s)?;
            if inside {
                None
            } else if in_box(p, dst, slop) {
                Some(Part::ZoomCallout)
            } else if in_box(p, src, slop) {
                Some(Part::ZoomDetail)
            } else {
                None
            }
        }
        Tool::Crop | Tool::Select => None,
    }
}

/// The topmost mark under `p`, preferring ink over the inside of hollow shapes.
fn hit_test(st: &Editor, p: (f32, f32)) -> Option<(usize, Part)> {
    let slop = scf(6.0, st.dpi) / st.scale;
    for inside in [false, true] {
        for (i, s) in st.strokes.iter().enumerate().rev() {
            if let Some(part) = hit(st, s, p, slop, inside) {
                return Some((i, part));
            }
        }
    }
    None
}

fn part_range(s: &Stroke, part: Part) -> std::ops::Range<usize> {
    let n = s.pts.len();
    match part {
        Part::All => 0..n,
        Part::ZoomDetail => 0..n.min(2),
        Part::ZoomCallout => n.min(2)..n,
    }
}

fn translate(s: &mut Stroke, part: Part, d: (f32, f32)) {
    let range = part_range(s, part);
    for p in &mut s.pts[range] {
        p.0 += d.0;
        p.1 += d.1;
    }
}

/// Limit a move so the mark can't be dragged off the picture (a zoom's detail must
/// stay entirely on it; anything else keeps its middle on it).
fn clamp_move(st: &Editor, s: &Stroke, part: Part, d: (f32, f32)) -> (f32, f32) {
    let pts = &s.pts[part_range(s, part)];
    if pts.is_empty() {
        return (0.0, 0.0);
    }
    let (w, h) = (st.base.w as f32, st.base.h as f32);
    let b = bbox(pts, 0.0);
    if part == Part::ZoomDetail {
        return (d.0.clamp(-b.0, (w - b.2).max(-b.0)), d.1.clamp(-b.1, (h - b.3).max(-b.1)));
    }
    let (cx, cy) = ((b.0 + b.2) / 2.0, (b.1 + b.3) / 2.0);
    ((cx + d.0).clamp(0.0, w) - cx, (cy + d.1).clamp(0.0, h) - cy)
}

/// Lift the pressed mark out of the picture so it can follow the mouse.
fn start_move(st: &mut Editor, idx: usize, part: Part, start: (f32, f32)) {
    if idx >= st.strokes.len() {
        return;
    }
    let stroke = st.strokes.remove(idx);
    let orig = stroke.pts.clone();
    st.moving = Some(Moving { idx, part, stroke, orig, start, d: (0.0, 0.0) });
    rebuild_committed(st);
    rebuild_display(st);
}

fn drag_move(st: &mut Editor, p: (f32, f32)) {
    let Some(m) = st.moving.as_ref() else { return };
    let mut probe = m.stroke.clone();
    probe.pts = m.orig.clone();
    let d = clamp_move(st, &probe, m.part, (p.0 - m.start.0, p.1 - m.start.1));
    if let Some(m) = st.moving.as_mut() {
        m.d = d;
        m.stroke.pts = m.orig.clone();
        translate(&mut m.stroke, m.part, d);
    }
}

/// Put the dragged mark back (where it was in the stacking order).
fn end_move(hwnd: HWND, st: &mut Editor, m: Moving) {
    let idx = m.idx.min(st.strokes.len());
    st.strokes.insert(idx, m.stroke);
    st.sel = Some((idx, m.part));
    rebuild_committed(st);
    if m.d.0 != 0.0 || m.d.1 != 0.0 {
        st.history.push(Edit::Move { idx, part: m.part, d: m.d });
        committed_changed(hwnd, st);
    } else {
        rebuild_display(st);
        invalidate(hwnd, st.view);
    }
}

/// Arrow keys: move the selected mark by a screen pixel (10 with Shift).
fn nudge(hwnd: HWND, st: &mut Editor, dx: f32, dy: f32) {
    let Some((idx, part)) = st.sel else { return };
    let Some(s) = st.strokes.get(idx) else { return };
    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
    let step = (if shift { 10.0 } else { 1.0 }) / st.scale;
    let d = clamp_move(st, s, part, (dx * step, dy * step));
    if d == (0.0, 0.0) {
        return;
    }
    if let Some(s) = st.strokes.get_mut(idx) {
        translate(s, part, d);
    }
    // Holding an arrow key: one undo step for the whole slide.
    let merge = st.nudging && matches!(st.history.last(), Some(Edit::Move { idx: i, part: p, .. }) if *i == idx && *p == part);
    if merge {
        if let Some(Edit::Move { d: total, .. }) = st.history.last_mut() {
            total.0 += d.0;
            total.1 += d.1;
        }
    } else {
        st.history.push(Edit::Move { idx, part, d });
    }
    st.nudging = true;
    rebuild_committed(st);
    committed_changed(hwnd, st);
}

fn delete_selected(hwnd: HWND, st: &mut Editor) {
    let Some((idx, _)) = st.sel.take() else { return };
    if idx >= st.strokes.len() {
        return;
    }
    let stroke = st.strokes.remove(idx);
    st.history.push(Edit::Delete { idx, stroke });
    rebuild_committed(st);
    committed_changed(hwnd, st);
}

fn recolor_selected(hwnd: HWND, st: &mut Editor, color: u32) {
    let Some((idx, _)) = st.sel else { return };
    let Some(s) = st.strokes.get_mut(idx) else { return };
    if matches!(s.tool, Tool::Blur | Tool::Redact) || s.color == color {
        return;
    }
    let old = s.clone();
    s.color = color;
    st.history.push(Edit::Replace { idx, old });
    rebuild_committed(st);
    committed_changed(hwnd, st);
}

/// Reopen a text label for editing, in place.
fn edit_label(hwnd: HWND, st: &mut Editor, idx: usize) {
    if st.strokes.get(idx).map_or(true, |s| s.tool != Tool::Text) {
        return;
    }
    let s = st.strokes.remove(idx);
    st.sel = None;
    rebuild_committed(st);
    rebuild_display(st);
    invalidate(hwnd, st.view);
    let (x, y) = view_map(st).p(s.pts[0]);
    let (x, y) = (x.round() as i32, y.round() as i32);
    let px = ((s.width * st.scale).round() as i32).clamp(6, 600);
    unsafe {
        let _ = DeleteObject(st.edit_font.into());
    }
    st.edit_font = font_px(px, 600);
    let h = px + sc(10, st.dpi);
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let w = (st.view.right.min(rc.right) - x).max(sc(160, st.dpi));
    match create_edit(hwnd, x, y, w, h, st.edit_font) {
        Some(edit) => unsafe {
            let t = WStr::new(&s.text);
            let _ = SetWindowTextW(edit, t.p());
            SendMessageW(edit, 0x00B1 /* EM_SETSEL */, Some(WPARAM(0)), Some(LPARAM(-1)));
            st.entry = Some(TextEntry { edit, at: s.pts[0], color: s.color, purpose: Purpose::Label, replacing: Some((idx, s)) });
        },
        None => {
            st.strokes.insert(idx.min(st.strokes.len()), s);
            rebuild_committed(st);
            rebuild_display(st);
        }
    }
}

/// A mark being dragged, drawn over the picture.
fn draw_moving(dc: HDC, st: &Editor, s: &Stroke) {
    match s.tool {
        Tool::Zoom if s.pts.len() >= 3 => {
            let z = ZoomPlacing {
                src: (s.pts[0].0, s.pts[0].1, s.pts[1].0, s.pts[1].1),
                at: s.pts[2],
                color: s.color,
                width: s.width,
            };
            draw_zoom_placing(dc, st, &z);
        }
        Tool::Blur => draw_preview(dc, st, s),
        _ => render(dc, s, view_map(st)),
    }
}

/// Outline and corner handles around the selected (or dragged) mark.
fn draw_selection(dc: HDC, st: &Editor) {
    let (s, part) = match (&st.moving, st.sel) {
        (Some(m), _) => (&m.stroke, m.part),
        (None, Some((i, part))) => match st.strokes.get(i) {
            Some(s) => (s, part),
            None => return,
        },
        _ => return,
    };
    let b = item_bounds(st, s, part);
    let m = view_map(st);
    let pad = scf(4.0, st.dpi);
    let (a, z) = (m.p((b.0, b.1)), m.p((b.2, b.3)));
    let (x, y, w, h) = (a.0 - pad, a.1 - pad, z.0 - a.0 + pad * 2.0, z.1 - a.1 + pad * 2.0);
    let Some(g) = Graphics::from_hdc(dc) else { return };
    g.stroke_round_rect(x, y, w, h, scf(3.0, st.dpi), scf(3.0, st.dpi), argb(120, 0, 0, 0));
    g.stroke_round_rect(x, y, w, h, scf(3.0, st.dpi), scf(1.5, st.dpi), ACCENT);
    let k = scf(3.5, st.dpi);
    for (hx, hy) in [(x, y), (x + w, y), (x, y + h), (x + w, y + h)] {
        g.fill_round_rect(hx - k, hy - k, k * 2.0, k * 2.0, scf(1.5, st.dpi), argb(255, 255, 255, 255));
        g.stroke_round_rect(hx - k, hy - k, k * 2.0, k * 2.0, scf(1.5, st.dpi), scf(1.2, st.dpi), ACCENT);
    }
}

fn do_crop(hwnd: HWND, st: &mut Editor, s: &Stroke) {
    let (x0, y0, x1, y1) = s.bounds();
    let r = rect(x0.round() as i32, y0.round() as i32, x1.round() as i32, y1.round() as i32);
    unsafe {
        let _ = GdiFlush();
    }
    let img = crop(st.committed.pixels_mut(), st.committed.w, st.committed.h, r);
    if img.w < 2 || img.h < 2 {
        return;
    }
    let Some(new_base) = Dib::from_image(&img) else { return };
    let old_base = std::mem::replace(&mut st.base, new_base);
    let old_strokes = std::mem::take(&mut st.strokes);
    st.crops.push((old_base, old_strokes));
    st.history.push(Edit::Crop);
    st.sel = None;
    rebuild_committed(st);
    st.mag = 1.0; // the picture changed size: show all of it
    st.view = RECT::default();
    layout(hwnd, st);
    invalidate_all(hwnd);
    committed_changed(hwnd, st);
}

fn press(hwnd: HWND, st: &mut Editor, b: Btn) {
    st.note = None;
    match b {
        Btn::Tool(t) => {
            // Clicking Measure while it's already selected sets a new scale.
            if t == Tool::Measure && st.tool == Tool::Measure && st.cal.is_some() {
                st.recalibrate = true;
            }
            if t != Tool::Area && st.poly.is_some() {
                finish_area(hwnd, st);
            }
            st.tool = t;
            if t != Tool::Select && st.sel.take().is_some() {
                invalidate(hwnd, st.view);
            }
        }
        Btn::Color(i) => {
            st.color = i;
            if st.tool == Tool::Select && !busy(st) {
                recolor_selected(hwnd, st, COLORS[i]);
            }
        }
        Btn::Size => st.size = (st.size + 1) % 3,
        Btn::Undo => undo(hwnd, st),
        Btn::Copy => copy_now(hwnd, st),
        Btn::Pin => pin_now(st),
    }
    let r = bar_rect(hwnd, st);
    invalidate(hwnd, r);
}

/// Live-only previews for tools whose result isn't a plain shape.
fn draw_preview(dc: HDC, st: &Editor, s: &Stroke) {
    let m = view_map(st);
    let (x0, y0, x1, y1) = s.bounds();
    let (a, b) = (m.p((x0, y0)), m.p((x1, y1)));
    match s.tool {
        Tool::Blur | Tool::Zoom => {
            if let Some(g) = Graphics::from_hdc(dc) {
                g.fill_round_rect(a.0, a.1, b.0 - a.0, b.1 - a.1, 0.0, argb(60, 255, 255, 255));
                g.stroke_round_rect(a.0, a.1, b.0 - a.0, b.1 - a.1, 0.0, 1.5, argb(230, 255, 255, 255));
            }
        }
        Tool::Crop => {
            let v = st.view;
            let (l, t, r, btm) = (v.left as f32, v.top as f32, v.right as f32, v.bottom as f32);
            if let Some(g) = Graphics::from_hdc(dc) {
                let shade = argb(150, 0, 0, 0);
                g.fill_round_rect(l, t, r - l, a.1 - t, 0.0, shade);
                g.fill_round_rect(l, b.1, r - l, btm - b.1, 0.0, shade);
                g.fill_round_rect(l, a.1, a.0 - l, b.1 - a.1, 0.0, shade);
                g.fill_round_rect(b.0, a.1, r - b.0, b.1 - a.1, 0.0, shade);
                g.stroke_round_rect(a.0, a.1, b.0 - a.0, b.1 - a.1, 0.0, 1.5, argb(255, 255, 255, 255));
            }
        }
        Tool::Measure => {
            let px = dist(s.pts[0], s.pts[s.pts.len() - 1]) as f64;
            let cal = if st.recalibrate { None } else { st.cal };
            let mut live = Stroke { tool: s.tool, color: s.color, width: s.width, pts: s.pts.clone(), text: String::new() };
            live.text = measure::label(px, cal);
            render(dc, &live, m);
        }
        _ => render(dc, s, m),
    }
}

/// The magnified copy following the mouse, before it's placed.
fn draw_zoom_placing(dc: HDC, st: &Editor, z: &ZoomPlacing) {
    let m = view_map(st);
    let dst = zoom_dest(z.src, z.at, st.base.w as f32, st.base.h as f32);
    zoom_frame(dc, z.src, dst, z.color, z.width, m);
    let (d0, d1) = (m.p((dst.0, dst.1)), m.p((dst.2, dst.3)));
    unsafe {
        let _ = GdiFlush();
        SetStretchBltMode(dc, HALFTONE);
        let _ = SetBrushOrgEx(dc, 0, 0, None);
        let _ = StretchBlt(
            dc,
            d0.0.round() as i32,
            d0.1.round() as i32,
            (d1.0 - d0.0).round() as i32,
            (d1.1 - d0.1).round() as i32,
            Some(st.committed.dc),
            z.src.0.round() as i32,
            z.src.1.round() as i32,
            (z.src.2 - z.src.0).round().max(1.0) as i32,
            (z.src.3 - z.src.1).round().max(1.0) as i32,
            SRCCOPY,
        );
        let _ = GdiFlush();
    }
    zoom_border(dc, dst, z.color, z.width, m);
}

fn paint(hwnd: HWND, st: &mut Editor) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let rc = ps.rcPaint;
        let Some(back) = st.back.as_ref() else {
            let _ = EndPaint(hwnd, &ps);
            return;
        };
        let dpi = st.dpi;
        let bar = bar_rect(hwnd, st);
        let (pw, ph) = (rect_w(&rc), rect_h(&rc));

        // Background (only the dirty part).
        if let Some(g) = Graphics::from_hdc(back.dc) {
            g.clip(rc.left, rc.top, pw, ph);
            g.fill_round_rect(rc.left as f32, rc.top as f32, pw as f32, ph as f32, 0.0, BG);
        }

        // Toolbar.
        if intersect(rc, bar).is_some() {
            if let Some(g) = Graphics::from_hdc(back.dc) {
                g.fill_round_rect(0.0, 0.0, rect_w(&bar) as f32, rect_h(&bar) as f32, 0.0, BAR);
                for (i, (b, r)) in st.buttons.iter().enumerate() {
                    let (x, y, w, h) = (r.left as f32, r.top as f32, rect_w(r) as f32, rect_h(r) as f32);
                    let (cxp, cyp) = (x + w / 2.0, y + h / 2.0);
                    let hot = st.hot == Some(i);
                    match b {
                        Btn::Color(ci) => {
                            if *ci == st.color {
                                g.stroke_ellipse(cxp, cyp, w / 2.0 - 1.5, scf(2.0, dpi), argb(255, 255, 255, 255));
                            } else if hot {
                                g.stroke_ellipse(cxp, cyp, w / 2.0 - 1.5, scf(1.5, dpi), argb(90, 255, 255, 255));
                            }
                            g.fill_ellipse(cxp, cyp, w / 2.0 - scf(6.0, dpi), COLORS[*ci]);
                            if *ci == 4 {
                                g.stroke_ellipse(cxp, cyp, w / 2.0 - scf(6.0, dpi), 1.0, argb(110, 255, 255, 255));
                            }
                        }
                        Btn::Size => {
                            if hot {
                                g.fill_round_rect(x, y, w, h, h / 2.0, argb(36, 255, 255, 255));
                            }
                            let r = scf([2.5, 4.5, 7.0][st.size], dpi);
                            g.fill_ellipse(cxp, cyp, r, argb(255, 225, 225, 232));
                            g.stroke_ellipse(cxp, cyp, scf(9.0, dpi), 1.0, argb(70, 255, 255, 255));
                        }
                        Btn::Tool(t) => {
                            let active = *t == st.tool;
                            if active {
                                g.fill_round_rect(x, y, w, h, scf(8.0, dpi), ACCENT);
                            } else if hot {
                                g.fill_round_rect(x, y, w, h, scf(8.0, dpi), argb(36, 255, 255, 255));
                            }
                            let c = if active { argb(255, 255, 255, 255) } else { argb(255, 205, 205, 215) };
                            draw_icon(&g, *t, cxp, cyp, dpi, c);
                        }
                        Btn::Undo | Btn::Copy | Btn::Pin => {
                            if hot {
                                g.fill_round_rect(x, y, w, h, h / 2.0, argb(36, 255, 255, 255));
                            }
                        }
                    }
                }
            }
            for (b, r) in st.buttons.iter() {
                let (text, c) = match b {
                    Btn::Undo => ("Undo", argb(255, 205, 205, 215)),
                    Btn::Copy if st.copied => ("Copied \u{2713}", argb(255, 0x34, 0xC7, 0x59)),
                    Btn::Copy => ("Copy", argb(255, 205, 205, 215)),
                    Btn::Pin => ("Pin", argb(255, 205, 205, 215)),
                    _ => continue,
                };
                draw_text(back.dc, text, *r, st.font, c, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            // Hint after the last button, if there's room.
            let hint_left = st.bar_w;
            if bar.right - sc(12, dpi) > hint_left + sc(40, dpi) {
                let h = hint(st);
                let color = if st.note.is_some() { argb(255, 0xFF, 0x9F, 0x0A) } else { MUTED };
                draw_text(
                    back.dc, &h, rect(hint_left, 0, bar.right - sc(12, dpi), bar.bottom),
                    st.font, color, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }

        // Image (from the pre-scaled copy) and anything in progress.
        let below_bar = rect(0, bar.bottom, rc.right.max(bar.right), rc.bottom.max(st.view.bottom));
        if let Some(i) = intersect(rc, st.view).and_then(|i| intersect(i, below_bar)) {
            let saved = SaveDC(back.dc);
            let _ = IntersectClipRect(back.dc, i.left, i.top, i.right, i.bottom);
            if st.display.is_some() || st.scale == 1.0 {
                let src = st.display.as_ref().unwrap_or(&st.committed);
                let _ = BitBlt(
                    back.dc, i.left, i.top, rect_w(&i), rect_h(&i),
                    Some(src.dc), i.left - st.view.left, i.top - st.view.top, SRCCOPY,
                );
            } else {
                // Zoomed: stretch just the image pixels that show. Blown up, they stay
                // crisp squares, which is what you want for detail work.
                let s = st.scale;
                let (cw, ch) = (st.committed.w, st.committed.h);
                let sx0 = (((i.left - st.view.left) as f32 / s).floor() as i32).clamp(0, cw);
                let sy0 = (((i.top - st.view.top) as f32 / s).floor() as i32).clamp(0, ch);
                let sx1 = (((i.right - st.view.left) as f32 / s).ceil() as i32).clamp(sx0, cw);
                let sy1 = (((i.bottom - st.view.top) as f32 / s).ceil() as i32).clamp(sy0, ch);
                let dx0 = st.view.left + (sx0 as f32 * s).round() as i32;
                let dy0 = st.view.top + (sy0 as f32 * s).round() as i32;
                let dx1 = st.view.left + (sx1 as f32 * s).round() as i32;
                let dy1 = st.view.top + (sy1 as f32 * s).round() as i32;
                SetStretchBltMode(back.dc, if s >= 1.0 { COLORONCOLOR } else { HALFTONE });
                let _ = SetBrushOrgEx(back.dc, 0, 0, None);
                let _ = StretchBlt(
                    back.dc, dx0, dy0, dx1 - dx0, dy1 - dy0,
                    Some(st.committed.dc), sx0, sy0, sx1 - sx0, sy1 - sy0, SRCCOPY,
                );
            }
            if let Some(s) = &st.current {
                draw_preview(back.dc, st, s);
            }
            if let Some(s) = &st.pending_measure {
                render(back.dc, s, view_map(st));
            }
            if let Some(z) = &st.zoom {
                draw_zoom_placing(back.dc, st, z);
            }
            if let Some(m) = &st.moving {
                draw_moving(back.dc, st, &m.stroke);
            }
            draw_area_preview(back.dc, st);
            draw_selection(back.dc, st);
            let _ = RestoreDC(back.dc, saved);
        }

        let _ = BitBlt(hdc, rc.left, rc.top, pw, ph, Some(back.dc), rc.left, rc.top, SRCCOPY);
        let _ = EndPaint(hwnd, &ps);
    }
}

fn finish_stroke(hwnd: HWND, st: &mut Editor) {
    let Some(mut s) = st.current.take() else { return };
    unsafe {
        let _ = ReleaseCapture();
    }
    let dirty = st.current_dirty;
    st.current_dirty = RECT::default();
    let discard = |hwnd: HWND, st: &Editor, crop_like: bool| {
        invalidate(hwnd, if crop_like { st.view } else { dirty });
    };
    if s.tool.two_point() || matches!(s.tool, Tool::Arrow | Tool::Curve) {
        let (x0, y0, x1, y1) = if matches!(s.tool, Tool::Arrow | Tool::Curve) {
            s.pts.iter().fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |b, p| {
                (b.0.min(p.0), b.1.min(p.1), b.2.max(p.0), b.3.max(p.1))
            })
        } else {
            s.bounds()
        };
        let (w, h) = ((x1 - x0) * st.scale, (y1 - y0) * st.scale);
        let too_small = match s.tool {
            Tool::Arrow | Tool::Curve | Tool::Measure => (w * w + h * h).sqrt() < 6.0,
            _ => w < 4.0 || h < 4.0,
        };
        if too_small {
            // A click, not a drag: discard it.
            discard(hwnd, st, s.tool == Tool::Crop);
            return;
        }
    }
    match s.tool {
        Tool::Crop => do_crop(hwnd, st, &s),
        Tool::Zoom => {
            // Detail picked; now the magnified copy follows the mouse until a click.
            let (x0, y0, x1, y1) = s.bounds();
            st.zoom = Some(ZoomPlacing { src: (x0, y0, x1, y1), at: s.pts[1], color: s.color, width: s.width });
            invalidate(hwnd, st.view);
            invalidate(hwnd, bar_rect(hwnd, st));
        }
        Tool::Measure => {
            let px = dist(s.pts[0], s.pts[1]) as f64;
            if st.cal.is_none() || st.recalibrate {
                begin_scale_entry(hwnd, st, s);
            } else {
                s.text = measure::label(px, st.cal);
                commit(hwnd, st, s);
            }
        }
        Tool::Arrow | Tool::Curve => {
            s.pts = arrow_points(&s.pts, s.width);
            invalidate(hwnd, dirty);
            commit(hwnd, st, s);
        }
        _ => commit(hwnd, st, s),
    }
}

fn place_zoom(hwnd: HWND, st: &mut Editor) {
    let Some(z) = st.zoom.take() else { return };
    let s = Stroke {
        tool: Tool::Zoom,
        color: z.color,
        width: z.width,
        pts: vec![(z.src.0, z.src.1), (z.src.2, z.src.3), z.at],
        text: String::new(),
    };
    commit(hwnd, st, s);
    invalidate(hwnd, bar_rect(hwnd, st));
}

fn cancel_zoom(hwnd: HWND, st: &mut Editor) {
    if st.zoom.take().is_some() {
        invalidate(hwnd, st.view);
        invalidate(hwnd, bar_rect(hwnd, st));
    }
}

// ---------------------------------------------------------------------------
// Text boxes: for labels (click, type, Enter) and for the Measure scale (type the
// real length of the line you just drew). Clicking away keeps what was typed;
// Esc cancels.
// ---------------------------------------------------------------------------

fn create_edit(hwnd: HWND, x: i32, y: i32, w: i32, h: i32, font: HFONT) -> Option<HWND> {
    let cls = WStr::new("EDIT");
    unsafe {
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls.p(),
            None,
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            x,
            y,
            w,
            h,
            Some(hwnd),
            None,
            Some(hinstance()),
            None,
        )
        .ok()?;
        SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        SendMessageW(edit, EM_SETMARGINS, Some(WPARAM(3)), Some(LPARAM(0))); // no inner margins
        let _ = SetWindowSubclass(edit, Some(edit_proc), 1, hwnd.0 as usize);
        let _ = SetFocus(Some(edit));
        Some(edit)
    }
}

fn begin_text(hwnd: HWND, st: &mut Editor, x: i32, y: i32) {
    let at = clamp_to_image(st, to_image_space(st, x, y));
    // Shown at the size the text will have in the picture at the current zoom.
    let px = ((sc(TEXT_PX[st.size], st.dpi) as f32 * st.scale / st.fit).round() as i32).clamp(6, 600);
    unsafe {
        let _ = DeleteObject(st.edit_font.into());
    }
    st.edit_font = font_px(px, 600);
    let h = px + sc(10, st.dpi);
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let w = (st.view.right.min(rc.right) - x).max(sc(160, st.dpi));
    if let Some(edit) = create_edit(hwnd, x, y, w, h, st.edit_font) {
        st.entry = Some(TextEntry { edit, at, color: COLORS[st.color], purpose: Purpose::Label, replacing: None });
    }
}

/// Ask for the real length of the measure line just drawn.
fn begin_scale_entry(hwnd: HWND, st: &mut Editor, s: Stroke) {
    let m = view_map(st);
    let (a, b) = (m.p(s.pts[0]), m.p(s.pts[1]));
    let (w, h) = (sc(210, st.dpi), sc(30, st.dpi));
    let x = (((a.0 + b.0) / 2.0) as i32 - w / 2).clamp(st.view.left.min(st.view.right - w), (st.view.right - w).max(st.view.left));
    let y = (((a.1 + b.1) / 2.0) as i32 + sc(14, st.dpi)).min(st.view.bottom - h).max(st.view.top);
    let at = to_image_space(st, x, y);
    let Some(edit) = create_edit(hwnd, x, y, w, h, st.font) else {
        // No box: keep the line in pixels.
        let mut s = s;
        s.text = measure::label(dist(s.pts[0], s.pts[1]) as f64, None);
        commit(hwnd, st, s);
        return;
    };
    let cue = WStr::new("Real length, e.g. 20' 6\" or 5 m");
    unsafe {
        SendMessageW(edit, EM_SETCUEBANNER, Some(WPARAM(1)), Some(LPARAM(cue.0.as_ptr() as isize)));
    }
    st.pending_measure = Some(s);
    st.entry = Some(TextEntry { edit, at, color: argb(255, 245, 245, 250), purpose: Purpose::Scale, replacing: None });
    invalidate(hwnd, st.view);
    invalidate(hwnd, bar_rect(hwnd, st));
}

fn end_text(hwnd: HWND, st: &mut Editor, keep: bool, refocus: bool) {
    let Some(entry) = st.entry.take() else { return };
    let text = unsafe {
        let n = GetWindowTextLengthW(entry.edit).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(entry.edit, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..got])
    };
    unsafe {
        // Only take focus back if the text box still had it. Otherwise (e.g. the user
        // just pressed the snip shortcut) grabbing focus would re-activate this window
        // and close the new snip overlay.
        let had_focus = GetFocus() == entry.edit;
        let _ = DestroyWindow(entry.edit);
        if refocus && had_focus {
            let _ = SetFocus(Some(hwnd));
        }
    }
    match entry.purpose {
        Purpose::Label if entry.replacing.is_some() => {
            let (idx, old) = entry.replacing.unwrap();
            let idx = idx.min(st.strokes.len());
            if !keep || text == old.text {
                // Unchanged (or Esc): put it back as it was.
                st.strokes.insert(idx, old);
                rebuild_committed(st);
                rebuild_display(st);
            } else if text.trim().is_empty() {
                // Emptied: the label is gone.
                st.history.push(Edit::Delete { idx, stroke: old });
                rebuild_committed(st);
                committed_changed(hwnd, st);
            } else {
                let mut s = old.clone();
                s.text = text;
                st.strokes.insert(idx, s);
                st.history.push(Edit::Replace { idx, old });
                rebuild_committed(st);
                committed_changed(hwnd, st);
            }
        }
        Purpose::Label => {
            if keep && !text.trim().is_empty() {
                let s = Stroke {
                    tool: Tool::Text,
                    color: entry.color,
                    // Same pixel size as the text box.
                    width: sc(TEXT_PX[st.size], st.dpi) as f32 / st.fit,
                    pts: vec![entry.at],
                    text,
                };
                commit(hwnd, st, s);
            }
        }
        Purpose::Scale => {
            if let Some(mut s) = st.pending_measure.take() {
                if !keep {
                    // Esc: drop the line; the scale stays as it was.
                    st.recalibrate = false;
                    invalidate(hwnd, st.view);
                    invalidate(hwnd, bar_rect(hwnd, st));
                    return;
                }
                let px = dist(s.pts[0], s.pts[1]) as f64;
                let typed = if keep { measure::parse(&text) } else { None };
                match typed {
                    Some((value, units)) => {
                        st.cal = Some(Scale { units, per_px: value / px.max(1e-6) });
                        st.recalibrate = false;
                        st.note = None;
                        s.text = measure::format(value, units);
                    }
                    None => {
                        if keep && !text.trim().is_empty() {
                            st.note = Some("Couldn't read that length \u{2014} try 20' 6\" or 5 m".into());
                        }
                        s.text = measure::label(px, if st.recalibrate { None } else { st.cal });
                    }
                }
                commit(hwnd, st, s);
            }
        }
    }
    invalidate(hwnd, st.view);
    invalidate(hwnd, bar_rect(hwnd, st));
}

unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    parent: usize,
) -> LRESULT {
    let parent = HWND(parent as *mut _);
    match msg {
        WM_KEYDOWN if wp.0 == VK_RETURN.0 as usize || wp.0 == VK_ESCAPE.0 as usize => {
            let keep = wp.0 == VK_RETURN.0 as usize;
            let _ = PostMessageW(Some(parent), WM_APP_TEXT_DONE, WPARAM(keep as usize), LPARAM(0));
            LRESULT(0)
        }
        // Swallow the matching characters so the box doesn't beep.
        WM_CHAR if wp.0 == 0x0D || wp.0 == 0x1B => LRESULT(0),
        WM_KILLFOCUS => {
            let _ = PostMessageW(Some(parent), WM_APP_TEXT_DONE, WPARAM(1), LPARAM(0));
            DefSubclassProc(hwnd, msg, wp, lp)
        }
        WM_NCDESTROY => {
            let _ = RemoveWindowSubclass(hwnd, Some(edit_proc), 1);
            DefSubclassProc(hwnd, msg, wp, lp)
        }
        _ => DefSubclassProc(hwnd, msg, wp, lp),
    }
}

fn set_size(hwnd: HWND, st: &mut Editor, size: usize) {
    st.size = size.min(2);
    invalidate(hwnd, bar_rect(hwnd, st));
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(st) = get_state::<Editor>(hwnd) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    match msg {
        WM_PAINT => {
            paint(hwnd, st);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            end_text(hwnd, st, true, false);
            layout(hwnd, st);
            invalidate_all(hwnd);
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            // Never narrower than the toolbar.
            let mut wr = rect(0, 0, st.bar_w.max(sc(400, st.dpi)), sc(260, st.dpi));
            let _ = AdjustWindowRectExForDpi(&mut wr, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0), st.dpi);
            let mmi = &mut *(lp.0 as *mut MINMAXINFO);
            mmi.ptMinTrackSize = POINT { x: rect_w(&wr), y: rect_h(&wr) };
            LRESULT(0)
        }
        WM_DPICHANGED => {
            end_text(hwnd, st, true, false);
            st.dpi = (hiword(wp.0) as u32).max(96);
            let _ = DeleteObject(st.font.into());
            st.font = ui_font(sc(13, st.dpi), 500);
            let r = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd, None, r.left, r.top, rect_w(r), rect_h(r),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            layout(hwnd, st);
            invalidate_all(hwnd);
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wp.0 as *mut _);
            let color = st.entry.as_ref().map_or(COLORS[st.color], |e| e.color);
            let (r, g, b) = ((color >> 16) & 0xFF, (color >> 8) & 0xFF, color & 0xFF);
            let dark = (r * 299 + g * 587 + b * 114) / 1000 < 0x60;
            SetTextColor(hdc, rgb_from_argb(color));
            if dark {
                SetBkColor(hdc, rgb_from_argb(argb(255, 236, 236, 240)));
                LRESULT(st.edit_brush_light.0 as isize)
            } else {
                SetBkColor(hdc, rgb_from_argb(argb(255, 44, 44, 50)));
                LRESULT(st.edit_brush.0 as isize)
            }
        }
        WM_APP_TEXT_DONE => {
            end_text(hwnd, st, wp.0 != 0, true);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            // Over the text box: let it show its own I-beam.
            if HWND(wp.0 as *mut _) == hwnd && loword(lp.0 as usize) as u32 == HTCLIENT {
                let (x, y) = cursor_pos();
                let mut p = POINT { x, y };
                let _ = ScreenToClient(hwnd, &mut p);
                let c = if st.panning.is_some() {
                    IDC_SIZEALL
                } else if p.y >= sc(BAR_H, st.dpi) && pt_in(&st.view, p.x, p.y) {
                    match st.tool {
                        _ if st.zoom.is_some() => IDC_HAND,
                        Tool::Select if st.moving.is_some() || st.press.is_some() => IDC_SIZEALL,
                        Tool::Select if hit_test(st, to_image_space(st, p.x, p.y)).is_some() => IDC_SIZEALL,
                        Tool::Select => IDC_ARROW,
                        Tool::Text => IDC_IBEAM,
                        _ => IDC_CROSS,
                    }
                } else if st.buttons.iter().any(|(_, r)| pt_in(r, p.x, p.y)) {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                SetCursor(LoadCursorW(None, c).ok());
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_LBUTTONDOWN => {
            if st.entry.is_some() {
                // First click away from a text box just places the text.
                end_text(hwnd, st, true, true);
                return LRESULT(0);
            }
            let (x, y) = lparam_point(lp);
            if st.zoom.is_some() {
                if pt_in(&st.view, x, y) {
                    place_zoom(hwnd, st);
                } else {
                    cancel_zoom(hwnd, st);
                }
                return LRESULT(0);
            }
            if let Some((b, _)) = st.buttons.iter().copied().find(|(_, r)| pt_in(r, x, y)) {
                press(hwnd, st, b);
                return LRESULT(0);
            }
            if pt_in(&st.view, x, y) && st.current.is_none() && st.moving.is_none() {
                st.note = None;
                match st.tool {
                    Tool::Area => {
                        area_click(hwnd, st, x, y);
                        return LRESULT(0);
                    }
                    Tool::Select => {
                        match hit_test(st, to_image_space(st, x, y)) {
                            Some((i, part)) => {
                                let was = st.sel == Some((i, part));
                                st.sel = Some((i, part));
                                st.press = Some((x, y, i, part, was));
                                SetCapture(hwnd);
                            }
                            None => st.sel = None,
                        }
                        st.nudging = false;
                        invalidate(hwnd, st.view);
                        invalidate(hwnd, bar_rect(hwnd, st));
                        return LRESULT(0);
                    }
                    Tool::Text => {
                        // Clicking an existing label edits it; anywhere else starts a new one.
                        let p = to_image_space(st, x, y);
                        match hit_test(st, p).filter(|(i, _)| st.strokes[*i].tool == Tool::Text) {
                            Some((i, _)) => edit_label(hwnd, st, i),
                            None => begin_text(hwnd, st, x, y),
                        }
                        return LRESULT(0);
                    }
                    Tool::Number => {
                        let p = clamp_to_image(st, to_image_space(st, x, y));
                        let s = Stroke {
                            tool: Tool::Number,
                            color: COLORS[st.color],
                            width: stroke_width(st, Tool::Number),
                            pts: vec![p],
                            text: (count_numbers(st) + 1).to_string(),
                        };
                        commit(hwnd, st, s);
                        return LRESULT(0);
                    }
                    _ => {}
                }
                let p = to_image_space(st, x, y);
                let p = if st.tool.two_point() { clamp_to_image(st, p) } else { p };
                let s = Stroke {
                    tool: st.tool,
                    color: COLORS[st.color],
                    // Same thickness on screen no matter how far the view is zoomed out.
                    width: stroke_width(st, st.tool),
                    // Pen/marker start as a single point, so a click leaves a dot.
                    pts: if st.tool.two_point() { vec![p, p] } else { vec![p] },
                    text: String::new(),
                };
                st.current_dirty = screen_bounds(st, &s.pts, s.reach());
                st.current = Some(s);
                SetCapture(hwnd);
                invalidate(hwnd, st.current_dirty);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = lparam_point(lp);
            if let Some((px, py)) = st.panning {
                st.panning = Some((x, y));
                pan(hwnd, st, x - px, y - py);
                return LRESULT(0);
            }
            let hot = st.buttons.iter().position(|(_, r)| pt_in(r, x, y));
            if hot != st.hot {
                st.hot = hot;
                invalidate(hwnd, bar_rect(hwnd, st));
            }
            if st.zoom.is_some() {
                let p = clamp_to_image(st, to_image_space(st, x, y));
                if let Some(z) = st.zoom.as_mut() {
                    z.at = p;
                }
                invalidate(hwnd, st.view);
                return LRESULT(0);
            }
            if st.poly.is_some() {
                st.poly_hover = Some(clamp_to_image(st, to_image_space(st, x, y)));
                invalidate(hwnd, st.view);
                return LRESULT(0);
            }
            if let Some((px, py, i, part, _)) = st.press {
                if st.moving.is_none() {
                    // A few pixels of wobble is still a click (and keeps text editable).
                    let th = sc(3, st.dpi);
                    if (x - px).abs() <= th && (y - py).abs() <= th {
                        return LRESULT(0);
                    }
                    let start = to_image_space(st, px, py);
                    start_move(st, i, part, start);
                }
                drag_move(st, to_image_space(st, x, y));
                invalidate(hwnd, st.view);
                return LRESULT(0);
            }
            if st.current.is_none() {
                return LRESULT(0);
            }
            let raw = to_image_space(st, x, y);
            let tool = st.current.as_ref().map_or(Tool::Pen, |s| s.tool);
            let two = tool.two_point();
            let mut p = if two { clamp_to_image(st, raw) } else { raw };
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let origin = st.current.as_ref().unwrap().pts[0];
            if shift {
                match tool {
                    // Perfect circle / square.
                    Tool::Rect | Tool::Ellipse => {
                        let (dx, dy) = (p.0 - origin.0, p.1 - origin.1);
                        let side = dx.abs().max(dy.abs());
                        p = clamp_to_image(st, (origin.0 + side * dx.signum(), origin.1 + side * dy.signum()));
                    }
                    // Straight, at 0/45/90°.
                    Tool::Measure | Tool::Arrow => p = clamp_to_image(st, snap45(origin, p)),
                    _ => {}
                }
            }
            let dirty = {
                let s = st.current.as_mut().unwrap();
                let last = *s.pts.last().unwrap();
                if (last.0 - p.0).abs() < 0.5 && (last.1 - p.1).abs() < 0.5 {
                    return LRESULT(0); // sub-pixel jitter
                }
                if two {
                    let n = s.pts.len() - 1;
                    s.pts[n] = p;
                    None
                } else if tool == Tool::Arrow {
                    s.pts = vec![origin, p];
                    None
                } else {
                    s.pts.push(p);
                    if tool == Tool::Curve { None } else { Some([last, p]) }
                }
            };
            let s = st.current.as_ref().unwrap();
            let reach = s.reach();
            // Crop shading, measure labels and smoothed arrow curves can reach anywhere.
            let r = if matches!(tool, Tool::Crop | Tool::Measure | Tool::Curve) {
                st.view
            } else {
                match dirty {
                    // Free-hand: only the newest segment changed.
                    Some(seg) => screen_bounds(st, &seg, reach),
                    // Shapes and arrows: old and new outline.
                    None => {
                        let now = screen_bounds(st, &s.pts, reach);
                        let r = union(st.current_dirty, now);
                        st.current_dirty = now;
                        r
                    }
                }
            };
            invalidate(hwnd, r);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some((_, _, i, _, was)) = st.press.take() {
                let moved = st.moving.take();
                let _ = ReleaseCapture();
                match moved {
                    Some(m) => end_move(hwnd, st, m),
                    // A second click on a selected label: edit its words.
                    None if was && st.strokes.get(i).is_some_and(|s| s.tool == Tool::Text) => edit_label(hwnd, st, i),
                    None => {}
                }
                return LRESULT(0);
            }
            finish_stroke(hwnd, st);
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let notches = ((wp.0 >> 16) as u16 as i16) as f32 / WHEEL_DELTA as f32;
            let (x, y) = lparam_point(lp);
            let mut p = POINT { x, y }; // wheel messages carry screen coordinates
            let _ = ScreenToClient(hwnd, &mut p);
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            if ctrl && msg == WM_MOUSEWHEEL {
                zoom_at(hwnd, st, 1.25f32.powf(notches), p.x, p.y);
            } else {
                // Zoomed in: the wheel moves around (Shift or a tilt wheel: sideways).
                let step = (notches * sc(120, st.dpi) as f32).round() as i32;
                if msg == WM_MOUSEHWHEEL {
                    pan(hwnd, st, -step, 0);
                } else if shift {
                    pan(hwnd, st, step, 0);
                } else {
                    pan(hwnd, st, 0, step);
                }
            }
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            if st.mag > 1.0 && st.current.is_none() {
                st.panning = Some(lparam_point(lp));
                SetCapture(hwnd);
                SetCursor(LoadCursorW(None, IDC_SIZEALL).ok());
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            if st.panning.take().is_some() {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            cancel_zoom(hwnd, st);
            LRESULT(0)
        }
        WM_CAPTURECHANGED if st.press.is_some() && HWND(lp.0 as *mut _) != hwnd => {
            st.press = None;
            if let Some(m) = st.moving.take() {
                end_move(hwnd, st, m);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED if st.panning.is_some() && HWND(lp.0 as *mut _) != hwnd => {
            st.panning = None;
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Capture stolen mid-stroke (e.g. alt-tab): keep what was drawn.
            if st.current.is_some() && HWND(lp.0 as *mut _) != hwnd {
                finish_stroke(hwnd, st);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let key = VIRTUAL_KEY(wp.0 as u16);
            if st.poly.is_some() {
                match key {
                    VK_ESCAPE => cancel_area(hwnd, st),
                    VK_RETURN => finish_area(hwnd, st),
                    VK_BACK | VK_DELETE => {
                        let empty = st.poly.as_mut().is_some_and(|p| {
                            p.pts.pop();
                            p.pts.is_empty()
                        });
                        if empty {
                            cancel_area(hwnd, st);
                        } else {
                            invalidate(hwnd, st.view);
                        }
                    }
                    _ => {}
                }
                return LRESULT(0);
            }
            if key == VK_ESCAPE {
                if st.zoom.is_some() {
                    cancel_zoom(hwnd, st);
                } else if st.press.is_some() {
                    // Esc mid-drag: put it back where it was.
                    st.press = None;
                    if let Some(mut m) = st.moving.take() {
                        m.stroke.pts = std::mem::take(&mut m.orig);
                        m.d = (0.0, 0.0);
                        end_move(hwnd, st, m);
                    }
                    let _ = ReleaseCapture();
                } else if st.sel.is_some() {
                    st.sel = None;
                    invalidate(hwnd, st.view);
                    invalidate(hwnd, bar_rect(hwnd, st));
                } else if st.current.is_none() {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            if ctrl {
                let mid = (-1, -1); // zoom around the middle of the window
                match key {
                    VK_Z => undo(hwnd, st),
                    VK_C => copy_now(hwnd, st),
                    VK_T => pin_now(st),
                    VK_0 | VK_NUMPAD0 => zoom_at(hwnd, st, 0.0, mid.0, mid.1),
                    VK_OEM_PLUS | VK_ADD => zoom_at(hwnd, st, 1.25, mid.0, mid.1),
                    VK_OEM_MINUS | VK_SUBTRACT => zoom_at(hwnd, st, 0.8, mid.0, mid.1),
                    _ => {}
                }
                return LRESULT(0);
            }
            if busy(st) || st.press.is_some() {
                return LRESULT(0);
            }
            if st.sel.is_some() {
                match key {
                    VK_DELETE | VK_BACK => {
                        delete_selected(hwnd, st);
                        invalidate(hwnd, bar_rect(hwnd, st));
                        return LRESULT(0);
                    }
                    VK_LEFT => return { nudge(hwnd, st, -1.0, 0.0); LRESULT(0) },
                    VK_RIGHT => return { nudge(hwnd, st, 1.0, 0.0); LRESULT(0) },
                    VK_UP => return { nudge(hwnd, st, 0.0, -1.0); LRESULT(0) },
                    VK_DOWN => return { nudge(hwnd, st, 0.0, 1.0); LRESULT(0) },
                    _ => {}
                }
            }
            match key {
                k if (VK_1.0..=VK_5.0).contains(&k.0) => press(hwnd, st, Btn::Color((k.0 - VK_1.0) as usize)),
                VK_OEM_4 => set_size(hwnd, st, st.size.saturating_sub(1)), // [
                VK_OEM_6 => set_size(hwnd, st, st.size + 1),              // ]
                k => {
                    let c = char::from_u32(k.0 as u32).unwrap_or(' ');
                    // A tool's key re-pressed does nothing (only clicking Measure resets its scale).
                    if let Some((t, _, _)) = TOOLS.iter().find(|t| t.2 == c && t.0 != st.tool) {
                        press(hwnd, st, Btn::Tool(*t));
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYUP => {
            st.nudging = false; // the next arrow press is a new undo step
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_STATUS => {
                    let _ = KillTimer(Some(hwnd), TIMER_STATUS);
                    st.copied = false;
                    invalidate(hwnd, bar_rect(hwnd, st));
                }
                TIMER_COPY => copy_now(hwnd, st),
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // Closing right after a change: still put the final image on the clipboard.
            st.press = None;
            if let Some(m) = st.moving.take() {
                end_move(hwnd, st, m);
            }
            finish_area(hwnd, st);
            end_text(hwnd, st, true, false);
            st.zoom = None;
            if st.current.as_ref().map_or(false, |s| s.tool == Tool::Measure) {
                // Don't open a scale box on a closing window: keep the line as measured.
                let mut s = st.current.take().unwrap();
                let _ = ReleaseCapture();
                let px = dist(s.pts[0], s.pts[s.pts.len() - 1]) as f64;
                s.text = measure::label(px, if st.recalibrate { None } else { st.cal });
                commit(hwnd, st, s);
            } else if st.current.is_some() {
                finish_stroke(hwnd, st);
            }
            if st.copy_pending {
                let _ = GdiFlush();
                copy_to_clipboard(crate::host(), st.committed.pixels_mut(), st.committed.w, st.committed.h);
                st.copy_pending = false;
            }
            save_now(st);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_STATUS);
            let _ = KillTimer(Some(hwnd), TIMER_COPY);
            drop(take_state::<Editor>(hwnd));
            trim_memory();
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
