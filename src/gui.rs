//! Окно, значок в трее и уведомления на чистом Win32.
//!
//! STATE нельзя держать занятым во время MessageBox и меню: они крутят свой
//! цикл сообщений, и таймер придёт повторно.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::config::{Config, beside_exe};
use crate::draw::{self, Align, Canvas, Color, Font, Painter, Rect, Theme};
use crate::monitor::{App, Monitor, Sort, is_system};
use crate::origin::Origin;
use crate::sys::{self, Key, MB, Proc, wide};
use crate::{gb, mb};

const CLASS: &str = "MemWatchWindow";
const TITLE: &str = "MemWatch";
const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW_ME: u32 = WM_APP + 2;
const TIMER_SAMPLE: usize = 1;
const TIMER_CLOSE: usize = 2;
const ID_CLEAN: usize = 101;
const ID_CLOSE: usize = 102;
const ID_AUTO: usize = 103;
const ID_OPEN: usize = 201;
const ID_EXIT: usize = 202;
const ROWS: usize = 500;
const ROW_H: f32 = 60.0;
const HISTORY: usize = 60;

type AppId = (String, bool);

/// Строка списка: программа или, если она раскрыта, один из её процессов.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Line {
    App(usize),
    Proc(usize, usize),
}

#[derive(Clone, Debug, PartialEq)]
struct Selected {
    app: AppId,
    process: Option<Key>,
}

struct Closing {
    name: String,
    keys: Vec<Key>,
}

/// Что находится под указателем или в фокусе клавиатуры.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Nothing,
    Row(usize),
    Header(Sort),
    Thumb,
    Clean,
    Close,
    Folder,
    Auto,
}

struct State {
    monitor: Monitor,
    painter: Painter,
    theme: Theme,
    history: VecDeque<f32>,
    status: String,
    selected: Option<Selected>,
    expanded: Option<AppId>,
    hover: Hit,
    focus: Hit,
    scroll: f32,
    /// Смещение указателя внутри ползунка, пока его тянут.
    drag: Option<f32>,
    search: (String, Option<Instant>),
    closing: Option<Closing>,
    last_alert: Option<Instant>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

/// Даёт доступ к состоянию; None, если оно уже занято.
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

fn dpi(n: i32) -> i32 {
    n * unsafe { GetDpiForSystem() } as i32 / 96
}

fn app_icon(size: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let px = GetSystemMetrics(size);
        // Ресурс 1 из build.rs. LR_SHARED: освобождать не нужно.
        LoadImageW(
            GetModuleHandleW(null()),
            1 as _,
            IMAGE_ICON,
            px,
            px,
            LR_SHARED,
        )
    }
}

fn message(owner: HWND, title: &str, text: &str, flags: u32) -> i32 {
    unsafe { MessageBoxW(owner, wide(text).as_ptr(), wide(title).as_ptr(), flags) }
}

fn log(text: &str) {
    let path: PathBuf = beside_exe("memwatch.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MB) {
        let _ = std::fs::rename(&path, beside_exe("memwatch.old.log"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let t = unsafe {
            let mut t = zeroed();
            GetLocalTime(&mut t);
            t
        };
        let _ = writeln!(
            f,
            "{}-{:02}-{:02} {:02}:{:02}:{:02}  {text}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        );
    }
}

fn say(hwnd: HWND, text: &str) {
    log(text);
    hint(hwnd, text);
}

fn hint(hwnd: HWND, text: &str) {
    with_state(|s| s.status = text.to_owned());
    draw::redraw(hwnd);
}

fn copy_wide(dst: &mut [u16], text: &str) {
    let mut end = 0;
    for c in text.chars() {
        let mut pair = [0; 2];
        let part = c.encode_utf16(&mut pair);
        if end + part.len() >= dst.len() {
            break;
        }
        dst[end..end + part.len()].copy_from_slice(part);
        end += part.len();
    }
    dst[end..].fill(0);
}

fn tray(hwnd: HWND, action: u32, tip: Option<&str>, balloon: Option<&str>) {
    unsafe {
        let mut d: NOTIFYICONDATAW = zeroed();
        d.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        d.hWnd = hwnd;
        d.uID = 1;
        d.uFlags = NIF_MESSAGE | NIF_ICON;
        d.uCallbackMessage = WM_TRAY;
        d.hIcon = app_icon(SM_CXSMICON);
        if let Some(t) = tip {
            d.uFlags |= NIF_TIP;
            let mut buf = [0u16; 128];
            copy_wide(&mut buf, t);
            d.szTip = buf;
        }
        if let Some(t) = balloon {
            d.uFlags |= NIF_INFO;
            d.dwInfoFlags = NIIF_WARNING;
            let mut title = [0u16; 64];
            copy_wide(&mut title, "Мало оперативной памяти");
            d.szInfoTitle = title;
            let mut info = [0u16; 256];
            copy_wide(&mut info, t);
            d.szInfo = info;
        }
        Shell_NotifyIconW(action, &d);
    }
}

/// Расположение частей окна в координатах без учёта масштаба.
struct Layout {
    top: Rect,
    list: Rect,
    rows: Rect,
    clean: Rect,
    close: Rect,
    folder: Rect,
    auto: Rect,
    status: Rect,
}

impl Layout {
    fn new(w: f32, h: f32) -> Self {
        let (pad, inner) = (20.0, w - 40.0);
        let list = Rect::new(pad, 192.0, inner, (h - 192.0 - 92.0).max(80.0));
        let y = list.bottom() + 14.0;
        Self {
            top: Rect::new(pad, 12.0, inner, 168.0),
            list,
            rows: Rect::new(pad + 8.0, list.y + 36.0, inner - 16.0, list.h - 44.0),
            clean: Rect::new(pad, y, 144.0, 36.0),
            close: Rect::new(pad + 154.0, y, 164.0, 36.0),
            folder: Rect::new(pad + 328.0, y, 154.0, 36.0),
            auto: Rect::new(w - pad - 160.0, y, 160.0, 36.0),
            status: Rect::new(pad, y + 44.0, inner, 22.0),
        }
    }

    fn header(&self, i: usize) -> Rect {
        let x = self.rows.right() - COLUMNS[i].2 - COLUMN_W;
        Rect::new(x, self.list.y + 8.0, COLUMN_W, 26.0)
    }

    fn max_scroll(&self, rows: usize) -> f32 {
        (rows as f32 * ROW_H - self.rows.h).max(0.0)
    }

    fn thumb(&self, rows: usize, scroll: f32) -> Option<Rect> {
        let max = self.max_scroll(rows);
        if max <= 0.0 {
            return None;
        }
        let h = (self.rows.h * self.rows.h / (rows as f32 * ROW_H)).max(28.0);
        let y = self.rows.y + (self.rows.h - h) * (scroll / max);
        Some(Rect::new(self.rows.right() - 6.0, y, 6.0, h))
    }

    fn hit(&self, x: f32, y: f32, rows: usize, scroll: f32) -> Hit {
        let on = |r: &Rect| r.contains(x, y);
        if on(&self.clean) {
            Hit::Clean
        } else if on(&self.close) {
            Hit::Close
        } else if on(&self.folder) {
            Hit::Folder
        } else if on(&self.auto) {
            Hit::Auto
        } else if let Some(i) = (0..COLUMNS.len()).find(|&i| on(&self.header(i))) {
            Hit::Header(COLUMNS[i].0)
        } else if self
            .thumb(rows, scroll)
            .is_some_and(|t| t.grow(4.0).contains(x, y))
        {
            Hit::Thumb
        } else if on(&self.rows) {
            let i = ((y - self.rows.y + scroll) / ROW_H) as usize;
            if i < rows { Hit::Row(i) } else { Hit::Nothing }
        } else {
            Hit::Nothing
        }
    }
}

/// Правые края числовых столбцов, считая от правого края списка.
const COLUMNS: [(Sort, &str, f32); 3] = [
    (Sort::Ram, "В ОЗУ, МБ", 262.0),
    (Sort::Private, "Выделено, МБ", 142.0),
    (Sort::Gpu, "Видеоядро, МБ", 22.0),
];
const COLUMN_W: f32 = 116.0;

impl State {
    fn apps(&self) -> &[App] {
        &self.monitor.apps[..self.monitor.apps.len().min(ROWS)]
    }

    fn selected_index(&self) -> Option<usize> {
        let id = &self.selected.as_ref()?.app;
        self.apps().iter().position(|a| a.id() == *id)
    }

    fn lines(&self) -> Vec<Line> {
        let mut out = Vec::with_capacity(self.apps().len());
        for (i, a) in self.apps().iter().enumerate() {
            out.push(Line::App(i));
            if self.expanded.as_ref() == Some(&a.id()) {
                out.extend((0..a.procs.len()).map(|j| Line::Proc(i, j)));
            }
        }
        out
    }

    fn describe(&self, line: Line) -> Selected {
        match line {
            Line::App(i) => Selected {
                app: self.apps()[i].id(),
                process: None,
            },
            Line::Proc(i, j) => Selected {
                app: self.apps()[i].id(),
                process: Some(self.apps()[i].procs[j].key()),
            },
        }
    }

    fn selected_line(&self) -> Option<usize> {
        let want = self.selected.as_ref()?;
        self.lines().iter().position(|&l| self.describe(l) == *want)
    }

    /// Выбранный процесс, а если выбрана программа целиком - её главный процесс.
    fn selected_process(&self) -> Option<&Proc> {
        let app = &self.apps()[self.selected_index()?];
        match self.selected.as_ref()?.process {
            Some(key) => app.procs.iter().find(|p| p.key() == key),
            None => app.main(),
        }
    }

    /// Полные сведения о выбранном процессе для нижней строки.
    fn details(&self) -> Option<String> {
        let p = self.selected_process()?;
        let o = self.monitor.origin(p);
        let parent = self
            .apps()
            .iter()
            .flat_map(|a| &a.procs)
            .find(|x| x.pid == p.ppid && x.created <= p.created)
            .map_or("уже завершён".into(), |x| {
                format!("{} (PID {})", x.name, x.pid)
            });
        let owner = owner_text(&o, is_system(p));
        Some(format!(
            "{} · PID {} · владелец: {owner} · кем запущен: {parent}",
            p.name, p.pid
        ))
    }

    fn toggle_expanded(&mut self) {
        let Some(app) = self.selected.as_ref().map(|s| s.app.clone()) else {
            return;
        };
        self.expanded = (self.expanded.as_ref() != Some(&app)).then_some(app);
    }

    fn can_close(&self) -> bool {
        self.closing.is_none()
            && self
                .selected_index()
                .is_some_and(|i| !self.apps()[i].system)
    }

    fn select(&mut self, i: usize, l: &Layout) {
        self.selected = self.lines().get(i).map(|&line| self.describe(line));
        if let Some(text) = self.details() {
            self.status = text;
        }
        let top = i as f32 * ROW_H;
        self.scroll = self
            .scroll
            .clamp((top + ROW_H - l.rows.h).max(0.0), top.max(0.0));
    }

    fn scroll_to(&mut self, y: f32, l: &Layout) {
        self.scroll = y.clamp(0.0, l.max_scroll(self.lines().len()));
    }

    fn draw(&self, c: &mut Canvas, w: f32, h: f32) {
        let l = Layout::new(w, h);
        self.draw_top(c, l.top);
        self.draw_list(c, &l);

        let t = &self.theme;
        let face =
            |hit: Hit, normal: Color, over: Color| if self.hover == hit { over } else { normal };
        c.fill(l.clean, 9.0, face(Hit::Clean, t.accent, t.accent_hover));
        c.text(
            "Очистить сейчас",
            l.clean,
            Font::Strong,
            0xFFFFFFFF,
            Align::Center,
        );
        let ready = self.can_close();
        c.fill(
            l.close,
            9.0,
            if ready {
                face(Hit::Close, t.track, t.selected)
            } else {
                t.card
            },
        );
        let color = if ready { t.text } else { t.muted };
        c.text(
            "Закрыть программу",
            l.close,
            Font::Strong,
            color,
            Align::Center,
        );
        let found = self.selected_process().is_some();
        c.fill(
            l.folder,
            9.0,
            if found {
                face(Hit::Folder, t.track, t.selected)
            } else {
                t.card
            },
        );
        let color = if found { t.text } else { t.muted };
        c.text(
            "Открыть папку",
            l.folder,
            Font::Strong,
            color,
            Align::Center,
        );

        let on = self.monitor.cfg.auto_clean;
        let track = Rect::new(l.auto.right() - 44.0, l.auto.y + 7.0, 42.0, 22.0);
        c.fill(track, 11.0, if on { t.accent } else { t.track });
        let knob = if on {
            track.right() - 19.0
        } else {
            track.x + 3.0
        };
        c.fill(Rect::new(knob, track.y + 3.0, 16.0, 16.0), 8.0, 0xFFFFFFFF);
        let label = Rect {
            w: l.auto.w - 56.0,
            ..l.auto
        };
        c.text("Автоочистка", label, Font::Body, t.text, Align::Right);
        let ring = match self.focus {
            Hit::Clean => Some(l.clean),
            Hit::Close => Some(l.close),
            Hit::Folder => Some(l.folder),
            Hit::Auto => Some(l.auto),
            _ => None,
        };
        if let Some(r) = ring {
            c.outline(r.grow(3.0), 11.0, t.text);
        }
        c.text(&self.status, l.status, Font::Small, t.muted, Align::Left);
    }

    fn draw_top(&self, c: &mut Canvas, r: Rect) {
        let (t, m, b) = (&self.theme, &self.monitor.mem, self.monitor.breakdown);
        c.fill(r, 14.0, t.card);
        let (x, inner) = (r.x + 20.0, r.w - 40.0);
        c.text(
            format!("{} ГБ", gb(m.available)),
            Rect::new(x, r.y + 12.0, 200.0, 44.0),
            Font::Huge,
            t.text,
            Align::Left,
        );
        c.text(
            format!("доступно из {} ГБ", gb(m.total)),
            Rect::new(x + 2.0, r.y + 54.0, 220.0, 22.0),
            Font::Body,
            t.muted,
            Align::Left,
        );
        let low = m.available < self.monitor.cfg.min_available_mb * MB;
        let (label, color) = if low {
            ("Мало памяти", draw::BAD)
        } else {
            ("Памяти хватает", draw::GOOD)
        };
        let pill = Rect::new(x + 214.0, r.y + 23.0, 124.0, 26.0);
        c.fill(pill, 13.0, color);
        c.text(label, pill, Font::Small, 0xFFFFFFFF, Align::Center);
        c.text(
            format!(
                "С файлом подкачки: {} из {} ГБ",
                gb(m.commit),
                gb(m.commit_limit)
            ),
            Rect::new(x + 214.0, r.y + 54.0, 260.0, 22.0),
            Font::Small,
            t.muted,
            Align::Left,
        );
        let chart = Rect::new(x + 490.0, r.y + 18.0, inner - 490.0, 54.0);
        if chart.w > 60.0 {
            c.fill(chart, 6.0, t.bg);
            let values: Vec<f32> = self.history.iter().copied().collect();
            c.chart(
                Rect {
                    y: chart.y + 3.0,
                    h: chart.h - 3.0,
                    ..chart
                },
                &values,
                HISTORY,
                if low { draw::BAD } else { t.accent },
            );
        }

        let total = m.total.max(1) as f32;
        let parts = [
            ("Видеоядро", b.gpu, draw::GPU),
            ("Программы", b.programs, draw::PROGRAMS),
            ("Ядро и драйверы", b.kernel, draw::KERNEL),
            ("Общее и прочее", b.other, draw::OTHER),
            ("Доступно", b.available, t.track),
        ];
        let shares = parts.map(|(_, n, color)| (n as f32 / total, color));
        c.stacked(Rect::new(x, r.y + 90.0, inner, 16.0), t.track, &shares[..4]);
        let step = inner / parts.len() as f32;
        for (i, (name, bytes, color)) in parts.into_iter().enumerate() {
            let left = x + step * i as f32;
            c.fill(Rect::new(left, r.y + 124.0, 10.0, 10.0), 5.0, color);
            c.text(
                name,
                Rect::new(left + 16.0, r.y + 118.0, step - 18.0, 20.0),
                Font::Small,
                t.muted,
                Align::Left,
            );
            c.text(
                format!("{} ГБ", gb(bytes)),
                Rect::new(left + 16.0, r.y + 137.0, step - 18.0, 20.0),
                Font::Strong,
                t.text,
                Align::Left,
            );
        }
    }

    fn draw_list(&self, c: &mut Canvas, l: &Layout) {
        let t = &self.theme;
        c.fill(l.list, 14.0, t.card);
        let head = Rect::new(l.rows.x + 12.0, l.list.y + 8.0, 200.0, 26.0);
        c.text("Программа", head, Font::Small, t.muted, Align::Left);
        let cell = |i: usize, y: f32, h: f32| Rect {
            y,
            h,
            ..l.header(i)
        };
        let by = self.monitor.cfg.sort;
        for (i, &(column, title, _)) in COLUMNS.iter().enumerate() {
            let active = column == by;
            let title = if active {
                format!("▼ {title}")
            } else {
                title.into()
            };
            let bright = active || self.hover == Hit::Header(column);
            let color = if bright { t.text } else { t.muted };
            c.text(title, l.header(i), Font::Small, color, Align::Right);
        }
        c.clip(Some(l.rows));
        let biggest = self.apps().first().map_or(1, |a| a.value(by).max(1)) as f32;
        let chosen = self.selected_line();
        let first = (self.scroll / ROW_H) as usize;
        let lines = self.lines();
        for (i, &line) in lines.iter().enumerate().skip(first) {
            let y = l.rows.y + i as f32 * ROW_H - self.scroll;
            if y > l.rows.bottom() {
                break;
            }
            let row = Rect::new(l.rows.x, y + 1.0, l.rows.w - 12.0, ROW_H - 2.0);
            if chosen == Some(i) {
                c.fill(row, 9.0, t.selected);
            } else if self.hover == Hit::Row(i) {
                c.fill(row, 9.0, t.hover);
            }
            let (a, process) = match line {
                Line::App(i) => (&self.apps()[i], None),
                Line::Proc(i, j) => (&self.apps()[i], Some(&self.apps()[i].procs[j])),
            };
            let origin = process
                .or(a.main())
                .map(|p| self.monitor.origin(p))
                .unwrap_or_default();
            let owner = owner_text(&origin, a.system);
            let (name, note, value, gpu_ram, gpu) = match process {
                None => {
                    let open = self.expanded.as_ref() == Some(&a.id());
                    let note = format!("процессов: {}  ·  {owner}", a.procs.len());
                    (
                        format!("{} {}", if open { "▾" } else { "▸" }, a.name),
                        note,
                        a.value(by),
                        a.gpu_ram,
                        a.gpu,
                    )
                }
                Some(p) => {
                    let whose = if origin.services.is_empty() {
                        owner.to_owned()
                    } else {
                        origin.services.join(", ")
                    };
                    (
                        format!("{}  ·  {}", p.name, p.pid),
                        whose,
                        p.value(by),
                        p.gpu_ram,
                        p.gpu,
                    )
                }
            };
            let indent = if process.is_some() { 36.0 } else { 12.0 };
            let left = row.x + indent;
            let name_w = (cell(0, 0.0, 0.0).x - left - 12.0).max(60.0);
            let font = if process.is_some() {
                Font::Body
            } else {
                Font::Strong
            };
            let color = if a.system { t.muted } else { t.text };
            c.text(
                name,
                Rect::new(left, y + 4.0, name_w * 0.52, 20.0),
                font,
                color,
                Align::Left,
            );
            let side = Rect::new(left + name_w * 0.54, y + 4.0, name_w * 0.46, 20.0);
            c.text(note, side, Font::Small, t.muted, Align::Right);
            let path = if origin.path.is_empty() {
                "процесс ядра Windows, без файла"
            } else {
                &origin.path
            };
            c.text(
                path,
                Rect::new(left, y + 24.0, name_w, 18.0),
                Font::Small,
                t.muted,
                Align::Left,
            );
            // Полоска показывает выбранный столбец, доля видеоядра - его цветом.
            let bar = Rect::new(left, y + 47.0, name_w, 5.0);
            let gpu = if by == Sort::Ram { gpu_ram } else { gpu }.min(value);
            c.fill(bar, 2.5, t.track);
            let width = |n: u64| name_w * n as f32 / biggest;
            let main = if a.system {
                draw::OTHER
            } else {
                draw::PROGRAMS
            };
            c.fill(
                Rect {
                    w: width(value).max(3.0),
                    ..bar
                },
                2.5,
                main,
            );
            c.fill(
                Rect {
                    w: width(gpu),
                    ..bar
                },
                2.5,
                draw::GPU,
            );
            for (k, &(column, _, _)) in COLUMNS.iter().enumerate() {
                let n = process.map_or_else(|| a.value(column), |p| p.value(column));
                let (font, color) = if column == by {
                    (font, t.text)
                } else {
                    (Font::Body, t.muted)
                };
                c.text(mb(n), cell(k, y, ROW_H), font, color, Align::Right);
            }
        }
        c.clip(None);
        if let Some(thumb) = l.thumb(lines.len(), self.scroll) {
            let over = self.hover == Hit::Thumb || self.drag.is_some();
            c.fill(thumb, 3.0, if over { t.muted } else { t.track });
        }
    }
}

fn layout(hwnd: HWND, scale: f32) -> Layout {
    let mut r: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(hwnd, &mut r) };
    Layout::new(r.right as f32 / scale, r.bottom as f32 / scale)
}

fn show_window(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
    draw::redraw(hwnd);
}

fn clean(hwnd: HWND, auto: bool) {
    let Some(((n, moved), idle)) = with_state(|s| (s.monitor.clean(), s.monitor.cfg.idle_sec))
    else {
        return;
    };
    if n > 0 {
        let kind = if auto {
            "Автоочистка"
        } else {
            "Очистка"
        };
        say(
            hwnd,
            &format!(
                "{kind}: ужато процессов {n}, вытеснено из ОЗУ около {} МБ",
                mb(moved)
            ),
        );
    } else if !auto {
        hint(
            hwnd,
            &format!(
                "Нет программ, простаивающих {idle} с и дольше (счёт идёт с запуска монитора)"
            ),
        );
    }
}

fn sample(hwnd: HWND) {
    let now = Instant::now();
    let Some(result) = with_state(|s| {
        s.monitor.sample()?;
        let used = 1.0 - s.monitor.mem.available as f32 / s.monitor.mem.total.max(1) as f32;
        let l = layout(hwnd, s.painter.scale);
        s.scroll_to(s.scroll, &l);
        if s.history.len() == HISTORY {
            s.history.pop_front();
        }
        s.history.push_back(used);
        let m = &s.monitor;
        let tip = format!(
            "MemWatch: доступно {} из {} ГБ",
            gb(m.mem.available),
            gb(m.mem.total)
        );
        let pause = Duration::from_secs(m.cfg.alert_every_sec);
        let alert = (m.is_low(now) && s.last_alert.is_none_or(|t| now.duration_since(t) >= pause))
            .then(|| {
                let mut big: Vec<&App> = m.apps.iter().filter(|a| !a.system).collect();
                big.sort_by_key(|a| std::cmp::Reverse(a.ram));
                let big: Vec<String> = big
                    .iter()
                    .take(3)
                    .map(|a| format!("{}: {} ГБ", a.name, gb(a.ram)))
                    .collect();
                format!(
                    "Доступно {} МБ. Больше всего занимают:\n{}",
                    mb(m.mem.available),
                    big.join("\n")
                )
            });
        if alert.is_some() {
            s.last_alert = Some(now);
        }
        Ok::<_, String>((tip, alert, s.monitor.auto_clean_due(now)))
    }) else {
        return;
    };
    match result {
        Ok((tip, alert, due)) => {
            if due {
                clean(hwnd, true);
            }
            tray(hwnd, NIM_MODIFY, Some(&tip), alert.as_deref());
            draw::redraw(hwnd);
        }
        Err(e) => say(hwnd, &format!("Ошибка замера: {e}")),
    }
}

/// Показывает файл выбранного процесса в Проводнике.
fn open_folder(hwnd: HWND) {
    let Some(found) = with_state(|s| s.selected_process().map(|p| s.monitor.origin(p).path)) else {
        return;
    };
    match found.as_deref() {
        None => hint(hwnd, "Сначала выберите программу в списке"),
        Some("") => hint(hwnd, "Это процесс ядра Windows, файла у него нет"),
        Some(path) => unsafe {
            let args = wide(&format!("/select,\"{path}\""));
            ShellExecuteW(
                hwnd,
                null(),
                wide("explorer.exe").as_ptr(),
                args.as_ptr(),
                null(),
                SW_SHOWNORMAL,
            );
        },
    }
}

/// Владельца системных процессов Windows сообщает только администратору.
fn owner_text(o: &Origin, system: bool) -> &str {
    match (o.owner.as_str(), system) {
        ("", true) => "система",
        ("", false) => "нет доступа",
        (name, _) => name,
    }
}

fn close_selected(hwnd: HWND) {
    let Some(found) = with_state(|s| {
        if s.closing.is_some() {
            return Err("Подождите: ещё закрывается предыдущая программа");
        }
        s.selected_index()
            .map(|i| s.apps()[i].clone())
            .ok_or("Сначала выберите программу в списке")
    }) else {
        return;
    };
    let app = match found {
        Ok(a) => a,
        Err(text) => return hint(hwnd, text),
    };
    if app.system || app.procs.iter().any(|p| p.pid == std::process::id()) {
        return hint(
            hwnd,
            &format!(
                "{}: системный процесс или программа, из которой запущен сам монитор. Закрыть отсюда нельзя",
                app.name
            ),
        );
    }
    let text = format!(
        "Закрыть {} (процессов: {}, выделено {} МБ)?\n\nПрограмма получит обычную команду закрытия и сможет предложить сохранить документы.",
        app.name,
        app.procs.len(),
        mb(app.private)
    );
    if message(
        hwnd,
        "Закрыть программу?",
        &text,
        MB_YESNO | MB_ICONQUESTION,
    ) != IDYES
    {
        return;
    }
    let victims: Vec<Key> = app
        .procs
        .iter()
        .filter(|p| !is_system(p))
        .map(|p| p.key())
        .collect();
    let pids: Vec<u32> = still_alive(&victims).iter().map(|k| k.0).collect();
    let sent = sys::ask_close(&pids);
    say(
        hwnd,
        &format!("{}: команда закрытия отправлена, окон: {sent}", app.name),
    );
    with_state(|s| {
        s.closing = Some(Closing {
            name: app.name.clone(),
            keys: victims,
        })
    });
    unsafe { SetTimer(hwnd, TIMER_CLOSE, if sent > 0 { 6000 } else { 100 }, None) };
}

fn still_alive(keys: &[Key]) -> Vec<Key> {
    sys::processes()
        .unwrap_or_default()
        .iter()
        .map(|p| p.key())
        .filter(|k| keys.contains(k))
        .collect()
}

fn check_closed(hwnd: HWND) {
    let Some(Some(c)) = with_state(|s| s.closing.take()) else {
        return;
    };
    let left = still_alive(&c.keys);
    if left.is_empty() {
        return say(hwnd, &format!("{}: закрыта", c.name));
    }
    let text = format!(
        "{} ещё работает (процессов: {}). Возможно, она свернулась в трей или ждёт ответа о сохранении.\n\nЗавершить принудительно? НЕСОХРАНЁННЫЕ ДАННЫЕ ПРОПАДУТ.",
        c.name,
        left.len()
    );
    let flags = MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2;
    if message(hwnd, "Программа ещё работает", &text, flags) == IDYES {
        let done = left.iter().filter(|k| sys::terminate(**k)).count();
        say(
            hwnd,
            &format!(
                "{}: принудительно завершено {done} из {}",
                c.name,
                left.len()
            ),
        );
    }
}

fn toggle_auto(hwnd: HWND) {
    let result = with_state(|s| {
        let cfg = &mut s.monitor.cfg;
        cfg.auto_clean = !cfg.auto_clean;
        s.status = if cfg.auto_clean {
            format!(
                "Автоочистка включена: сработает, если доступно меньше {} МБ",
                mb(cfg.min_available_mb * MB)
            )
        } else {
            "Автоочистка выключена".into()
        };
        cfg.save(&beside_exe("memwatch.ini"))
    });
    if let Some(Err(e)) = result {
        say(hwnd, &format!("Не удалось сохранить настройки: {e}"));
    }
    draw::redraw(hwnd);
}

fn sort_by(hwnd: HWND, by: Sort) {
    let saved = with_state(|s| {
        s.monitor.cfg.sort = by;
        s.monitor.sort();
        s.scroll = 0.0;
        s.monitor.cfg.save(&beside_exe("memwatch.ini"))
    });
    if let Some(Err(e)) = saved {
        say(hwnd, &format!("Не удалось сохранить настройки: {e}"));
    }
    draw::redraw(hwnd);
}

fn press(hwnd: HWND, hit: Hit) {
    match hit {
        Hit::Header(by) => sort_by(hwnd, by),
        Hit::Clean => clean(hwnd, false),
        Hit::Close => close_selected(hwnd),
        Hit::Folder => open_folder(hwnd),
        Hit::Auto => toggle_auto(hwnd),
        _ => {}
    }
}

/// Указатель в координатах окна без учёта масштаба.
fn mouse(lp: LPARAM, scale: f32) -> (f32, f32) {
    (lp as i16 as f32 / scale, (lp >> 16) as i16 as f32 / scale)
}

fn mouse_move(hwnd: HWND, lp: LPARAM) {
    let changed = with_state(|s| {
        let l = layout(hwnd, s.painter.scale);
        let (x, y) = mouse(lp, s.painter.scale);
        let rows = s.lines().len();
        if let (Some(grab), Some(t)) = (s.drag, l.thumb(rows, s.scroll)) {
            let share = (y - grab - l.rows.y) / (l.rows.h - t.h).max(1.0);
            s.scroll_to(share * l.max_scroll(rows), &l);
            return true;
        }
        let hit = l.hit(x, y, rows, s.scroll);
        std::mem::replace(&mut s.hover, hit) != hit
    });
    if changed == Some(true) {
        draw::redraw(hwnd);
        let mut e = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        unsafe { TrackMouseEvent(&mut e) };
    }
}

fn mouse_down(hwnd: HWND, lp: LPARAM) {
    let hit = with_state(|s| {
        let l = layout(hwnd, s.painter.scale);
        let (x, y) = mouse(lp, s.painter.scale);
        let rows = s.lines().len();
        let hit = l.hit(x, y, rows, s.scroll);
        s.focus = Hit::Nothing;
        match hit {
            Hit::Row(i) => {
                s.select(i, &l);
                if s.selected.as_ref().is_some_and(|x| x.process.is_none()) {
                    s.toggle_expanded();
                    s.scroll_to(s.scroll, &l);
                }
            }
            Hit::Thumb => {
                s.drag = l.thumb(rows, s.scroll).map(|t| y - t.y);
                unsafe { SetCapture(hwnd) };
            }
            _ => {}
        }
        hit
    });
    draw::redraw(hwnd);
    press(hwnd, hit.unwrap_or(Hit::Nothing));
}

fn wheel(hwnd: HWND, wp: WPARAM) {
    with_state(|s| {
        let l = layout(hwnd, s.painter.scale);
        let ticks = (wp >> 16) as i16 as f32 / 120.0;
        s.scroll_to(s.scroll - ticks * ROW_H * 2.0, &l);
        s.hover = Hit::Nothing;
    });
    draw::redraw(hwnd);
}

fn key_down(hwnd: HWND, key: u16) -> bool {
    let action = with_state(|s| {
        let l = layout(hwnd, s.painter.scale);
        let last = s.lines().len().saturating_sub(1);
        let page = (l.rows.h / ROW_H) as usize;
        let at = s.selected_line();
        let go = |s: &mut State, i: usize| {
            s.select(i.min(last), &l);
            Some(Hit::Nothing)
        };
        match key {
            VK_DOWN => go(s, at.map_or(0, |i| i + 1)),
            VK_UP => go(s, at.map_or(0, |i| i.saturating_sub(1))),
            VK_NEXT => go(s, at.unwrap_or(0) + page),
            VK_PRIOR => go(s, at.unwrap_or(0).saturating_sub(page)),
            VK_HOME => go(s, 0),
            VK_END => go(s, last),
            VK_DELETE => Some(Hit::Close),
            VK_F5 => Some(Hit::Clean),
            VK_TAB => {
                let back = unsafe { GetKeyState(VK_SHIFT as i32) } < 0;
                s.focus = match (s.focus, back) {
                    (Hit::Clean, false) | (Hit::Folder, true) => Hit::Close,
                    (Hit::Close, false) | (Hit::Auto, true) => Hit::Folder,
                    (Hit::Folder, false) | (Hit::Nothing, true) => Hit::Auto,
                    (Hit::Auto, false) | (Hit::Clean, true) => Hit::Nothing,
                    _ => Hit::Clean,
                };
                Some(Hit::Nothing)
            }
            VK_RETURN | VK_SPACE => {
                if s.focus == Hit::Nothing {
                    s.toggle_expanded();
                }
                Some(s.focus)
            }
            _ => None,
        }
    });
    let Some(Some(hit)) = action else {
        return false;
    };
    draw::redraw(hwnd);
    press(hwnd, hit);
    true
}

/// Быстрый поиск: набираете начало названия, и список прыгает к программе.
fn typed(hwnd: HWND, c: char) {
    if c.is_control() || c == ' ' {
        return;
    }
    with_state(|s| {
        let now = Instant::now();
        if s.search
            .1
            .is_none_or(|t| now.duration_since(t).as_millis() > 1200)
        {
            s.search.0.clear();
        }
        s.search.0.extend(c.to_lowercase());
        s.search.1 = Some(now);
        let found = s.lines().iter().position(|&line| match line {
            Line::App(i) => s.apps()[i].name.to_lowercase().starts_with(&s.search.0),
            Line::Proc(..) => false,
        });
        if let Some(i) = found {
            let l = layout(hwnd, s.painter.scale);
            s.select(i, &l);
        }
    });
    draw::redraw(hwnd);
}

fn tray_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        for (id, text) in [
            (ID_OPEN, "Открыть"),
            (ID_CLEAN, "Очистить сейчас"),
            (ID_EXIT, "Выход"),
        ] {
            AppendMenuW(menu, MF_STRING, id, wide(text).as_ptr());
        }
        let mut p: POINT = zeroed();
        GetCursorPos(&mut p);
        SetForegroundWindow(hwnd); // иначе меню не закроется щелчком мимо
        TrackPopupMenu(menu, TPM_RIGHTBUTTON, p.x, p.y, 0, hwnd, null());
        DestroyMenu(menu);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let default = || unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    match msg {
        WM_PAINT => {
            let done = with_state(|s| s.painter.paint(hwnd, s.theme.bg, |c, w, h| s.draw(c, w, h)));
            if done.is_none() {
                return default();
            }
        }
        WM_ERASEBKGND => return 1,
        WM_SIZE => {
            with_state(|s| {
                let l = layout(hwnd, s.painter.scale);
                s.scroll_to(s.scroll, &l);
            });
            draw::redraw(hwnd);
        }
        WM_MOUSEMOVE => mouse_move(hwnd, lp),
        WM_MOUSELEAVE => {
            with_state(|s| s.hover = Hit::Nothing);
            draw::redraw(hwnd);
        }
        WM_LBUTTONDOWN => mouse_down(hwnd, lp),
        WM_LBUTTONUP => unsafe {
            ReleaseCapture();
        },
        WM_CAPTURECHANGED => {
            with_state(|s| s.drag = None);
            draw::redraw(hwnd);
        }
        WM_MOUSEWHEEL => wheel(hwnd, wp),
        WM_KEYDOWN if key_down(hwnd, wp as u16) => {}
        WM_CHAR => typed(hwnd, char::from_u32(wp as u32).unwrap_or('\0')),
        WM_SETTINGCHANGE => {
            if let Some(t) = with_state(|s| {
                s.theme = draw::theme(&s.monitor.cfg.theme);
                s.theme
            }) {
                draw::style_title(hwnd, &t);
                draw::redraw(hwnd);
            }
            return default();
        }
        WM_TIMER if wp == TIMER_SAMPLE => sample(hwnd),
        WM_TIMER if wp == TIMER_CLOSE => {
            unsafe { KillTimer(hwnd, TIMER_CLOSE) };
            check_closed(hwnd);
        }
        WM_COMMAND => match wp & 0xFFFF {
            ID_CLEAN => clean(hwnd, false),
            ID_CLOSE => close_selected(hwnd),
            ID_AUTO => toggle_auto(hwnd),
            ID_OPEN => show_window(hwnd),
            ID_EXIT => unsafe {
                DestroyWindow(hwnd);
            },
            _ => return default(),
        },
        WM_TRAY => match lp as u32 {
            WM_LBUTTONUP | NIN_BALLOONUSERCLICK => show_window(hwnd),
            WM_RBUTTONUP => tray_menu(hwnd),
            _ => {}
        },
        WM_SHOW_ME => show_window(hwnd),
        WM_CLOSE => unsafe {
            ShowWindow(hwnd, SW_HIDE);
        },
        WM_GETMINMAXINFO => unsafe {
            (*(lp as *mut MINMAXINFO)).ptMinTrackSize = POINT {
                x: dpi(720),
                y: dpi(520),
            };
        },
        WM_DESTROY => {
            tray(hwnd, NIM_DELETE, None, None);
            unsafe { PostQuitMessage(0) };
        }
        // Проводник перезапустился: значок нужно добавить заново.
        m if m != 0 && m == TASKBAR_CREATED.get() => tray(hwnd, NIM_ADD, Some("MemWatch"), None),
        _ => return default(),
    }
    0
}

pub fn run(cfg: Config, hidden: bool) {
    unsafe {
        let class = wide(CLASS);
        // Второй запуск просто показывает окно первого.
        let mutex = CreateMutexW(null(), 0, wide("MemWatch_single_instance_rs").as_ptr());
        if !mutex.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            let other = FindWindowW(class.as_ptr(), null());
            if !other.is_null() {
                PostMessageW(other, WM_SHOW_ME, 0, 0);
            }
            return;
        }
        let instance = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = instance;
        wc.lpszClassName = class.as_ptr();
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.hIcon = app_icon(SM_CXICON);
        RegisterClassW(&wc);
        let main = CreateWindowExW(
            0,
            class.as_ptr(),
            wide(TITLE).as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            dpi(900),
            dpi(700),
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if main.is_null() {
            message(
                null_mut(),
                "MemWatch",
                "Не удалось создать окно",
                MB_ICONERROR,
            );
            return;
        }
        SendMessageW(
            main,
            WM_SETICON,
            ICON_SMALL as usize,
            app_icon(SM_CXSMICON) as isize,
        );
        let interval = cfg.interval_sec.min(3600) as u32 * 1000;
        let theme = draw::theme(&cfg.theme);
        draw::style_title(main, &theme);
        STATE.set(Some(State {
            monitor: Monitor::new(cfg),
            painter: Painter::new(GetDpiForSystem() as f32 / 96.0),
            theme,
            history: VecDeque::with_capacity(HISTORY),
            status: "Слежу за памятью. Крестик прячет окно в трей".into(),
            selected: None,
            expanded: None,
            hover: Hit::Nothing,
            focus: Hit::Nothing,
            scroll: 0.0,
            drag: None,
            search: (String::new(), None),
            closing: None,
            last_alert: None,
        }));
        TASKBAR_CREATED.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
        tray(main, NIM_ADD, Some("MemWatch"), None);
        sample(main);
        if !hidden {
            ShowWindow(main, SW_SHOWNORMAL);
        }
        SetTimer(main, TIMER_SAMPLE, interval, None);

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        STATE.set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_land_on_what_is_drawn() {
        let l = Layout::new(900.0, 660.0);
        let mid = |r: &Rect| (r.x + r.w / 2.0, r.y + r.h / 2.0);
        let at = |(x, y), scroll| l.hit(x, y, 50, scroll);
        assert_eq!(at(mid(&l.clean), 0.0), Hit::Clean);
        assert_eq!(at(mid(&l.close), 0.0), Hit::Close);
        assert_eq!(at(mid(&l.folder), 0.0), Hit::Folder);
        assert_eq!(at(mid(&l.auto), 0.0), Hit::Auto);
        let narrow = Layout::new(704.0, 480.0);
        assert!(narrow.folder.right() < narrow.auto.x);
        assert_eq!(at(mid(&l.header(0)), 0.0), Hit::Header(Sort::Ram));
        assert_eq!(at(mid(&l.header(2)), 0.0), Hit::Header(Sort::Gpu));
        let first = (l.rows.x + 20.0, l.rows.y + 5.0);
        assert_eq!(at(first, 0.0), Hit::Row(0));
        assert_eq!(at(first, ROW_H * 3.0), Hit::Row(3));
        assert_eq!(l.hit(first.0, l.rows.y + ROW_H * 2.5, 2, 0.0), Hit::Nothing);
    }

    #[test]
    fn scrollbar_reaches_both_ends_and_hides_for_short_lists() {
        let l = Layout::new(900.0, 660.0);
        assert!(l.thumb(2, 0.0).is_none());
        let top = l.thumb(50, 0.0).unwrap();
        let end = l.thumb(50, l.max_scroll(50)).unwrap();
        assert_eq!(top.y, l.rows.y);
        assert!((end.bottom() - l.rows.bottom()).abs() < 0.01);
    }
}
