//! 全部设置：左边一列分节，右边是那一节的内容。数字能直接填，旁边的预设点一下
//! 就生效。
//!
//! 只有输入框是系统 EDIT（图的是光标和输入法），其余——分节标签、预设药丸、分组
//! 那几个小按钮、底下两个按钮、关闭红点——都是画出来的。画和点共用 `sheet()` 那
//! 一份几何，位置不会两头算歪。
//!
//! 上一版是一张定死高度的表，每行的 Y 都写成常量，「分组管理」这种行数不定的东西
//! 根本排不进去。现在正文是一列流式排下来的行：每行多高由里面最高的那件东西决定，
//! 一节一节地换，谁也不挤谁。
//!
//! 行情条外观之外的那些项（刷新、行情台、图表、分组）不在 `[bar]` 里，点下去各走
//! 各的命令，见 `Ui::tune` 和 `Ui::apply_settings`。

use tracing::warn;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::{EM_SETSEL, WM_MOUSELEAVE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::config::{BarConfig, ChartConfig, WindowConfig};
use crate::market::Period;

use super::Tweak;
use super::chart;
use super::paint::{self, Rect, Text};
use super::theme::Theme;
use super::w32::{
    self, Canvas, colorref, create_font, dpi_for, point_of, scale, text_width, utf16, wide,
    window_text, work_area,
};

pub const CLASS: &str = "StockBarSettings";

// 版面尺寸，单位是 96 DPI 下的像素。
const PAD: i32 = 18;
const WIDTH: i32 = 600;
const HEIGHT: i32 = 490;
const TITLE_H: i32 = 44;
/// 左边那列分节标签：多宽、每颗多高、彼此隔多远，以及它和正文之间的空档。
const SIDE_W: i32 = 96;
const SIDE_H: i32 = 30;
const SIDE_GAP: i32 = 4;
const GAP: i32 = 16;
/// 行标签那一栏。
const LABEL_W: i32 = 66;
const FIELD_H: i32 = 26;
/// 行与行之间。
const ROW_GAP: i32 = 8;
const CHIP_H: i32 = 24;
const CHIP_GAP: i32 = 6;
const CHIP_PAD: i32 = 10;
/// 分组那一节里一行多高。
const GROUP_H: i32 = 30;
const DOT: i32 = 12;
const DOT_RIGHT: i32 = 15;
const RADIUS: i32 = 8;
const ACTION_H: i32 = 30;

// 和行情台一样：没有系统标题栏，关闭是右上角那颗红点。
const STYLE: u32 = WS_POPUP | WS_SYSMENU | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;

/// 字体 + 行高。
type Face = (HFONT, i32);

/// 左边那列分节。一节一屏，正文只画当前这一节。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Bar,
    Refresh,
    Board,
    Chart,
    Groups,
}

impl Section {
    const ALL: [Section; 5] = [
        Section::Bar,
        Section::Refresh,
        Section::Board,
        Section::Chart,
        Section::Groups,
    ];

    fn label(self) -> &'static str {
        match self {
            Section::Bar => "行情条",
            Section::Refresh => "刷新",
            Section::Board => "行情台",
            Section::Chart => "图表",
            Section::Groups => "分组",
        }
    }
    /// 每节顶上那句说明。
    fn note(self) -> &'static str {
        match self {
            Section::Bar => "贴在任务栏上那条，顺带管托盘图标。数字填完按「应用」",
            Section::Refresh => "沪深的一级行情本身 3 秒一笔，填 1~2 秒只是不漏掉任何一笔",
            Section::Board => "宽高填完按「应用」；拖动和缩放会自己记住，不用来这儿",
            Section::Chart => "均线写成「5,10,20」，去重升序，最多 4 条",
            Section::Groups => "这里的顺序就是行情台左栏标签条的顺序",
        }
    }
}

/// 输入框。判别式就是它在 `FIELDS` 和 `edits` 里的下标，也是控件 id 的偏移。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    FontSize = 0,
    Rows,
    Columns,
    MaxWidth,
    OffsetX,
    Interval,
    BoardWidth,
    BoardHeight,
    Ma,
    Candles,
    GroupName,
}

/// 顺序必须和 `Field` 的判别式一致。
const FIELDS: [Field; 11] = [
    Field::FontSize,
    Field::Rows,
    Field::Columns,
    Field::MaxWidth,
    Field::OffsetX,
    Field::Interval,
    Field::BoardWidth,
    Field::BoardHeight,
    Field::Ma,
    Field::Candles,
    Field::GroupName,
];

/// 输入框的控件 id 从这儿往后排。
const ID_BASE: usize = 2001;
impl Field {
    fn index(self) -> usize {
        self as usize
    }

    fn id(self) -> usize {
        ID_BASE + self as usize
    }

    /// 这个框要多宽（96 DPI 下的像素）：均线得写下「5,10,20,60」，分组名更长。
    fn width(self) -> i32 {
        match self {
            Field::Ma => 104,
            Field::GroupName => 150,
            _ => 56,
        }
    }
}

/// 能点的东西。`Tweak` 直接带着「点了要改成什么」。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Close,
    Reset,
    Apply,
    Chip(Tweak),
    /// 左边那列，切到某一节。
    Pick(Section),
    /// 行情台回到默认大小和位置。
    BoardHome,
    /// 分组：新建（正在改名时是「保存」）、放弃改名、改第几个、删第几个、
    /// 把第几个挪一格。
    GroupCommit,
    GroupCancel,
    GroupRename(usize),
    GroupRemove(usize),
    GroupMove(usize, i32),
}

/// 一颗药丸：预设、开关、分组行右边那几个小按钮都是它。
struct Chip {
    label: String,
    rect: Rect,
    hit: Hit,
    /// 点不动的（比如第一个组的「上移」）只画个灰字。
    enabled: bool,
}
/// 正文里的一行：标签 + 可选输入框 + 一排药丸。
struct Line {
    label: &'static str,
    /// 整行占的地方。药丸换了行它就变高。
    rect: Rect,
    edit: Option<(Field, Rect)>,
    chips: Vec<Chip>,
}

/// 分组那一节里的一行：组名在左，四个小按钮靠右。
struct GroupRow {
    name: String,
    rect: Rect,
    buttons: Vec<Chip>,
}

/// 正文那一列的游标：一行一行往下摆。
struct Flow {
    left: i32,
    right: i32,
    y: i32,
}

/// 画这张表、做命中测试都要知道的一整套当前取值，外加行情条上一帧真正排出来的
/// 样子（用来解释「为什么写了 4 列只出来 2 列」）。
pub struct Live {
    pub bar: BarConfig,
    pub interval_secs: u64,
    pub slow_when_closed: bool,
    pub tray: bool,
    /// 行情台置顶。
    pub topmost: bool,
    /// 行情台默认周期。
    pub period: Period,
    pub chart: ChartConfig,
    /// 行情台的位置和大小。
    pub board: WindowConfig,
    /// 分组顺序，和行情台的标签条一致。
    pub groups: Vec<String>,
    pub grid: (u32, u32),
    pub bar_width: u32,
}

/// 从输入框里读回来的一整套数值。
pub struct Parsed {
    pub bar: BarConfig,
    pub interval_secs: u64,
    pub chart: ChartConfig,
    pub board: WindowConfig,
}
/// 整张表的几何。
struct Sheet {
    /// 左边那列分节标签。
    tabs: Vec<(Rect, Section)>,
    /// 正文顶上那句说明写在哪儿。
    note: (i32, i32),
    lines: Vec<Line>,
    /// 分组那一节画得出的那几行。
    groups: Vec<GroupRow>,
    /// 分组一个都排不出来时，那句话写在哪儿。
    empty: (i32, i32),
    /// 这一屏排不下的分组个数。
    hidden: usize,
    /// 提示行。
    hint: i32,
    close: Rect,
    reset: Rect,
    apply: Rect,
}

pub struct Window {
    hwnd: HWND,
    dpi: u32,
    body: Face,
    small: Face,
    strong: Face,
    /// 只用来量字。
    probe: Canvas,
    canvas: Option<Canvas>,
    mask: Option<Canvas>,
    /// 输入框底色刷，深浅换了才重建。
    brush: Option<(bool, HBRUSH)>,
    /// 顺序和 `FIELDS` 一致。
    edits: Vec<HWND>,
    /// 鼠标正压着的热区，只影响高亮。
    hover: Option<Hit>,
    /// 正在看哪一节。
    section: Section,
    /// 正在给哪个组改名（`None` = 那个框是用来新建的）。
    renaming: Option<String>,
    /// 分组列表滚过去了几行。
    scroll: usize,
    positioned: bool,
}
impl Default for Window {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            dpi: w32::BASE_DPI,
            body: (std::ptr::null_mut(), 16),
            small: (std::ptr::null_mut(), 14),
            strong: (std::ptr::null_mut(), 16),
            probe: Canvas::new(1, 1).expect("离屏画布创建失败"),
            canvas: None,
            mask: None,
            brush: None,
            edits: Vec::new(),
            hover: None,
            section: Section::Bar,
            renaming: None,
            scroll: 0,
            positioned: false,
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.destroy();
    }
}

impl Window {
    pub fn created(&self) -> bool {
        !self.hwnd.is_null()
    }

    pub fn visible(&self) -> bool {
        self.created() && unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    pub fn destroy(&mut self) {
        if self.created() {
            unsafe { DestroyWindow(self.hwnd) };
            self.hwnd = std::ptr::null_mut();
        }
        for face in [self.body, self.small, self.strong] {
            if !face.0.is_null() {
                unsafe { DeleteObject(face.0 as HGDIOBJ) };
            }
        }
        self.body.0 = std::ptr::null_mut();
        self.small.0 = std::ptr::null_mut();
        self.strong.0 = std::ptr::null_mut();
        if let Some((_, brush)) = self.brush.take() {
            unsafe { DeleteObject(brush as HGDIOBJ) };
        }
    }
    pub fn hide(&self) {
        if self.created() {
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    /// 外面改了什么（比如从行情台那边翻了置顶），让这张表重画一遍。
    pub fn repaint(&self) {
        if self.created() {
            unsafe { InvalidateRect(self.hwnd, std::ptr::null(), 0) };
        }
    }

    /// 配色换了：系统边框跟着换，整张表重画。
    pub fn restyle(&self, dark: bool) {
        if !self.created() {
            return;
        }
        w32::polish_window(self.hwnd, dark, Theme::of(dark).window);
        self.repaint();
    }

    fn face(&self, size: i32, weight: u32) -> Face {
        let font = create_font(scale(size, self.dpi), weight);
        unsafe { SelectObject(self.probe.dc, font as HGDIOBJ) };
        (font, w32::line_height(self.probe.dc))
    }

    fn edit(&self, field: Field) -> Option<HWND> {
        self.edits
            .get(field.index())
            .copied()
            .filter(|hwnd| !hwnd.is_null())
    }

    /// 打开（或切到）设置窗口。`live` 用来填输入框的初值。
    pub fn open(&mut self, state: *mut super::UiCell, live: &Live, dark: bool) {
        if !self.create(state, dark) {
            return;
        }
        w32::polish_window(self.hwnd, dark, Theme::of(dark).window);
        self.scroll = 0;
        self.clear_group_name();
        self.fill(live, true);
        self.place_fields(live);
        if !self.positioned {
            self.center();
            self.positioned = true;
        }
        unsafe {
            ShowWindow(self.hwnd, SW_SHOW);
            SetForegroundWindow(self.hwnd);
            InvalidateRect(self.hwnd, std::ptr::null(), 1);
        }
    }
    fn create(&mut self, state: *mut super::UiCell, dark: bool) -> bool {
        if self.created() {
            return true;
        }
        let hwnd = unsafe {
            CreateWindowExW(
                EX_STYLE,
                wide(CLASS).as_ptr(),
                wide("StockBar · 设置").as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                scale(WIDTH, w32::BASE_DPI),
                scale(HEIGHT, w32::BASE_DPI),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                w32::instance(),
                state.cast(),
            )
        };
        if hwnd.is_null() {
            warn!("创建设置窗口失败");
            return false;
        }
        self.hwnd = hwnd;
        self.dpi = dpi_for(hwnd);
        self.body = self.face(13, FW_NORMAL);
        self.small = self.face(11, FW_NORMAL);
        self.strong = self.face(13, FW_SEMIBOLD);
        w32::polish_window(hwnd, dark, Theme::of(dark).window);
        self.build_controls();
        true
    }

    /// 那一排输入框。外面那圈圆角是画的，所以控件本身不要边框；位置归
    /// `place_fields` 管，不在这一节的那几个直接藏起来。
    fn build_controls(&mut self) {
        for field in FIELDS {
            // 数字居中好看；均线和组名是一串字，居中反而找不到光标在哪。
            let align = if matches!(field, Field::Ma | Field::GroupName) {
                0
            } else {
                ES_CENTER as u32
            };
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    wide("EDIT").as_ptr(),
                    wide("").as_ptr(),
                    WS_CHILD | WS_TABSTOP | align | ES_AUTOHSCROLL as u32,
                    0,
                    0,
                    0,
                    0,
                    self.hwnd,
                    field.id() as *mut std::ffi::c_void,
                    w32::instance(),
                    std::ptr::null_mut(),
                )
            };
            if hwnd.is_null() {
                warn!("创建设置窗口的输入框失败");
            } else {
                unsafe {
                    SendMessageW(hwnd, WM_SETFONT, self.body.0 as WPARAM, 1);
                    // 回车 / Esc / Tab 得自己接过来，EDIT 默认会响系统提示音。
                    SetWindowSubclass(hwnd, Some(field_proc), field.index(), 0);
                }
            }
            self.edits.push(hwnd);
        }
    }

    /// 摆在工作区中间偏上，别压住任务栏上的行情条。
    fn center(&self) {
        let dip = |value: i32| scale(value, self.dpi);
        let work = work_area(self.hwnd);
        let (width, height) = (dip(WIDTH), dip(HEIGHT));
        let x = work.left + (work.right - work.left - width) / 2;
        let y = work.top + ((work.bottom - work.top - height) / 3).max(0);
        unsafe { SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, width, height, SWP_NOACTIVATE) };
    }
    /// 输入框跟着当前那一节走：这一节里的摆到位，别的节全藏起来。
    fn place_fields(&self, live: &Live) {
        let sheet = self.sheet(live);
        let inset = scale(5, self.dpi);
        let mut shown = [false; FIELDS.len()];
        for line in &sheet.lines {
            let Some((field, rect)) = line.edit else {
                continue;
            };
            let Some(edit) = self.edit(field) else {
                continue;
            };
            place(
                edit,
                rect.left as i32 + inset,
                rect.top as i32 + inset,
                rect.width() as i32 - 2 * inset,
                rect.height() as i32 - 2 * inset,
            );
            shown[field.index()] = true;
            unsafe { ShowWindow(edit, SW_SHOW) };
        }
        for field in FIELDS.into_iter().filter(|field| !shown[field.index()]) {
            if let Some(edit) = self.edit(field) {
                unsafe { ShowWindow(edit, SW_HIDE) };
            }
        }
    }

    /// 正在看的是不是分组那一节。那一节的回车归「保存这个组」，不是「应用」。
    pub fn in_groups(&self) -> bool {
        self.section == Section::Groups
    }

    /// 切到某一节。
    pub fn show_section(&mut self, section: Section, live: &Live) {
        if self.section == section {
            return;
        }
        self.section = section;
        self.scroll = 0;
        self.place_fields(live);
        self.repaint();
    }

    /// 分组列表滚一段。只有分组那一节有得滚。
    fn scroll_groups(&mut self, step: i32, live: &Live) {
        if self.section != Section::Groups || step == 0 {
            return;
        }
        // 最后一个组总留在列表里，不然滚过头就是一片空白。
        let last = live.groups.len().saturating_sub(1);
        let wanted = (self.scroll as i32 + step).clamp(0, last as i32) as usize;
        if wanted != self.scroll {
            self.scroll = wanted;
            self.repaint();
        }
    }
    /// 把配置里的数字写回输入框。`force` 之外的场合不动正在打字的那个。
    ///
    /// 分组名那个框不在这儿填：它是用户自己在打字，只有提交和放弃时才清。
    pub fn fill(&mut self, live: &Live, force: bool) {
        if !self.created() || (!force && !self.visible()) {
            return;
        }
        // 组被删光之后 scroll 可能还停在很后面。
        self.scroll = self.scroll.min(live.groups.len().saturating_sub(1));
        let focus = unsafe { GetFocus() };
        let ma: Vec<String> = live.chart.ma.iter().map(u32::to_string).collect();
        let values = [
            (Field::FontSize, live.bar.font_size.to_string()),
            (Field::Rows, live.bar.rows.to_string()),
            (Field::Columns, live.bar.columns.to_string()),
            (Field::MaxWidth, live.bar.max_width.to_string()),
            (Field::OffsetX, live.bar.offset_x.to_string()),
            (Field::Interval, live.interval_secs.to_string()),
            (Field::BoardWidth, live.board.width.to_string()),
            (Field::BoardHeight, live.board.height.to_string()),
            (Field::Ma, ma.join(",")),
            (Field::Candles, live.chart.candles.to_string()),
        ];
        for (field, value) in values {
            let Some(edit) = self.edit(field) else {
                continue;
            };
            // 正在打字的那个别动，否则光标会跳回行首。
            if (!force && edit == focus) || window_text(edit) == value {
                continue;
            }
            unsafe { SetWindowTextW(edit, wide(&value).as_ptr()) };
        }
        unsafe { InvalidateRect(self.hwnd, std::ptr::null(), 0) };
    }

    /// 开始给某个组改名：名字填进那个框、光标全选，主按钮变成「保存」。
    pub fn start_rename(&mut self, name: &str) {
        self.renaming = Some(name.to_string());
        if let Some(edit) = self.edit(Field::GroupName) {
            unsafe {
                SetWindowTextW(edit, wide(name).as_ptr());
                SetFocus(edit);
                // 全选：直接打字就顶掉旧名字。
                SendMessageW(edit, EM_SETSEL, 0, -1);
            }
        }
        self.repaint();
    }
    /// 放弃改名。返回 true 表示确实在改名（Esc 要据此决定是不是收窗口）。
    pub fn cancel_rename(&mut self) -> bool {
        if self.renaming.is_none() {
            return false;
        }
        self.clear_group_name();
        true
    }

    /// 正在改的是哪个组（`None` = 新建），以及那个框里现在写着什么。
    pub fn pending_group(&self) -> (Option<String>, String) {
        let name = self
            .edit(Field::GroupName)
            .map(window_text)
            .unwrap_or_default();
        (self.renaming.clone(), name.trim().to_string())
    }

    /// 把分组名那个框清回「新建」的样子。
    pub fn clear_group_name(&mut self) {
        self.renaming = None;
        if let Some(edit) = self.edit(Field::GroupName) {
            unsafe { SetWindowTextW(edit, wide("").as_ptr()) };
        }
        self.repaint();
    }

    /// 把输入框里的内容读回来。空的或看不懂的保留原值，越界的交给业务侧的
    /// `normalize` 去夹。
    pub fn parsed(&self, live: &Live) -> Parsed {
        let value = |field: Field| -> Option<i64> {
            let text = window_text(self.edit(field)?);
            text.trim()
                .replace('＋', "+")
                .replace('－', "-")
                .parse()
                .ok()
        };
        let mut bar = live.bar.clone();
        if let Some(size) = value(Field::FontSize) {
            bar.font_size = size.clamp(0, 200) as u32;
        }
        if let Some(rows) = value(Field::Rows) {
            bar.rows = rows.clamp(0, 9) as u32;
        }
        if let Some(columns) = value(Field::Columns) {
            bar.columns = columns.clamp(0, 99) as u32;
        }
        if let Some(width) = value(Field::MaxWidth) {
            bar.max_width = width.clamp(0, 4000) as u32;
        }
        if let Some(offset) = value(Field::OffsetX) {
            bar.offset_x = offset.clamp(-4000, 4000) as i32;
        }
        let mut board = live.board.clone();
        if let Some(width) = value(Field::BoardWidth) {
            board.width = width.clamp(0, 4000) as u32;
        }
        if let Some(height) = value(Field::BoardHeight) {
            board.height = height.clamp(0, 3000) as u32;
        }
        // 行情台的几何存了不推快照（拖窗口时不该被打断），所以这里先自己夹好，
        // 免得表里显示的和配置里存的是两个数。
        board.normalize();

        let mut chart = live.chart.clone();
        if let Some(text) = self.edit(Field::Ma).map(window_text)
            && let Some(list) = periods(&text)
        {
            chart.ma = list;
        }
        if let Some(count) = value(Field::Candles) {
            chart.candles = count.clamp(0, 1000) as u32;
        }
        chart.normalize();

        Parsed {
            bar,
            // 间隔的上下限和业务侧一致，0 秒会把自己刷死。
            interval_secs: value(Field::Interval)
                .map(|secs| secs.clamp(1, 3600) as u64)
                .unwrap_or(live.interval_secs),
            chart,
            board,
        }
    }
}
// 版面：一节的内容一行一行流下来，画和点都只看这一份。
impl Window {
    fn measure(&self, content: &str, face: Face) -> i32 {
        if content.is_empty() {
            return 0;
        }
        unsafe { SelectObject(self.probe.dc, face.0 as HGDIOBJ) };
        text_width(self.probe.dc, &utf16(content))
    }

    /// 一排药丸，宽度各按自己的文字算；一行排不下就换到下一行。
    ///
    /// 会换行这件事不是摆设：药丸的宽度按字算，字体或 DPI 一换就可能多出十几像素，
    /// 「默认周期」那六颗正好卡在边上。
    fn chips(
        &self,
        left: i32,
        top: i32,
        right: i32,
        items: Vec<(String, Hit)>,
    ) -> (Vec<Chip>, i32) {
        let dip = |value: i32| scale(value, self.dpi);
        let (mut x, mut y) = (left, top);
        let mut chips = Vec::with_capacity(items.len());
        for (label, hit) in items {
            let width = self.measure(&label, self.body) + 2 * dip(CHIP_PAD);
            if x > left && x + width > right {
                x = left;
                y += dip(CHIP_H) + dip(CHIP_GAP);
            }
            chips.push(Chip {
                rect: Rect::new(x, y, width, dip(CHIP_H)),
                label,
                hit,
                enabled: true,
            });
            x += width + dip(CHIP_GAP);
        }
        let bottom = if chips.is_empty() {
            top
        } else {
            y + dip(CHIP_H)
        };
        (chips, bottom)
    }

    /// 摆一行：标签在最左，输入框跟着，药丸排在后面。
    fn line(
        &self,
        flow: &mut Flow,
        label: &'static str,
        edit: Option<Field>,
        items: Vec<(String, Hit)>,
    ) -> Line {
        let dip = |value: i32| scale(value, self.dpi);
        let field_h = dip(FIELD_H);
        let top = flow.y;
        let mut x = flow.left + dip(LABEL_W);
        let edit = edit.map(|field| {
            let rect = Rect::new(x, top, dip(field.width()), field_h);
            x += dip(field.width()) + dip(12);
            (field, rect)
        });
        // 药丸和输入框对齐居中。
        let (chips, bottom) = self.chips(x, top + (field_h - dip(CHIP_H)) / 2, flow.right, items);
        let height = (bottom - top).max(field_h);
        flow.y = top + height + dip(ROW_GAP);
        Line {
            label,
            rect: Rect::new(flow.left, top, flow.right - flow.left, height),
            edit,
            chips,
        }
    }
    /// 行情条那一节：行列数、字号、宽度、偏移、主题、显示什么，加上两个总开关。
    fn bar_lines(&self, flow: &mut Flow) -> Vec<Line> {
        let widths = [0u32, 480, 640, 960]
            .iter()
            .map(|width| {
                let label = if *width == 0 {
                    "自动".to_string()
                } else {
                    width.to_string()
                };
                (label, Hit::Chip(Tweak::MaxWidth(*width)))
            })
            .collect();
        let offsets = [-40i32, -20, 0, 20]
            .iter()
            .map(|offset| (offset.to_string(), Hit::Chip(Tweak::Offset(*offset))))
            .collect();
        let themes = vec![
            ("自动".to_string(), Hit::Chip(Tweak::Theme("auto"))),
            ("浅色".to_string(), Hit::Chip(Tweak::Theme("light"))),
            ("深色".to_string(), Hit::Chip(Tweak::Theme("dark"))),
        ];
        vec![
            self.line(
                flow,
                "字号",
                Some(Field::FontSize),
                numbers(&[10, 11, 12, 13, 14], Tweak::FontSize),
            ),
            self.line(
                flow,
                "行数",
                Some(Field::Rows),
                numbers(&[1, 2, 3], Tweak::Rows),
            ),
            self.line(
                flow,
                "列数",
                Some(Field::Columns),
                numbers(&[1, 2, 3, 4, 5, 6], Tweak::Columns),
            ),
            self.line(flow, "轮播秒", None, {
                let mut items = Vec::new();
                for secs in [2u32, 3, 5, 10] {
                    items.push((format!("{secs} 秒"), Hit::Chip(Tweak::ScrollSecs(secs))));
                }
                items
            }),
            self.line(
                flow,
                "滚动速度",
                None,
                vec![
                    ("关闭".to_string(), Hit::Chip(Tweak::ScrollMs(0))),
                    ("快".to_string(), Hit::Chip(Tweak::ScrollMs(120))),
                    ("中".to_string(), Hit::Chip(Tweak::ScrollMs(220))),
                    ("慢".to_string(), Hit::Chip(Tweak::ScrollMs(360))),
                ],
            ),
            self.line(flow, "最大宽度", Some(Field::MaxWidth), widths),
            self.line(flow, "水平偏移", Some(Field::OffsetX), offsets),
            self.line(flow, "主题", None, themes),
            self.line(
                flow,
                "显示",
                None,
                switches(&[
                    ("价格", Tweak::ShowPrice),
                    ("涨跌额", Tweak::ShowChange),
                    ("涨跌幅", Tweak::ShowPct),
                    ("圆角底板", Tweak::Backdrop),
                ]),
            ),
            self.line(
                flow,
                "开关",
                None,
                switches(&[
                    ("开启", Tweak::Enabled),
                    ("贴进任务栏", Tweak::Embed),
                    ("自动滚动", Tweak::Scroll),
                    ("托盘图标", Tweak::Tray),
                ]),
            ),
        ]
    }
    /// 刷新那一节。
    fn refresh_lines(&self, flow: &mut Flow) -> Vec<Line> {
        let intervals = [1u64, 3, 5, 10, 30, 60]
            .iter()
            .map(|secs| (secs.to_string(), Hit::Chip(Tweak::Interval(*secs))))
            .collect();
        vec![
            self.line(flow, "间隔秒", Some(Field::Interval), intervals),
            self.line(
                flow,
                "闭市",
                None,
                switches(&[("非交易时段 60 秒一刷", Tweak::SlowWhenClosed)]),
            ),
        ]
    }

    /// 行情台那一节：窗口多大、摆在哪、置顶、默认周期。
    fn board_lines(&self, flow: &mut Flow) -> Vec<Line> {
        let periods = Period::ALL
            .iter()
            .map(|period| {
                (
                    period.label().to_string(),
                    Hit::Chip(Tweak::Period(*period)),
                )
            })
            .collect();
        vec![
            self.line(flow, "窗口宽", Some(Field::BoardWidth), Vec::new()),
            self.line(flow, "窗口高", Some(Field::BoardHeight), Vec::new()),
            self.line(
                flow,
                "位置",
                None,
                vec![("回到默认位置".to_string(), Hit::BoardHome)],
            ),
            self.line(
                flow,
                "置顶",
                None,
                switches(&[("压在别的窗口上面", Tweak::Topmost)]),
            ),
            self.line(flow, "默认周期", None, periods),
        ]
    }
    /// 图表那一节：均线和一屏根数。两个都得填字，旁边给几套常用的。
    fn chart_lines(&self, flow: &mut Flow) -> Vec<Line> {
        let mas = ["5,10,20", "5,10,20,60", "10,30", ""]
            .iter()
            .map(|list| {
                let label = if list.is_empty() {
                    "不画".to_string()
                } else {
                    (*list).to_string()
                };
                (label, Hit::Chip(Tweak::Ma(list)))
            })
            .collect();
        let counts = [0u32, 60, 120, 250]
            .iter()
            .map(|count| {
                let label = if *count == 0 {
                    "自动".to_string()
                } else {
                    count.to_string()
                };
                (label, Hit::Chip(Tweak::Candles(*count)))
            })
            .collect();
        vec![
            self.line(flow, "均线", Some(Field::Ma), mas),
            self.line(flow, "一屏根数", Some(Field::Candles), counts),
        ]
    }

    /// 分组那一节的正文：上面一行是新建 / 改名，下面是现有的组。
    fn group_lines(&self, flow: &mut Flow) -> Vec<Line> {
        let renaming = self.renaming.is_some();
        let mut chips = vec![(
            if renaming { "保存" } else { "新建" }.to_string(),
            Hit::GroupCommit,
        )];
        if renaming {
            chips.push(("取消".to_string(), Hit::GroupCancel));
        }
        vec![self.line(
            flow,
            if renaming { "改名" } else { "新建" },
            Some(Field::GroupName),
            chips,
        )]
    }
    /// 现有的分组，一行一个：名字在左，上移 / 下移 / 改名 / 删除靠右。
    ///
    /// 排不下的留给滚轮，返回还剩几个没画出来——那句「还有 N 个」得照它写。
    fn group_rows(&self, flow: &mut Flow, live: &Live, bottom: i32) -> (Vec<GroupRow>, usize) {
        let dip = |value: i32| scale(value, self.dpi);
        let row_h = dip(GROUP_H);
        let mut rows = Vec::new();
        let mut shown = 0usize;
        for (index, name) in live.groups.iter().enumerate().skip(self.scroll) {
            if flow.y + row_h > bottom {
                break;
            }
            let rect = Rect::new(flow.left, flow.y, flow.right - flow.left, row_h);
            // 靠右排四颗，从最右边往左倒着摆，宽度各按自己的字算。
            let mut right = flow.right;
            let mut buttons = Vec::new();
            for (label, hit, enabled) in [
                ("删除", Hit::GroupRemove(index), true),
                ("改名", Hit::GroupRename(index), true),
                (
                    "下移",
                    Hit::GroupMove(index, 1),
                    index + 1 < live.groups.len(),
                ),
                ("上移", Hit::GroupMove(index, -1), index > 0),
            ] {
                let width = self.measure(label, self.small) + 2 * dip(CHIP_PAD);
                right -= width;
                buttons.push(Chip {
                    label: label.to_string(),
                    rect: Rect::new(
                        right,
                        flow.y + (row_h - dip(CHIP_H)) / 2,
                        width,
                        dip(CHIP_H),
                    ),
                    hit,
                    enabled,
                });
                right -= dip(CHIP_GAP);
            }
            rows.push(GroupRow {
                name: name.clone(),
                rect,
                buttons,
            });
            flow.y += row_h;
            shown += 1;
        }
        let hidden = live.groups.len().saturating_sub(self.scroll + shown);
        (rows, hidden)
    }
    /// 整张表的几何：左边一列分节，右边是这一节的正文，底下一句提示和两个按钮。
    /// 画和点都只看这一份，两头不会算歪。
    fn sheet(&self, live: &Live) -> Sheet {
        let dip = |value: i32| scale(value, self.dpi);
        let (width, height) = (dip(WIDTH), dip(HEIGHT));
        let (pad, top) = (dip(PAD), dip(TITLE_H));
        let dot = dip(DOT);
        let close = Rect::new(width - dip(DOT_RIGHT) - dot / 2, (top - dot) / 2, dot, dot);

        let tabs = Section::ALL
            .iter()
            .enumerate()
            .map(|(index, section)| {
                let y = top + index as i32 * (dip(SIDE_H) + dip(SIDE_GAP));
                (Rect::new(pad, y, dip(SIDE_W), dip(SIDE_H)), *section)
            })
            .collect();

        // 底下那一排：按钮贴着下沿，提示行压在它上面。
        let action_h = dip(ACTION_H);
        let actions_top = height - pad - action_h;
        let hint = actions_top - dip(6) - self.small.1;
        let button = |label: &str, right: i32| {
            let w = (self.measure(label, self.body) + 2 * dip(14)).max(dip(72));
            Rect::new(right - w, actions_top, w, action_h)
        };
        let apply = button("应用", width - pad);
        let reset = button("恢复默认外观", apply.left as i32 - dip(CHIP_GAP));

        let mut flow = Flow {
            left: pad + dip(SIDE_W) + dip(GAP),
            right: width - pad,
            y: top + self.small.1 + dip(12),
        };
        let note = (flow.left, top);
        let body_bottom = hint - dip(8);
        let mut groups = Vec::new();
        let mut hidden = 0;
        let lines = match self.section {
            Section::Bar => self.bar_lines(&mut flow),
            Section::Refresh => self.refresh_lines(&mut flow),
            Section::Board => self.board_lines(&mut flow),
            Section::Chart => self.chart_lines(&mut flow),
            Section::Groups => {
                let lines = self.group_lines(&mut flow);
                flow.y += dip(4);
                (groups, hidden) = self.group_rows(&mut flow, live, body_bottom);
                lines
            }
        };
        Sheet {
            tabs,
            note,
            lines,
            groups,
            empty: (flow.left, flow.y),
            hidden,
            hint,
            close,
            reset,
            apply,
        }
    }
}
// 画：形状一趟、文字一趟（`Text` 会独占画布，两趟不能混着来）。
impl Window {
    fn paint(&mut self, dc: HDC, palette: &Theme, live: &Live) {
        let dip = |value: i32| scale(value, self.dpi);
        let (width, height) = (dip(WIDTH), dip(HEIGHT));
        let stale = self
            .canvas
            .as_ref()
            .is_none_or(|canvas| canvas.width != width || canvas.height != height);
        if stale {
            self.canvas = Canvas::new(width, height);
            self.mask = Canvas::new(width, height);
        }
        let unit = self.dpi as f32 / w32::BASE_DPI as f32;
        let radius = dip(RADIUS) as f32;
        let sheet = self.sheet(live);
        let hover = self.hover;
        let section = self.section;
        let renaming = self.renaming.is_some();
        let hint = hint_of(&live.bar, live.grid, live.bar_width);
        let probe = self.probe.dc;
        let (body, small, strong) = (self.body, self.small, self.strong);
        let (canvas, mask) = match (&mut self.canvas, &mut self.mask) {
            (Some(canvas), Some(mask)) => (canvas, mask),
            _ => return,
        };

        canvas.fill(0xFF00_0000 | palette.window);
        paint::close_dot(
            canvas,
            sheet.close,
            palette.close,
            hover == Some(Hit::Close),
            unit,
        );

        // 左边那一列：当前这节填强调色，鼠标压着的填弱高亮。
        for (rect, tab) in &sheet.tabs {
            let fill = match (*tab == section, hover == Some(Hit::Pick(*tab))) {
                (true, _) => Some(palette.accent),
                (false, true) => Some(palette.hover),
                (false, false) => None,
            };
            if let Some(fill) = fill {
                paint::fill_round_rect(canvas, *rect, radius, fill, 255);
            }
        }
        // 正文：输入框外面那圈圆角是画的，药丸按「是不是当前值」上色。
        let field_radius = dip(RADIUS - 1).max(2) as f32;
        for line in &sheet.lines {
            if let Some((_, rect)) = line.edit {
                paint::fill_round_rect(canvas, rect, field_radius, palette.field, 255);
                paint::stroke_round_rect(canvas, rect, field_radius, 1.0, palette.border, 220);
            }
            for chip in &line.chips {
                let on = active(chip.hit, live, renaming);
                let fill = match (on, hover == Some(chip.hit)) {
                    (true, _) => Some(palette.accent),
                    (false, true) => Some(palette.hover),
                    (false, false) => None,
                };
                match fill {
                    Some(fill) => {
                        paint::fill_round_rect(canvas, chip.rect, field_radius, fill, 255)
                    }
                    None => paint::stroke_round_rect(
                        canvas,
                        chip.rect,
                        field_radius,
                        1.0,
                        palette.border,
                        200,
                    ),
                }
            }
        }

        // 分组：一行一张浅底卡片，右边四颗小按钮。
        for row in &sheet.groups {
            paint::fill_round_rect(
                canvas,
                row.rect.inset(0.0, unit),
                field_radius,
                palette.card,
                255,
            );
            for chip in &row.buttons {
                if chip.enabled && hover == Some(chip.hit) {
                    paint::fill_round_rect(canvas, chip.rect, field_radius, palette.hover, 255);
                }
            }
        }

        // 底下两个按钮。
        for (rect, hit) in [(sheet.reset, Hit::Reset), (sheet.apply, Hit::Apply)] {
            let hot = hover == Some(hit);
            let fill = if hit == Hit::Apply {
                palette.accent
            } else if hot {
                palette.hover
            } else {
                palette.card
            };
            paint::fill_round_rect(canvas, rect, radius, fill, if hot { 255 } else { 235 });
            if hit != Hit::Apply {
                paint::stroke_round_rect(canvas, rect, radius, 1.0, palette.border, 200);
            }
        }
        let Some(mut text) = Text::new(canvas, mask) else {
            return;
        };
        let dip_pad = dip(PAD);
        chart::draw_text(
            &mut text,
            probe,
            dip_pad,
            (dip(TITLE_H) - strong.1) / 2,
            "全部设置",
            strong,
            palette.text,
        );
        for (rect, tab) in &sheet.tabs {
            let ink = match (*tab == section, hover == Some(Hit::Pick(*tab))) {
                (true, _) => palette.on_accent,
                (false, true) => palette.text,
                (false, false) => palette.subtle,
            };
            chart::center_text(
                &mut text,
                probe,
                (rect.left + rect.right) / 2.0,
                rect.top as i32 + (rect.height() as i32 - body.1) / 2,
                tab.label(),
                body,
                ink,
            );
        }
        chart::draw_text(
            &mut text,
            probe,
            sheet.note.0,
            sheet.note.1,
            section.note(),
            small,
            palette.faint,
        );
        let field_h = dip(FIELD_H);
        for line in &sheet.lines {
            chart::draw_text(
                &mut text,
                probe,
                line.rect.left as i32,
                line.rect.top as i32 + (field_h - body.1) / 2,
                line.label,
                body,
                palette.subtle,
            );
            for chip in &line.chips {
                let ink = match (active(chip.hit, live, renaming), hover == Some(chip.hit)) {
                    (true, _) => palette.on_accent,
                    (false, true) => palette.text,
                    (false, false) => palette.subtle,
                };
                chart::center_text(
                    &mut text,
                    probe,
                    (chip.rect.left + chip.rect.right) / 2.0,
                    chip.rect.top as i32 + (chip.rect.height() as i32 - body.1) / 2,
                    &chip.label,
                    body,
                    ink,
                );
            }
        }
        for row in &sheet.groups {
            chart::draw_text(
                &mut text,
                probe,
                row.rect.left as i32 + dip(CHIP_PAD),
                row.rect.top as i32 + (row.rect.height() as i32 - body.1) / 2,
                &row.name,
                body,
                palette.text,
            );
            for chip in &row.buttons {
                let ink = match (chip.enabled, hover == Some(chip.hit)) {
                    (false, _) => palette.faint,
                    (true, true) => palette.text,
                    (true, false) => palette.subtle,
                };
                chart::center_text(
                    &mut text,
                    probe,
                    (chip.rect.left + chip.rect.right) / 2.0,
                    chip.rect.top as i32 + (chip.rect.height() as i32 - small.1) / 2,
                    &chip.label,
                    small,
                    ink,
                );
            }
        }
        // 分组一个都没有、或者这一屏没排完，都在正文末尾交代一句。
        if section == Section::Groups {
            let note = match (live.groups.is_empty(), sheet.hidden) {
                (true, _) => Some("还没有分组 · 上面填个名字按「新建」".to_string()),
                (false, 0) => None,
                (false, hidden) => Some(format!("还有 {hidden} 个 · 滚轮往下看")),
            };
            if let Some(note) = note {
                chart::draw_text(
                    &mut text,
                    probe,
                    sheet.empty.0,
                    sheet.empty.1 + dip(6),
                    &note,
                    small,
                    palette.faint,
                );
            }
        }

        chart::draw_text(
            &mut text,
            probe,
            dip_pad,
            sheet.hint,
            &hint,
            small,
            palette.faint,
        );
        for (rect, label, ink) in [
            (sheet.reset, "恢复默认外观", palette.text),
            (sheet.apply, "应用", palette.on_accent),
        ] {
            chart::center_text(
                &mut text,
                probe,
                (rect.left + rect.right) / 2.0,
                rect.top as i32 + (rect.height() as i32 - body.1) / 2,
                label,
                body,
                ink,
            );
        }

        unsafe { BitBlt(dc, 0, 0, width, height, canvas.dc, 0, 0, SRCCOPY) };
    }
}
// 命中测试和鼠标：热区全从 `sheet()` 那一份几何里找，和画的时候是同一份。
impl Window {
    /// 点在哪个热区上。`None` = 空白，落在标题栏里就是拖窗口。
    pub fn hit(&self, live: &Live, x: i32, y: i32) -> Option<Hit> {
        let sheet = self.sheet(live);
        let grow = scale(4, self.dpi) as f32;
        if sheet.close.contains(x, y, grow) {
            return Some(Hit::Close);
        }
        for (rect, hit) in [(sheet.apply, Hit::Apply), (sheet.reset, Hit::Reset)] {
            if rect.contains(x, y, 0.0) {
                return Some(hit);
            }
        }
        if let Some((_, tab)) = sheet.tabs.iter().find(|(rect, _)| rect.contains(x, y, 0.0)) {
            return Some(Hit::Pick(*tab));
        }
        let chips = sheet
            .lines
            .iter()
            .flat_map(|line| &line.chips)
            .chain(sheet.groups.iter().flat_map(|row| &row.buttons));
        chips
            .filter(|chip| chip.enabled)
            .find(|chip| chip.rect.contains(x, y, 0.0))
            .map(|chip| chip.hit)
    }

    /// 标题栏空白处按下就是拖窗口。
    pub fn in_title(&self, y: i32) -> bool {
        y < scale(TITLE_H, self.dpi)
    }

    pub fn on_mouse_move(&mut self, live: &Live, x: i32, y: i32) {
        let hit = self.hit(live, x, y);
        if hit != self.hover {
            self.hover = hit;
            self.repaint();
        }
        w32::track_mouse_leave(self.hwnd);
    }

    pub fn clear_hover(&mut self) {
        if self.hover.take().is_some() {
            self.repaint();
        }
    }

    /// 滚轮：只有分组那一节有得滚。
    pub fn on_wheel(&mut self, live: &Live, delta: i16) {
        // 往前推是正数，对应列表往上走。
        self.scroll_groups(if delta > 0 { -1 } else { 1 }, live);
    }

    /// 输入框的底色由我们指定，它才能融进画出来的圆角框里。
    pub fn ctl_color(&mut self, dc: HDC, palette: &Theme) -> HBRUSH {
        if let Some((dark, brush)) = self.brush
            && dark == palette.dark
        {
            return apply_ink(dc, palette, brush);
        }
        if let Some((_, brush)) = self.brush.take() {
            unsafe { DeleteObject(brush as HGDIOBJ) };
        }
        let brush = unsafe { CreateSolidBrush(colorref(palette.field)) };
        self.brush = Some((palette.dark, brush));
        apply_ink(dc, palette, brush)
    }
}
/// 输入框里的字色和底色。刷子由调用方拿着，这儿只管把 DC 设好。
fn apply_ink(dc: HDC, palette: &Theme, brush: HBRUSH) -> HBRUSH {
    unsafe {
        SetBkMode(dc, OPAQUE as i32);
        SetBkColor(dc, colorref(palette.field));
        SetTextColor(dc, colorref(palette.text));
    }
    brush
}

/// 一排数字预设。
fn numbers(values: &[u32], make: fn(u32) -> Tweak) -> Vec<(String, Hit)> {
    values
        .iter()
        .map(|value| (value.to_string(), Hit::Chip(make(*value))))
        .collect()
}

/// 一排开关。点一下翻一次，亮着表示开。
fn switches(items: &[(&str, Tweak)]) -> Vec<(String, Hit)> {
    items
        .iter()
        .map(|(label, tweak)| ((*label).to_string(), Hit::Chip(*tweak)))
        .collect()
}

/// 把「5,10,20」读成一串均线周期。空的就是不画；有一段看不懂就整串不认，
/// 保住原来的值——打错一个字符不该把均线悄悄清空。
fn periods(text: &str) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    for token in text.split([',', '，', '、', ' ', '/']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        out.push(token.parse::<u32>().ok()?);
    }
    Some(out)
}

fn place(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    if !hwnd.is_null() {
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                width.max(0),
                height.max(0),
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }
}
/// 这颗药丸现在是不是「当前值」。亮着的那颗就是照这个判的。
fn active(hit: Hit, live: &Live, renaming: bool) -> bool {
    let Hit::Chip(tweak) = hit else {
        // 改名时主按钮变成「保存」，让它亮着，好认出这个框正被占着。
        return renaming && hit == Hit::GroupCommit;
    };
    let bar = &live.bar;
    match tweak {
        Tweak::Rows(rows) => bar.rows == rows,
        Tweak::Columns(columns) => bar.columns == columns,
        Tweak::FontSize(size) => bar.font_size == size,
        Tweak::MaxWidth(width) => bar.max_width == width,
        Tweak::Offset(offset) => bar.offset_x == offset,
        Tweak::Theme(name) => bar.theme == name,
        Tweak::Backdrop => bar.backdrop,
        Tweak::ShowPrice => bar.show_price,
        Tweak::ShowChange => bar.show_change,
        Tweak::ShowPct => bar.show_pct,
        Tweak::Enabled => bar.enabled,
        Tweak::Embed => bar.embed,
        Tweak::Scroll => bar.scroll,
        Tweak::ScrollSecs(secs) => bar.scroll_secs == secs,
        Tweak::ScrollMs(ms) => bar.scroll_ms == ms,
        Tweak::Interval(secs) => live.interval_secs == secs,
        Tweak::SlowWhenClosed => live.slow_when_closed,
        Tweak::Tray => live.tray,
        Tweak::Topmost => live.topmost,
        Tweak::Period(period) => live.period == period,
        Tweak::Ma(list) => periods(list).is_some_and(|want| want == live.chart.ma),
        Tweak::Candles(count) => live.chart.candles == count,
        // 增量和「恢复默认」没有「当前值」这回事。
        Tweak::Widen(_) | Tweak::Nudge(_) | Tweak::Reset => false,
    }
}

/// 底下那句提示：行情条上一帧真正排成什么样，以及是被谁截住的。
///
/// 填 4 列只出来 2 列是最常见的困惑，所以这句话得把实际值和限制一起说了。
fn hint_of(bar: &BarConfig, grid: (u32, u32), bar_width: u32) -> String {
    if !bar.enabled {
        return "行情条关着 · 托盘图标顶上来了".to_string();
    }
    let (rows, columns) = grid;
    let mut note = format!("实际 {rows} 行 × {columns} 列 · 宽 {bar_width}px");
    if rows < bar.rows || columns < bar.columns {
        note.push_str("（任务栏装不下，自动减了）");
    } else if bar.max_width != 0 && bar_width >= bar.max_width {
        note.push_str("（顶到最大宽度了）");
    }
    note
}
pub fn register() {
    unsafe {
        let name = wide(CLASS);
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(wndproc);
        class.hInstance = w32::instance();
        class.lpszClassName = name.as_ptr();
        class.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        RegisterClassW(&class);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCREATE => super::adopt_state(hwnd, lparam),
            // 客户区吃掉整个窗口：标题栏是画的，关闭是右上角那颗红点。
            WM_NCCALCSIZE if wparam == 1 => return 0,
            WM_NCPAINT => return 0,
            WM_NCACTIVATE => return DefWindowProcW(hwnd, msg, wparam, -1),
            // 整窗自己画，别让系统再刷一遍底色，否则会闪。
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                let mut info: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(hwnd, &mut info);
                super::with_ui(hwnd, |ui| {
                    let palette = ui.palette();
                    let live = ui.sheet_live();
                    ui.settings.paint(dc, &palette, &live);
                });
                EndPaint(hwnd, &info);
                return 0;
            }
            // 借不到界面状态时不要返回空刷子，交给 DefWindowProc 用系统默认色。
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let brush = super::with_ui(hwnd, |ui| {
                    let palette = ui.palette();
                    ui.settings.ctl_color(wparam as HDC, &palette)
                });
                if let Some(brush) = brush.filter(|brush| !brush.is_null()) {
                    return brush as LRESULT;
                }
            }
            WM_MOUSEMOVE => {
                let (x, y) = point_of(lparam);
                super::with_ui(hwnd, |ui| {
                    let live = ui.sheet_live();
                    ui.settings.on_mouse_move(&live, x, y);
                });
                return 0;
            }
            WM_MOUSELEAVE => {
                super::with_ui(hwnd, |ui| ui.settings.clear_hover());
                return 0;
            }
            WM_MOUSEWHEEL => {
                let delta = (wparam >> 16) as i16;
                super::with_ui(hwnd, |ui| {
                    let live = ui.sheet_live();
                    ui.settings.on_wheel(&live, delta);
                });
                return 0;
            }
            WM_LBUTTONDOWN => {
                let (x, y) = point_of(lparam);
                let hit = super::with_ui(hwnd, |ui| {
                    let live = ui.sheet_live();
                    (ui.settings.hit(&live, x, y), ui.settings.in_title(y))
                });
                match hit {
                    Some((Some(hit), _)) => {
                        super::with_ui(hwnd, |ui| ui.on_sheet_hit(hit));
                    }
                    // 借出去的状态已经还回来了，这才敢进系统的拖动循环。
                    Some((None, true)) => w32::start_drag(hwnd),
                    _ => {}
                }
                return 0;
            }
            super::WM_SHEET_KEY => {
                super::with_ui(hwnd, |ui| ui.on_sheet_key(wparam as u16));
                return 0;
            }
            WM_KEYDOWN if matches!(wparam as u16, VK_ESCAPE | VK_RETURN) => {
                super::with_ui(hwnd, |ui| ui.on_sheet_key(wparam as u16));
                return 0;
            }
            // 关掉只是收起来，下次打开还是这个窗口。
            WM_CLOSE => {
                super::with_ui(hwnd, |ui| ui.settings.hide());
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
/// 输入框的子类过程：回车 / Esc 转给窗口，Tab 在框之间走。
///
/// 这三个键落到 EDIT 里会响系统提示音，所以 `WM_CHAR` 那一层也要吞掉。
unsafe extern "system" fn field_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _extra: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_KEYDOWN => {
                let key = wparam as u16;
                if key == VK_TAB {
                    let back = GetKeyState(VK_SHIFT as i32) < 0;
                    let next = GetNextDlgTabItem(GetParent(hwnd), hwnd, back.into());
                    if !next.is_null() {
                        SetFocus(next);
                    }
                    return 0;
                }
                if matches!(key, VK_RETURN | VK_ESCAPE) {
                    PostMessageW(GetParent(hwnd), super::WM_SHEET_KEY, key as WPARAM, 0);
                    return 0;
                }
            }
            WM_CHAR if matches!(wparam as u16, 0x0D | 0x1B | 0x09) => return 0,
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}
