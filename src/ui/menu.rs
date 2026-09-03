//! 自绘弹出菜单：行情台里那两个右键菜单走它，不再用系统的 `TrackPopupMenu`。
//!
//! 系统菜单是另一套外观——灰底、方角、系统字号，摆在这个到处是圆角卡片的窗口里
//! 像贴上去的。这里自己开一个 `WS_POPUP` 窗口，画法和行情台一模一样：圆角卡片、
//! `palette.hover` 的高亮底板、同一套字号，尺寸全按 DPI 缩放。
//!
//! 只有一层：分节标题加平铺的项，不做子菜单——弹出来的二级菜单正是「不像这个
//! 界面」的那一半。
//!
//! 收起来的路要全堵住：外面点一下、Esc、丢掉激活、宿主窗口没了，四条路都得关掉
//! 而且什么都不选。所以它自己抓住鼠标捕获，并且跑自己的模态循环——进循环之前
//! 调用方必须先把界面状态还回去，不然循环期间每条消息都借不到状态。

use std::cell::RefCell;

use tracing::warn;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::paint::{self, Rect, Text};
use super::theme::Theme;
use super::w32::{
    self, Canvas, create_font, dpi_for, point_of, scale, text_width, utf16, wide, work_area,
};

pub const CLASS: &str = "StockBarMenu";

// 版面尺寸，单位是 96 DPI 下的像素。
/// 卡片四边的内边距。
const PAD: i32 = 6;
/// 一项里文字左右两边的留白。
const ITEM_PAD: i32 = 12;
/// 打勾那一栏的宽度，勾就画在里面。
const CHECK_W: i32 = 18;
const RADIUS: i32 = 8;
const ITEM_RADIUS: i32 = 6;
/// 分隔线那一行多高（线画在正中间）。
const RULE_H: i32 = 9;
const MIN_W: i32 = 148;
const MAX_W: i32 = 280;

// 没有系统外框，也不进任务栏和 Alt+Tab。
const STYLE: u32 = WS_POPUP;
const EX_STYLE: u32 = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;

/// 字体 + 行高。
type Face = (HFONT, i32);

type MenuCell = RefCell<Popup>;

/// 菜单里一行是什么。
#[derive(Clone, Copy)]
enum Kind {
    /// 分节标题，点不动。
    Header,
    Rule,
    /// 能点的项：对应第几个动作、点不点得动、要不要打勾。
    Item {
        slot: usize,
        enabled: bool,
        checked: bool,
    },
}

/// 排好版的一行。
struct Line {
    label: String,
    kind: Kind,
    rect: Rect,
}

impl Line {
    /// 点得动吗（标题和分隔线都不算）。
    fn live(&self) -> bool {
        matches!(self.kind, Kind::Item { enabled: true, .. })
    }

    /// 点下去要交出去的动作序号。
    fn slot(&self) -> Option<usize> {
        match self.kind {
            Kind::Item {
                slot,
                enabled: true,
                ..
            } => Some(slot),
            _ => None,
        }
    }
}

/// 攒一份菜单：加标题、加项、加分隔线，最后 `track` 一下等结果。
///
/// 动作攒在 `actions` 里，行上只记下标——窗口过程是一份非泛型的函数，拿不动
/// `T`，所以「长什么样」和「点了要干什么」分开放。
pub struct Menu<T> {
    lines: Vec<Line>,
    actions: Vec<T>,
}

impl<T> Default for Menu<T> {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            actions: Vec::new(),
        }
    }
}

impl<T> Menu<T> {
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, label: &str, kind: Kind) {
        self.lines.push(Line {
            label: label.to_string(),
            kind,
            rect: Rect::new(0, 0, 0, 0),
        });
    }

    /// 分节标题，比如「分组」。
    pub fn header(&mut self, label: &str) {
        self.push(label, Kind::Header);
    }

    pub fn rule(&mut self) {
        self.push("", Kind::Rule);
    }

    pub fn item(&mut self, label: &str, action: T) {
        self.item_with(label, action, true, false);
    }

    pub fn item_with(&mut self, label: &str, action: T, enabled: bool, checked: bool) {
        self.actions.push(action);
        let kind = Kind::Item {
            slot: self.actions.len() - 1,
            enabled,
            checked,
        };
        self.push(label, kind);
    }

    /// 弹出来，等一个结果。`owner` 是宿主窗口（它没了菜单跟着没），`(x, y)` 是
    /// 屏幕坐标，一般就是鼠标那一点。
    ///
    /// 里面跑的是自己的模态循环，所以调用方必须先把界面状态还回去；没得选的
    /// 菜单（一项都点不动）直接不弹。
    pub fn track(self, owner: HWND, x: i32, y: i32, dark: bool) -> Option<T> {
        if !self.lines.iter().any(Line::live) {
            return None;
        }
        let mut popup = Popup::new(dpi_for(owner), dark)?;
        popup.lines = self.lines;
        popup.layout();
        let (width, height) = (popup.width, popup.height);
        let (left, top) = plan(work_area(owner), x, y, width, height);

        let cell = RefCell::new(popup);
        let state = (&cell as *const MenuCell).cast_mut();
        let hwnd = unsafe {
            CreateWindowExW(
                EX_STYLE,
                wide(CLASS).as_ptr(),
                wide("StockBar · 菜单").as_ptr(),
                STYLE,
                left,
                top,
                width,
                height,
                owner,
                std::ptr::null_mut(),
                w32::instance(),
                state.cast(),
            )
        };
        if hwnd.is_null() {
            warn!("创建菜单窗口失败");
            return None;
        }
        // 焦点先记下来：菜单收起来之后还回去，键盘接着还能用。
        let focus = unsafe { GetFocus() };
        w32::polish_window(hwnd, dark, Theme::of(dark).border);
        cell.borrow_mut().hwnd = hwnd;
        // 这几下会同步发消息回来，所以状态一定不能还借在手上。
        unsafe {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            // 键盘要能用就得先拿到焦点；捕获放在激活之后抓，免得激活顺手把它撤了。
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);
            SetCapture(hwnd);
        }
        cell.borrow_mut().captured = true;

        pump(hwnd, &cell);

        unsafe {
            ReleaseCapture();
            if IsWindow(hwnd) != 0 {
                DestroyWindow(hwnd);
            }
            if !focus.is_null() && IsWindow(focus) != 0 {
                SetFocus(focus);
            }
        }
        let picked = cell.borrow().picked?;
        let mut actions = self.actions;
        (picked < actions.len()).then(|| actions.swap_remove(picked))
    }
}

/// 弹出来的那个窗口。活在 `track` 的栈上，指针挂在窗口的 `GWLP_USERDATA` 里。
struct Popup {
    hwnd: HWND,
    dpi: u32,
    body: Face,
    small: Face,
    /// 只用来量字。
    probe: Canvas,
    canvas: Option<Canvas>,
    mask: Option<Canvas>,
    lines: Vec<Line>,
    width: i32,
    height: i32,
    /// 高亮的那一行：鼠标压着的，或者键盘走到的。
    hot: Option<usize>,
    /// 选中的动作序号，`None` = 什么都没选。
    picked: Option<usize>,
    /// 捕获抓到手了吗。抓之前来的 `WM_CAPTURECHANGED` 不算「被人抢走」。
    captured: bool,
    /// 该收起来了，模态循环看着它退出。
    done: bool,
    /// 按深色还是浅色画。菜单是一闪而过的东西，开着的时候不跟主题变化。
    dark: bool,
}

impl Drop for Popup {
    fn drop(&mut self) {
        for face in [self.body, self.small] {
            if !face.0.is_null() {
                unsafe { DeleteObject(face.0 as HGDIOBJ) };
            }
        }
    }
}

impl Popup {
    fn new(dpi: u32, dark: bool) -> Option<Self> {
        let probe = Canvas::new(1, 1)?;
        let face = |size: i32, weight: u32| {
            let font = create_font(scale(size, dpi), weight);
            unsafe { SelectObject(probe.dc, font as HGDIOBJ) };
            (font, w32::line_height(probe.dc))
        };
        let (body, small) = (face(13, FW_NORMAL), face(11, FW_NORMAL));
        Some(Self {
            hwnd: std::ptr::null_mut(),
            dpi,
            body,
            small,
            probe,
            canvas: None,
            mask: None,
            lines: Vec::new(),
            width: 0,
            height: 0,
            hot: None,
            picked: None,
            captured: false,
            done: false,
            dark,
        })
    }

    /// 量一遍字算出该多大，顺手把每一行的位置定死。画和点都只看这一份。
    fn layout(&mut self) {
        let dip = |value: i32| scale(value, self.dpi);
        let probe = self.probe.dc;
        let (body, small) = (self.body, self.small);
        let gutter = dip(CHECK_W) + 2 * dip(ITEM_PAD);
        let room = dip(MAX_W) - 2 * dip(PAD) - gutter;
        let mut lines = std::mem::take(&mut self.lines);

        // 太长的名字先截掉：分组名想多长有多长，菜单不能被一个组名撑破。
        let mut content = dip(MIN_W) - 2 * dip(PAD) - gutter;
        for line in &mut lines {
            let face = if matches!(line.kind, Kind::Header) {
                small
            } else {
                body
            };
            line.label = elide(probe, &line.label, face, room);
            content = content.max(measure(probe, &line.label, face));
        }
        let width = content + gutter + 2 * dip(PAD);

        let mut y = dip(PAD);
        for line in &mut lines {
            let height = match line.kind {
                Kind::Header => small.1 + dip(9),
                Kind::Rule => dip(RULE_H),
                Kind::Item { .. } => body.1 + dip(10),
            };
            line.rect = Rect::new(dip(PAD), y, width - 2 * dip(PAD), height);
            y += height;
        }
        self.width = width;
        self.height = y + dip(PAD);
        self.lines = lines;
    }
}

// 鼠标、键盘、以及「收起来」这几件事。
impl Popup {
    fn repaint(&self) {
        if !self.hwnd.is_null() {
            unsafe { InvalidateRect(self.hwnd, std::ptr::null(), 0) };
        }
    }

    /// 客户区里的这一点压着哪一行（只认点得动的）。
    fn line_at(&self, x: i32, y: i32) -> Option<usize> {
        self.lines
            .iter()
            .position(|line| line.live() && line.rect.contains(x, y, 0.0))
    }

    /// 这一点还在菜单里面吗。抓着捕获的时候，外面的点也会送进来。
    fn inside(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.width && y < self.height
    }

    fn hover(&mut self, line: Option<usize>) {
        if self.hot != line {
            self.hot = line;
            self.repaint();
        }
    }

    /// 上下走一格，跳过标题和分隔线，首尾相接。
    fn step(&mut self, delta: i32) {
        let live: Vec<usize> = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.live())
            .map(|(index, _)| index)
            .collect();
        if live.is_empty() {
            return;
        }
        let at = self
            .hot
            .and_then(|hot| live.iter().position(|index| *index == hot));
        let next = match at {
            Some(at) => (at as i32 + delta).rem_euclid(live.len() as i32) as usize,
            // 还没停在任何一行：往下从头开始，往上从末尾开始。
            None if delta >= 0 => 0,
            None => live.len() - 1,
        };
        self.hover(Some(live[next]));
    }

    /// 选中高亮那一行，循环随即结束。没停在任何一行就什么都不做。
    fn choose(&mut self) {
        let Some(slot) = self.hot.and_then(|hot| self.lines.get(hot)?.slot()) else {
            return;
        };
        self.picked = Some(slot);
        self.done = true;
    }

    /// 什么都不选地收起来。
    fn dismiss(&mut self) {
        self.done = true;
    }
}

impl Popup {
    /// 整窗重画：先在离屏画布上画完，再一次 BitBlt 上去。
    fn paint(&mut self, dc: HDC) {
        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe { GetClientRect(self.hwnd, &mut client) };
        let (width, height) = (client.right.max(1), client.bottom.max(1));
        let stale = self
            .canvas
            .as_ref()
            .is_none_or(|canvas| canvas.width != width || canvas.height != height);
        if stale {
            self.canvas = Canvas::new(width, height);
            self.mask = Canvas::new(width, height);
        }

        let dip = |value: i32| scale(value, self.dpi);
        let unit = self.dpi as f32 / w32::BASE_DPI as f32;
        let palette = Theme::of(self.dark);
        let probe = self.probe.dc;
        let (body, small) = (self.body, self.small);
        let hot = self.hot;
        let lines = &self.lines;
        let (canvas, mask) = match (&mut self.canvas, &mut self.mask) {
            (Some(canvas), Some(mask)) => (canvas, mask),
            _ => return,
        };

        // 整块就是那张卡片：底色铺满，边线沿着圆角描一圈（窗口的圆角由 DWM 削）。
        canvas.fill(0xFF00_0000 | palette.card);
        let card = Rect::new(0, 0, width, height).inset(0.5, 0.5);
        paint::stroke_round_rect(canvas, card, dip(RADIUS) as f32, 1.0, palette.border, 235);
        for (index, line) in lines.iter().enumerate() {
            match line.kind {
                Kind::Rule => {
                    let y = (line.rect.top + line.rect.bottom) * 0.5;
                    let inset = dip(6) as f32;
                    paint::fill_rect(
                        canvas,
                        Rect {
                            left: line.rect.left + inset,
                            top: y - 0.5,
                            right: line.rect.right - inset,
                            bottom: y + 0.5,
                        },
                        palette.border,
                        200,
                    );
                }
                // 鼠标压着（或键盘走到）的那一行垫一块弱高亮，和列表里的选中态一路。
                Kind::Item { .. } if hot == Some(index) => {
                    let radius = dip(ITEM_RADIUS) as f32;
                    paint::fill_round_rect(canvas, line.rect, radius, palette.hover, 255);
                }
                _ => {}
            }
            if let Kind::Item { checked: true, .. } = line.kind {
                // 勾画在文字左边那一栏里。
                let box_ = Rect {
                    left: line.rect.left + dip(ITEM_PAD) as f32,
                    right: line.rect.left + (dip(ITEM_PAD) + dip(CHECK_W)) as f32,
                    ..line.rect
                };
                tick(canvas, box_, unit, palette.accent);
            }
        }

        let Some(mut text) = Text::new(canvas, mask) else {
            return;
        };
        let left = dip(PAD) + dip(ITEM_PAD);
        for line in lines {
            match line.kind {
                Kind::Rule => continue,
                Kind::Header => {
                    let y = line.rect.top as i32 + (line.rect.height() as i32 - small.1) / 2;
                    draw(
                        &mut text,
                        probe,
                        (left, y),
                        &line.label,
                        small,
                        palette.faint,
                    );
                }
                Kind::Item { enabled, .. } => {
                    let y = line.rect.top as i32 + (line.rect.height() as i32 - body.1) / 2;
                    let ink = if enabled { palette.text } else { palette.faint };
                    let at = (left + dip(CHECK_W), y);
                    draw(&mut text, probe, at, &line.label, body, ink);
                }
            }
        }

        unsafe { BitBlt(dc, 0, 0, width, height, canvas.dc, 0, 0, SRCCOPY) };
    }
}

/// 菜单摆在哪：默认从鼠标那一点往右下铺开，出了工作区就翻到另一边，再夹回屏幕里。
fn plan(work: RECT, x: i32, y: i32, width: i32, height: i32) -> (i32, i32) {
    let left = if x + width > work.right { x - width } else { x };
    let top = if y + height > work.bottom {
        y - height
    } else {
        y
    };
    (
        left.clamp(work.left, (work.right - width).max(work.left)),
        top.clamp(work.top, (work.bottom - height).max(work.top)),
    )
}

/// 菜单自己的模态循环。
///
/// 期间照常派发所有消息——行情还在刷，行情台该重画就重画——只是多了个出口：菜单
/// 一有结果，或者窗口没了（宿主被销毁会把它一起带走），就回去。
fn pump(hwnd: HWND, cell: &MenuCell) {
    let mut message: MSG = unsafe { std::mem::zeroed() };
    loop {
        if cell.borrow().done || unsafe { IsWindow(hwnd) } == 0 {
            return;
        }
        let got = unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) };
        if got == 0 {
            // 收到 WM_QUIT。这条不能吃掉，外层的消息循环还等着它退出。
            unsafe { PostQuitMessage(message.wParam as i32) };
            return;
        }
        if got < 0 {
            warn!("菜单的消息循环出错");
            return;
        }
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// 借出菜单状态。借不到说明正在重入，和界面状态一个规矩：丢掉这条消息。
fn with_popup<R>(hwnd: HWND, body: impl FnOnce(&mut Popup) -> R) -> Option<R> {
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const MenuCell;
    if raw.is_null() {
        return None;
    }
    match unsafe { &*raw }.try_borrow_mut() {
        Ok(mut popup) => Some(body(&mut popup)),
        Err(_) => None,
    }
}

/// 打勾。两笔折线画出来，和放大镜、关闭红点是一路笔法。
fn tick(canvas: &mut Canvas, box_: Rect, unit: f32, color: u32) {
    let cx = (box_.left + box_.right) * 0.5;
    let cy = (box_.top + box_.bottom) * 0.5;
    let arm = 3.4 * unit;
    let stroke = [
        (cx - arm, cy),
        (cx - arm * 0.25, cy + arm * 0.78),
        (cx + arm, cy - arm * 0.9),
    ];
    paint::polyline(canvas, &stroke, 1.5 * unit, color, 240);
}

fn measure(probe: HDC, content: &str, face: Face) -> i32 {
    if content.is_empty() {
        return 0;
    }
    unsafe { SelectObject(probe, face.0 as HGDIOBJ) };
    text_width(probe, &utf16(content))
}

/// 画一段文字。
fn draw(text: &mut Text, probe: HDC, at: (i32, i32), content: &str, face: Face, color: u32) {
    let utf = utf16(content);
    if utf.is_empty() {
        return;
    }
    unsafe { SelectObject(probe, face.0 as HGDIOBJ) };
    let width = text_width(probe, &utf);
    text.font(face.0, face.1);
    text.draw(at.0, at.1, &utf, width, color, 255);
}

/// 按像素宽度截断，超出的用省略号收尾。
fn elide(probe: HDC, content: &str, face: Face, room: i32) -> String {
    if content.is_empty() || room <= 0 {
        return String::new();
    }
    if measure(probe, content, face) <= room {
        return content.to_string();
    }
    let mut keep = content.chars().count();
    while keep > 1 {
        keep -= 1;
        let short: String = content
            .chars()
            .take(keep)
            .chain(std::iter::once('…'))
            .collect();
        if measure(probe, &short, face) <= room {
            return short;
        }
    }
    "…".to_string()
}

pub fn register() {
    unsafe {
        let name = wide(CLASS);
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(wndproc);
        class.hInstance = w32::instance();
        class.lpszClassName = name.as_ptr();
        class.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        // 菜单该有一层浅浅的投影，这一点跟系统菜单一致。
        class.style = CS_DROPSHADOW;
        RegisterClassW(&class);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCREATE => super::adopt_state(hwnd, lparam),
            // 客户区吃掉整个窗口：没有标题栏，也不要系统画的那圈边。
            WM_NCCALCSIZE if wparam == 1 => return 0,
            WM_NCPAINT => return 0,
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                let mut info: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(hwnd, &mut info);
                with_popup(hwnd, |popup| popup.paint(dc));
                EndPaint(hwnd, &info);
                return 0;
            }
            WM_MOUSEMOVE => {
                let (x, y) = point_of(lparam);
                with_popup(hwnd, |popup| {
                    let at = popup.line_at(x, y);
                    popup.hover(at);
                });
                return 0;
            }
            // 抓着捕获，外面按下的那一下也会送进来：那就是「不选了」。
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                let (x, y) = point_of(lparam);
                with_popup(hwnd, |popup| {
                    if popup.inside(x, y) {
                        let at = popup.line_at(x, y);
                        popup.hover(at);
                    } else {
                        popup.dismiss();
                    }
                });
                return 0;
            }
            // 和系统菜单一样，松手才算选中。
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                let (x, y) = point_of(lparam);
                with_popup(hwnd, |popup| match popup.line_at(x, y) {
                    Some(index) => {
                        popup.hover(Some(index));
                        popup.choose();
                    }
                    // 落在标题、分隔线上不算选；落在外面就收起来。
                    None if !popup.inside(x, y) => popup.dismiss(),
                    None => {}
                });
                return 0;
            }
            WM_KEYDOWN => {
                with_popup(hwnd, |popup| match wparam as u16 {
                    VK_ESCAPE => popup.dismiss(),
                    VK_UP => popup.step(-1),
                    VK_DOWN => popup.step(1),
                    VK_RETURN => popup.choose(),
                    _ => {}
                });
                return 0;
            }
            // 丢了激活（切到别的窗口、Alt+Tab）就收起来，别在屏幕上飘着。
            WM_ACTIVATE if wparam as u32 & 0xFFFF == WA_INACTIVE => {
                with_popup(hwnd, |popup| popup.dismiss());
                return 0;
            }
            WM_KILLFOCUS => {
                with_popup(hwnd, |popup| popup.dismiss());
                return 0;
            }
            // 捕获被人抢走了：外面的点从此收不到，只能就地收起来。
            WM_CAPTURECHANGED => {
                with_popup(hwnd, |popup| {
                    if popup.captured {
                        popup.dismiss();
                    }
                });
                return 0;
            }
            // 宿主窗口没了会把菜单一起带走，模态循环靠这一条出来。
            WM_CLOSE | WM_DESTROY => {
                with_popup(hwnd, |popup| popup.dismiss());
                return 0;
            }
            // 窗口都没了，指针不能再留在上面。
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        }
    }

    /// 默认从鼠标那一点往右下铺开。
    #[test]
    fn menu_opens_at_the_cursor() {
        assert_eq!(plan(work(), 300, 200, 180, 260), (300, 200));
    }

    /// 贴着右边或下边点出来时翻个方向，别有一半在屏幕外面。
    #[test]
    fn menu_flips_to_stay_on_screen() {
        assert_eq!(plan(work(), 1900, 200, 180, 260), (1720, 200));
        assert_eq!(plan(work(), 300, 1030, 180, 260), (300, 770));
        assert_eq!(plan(work(), 1900, 1030, 180, 260), (1720, 770));
    }

    /// 翻过来也放不下（菜单比工作区还高）时夹回工作区里，不能跑到负坐标去。
    #[test]
    fn menu_clamps_when_it_cannot_fit() {
        let (left, top) = plan(work(), 40, 20, 180, 1400);
        assert_eq!(left, 40);
        assert_eq!(top, 0);
    }
}
