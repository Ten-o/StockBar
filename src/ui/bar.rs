//! 任务栏行情条：一个逐像素透明的窗口，默认贴进 `Shell_TrayWnd` 内部。
//!
//! 之所以不用普通窗口 + WM_PAINT：任务栏背景是亚克力材质，只有
//! `UpdateLayeredWindow` 的逐像素 alpha 能真正透出背景。内容排成
//! 行 × 列的网格，每格一只标的，同一列的数字右对齐，看着像张表。

use std::time::{Duration, Instant};

use tracing::{debug, warn};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::app::{Row, Snapshot};
use crate::config::BarConfig;

use super::paint::{self, Rect, Text};
use super::theme::{self, BarTheme};
use super::w32::{self, Canvas, create_font, dpi_for, scale, text_width, utf16, wide, work_area};

pub const CLASS: &str = "StockBarStrip";

/// 背景填成 alpha=1 而不是 0：逐像素透明窗口上 alpha 为 0 的像素不参与命中
/// 测试，点击会穿到任务栏上去，条子就点不动了。视觉上 1/255 看不出来。
const TRANSPARENT_HIT: u32 = 0x0100_0000;

/// 一段文字：内容、宽度、颜色，以及是否右对齐、是否用半粗体。
struct Piece {
    text: Vec<u16>,
    width: i32,
    color: u32,
    right: bool,
    bold: bool,
}

/// 一格 = 一只标的。
struct Cell {
    pieces: Vec<Piece>,
}

/// 网格里的一列。`slot` 是每段在列内的宽度，用来让上下行对齐。
struct Column {
    cells: Vec<Cell>,
    slots: Vec<i32>,
    width: i32,
}

/// 排好版的一屏内容。
struct Layout {
    columns: Vec<Column>,
    /// 装不下的标的数量，会在末尾提示。
    hidden: usize,
    /// 轮播一共几页，以及当前显示的是第几页（从 0 起）。
    pages: usize,
    page: usize,
    width: i32,
    height: i32,
    /// 行与行之间的空隙。任务栏矮、行数多的时候会被压到 1 或 0。
    row_gap: i32,
    /// 实际用上的行数与列数（外观设置里要显示，好解释为什么没到配置的值）。
    grid: (u32, u32),
}

/// 条子要放到哪儿（坐标系取决于是否已贴进任务栏）。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Placement {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// 正在进行的翻页动画：从哪页滑到哪页，什么时候开始的。
#[derive(Clone, Copy)]
struct Slide {
    from: usize,
    to: usize,
    start: Instant,
}

pub struct Bar {
    hwnd: HWND,
    /// 已经是 `Shell_TrayWnd` 的子窗口了吗。
    embedded: bool,
    dpi: u32,
    /// 常规字重，名称和价格用。
    font: HFONT,
    /// 半粗，涨跌幅用，做一点视觉层级。
    strong: HFONT,
    font_px: i32,
    line_height: i32,
    /// 只用来量字的 1×1 画布，字体选在它的 DC 里。
    probe: Canvas,
    canvas: Option<Canvas>,
    mask: Option<Canvas>,
    placed: Placement,
    /// 上一帧内容的指纹，没变就不重绘。
    signature: u64,
    /// 上一帧实际用上的行 × 列，外观设置窗口拿它做提示。
    grid: (u32, u32),
    /// 当前显示第几页、一共几页。只有装不下并且开着轮播时页数才大于 1。
    page: usize,
    pages: usize,
    /// 上一页是什么时候翻过来的。
    flipped: Instant,
    /// 正在播放的滑入滑出动画。
    slide: Option<Slide>,
}

impl Bar {
    pub fn create(state: *mut super::UiCell, cfg: &BarConfig) -> Option<Self> {
        let probe = Canvas::new(1, 1)?;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                wide(CLASS).as_ptr(),
                wide("StockBar").as_ptr(),
                WS_POPUP,
                0,
                0,
                10,
                10,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                w32::instance(),
                state.cast(),
            )
        };
        if hwnd.is_null() {
            warn!("创建行情条窗口失败");
            return None;
        }

        let mut bar = Self {
            hwnd,
            embedded: false,
            dpi: 0,
            font: std::ptr::null_mut(),
            strong: std::ptr::null_mut(),
            font_px: 0,
            line_height: 16,
            probe,
            canvas: None,
            mask: None,
            placed: Placement::default(),
            signature: 0,
            grid: (1, 1),
            page: 0,
            pages: 1,
            flipped: Instant::now(),
            slide: None,
        };
        bar.attach(cfg.embed);
        unsafe { ShowWindow(bar.hwnd, SW_SHOWNOACTIVATE) };
        Some(bar)
    }

    pub fn alive(&self) -> bool {
        unsafe { IsWindow(self.hwnd) != 0 }
    }

    /// 上一帧真正排出来的行 × 列。
    pub fn grid(&self) -> (u32, u32) {
        self.grid
    }

    /// 上一帧的宽度，换算回 96 DPI 的像素（配置里的单位）。
    pub fn dip_width(&self) -> u32 {
        let dpi = if self.dpi == 0 {
            w32::BASE_DPI
        } else {
            self.dpi
        };
        (self.placed.width.max(0) as i64 * w32::BASE_DPI as i64 / dpi as i64) as u32
    }

    fn destroy(&mut self) {
        if !self.hwnd.is_null() {
            unsafe { DestroyWindow(self.hwnd) };
            self.hwnd = std::ptr::null_mut();
        }
        for font in [self.font, self.strong] {
            if !font.is_null() {
                unsafe { DeleteObject(font as HGDIOBJ) };
            }
        }
        self.font = std::ptr::null_mut();
        self.strong = std::ptr::null_mut();
    }
}

impl Bar {
    /// 贴进任务栏，失败就退回悬浮在任务栏上方。
    ///
    /// 子窗口/弹出窗口之间切换必须先改 `WS_CHILD`/`WS_POPUP` 再 `SetParent`，
    /// 顺序反了 Windows 会把窗口画到奇怪的位置。
    fn attach(&mut self, embed: bool) {
        let taskbar = find_taskbar();
        if embed && !taskbar.is_null() {
            if unsafe { GetParent(self.hwnd) } == taskbar {
                self.embedded = true;
                return;
            }
            unsafe {
                let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32;
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_STYLE,
                    ((style & !WS_POPUP) | WS_CHILD) as i32 as isize,
                );
                let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32;
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, (ex & !WS_EX_TOPMOST) as isize);
                SetParent(self.hwnd, taskbar);
                if GetParent(self.hwnd) == taskbar {
                    self.embedded = true;
                    self.placed = Placement::default();
                    debug!("行情条已贴进任务栏");
                    return;
                }
            }
            warn!("贴进任务栏失败，改为悬浮在任务栏上方");
        }

        unsafe {
            let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32;
            SetWindowLongPtrW(
                self.hwnd,
                GWL_STYLE,
                ((style & !WS_CHILD) | WS_POPUP) as i32 as isize,
            );
            SetParent(self.hwnd, std::ptr::null_mut());
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32;
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, (ex | WS_EX_TOPMOST) as isize);
        }
        self.embedded = false;
        self.placed = Placement::default();
    }

    /// 字号跟着 DPI 和配置走，变了才重建字体。
    fn sync_font(&mut self, dpi: u32, cfg: &BarConfig) {
        let px = scale(cfg.font_size as i32, dpi);
        if !self.font.is_null() && self.dpi == dpi && self.font_px == px {
            return;
        }
        let font = create_font(px, FW_NORMAL);
        let strong = create_font(px, FW_SEMIBOLD);
        if font.is_null() || strong.is_null() {
            return;
        }
        for old in [self.font, self.strong] {
            if !old.is_null() {
                unsafe { DeleteObject(old as HGDIOBJ) };
            }
        }
        self.font = font;
        self.strong = strong;
        self.font_px = px;
        self.dpi = dpi;
        unsafe { SelectObject(self.probe.dc, font as HGDIOBJ) };
        self.line_height = w32::line_height(self.probe.dc);
        // 换了字号，遮罩里的字体也失效了，下一帧重建。
        self.canvas = None;
        self.mask = None;
    }
}

/// 排版常量，单位都是 96 DPI 下的像素。
const PAD_X: i32 = 10;
const GAP_PIECE: i32 = 6;
const GAP_COLUMN: i32 = 16;
const GAP_ROW: i32 = 2;
const PLATE_PAD_Y: i32 = 5;
const PLATE_RADIUS: i32 = 8;

impl Bar {
    fn measure(&self, text: &[u16], bold: bool) -> i32 {
        let font = if bold { self.strong } else { self.font };
        unsafe { SelectObject(self.probe.dc, font as HGDIOBJ) };
        text_width(self.probe.dc, text)
    }

    fn piece(&self, text: &str, color: u32, right: bool, bold: bool) -> Piece {
        let text = utf16(text);
        let width = self.measure(&text, bold);
        Piece {
            text,
            width,
            color,
            right,
            bold,
        }
    }

    fn cell(&self, row: &Row, cfg: &BarConfig, palette: &BarTheme) -> Cell {
        let trend = palette.trend(row.trend);
        let mut pieces = vec![
            self.piece(row.trend.glyph(), trend, false, false),
            self.piece(&row.name, palette.text, false, false),
        ];
        if cfg.show_price {
            pieces.push(self.piece(&row.price, palette.text, true, false));
        }
        if cfg.show_change {
            pieces.push(self.piece(&row.change, trend, true, false));
        }
        if cfg.show_pct {
            pieces.push(self.piece(&row.pct, trend, true, true));
        }
        Cell { pieces }
    }

    /// 只有一行字的版式：提示语、空列表、错误都走这里。
    fn single(&self, text: &str, color: u32) -> Layout {
        let piece = self.piece(text, color, false, false);
        let width = piece.width;
        Layout {
            columns: vec![Column {
                slots: vec![width],
                cells: vec![Cell {
                    pieces: vec![piece],
                }],
                width,
            }],
            hidden: 0,
            pages: 1,
            page: 0,
            width,
            height: self.line_height,
            row_gap: 0,
            grid: (1, 1),
        }
    }

    /// 把自选排成行 × 列的网格。列宽按列内最宽的那格算，所以上下行是对齐的。
    ///
    /// 一格装不下全部标的时，按 `rows × columns` 分页；开着 `scroll` 就由
    /// [`Bar::tick`] 定时翻页，所有标的都能轮到。
    fn layout(
        &self,
        cfg: &BarConfig,
        snapshot: &Snapshot,
        status: Option<&str>,
        palette: &BarTheme,
        viewport: (i32, i32),
        wanted_page: usize,
    ) -> Layout {
        let (budget, height) = viewport;
        if let Some(message) = status {
            return self.single(message, palette.text);
        }
        if snapshot.rows.is_empty() {
            return match &snapshot.error {
                Some(err) => self.single(&format!("⚠ {err}"), palette.subtle),
                None => self.single("StockBar · 点这里添加自选", palette.subtle),
            };
        }

        let gap_piece = scale(GAP_PIECE, self.dpi);
        let gap_column = scale(GAP_COLUMN, self.dpi);
        // 不画底板时整条任务栏的高度都能用来排行，多一行的机会全在这几个像素上。
        let inner = if cfg.backdrop {
            height - 2 * scale(PLATE_PAD_Y, self.dpi)
        } else {
            height
        };
        let (rows, gap_row) = fit_rows(
            inner,
            self.line_height,
            cfg.rows.max(1),
            scale(GAP_ROW, self.dpi),
        );

        let total = snapshot.rows.len();
        let mut best: Option<Layout> = None;
        for wanted in (1..=cfg.columns.max(1) as usize).rev() {
            let capacity = rows * wanted;
            // 关掉轮播时永远只有一页，剩下的压成「+N」。
            let pages = if cfg.scroll {
                total.div_ceil(capacity).max(1)
            } else {
                1
            };
            let page = wanted_page.min(pages - 1);
            let page_start = page * capacity;
            let visible = if pages > 1 {
                total
            } else {
                total.min(capacity)
            };
            let used = if pages > 1 {
                wanted
            } else {
                visible.div_ceil(rows).min(wanted).max(1)
            };

            // 列宽按「这列在所有页里出现过的最宽那格」算，翻页时条子不会忽宽忽窄。
            let mut columns: Vec<Column> = (0..used)
                .map(|_| Column {
                    cells: Vec::new(),
                    slots: Vec::new(),
                    width: 0,
                })
                .collect();
            for (index, row) in snapshot.rows[..visible].iter().enumerate() {
                let cell = self.cell(row, cfg, palette);
                let column = &mut columns[index % capacity % used];
                if column.slots.len() < cell.pieces.len() {
                    column.slots.resize(cell.pieces.len(), 0);
                }
                for (slot, piece) in column.slots.iter_mut().zip(&cell.pieces) {
                    *slot = (*slot).max(piece.width);
                }
                if index >= page_start && index < page_start + capacity {
                    column.cells.push(cell);
                }
            }
            for column in &mut columns {
                let count = column.slots.len();
                column.width =
                    column.slots.iter().sum::<i32>() + gap_piece * (count.max(1) as i32 - 1);
            }

            let hidden = if pages > 1 { 0 } else { total - visible };
            let mut width = columns.iter().map(|column| column.width).sum::<i32>()
                + gap_column * (used as i32 - 1);
            if pages > 1 {
                let text = format!("{}/{}", page + 1, pages);
                let mut piece = self.piece(&text, palette.subtle, false, false);
                // 宽度按最大页号预留，翻页时不会因为「9/10」变「10/10」抖一下。
                piece.width = self
                    .measure(&utf16(&format!("{pages}/{pages}")), false)
                    .max(piece.width);
                width += gap_column + piece.width;
                columns.push(Column {
                    slots: vec![piece.width],
                    width: piece.width,
                    cells: vec![Cell {
                        pieces: vec![piece],
                    }],
                });
            } else if hidden > 0 {
                let piece = self.piece(&format!("+{hidden}"), palette.subtle, false, false);
                width += gap_column + piece.width;
                columns.push(Column {
                    slots: vec![piece.width],
                    width: piece.width,
                    cells: vec![Cell {
                        pieces: vec![piece],
                    }],
                });
            }

            let layout = Layout {
                columns,
                hidden,
                pages,
                page,
                width,
                height: rows as i32 * self.line_height + (rows as i32 - 1) * gap_row,
                row_gap: gap_row,
                grid: (rows as u32, used as u32),
            };
            // 列数从多到少试，装得下就用；一个都装不下时留最后（最窄）那版。
            let fits = width <= budget;
            best = Some(layout);
            if fits {
                break;
            }
        }
        best.unwrap_or_else(|| self.single("StockBar", palette.subtle))
    }
}

/// 在给定高度里排下 `wanted` 行，返回（真正排下的行数, 用掉的行距）。
///
/// 行高由字号定死，能挤的只有行距：48px 的任务栏放三行 15px 的字，
/// 行距 2 差一像素，行距 1 刚好塞进去。所以从标准行距往下试。
fn fit_rows(inner: i32, line: i32, wanted: u32, gap: i32) -> (usize, i32) {
    let line = line.max(1);
    let mut best = (1usize, gap);
    for candidate in (0..=gap.max(0)).rev() {
        let room = ((inner + candidate) / (line + candidate)).max(1) as u32;
        let rows = room.min(wanted).max(1) as usize;
        if rows > best.0 {
            best = (rows, candidate);
        }
        if best.0 >= wanted as usize {
            break;
        }
    }
    best
}

impl Bar {
    /// 算出条子该占的位置。坐标系：贴进任务栏时是任务栏客户区坐标，
    /// 悬浮时是屏幕坐标。
    fn plan(&self, want_width: i32, dpi: u32, cfg: &BarConfig) -> Placement {
        let gap = scale(8, dpi);
        let floor = scale(40, dpi);
        let offset = scale(cfg.offset_x, dpi);
        // max_width = 0 是「自动」：宽度只由行列数和内容决定。
        let cap = if cfg.max_width == 0 {
            i32::MAX / 4
        } else {
            scale(cfg.max_width as i32, dpi)
        };
        let want = want_width.min(cap);

        let taskbar = find_taskbar();
        if taskbar.is_null() {
            // 找不到任务栏（极少见）：缩到工作区右下角，至少还看得见。
            let height = self.line_height * cfg.rows.max(1) as i32 + scale(12, dpi);
            let width = want.max(floor);
            let work = work_area(self.hwnd);
            return Placement {
                x: work.right - width - gap + offset,
                y: work.bottom - height - gap,
                width,
                height,
            };
        }

        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe { GetClientRect(taskbar, &mut client) };
        let full_width = (client.right - client.left).max(1);
        let full_height = (client.bottom - client.top).max(1);
        let horizontal = full_width >= full_height;
        let limit = if horizontal { full_width } else { full_height };

        // 默认贴在通知区域左侧（纵向任务栏则是上方）。
        let anchor = tray_anchor(taskbar, horizontal)
            .filter(|value| *value > floor && *value <= limit)
            .unwrap_or_else(|| limit - scale(180, dpi));

        let mut place = if horizontal {
            let right = (anchor - gap + offset).clamp(floor, full_width);
            let width = want.min(right).max(floor);
            Placement {
                x: (right - width).max(0),
                y: 0,
                width,
                height: full_height,
            }
        } else {
            let bottom = (anchor - gap).clamp(floor, full_height);
            let height =
                (self.line_height * cfg.rows.max(1) as i32 + scale(10, dpi)).min(full_height);
            Placement {
                x: 0,
                y: (bottom - height).max(0),
                width: full_width,
                height,
            }
        };

        if !self.embedded {
            let mut origin = POINT { x: 0, y: 0 };
            unsafe { ClientToScreen(taskbar, &mut origin) };
            place.x += origin.x;
            place.y += origin.y;
        }
        place
    }

    /// 重新排版并刷新（内容和位置都没变时什么都不做）。
    pub fn render(&mut self, cfg: &BarConfig, snapshot: &Snapshot, status: Option<&str>) {
        if self.hwnd.is_null() {
            return;
        }
        let reference = if self.embedded {
            let taskbar = find_taskbar();
            if taskbar.is_null() {
                self.hwnd
            } else {
                taskbar
            }
        } else {
            self.hwnd
        };
        self.sync_font(dpi_for(reference), cfg);

        // 字色按真实的任务栏定，不看 `theme`——那是窗口的配色，跟着它走会在
        // 浅色任务栏上写出浅色字。
        let palette = BarTheme::of(theme::taskbar_is_dark());
        let pad = scale(PAD_X, self.dpi);
        // 先问一遍「最多能占多宽多高」，再按这个预算排版。
        let room = self.plan(i32::MAX / 4, self.dpi, cfg);
        let layout = self.layout(
            cfg,
            snapshot,
            status,
            &palette,
            ((room.width - 2 * pad).max(0), room.height),
            self.page,
        );
        let place = self.plan(layout.width + 2 * pad, self.dpi, cfg);
        self.grid = layout.grid;
        self.page = layout.page;
        if layout.pages != self.pages {
            self.pages = layout.pages;
            // 页数变了重新计时，刚多出一页时别立刻翻走。
            self.flipped = Instant::now();
            self.slide = None;
        }
        if let Some(slide) = self.slide
            && (slide.to != self.page || slide.from >= self.pages || layout.pages <= 1)
        {
            self.slide = None;
        }

        if place != self.placed {
            let after = if self.embedded {
                HWND_TOP
            } else {
                HWND_TOPMOST
            };
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    after,
                    place.x,
                    place.y,
                    place.width,
                    place.height,
                    SWP_NOACTIVATE,
                )
            };
            self.placed = place;
        }

        // 滑动中每帧都重画，不走指纹跳过。
        if let Some(slide) = self.slide {
            let from_layout = self.layout(
                cfg,
                snapshot,
                status,
                &palette,
                ((room.width - 2 * pad).max(0), room.height),
                slide.from,
            );
            let ms = cfg.scroll_ms.clamp(1, 2000) as f32;
            let progress = (slide.start.elapsed().as_secs_f32() * 1000.0 / ms).clamp(0.0, 1.0);
            self.signature = 0;
            self.paint_slide(place, &from_layout, &layout, progress, &palette, cfg);
            return;
        }

        let signature = signature(&place, &layout, &palette, cfg.backdrop);
        if signature != self.signature || self.canvas.is_none() {
            self.signature = signature;
            self.paint(place, &layout, &palette, cfg);
        }
    }

    /// 定时推进：到点就翻页，翻页时把滑入滑出动画走完。
    pub fn tick(&mut self, cfg: &BarConfig, snapshot: &Snapshot, status: Option<&str>) {
        if self.hwnd.is_null() {
            return;
        }
        if let Some(slide) = self.slide {
            let ms = cfg.scroll_ms.clamp(1, 2000) as u128;
            if slide.start.elapsed().as_millis() >= ms {
                self.slide = None;
                self.page = slide.to;
                self.flipped = Instant::now();
            }
            self.render(cfg, snapshot, status);
            return;
        }
        if !cfg.scroll || self.pages <= 1 {
            return;
        }
        let wait = Duration::from_secs(cfg.scroll_secs.clamp(1, 60) as u64);
        if self.flipped.elapsed() < wait {
            return;
        }
        let from = self.page;
        let to = (self.page + 1) % self.pages;
        self.page = to;
        self.flipped = Instant::now();
        if cfg.scroll_ms == 0 {
            self.render(cfg, snapshot, status);
            return;
        }
        self.slide = Some(Slide {
            from,
            to,
            start: Instant::now(),
        });
        self.render(cfg, snapshot, status);
    }
}

impl Bar {
    fn paint(&mut self, place: Placement, layout: &Layout, palette: &BarTheme, cfg: &BarConfig) {
        self.compose(place, &[(layout, 0)], palette, cfg);
    }

    /// 翻页动画：旧页往左滑出，新页从右边滑进来。
    fn paint_slide(
        &mut self,
        place: Placement,
        from: &Layout,
        to: &Layout,
        progress: f32,
        palette: &BarTheme,
        cfg: &BarConfig,
    ) {
        let width = place.width.max(1) as f32;
        // smoothstep：起步和收尾都缓一下，比匀速看着自然。
        let eased = progress * progress * (3.0 - 2.0 * progress);
        let out = -(eased * width).round() as i32;
        let into = ((1.0 - eased) * width).round() as i32;
        self.compose(place, &[(from, out), (to, into)], palette, cfg);
    }

    /// 把一到两页内容画进同一张画布，`dx` 是每页的横向偏移（动画用）。
    fn compose(
        &mut self,
        place: Placement,
        pages: &[(&Layout, i32)],
        palette: &BarTheme,
        cfg: &BarConfig,
    ) {
        let (width, height) = (place.width.max(1), place.height.max(1));
        let stale = self
            .canvas
            .as_ref()
            .is_none_or(|canvas| canvas.width != width || canvas.height != height);
        if stale {
            self.canvas = Canvas::new(width, height);
            self.mask = Canvas::new(width, height);
        }

        let (regular, strong) = (self.font, self.strong);
        let line = self.line_height;
        let pad = scale(PAD_X, self.dpi);
        let gap_piece = scale(GAP_PIECE, self.dpi);
        let gap_column = scale(GAP_COLUMN, self.dpi);
        let plate_pad = scale(PLATE_PAD_Y, self.dpi);
        let radius = scale(PLATE_RADIUS, self.dpi) as f32;
        let hwnd = self.hwnd;
        let layout_height = pages.first().map_or(height, |(layout, _)| layout.height);

        let (canvas, mask) = match (&mut self.canvas, &mut self.mask) {
            (Some(canvas), Some(mask)) => (canvas, mask),
            _ => return,
        };
        canvas.fill(TRANSPARENT_HIT);
        // 滑动的每一帧旧文字位置都不一样，遮罩不清会拖出残影。
        mask.fill(0);

        // mac 控制中心那种圆角底板：既是装饰，也保证文字在任何壁纸上都读得清。
        if cfg.backdrop {
            let inset = ((height - layout_height) / 2 - plate_pad).max(0) as f32;
            let plate = Rect::new(0, 0, width, height).inset(0.5, inset.max(0.5));
            paint::fill_round_rect(canvas, plate, radius, palette.plate, palette.plate_alpha);
            paint::stroke_round_rect(
                canvas,
                plate,
                radius,
                1.0,
                palette.plate_border,
                palette.plate_border_alpha,
            );
        }

        let Some(mut text) = Text::new(canvas, mask) else {
            return;
        };
        for &(layout, dx) in pages {
            let top = ((height - layout.height) / 2).max(0);
            let mut x = pad + dx;
            for column in &layout.columns {
                for (order, cell) in column.cells.iter().enumerate() {
                    let y = top + order as i32 * (line + layout.row_gap);
                    let mut slot_x = x;
                    for (piece, slot) in cell.pieces.iter().zip(&column.slots) {
                        let at = if piece.right {
                            slot_x + slot - piece.width
                        } else {
                            slot_x
                        };
                        text.font(if piece.bold { strong } else { regular }, line);
                        text.draw(at, y, &piece.text, piece.width, piece.color, 255);
                        slot_x += slot + gap_piece;
                    }
                }
                x += column.width + gap_column;
            }
        }

        let size = SIZE {
            cx: width,
            cy: height,
        };
        let origin = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = unsafe {
            UpdateLayeredWindow(
                hwnd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
                canvas.dc,
                &origin,
                0,
                &blend,
                ULW_ALPHA,
            )
        };
        if ok == 0 {
            debug!("UpdateLayeredWindow 失败");
        }
    }

    /// 定时维护：explorer 重启后重贴、任务栏尺寸变了重排、被兄弟窗口盖住时抬回来。
    pub fn sync(&mut self, cfg: &BarConfig, snapshot: &Snapshot, status: Option<&str>) {
        if self.hwnd.is_null() {
            return;
        }
        let taskbar = find_taskbar();
        let detached = self.embedded && unsafe { GetParent(self.hwnd) } != taskbar;
        if cfg.embed && (!self.embedded || detached) {
            self.attach(true);
        } else if !cfg.embed && self.embedded {
            self.attach(false);
        }

        self.render(cfg, snapshot, status);

        unsafe {
            if self.embedded && !taskbar.is_null() {
                // GW_CHILD 返回 z 序最前的子窗口，只在真被压下去时才抬。
                if GetWindow(taskbar, GW_CHILD) != self.hwnd {
                    SetWindowPos(
                        self.hwnd,
                        HWND_TOP,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            } else if !self.embedded {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }
}

/// 丢掉 `Bar` 就等于关掉条子，省得每个分支都记着手动清理。
impl Drop for Bar {
    fn drop(&mut self) {
        self.destroy();
    }
}

pub fn register() {
    unsafe {
        let name = wide(CLASS);
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(wndproc);
        class.hInstance = w32::instance();
        class.lpszClassName = name.as_ptr();
        class.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_HAND);
        RegisterClassW(&class);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCREATE => super::adopt_state(hwnd, lparam),
            // 左键开行情台、中键立即刷新、右键菜单。
            WM_LBUTTONUP => {
                super::with_ui(hwnd, |ui| ui.toggle_board());
                return 0;
            }
            WM_MBUTTONUP => {
                super::with_ui(hwnd, |ui| ui.send(crate::app::Command::Refresh));
                return 0;
            }
            WM_RBUTTONUP => {
                super::popup_menu_for(hwnd);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

pub fn find_taskbar() -> HWND {
    unsafe { FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null()) }
}

/// 通知区域在任务栏客户区里的起点：横向取左边，纵向取上边。
fn tray_anchor(taskbar: HWND, horizontal: bool) -> Option<i32> {
    let tray = unsafe {
        FindWindowExW(
            taskbar,
            std::ptr::null_mut(),
            wide("TrayNotifyWnd").as_ptr(),
            std::ptr::null(),
        )
    };
    if tray.is_null() {
        return None;
    }
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetWindowRect(tray, &mut rect) } == 0 {
        return None;
    }
    let mut points = [
        POINT {
            x: rect.left,
            y: rect.top,
        },
        POINT {
            x: rect.right,
            y: rect.bottom,
        },
    ];
    // 源窗口传空 = 输入是屏幕坐标。
    unsafe { MapWindowPoints(std::ptr::null_mut(), taskbar, points.as_mut_ptr(), 2) };
    Some(if horizontal { points[0].x } else { points[0].y })
}

fn signature(place: &Placement, layout: &Layout, palette: &BarTheme, backdrop: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (place.x, place.y, place.width, place.height).hash(&mut hasher);
    (palette.text, palette.plate, palette.plate_alpha, backdrop).hash(&mut hasher);
    (layout.width, layout.height, layout.hidden, layout.row_gap).hash(&mut hasher);
    (layout.page, layout.pages).hash(&mut hasher);
    for column in &layout.columns {
        (column.width, &column.slots).hash(&mut hasher);
        for cell in &column.cells {
            for piece in &cell.pieces {
                (&piece.text, piece.color, piece.width, piece.right).hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::fit_rows;

    #[test]
    fn squeezes_row_gap_to_reach_the_wanted_rows() {
        // 48px 高的任务栏、15px 的行高：标准行距 2 只排得下两行，
        // 收到 1 就正好三行——「行数改成 3 没反应」就是这么来的。
        assert_eq!(fit_rows(48, 15, 3, 2), (3, 1));
        // 行数放得下时保留标准行距。
        assert_eq!(fit_rows(48, 15, 2, 2), (2, 2));
        // 行距挤到 0 也放不下就老实少排一行。
        assert_eq!(fit_rows(30, 15, 3, 2), (2, 0));
        // 再矮也要留一行。
        assert_eq!(fit_rows(4, 15, 2, 2), (1, 2));
    }
}
