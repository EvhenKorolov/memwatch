//! Рисование: сглаженные фигуры через GDI+, текст через GDI с ClearType.

use std::mem::zeroed;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::Win32::System::Registry::*;

use crate::sys::wide;

/// Цвет 0xAARRGGBB.
pub type Color = u32;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn grow(&self, d: f32) -> Self {
        Self::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }
}

#[derive(Clone, Copy)]
pub struct Theme {
    pub dark: bool,
    pub bg: Color,
    pub card: Color,
    pub hover: Color,
    pub selected: Color,
    pub track: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_hover: Color,
}

pub const GPU: Color = 0xFF8B5CF6;
pub const PROGRAMS: Color = 0xFF3B82F6;
pub const KERNEL: Color = 0xFFF59E0B;
pub const OTHER: Color = 0xFF64748B;
pub const GOOD: Color = 0xFF16A34A;
pub const BAD: Color = 0xFFDC2626;

const DARK: Theme = Theme {
    dark: true,
    bg: 0xFF12141A,
    card: 0xFF1B1E27,
    hover: 0xFF252936,
    selected: 0xFF2D3350,
    track: 0xFF2B3040,
    text: 0xFFF1F3F9,
    muted: 0xFF98A0B3,
    accent: 0xFF6D5AE6,
    accent_hover: 0xFF7F6DF2,
};

const LIGHT: Theme = Theme {
    dark: false,
    bg: 0xFFF2F4F9,
    card: 0xFFFFFFFF,
    hover: 0xFFF0F2F8,
    selected: 0xFFE4E3FC,
    track: 0xFFE1E5EE,
    text: 0xFF171A23,
    muted: 0xFF5D667A,
    accent: 0xFF5B47DB,
    accent_hover: 0xFF6C59E8,
};

fn colorref(c: Color) -> COLORREF {
    (c & 0xFF) << 16 | (c & 0xFF00) | (c >> 16 & 0xFF)
}

/// Выбранная тема, а для auto - тема приложений из настроек Windows.
pub fn theme(name: &str) -> Theme {
    match name {
        "dark" => return DARK,
        "light" => return LIGHT,
        _ => {}
    }
    let (mut light, mut size) = (1u32, 4u32);
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut light).cast(),
            &mut size,
        );
    }
    if light == 0 { DARK } else { LIGHT }
}

/// Красит заголовок окна под тему. На старых Windows просто не действует.
pub fn style_title(hwnd: HWND, t: &Theme) {
    let set = |attribute: u32, value: u32| unsafe {
        DwmSetWindowAttribute(hwnd, attribute as _, (&raw const value).cast(), 4);
    };
    set(20, t.dark as u32); // DWMWA_USE_IMMERSIVE_DARK_MODE
    set(35, colorref(t.bg)); // DWMWA_CAPTION_COLOR
}

#[derive(Clone, Copy, PartialEq)]
pub enum Font {
    Huge,
    Strong,
    Body,
    Small,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

struct Text {
    text: String,
    at: Rect,
    font: Font,
    color: Color,
    align: Align,
    clip: Option<Rect>,
}

/// Общие ресурсы на всё время работы окна.
pub struct Painter {
    token: usize,
    fonts: [HFONT; 4],
    pub scale: f32,
}

impl Painter {
    pub fn new(scale: f32) -> Self {
        let mut token = 0;
        let fonts = unsafe {
            let mut input: GdiplusStartupInput = zeroed();
            input.GdiplusVersion = 1;
            GdiplusStartup(&mut token, &input, null_mut());
            let make = |face: &str, px: f32| {
                let mut f: LOGFONTW = zeroed();
                f.lfHeight = -(px * scale).round() as i32;
                f.lfWeight = FW_NORMAL as i32;
                f.lfQuality = CLEARTYPE_QUALITY as _;
                f.lfCharSet = DEFAULT_CHARSET as _;
                let name = wide(face);
                f.lfFaceName[..name.len()].copy_from_slice(&name);
                CreateFontIndirectW(&f)
            };
            [
                make("Segoe UI Semibold", 34.0),
                make("Segoe UI Semibold", 14.0),
                make("Segoe UI", 14.0),
                make("Segoe UI", 12.0),
            ]
        };
        Self {
            token,
            fonts,
            scale,
        }
    }

    /// Рисует кадр в памяти и выводит его целиком, чтобы не мерцало.
    /// Координаты в `f` не зависят от масштаба экрана.
    pub fn paint(&self, hwnd: HWND, bg: Color, f: impl FnOnce(&mut Canvas, f32, f32)) {
        unsafe {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut r: RECT = zeroed();
            windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut r);
            let mem = CreateCompatibleDC(dc);
            let bmp = CreateCompatibleBitmap(dc, r.right.max(1), r.bottom.max(1));
            let old = SelectObject(mem, bmp);
            let brush = CreateSolidBrush(colorref(bg));
            FillRect(mem, &r, brush);
            DeleteObject(brush);

            let mut g = null_mut();
            GdipCreateFromHDC(mem, &mut g);
            GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
            GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
            let mut canvas = Canvas {
                g,
                scale: self.scale,
                clip: None,
                texts: vec![],
            };
            f(
                &mut canvas,
                r.right as f32 / self.scale,
                r.bottom as f32 / self.scale,
            );
            GdipDeleteGraphics(g);

            SetBkMode(mem, TRANSPARENT as _);
            for t in &canvas.texts {
                self.text(mem, t);
            }
            BitBlt(dc, 0, 0, r.right, r.bottom, mem, 0, 0, SRCCOPY);
            SelectObject(mem, old);
            DeleteObject(bmp);
            DeleteDC(mem);
            EndPaint(hwnd, &ps);
        }
    }

    unsafe fn text(&self, dc: HDC, t: &Text) {
        let px = |v: f32| (v * self.scale).round() as i32;
        let rect = |r: &Rect| RECT {
            left: px(r.x),
            top: px(r.y),
            right: px(r.right()),
            bottom: px(r.bottom()),
        };
        unsafe {
            let saved = SaveDC(dc);
            if let Some(c) = &t.clip {
                let c = rect(c);
                IntersectClipRect(dc, c.left, c.top, c.right, c.bottom);
            }
            SelectObject(dc, self.fonts[t.font as usize]);
            SetTextColor(dc, colorref(t.color));
            let align = match t.align {
                Align::Left => DT_LEFT,
                Align::Center => DT_CENTER,
                Align::Right => DT_RIGHT,
            };
            let mut r = rect(&t.at);
            // Путь сокращаем в середине, чтобы имя файла осталось видно.
            let cut = if t.text.contains('\\') {
                DT_PATH_ELLIPSIS
            } else {
                DT_END_ELLIPSIS
            };
            let flags = align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | cut;
            DrawTextW(dc, wide(&t.text).as_ptr(), -1, &mut r, flags);
            RestoreDC(dc, saved);
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        unsafe {
            for f in self.fonts {
                DeleteObject(f);
            }
            GdiplusShutdown(self.token);
        }
    }
}

pub struct Canvas {
    g: *mut GpGraphics,
    scale: f32,
    clip: Option<Rect>,
    texts: Vec<Text>,
}

impl Canvas {
    pub fn clip(&mut self, r: Option<Rect>) {
        self.clip = r;
        let s = self.scale;
        unsafe {
            match r {
                Some(r) => {
                    GdipSetClipRect(
                        self.g,
                        r.x * s,
                        r.y * s,
                        r.w * s,
                        r.h * s,
                        CombineModeReplace,
                    );
                }
                None => {
                    GdipResetClip(self.g);
                }
            }
        }
    }

    fn with_path(&self, r: Rect, radius: f32, f: impl FnOnce(*mut GpPath)) {
        let s = self.scale;
        let (x, y, w, h) = (r.x * s, r.y * s, r.w * s, r.h * s);
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let d = (radius * 2.0 * s).min(w).min(h).max(0.1);
        unsafe {
            let mut p = null_mut();
            GdipCreatePath(FillModeAlternate, &mut p);
            GdipAddPathArc(p, x, y, d, d, 180.0, 90.0);
            GdipAddPathArc(p, x + w - d, y, d, d, 270.0, 90.0);
            GdipAddPathArc(p, x + w - d, y + h - d, d, d, 0.0, 90.0);
            GdipAddPathArc(p, x, y + h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(p);
            f(p);
            GdipDeletePath(p);
        }
    }

    fn with_brush(color: Color, f: impl FnOnce(*mut GpBrush)) {
        unsafe {
            let mut b = null_mut();
            GdipCreateSolidFill(color, &mut b);
            f(b.cast());
            GdipDeleteBrush(b.cast());
        }
    }

    pub fn fill(&self, r: Rect, radius: f32, color: Color) {
        self.with_path(r, radius, |p| {
            Self::with_brush(color, |b| unsafe {
                GdipFillPath(self.g, b, p);
            })
        });
    }

    pub fn outline(&self, r: Rect, radius: f32, color: Color) {
        self.with_path(r, radius, |p| unsafe {
            let mut pen = null_mut();
            GdipCreatePen1(color, 2.0 * self.scale, UnitPixel, &mut pen);
            GdipDrawPath(self.g, pen, p);
            GdipDeletePen(pen);
        });
    }

    /// Полоса из цветных частей со скруглёнными концами. Доли от 0 до 1.
    pub fn stacked(&mut self, r: Rect, track: Color, parts: &[(f32, Color)]) {
        self.with_path(r, r.h / 2.0, |path| unsafe {
            GdipSetClipPath(self.g, path, CombineModeReplace);
        });
        self.fill(r, 0.0, track);
        let mut x = r.x;
        for &(share, color) in parts {
            let w = r.w * share.clamp(0.0, 1.0);
            self.fill(Rect::new(x, r.y, (w - 1.5).max(0.0), r.h), 0.0, color);
            x += w;
        }
        self.clip(None);
    }

    /// График: значения от 0 до 1, последнее всегда у правого края.
    pub fn chart(&self, r: Rect, values: &[f32], capacity: usize, color: Color) {
        if values.len() < 2 {
            return;
        }
        let (s, step) = (self.scale, r.w / (capacity - 1) as f32);
        let first = r.right() - step * (values.len() - 1) as f32;
        let mut pts: Vec<PointF> = values
            .iter()
            .enumerate()
            .map(|(i, v)| PointF {
                X: (first + step * i as f32) * s,
                Y: (r.bottom() - r.h * v.clamp(0.0, 1.0)) * s,
            })
            .collect();
        unsafe {
            let mut pen = null_mut();
            GdipCreatePen1(color, 2.0 * s, UnitPixel, &mut pen);
            GdipDrawLines(self.g, pen, pts.as_ptr(), pts.len() as i32);
            GdipDeletePen(pen);
            pts.push(PointF {
                X: r.right() * s,
                Y: r.bottom() * s,
            });
            pts.push(PointF {
                X: first * s,
                Y: r.bottom() * s,
            });
            Self::with_brush(color & 0x00FF_FFFF | 0x3000_0000, |b| {
                GdipFillPolygon(self.g, b, pts.as_ptr(), pts.len() as i32, FillModeAlternate);
            });
        }
    }

    pub fn text(
        &mut self,
        text: impl Into<String>,
        at: Rect,
        font: Font,
        color: Color,
        align: Align,
    ) {
        self.texts.push(Text {
            text: text.into(),
            at,
            font,
            color,
            align,
            clip: self.clip,
        });
    }
}

pub fn redraw(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, null(), 0) };
}
