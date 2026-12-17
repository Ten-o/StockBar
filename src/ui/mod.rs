//! Win32 界面层：宿主窗口 + 任务栏行情条 + 行情台 + 设置窗口 + 兜底托盘图标。
//!
//! 线程模型：这一层全部跑在主线程的消息循环里，业务侧的更新通过
//! `PostMessage` 投递进来；命令走 tokio channel 出去。界面状态放在一个
//! `RefCell` 里，指针存在各窗口的 `GWLP_USERDATA`，重入时借不到就丢消息。

mod bar;
mod board;
mod chart;
mod kline;
mod menu;
mod paint;
mod settings;
mod theme;
mod tray;
mod w32;
mod widget;

use std::cell::RefCell;
use std::sync::OnceLock;

use anyhow::{Result, bail};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::UI::Controls::{
    ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::app::{Command, Snapshot, UiUpdate};
use crate::icon;
use crate::market::{Period, Trend};

/// 业务更新到了，`lParam` 是 `Box<UiUpdate>` 的裸指针。
const WM_UPDATE: u32 = WM_APP + 1;
/// 托盘图标的回调消息。
pub const WM_TRAY: u32 = WM_APP + 2;
/// 设置窗口的输入框里按下的功能键，`wParam` 是虚拟键。
pub const WM_SHEET_KEY: u32 = WM_APP + 3;
/// 行情台的控件里按下的功能键，`wParam` 是虚拟键，`lParam` 是控件 id。
pub const WM_BOARD_KEY: u32 = WM_APP + 4;

const TIMER_MAINTAIN: usize = 1;
const TIMER_TOAST: usize = 2;
pub const TIMER_SEARCH: usize = 3;
const TIMER_SCROLL: usize = 4;

const HOST_CLASS: &str = "StockBarHost";
/// 贴条位置维护的心跳，兼顾任务栏尺寸变化和亮暗主题切换。
const MAINTAIN_MS: u32 = 2000;
/// 轮播翻页的检查粒度：要支撑滑入滑出的逐帧动画，平时空转很便宜。
const SCROLL_TICK_MS: u32 = 16;
const TOAST_MS: u32 = 2600;
/// 输入法打字很密，等一小会儿再发搜索请求。
const SEARCH_DEBOUNCE_MS: u32 = 260;

/// 「快速添加指数」的预置标的，secid 均已实测有效。
const PRESETS: &[(&str, &str)] = &[
    ("上证指数", "1.000001"),
    ("深证成指", "0.399001"),
    ("创业板指", "0.399006"),
    ("科创50", "1.000688"),
    ("沪深300", "1.000300"),
    ("上证50", "1.000016"),
    ("中证500", "1.000905"),
    ("北证50", "0.899050"),
    ("恒生指数", "100.HSI"),
    ("恒生科技", "124.HSTECH"),
    ("纳斯达克", "100.NDX"),
    ("标普500", "100.SPX"),
    ("道琼斯", "100.DJIA"),
    ("COMEX黄金", "101.GC00Y"),
];

const INTERVALS: &[u64] = &[1, 2, 3, 5, 10, 30, 60];

/// 菜单项点击后要干什么。
#[derive(Debug, Clone)]
enum Action {
    OpenBoard,
    OpenSettings,
    Refresh,
    SetInterval(u64),
    Add(&'static str),
    AddFromClipboard,
    /// 改一项设置。
    Tune(Tweak),
    EditConfig,
    OpenConfigDir,
    ToggleTray,
    Quit,
}

/// 行情台左栏的右键菜单项：自选行一套，分组标签一套。
#[derive(Debug, Clone)]
enum Side {
    Pin(String),
    Remove(String),
    /// 改分组，空组名 = 移出分组。
    SetGroup {
        secid: String,
        group: String,
    },
    /// 新建分组。`secid` 非空时建完顺手把这只放进去。
    NewGroup {
        secid: String,
    },
    RenameGroup(String),
    RemoveGroup(String),
}

/// 设置里的一处改动。`Widen` / `Nudge` 是增量，其余都是目标值。
///
/// 大部分落在 `[bar]` 里，整套发回业务侧；剩下几项各有自己的命令，见 `Ui::tune`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tweak {
    Rows(u32),
    Columns(u32),
    FontSize(u32),
    /// 最大宽度的目标值，0 = 自动。
    MaxWidth(u32),
    /// 最大宽度的增量（菜单里的加宽 / 收窄）。
    Widen(i32),
    Offset(i32),
    /// 水平偏移的增量（菜单里的左移 / 右移）。
    Nudge(i32),
    Theme(&'static str),
    Backdrop,
    ShowPrice,
    ShowChange,
    ShowPct,
    /// 行情条总开关。关掉之后托盘图标会顶上来，免得程序没有入口。
    Enabled,
    /// 贴进任务栏内部，还是悬浮在它上面。
    Embed,
    /// 装不下时自动轮播翻页。
    Scroll,
    /// 轮播每页停几秒。
    ScrollSecs(u32),
    /// 翻页滑动动画时长（毫秒），0 = 关闭。
    ScrollMs(u32),
    /// 刷新间隔（秒）。
    Interval(u64),
    /// 非交易时段自动降频。
    SlowWhenClosed,
    /// 额外显示托盘图标。
    Tray,
    /// 行情台压在别的窗口上面。它记在 `[board]` 里，不属于行情条。
    Topmost,
    /// 行情台默认周期，改完立刻切过去。
    Period(Period),
    /// 均线周期，写成「5,10,20」那样的一串预设。
    Ma(&'static str),
    /// 一屏画多少根 K 线，0 = 按窗口宽度自动。
    Candles(u32),
    Reset,
}

/// 字号菜单里给的几档。
const FONT_SIZES: &[u32] = &[10, 11, 12, 13, 14, 16, 18];

type UiCell = RefCell<Ui>;

/// 后台任务往界面线程投递更新的入口。
///
/// `HWND` 本身不是 `Send`，这里按整数搬运；窗口没了 `PostMessage` 会失败，
/// 那时把消息体收回来释放掉即可。
pub struct Sink {
    host: isize,
}

unsafe impl Send for Sink {}
unsafe impl Sync for Sink {}

impl Sink {
    pub fn send(&self, update: UiUpdate) {
        let boxed = Box::into_raw(Box::new(update));
        let posted = unsafe { PostMessageW(self.host as HWND, WM_UPDATE, 0, boxed as LPARAM) };
        if posted == 0 {
            drop(unsafe { Box::from_raw(boxed) });
        }
    }
}

/// 宿主窗口：不可见，只用来收广播消息、托盘回调和定时器。
///
/// 必须是顶层窗口——`TaskbarCreated` 这类广播消息不会发给消息专用窗口。
pub struct Host {
    hwnd: HWND,
    state: *mut UiCell,
}

impl Host {
    pub fn new(cmd_tx: UnboundedSender<Command>) -> Result<Self> {
        if !w32::claim_single_instance() {
            bail!("StockBar 已经在运行了");
        }
        unsafe {
            // 贴到任务栏上要和它算同一套坐标，DPI 感知必须先设好。
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        init_common_controls();
        register_classes();

        let state = Box::into_raw(Box::new(RefCell::new(Ui::new(cmd_tx))));
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w32::wide(HOST_CLASS).as_ptr(),
                w32::wide("StockBar").as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                w32::instance(),
                state.cast(),
            )
        };
        if hwnd.is_null() {
            drop(unsafe { Box::from_raw(state) });
            bail!("创建宿主窗口失败");
        }

        if let Ok(mut ui) = unsafe { &*state }.try_borrow_mut() {
            ui.attach(hwnd, state);
        }
        unsafe { SetTimer(hwnd, TIMER_MAINTAIN, MAINTAIN_MS, None) };
        unsafe { SetTimer(hwnd, TIMER_SCROLL, SCROLL_TICK_MS, None) };
        Ok(Self { hwnd, state })
    }

    pub fn sink(&self) -> Sink {
        Sink {
            host: self.hwnd as isize,
        }
    }

    pub fn run(self) {
        let mut message: MSG = unsafe { std::mem::zeroed() };
        unsafe {
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                // 输入法和键盘要靠它把按键翻译成 WM_CHAR。
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Ok(mut ui) = unsafe { &*self.state }.try_borrow_mut() {
            ui.shutdown();
        }
        unsafe { DestroyWindow(self.hwnd) };
        drop(unsafe { Box::from_raw(self.state) });
    }
}

pub struct Ui {
    host: HWND,
    state: *mut UiCell,
    cmd_tx: UnboundedSender<Command>,
    snapshot: Snapshot,
    /// 一次性提示，几秒后自动消失。
    toast: Option<String>,
    bar: Option<bar::Bar>,
    board: board::Board,
    settings: settings::Window,
    tray: tray::Tray,
    icon: HICON,
    /// 当前图标对应的（趋势, 涨跌幅×100），没变就不重建。
    icon_key: (Trend, i32),
    /// 行情条建不出来（或者被关掉）时，强制显示托盘图标，免得程序完全没有入口。
    force_tray: bool,
    /// 两个窗口现在按深色还是浅色画着。换了就得整块重画，见 `resync_theme`。
    dark: bool,
}

impl Ui {
    fn new(cmd_tx: UnboundedSender<Command>) -> Self {
        Self {
            host: std::ptr::null_mut(),
            state: std::ptr::null_mut(),
            cmd_tx,
            snapshot: Snapshot::default(),
            toast: None,
            bar: None,
            board: board::Board::default(),
            settings: settings::Window::default(),
            tray: tray::Tray::new(std::ptr::null_mut()),
            icon: std::ptr::null_mut(),
            icon_key: (Trend::Flat, i32::MIN),
            force_tray: false,
            dark: theme::is_dark(&Snapshot::default().bar.theme),
        }
    }

    /// 宿主窗口建好之后才能创建行情条和托盘图标。
    fn attach(&mut self, host: HWND, state: *mut UiCell) {
        self.host = host;
        self.state = state;
        self.tray = tray::Tray::new(host);
        self.refresh_bar();
        self.sync_tray();
    }

    fn send(&self, command: Command) {
        if self.cmd_tx.send(command).is_err() {
            warn!("后台任务已结束，命令被丢弃");
        }
    }

    fn shutdown(&mut self) {
        self.tray.remove();
        self.bar = None;
        self.settings.destroy();
        self.board.destroy();
        if !self.icon.is_null() {
            unsafe { DestroyIcon(self.icon) };
            self.icon = std::ptr::null_mut();
        }
    }
}

impl Ui {
    /// 行情条没建成、或者窗口已经被销毁（explorer 重启）时重建一个。
    fn ensure_bar(&mut self) {
        if !self.snapshot.bar.enabled {
            self.bar = None;
            // 条子被关掉了，托盘图标顶上来：不然点哪儿都开不出行情台。
            self.force_tray = true;
            return;
        }
        if self.bar.as_ref().is_some_and(|bar| bar.alive()) {
            return;
        }
        self.bar = None;
        self.bar = bar::Bar::create(self.state, &self.snapshot.bar);
        self.force_tray = self.bar.is_none();
    }

    fn refresh_bar(&mut self) {
        self.ensure_bar();
        if let Some(bar) = &mut self.bar {
            bar.render(&self.snapshot.bar, &self.snapshot, self.toast.as_deref());
        }
    }

    /// 心跳：重贴、跟随任务栏尺寸、跟随亮暗主题。
    fn maintain(&mut self) {
        self.ensure_bar();
        if let Some(bar) = &mut self.bar {
            bar.sync(&self.snapshot.bar, &self.snapshot, self.toast.as_deref());
        }
        self.sync_tray();
        // `auto` 模式下系统主题随时可能变，两个窗口也得跟上。
        self.resync_theme();
    }

    /// 轮播翻页：到点才重画，没多页时什么都不做。
    fn tick_bar(&mut self) {
        if let Some(bar) = &mut self.bar {
            bar.tick(&self.snapshot.bar, &self.snapshot, self.toast.as_deref());
        }
    }

    /// 任务栏被重建时，贴在里面的条子会跟着一起没，托盘图标也要重新注册。
    fn on_taskbar_created(&mut self) {
        debug!("任务栏已重建，重新贴条并注册托盘图标");
        self.bar = None;
        self.tray.forget();
        self.refresh_bar();
        self.sync_tray();
    }

    fn clear_toast(&mut self) {
        if self.toast.take().is_some() {
            self.refresh_bar();
        }
    }
}

impl Ui {
    fn on_update(&mut self, update: UiUpdate) {
        match update {
            UiUpdate::Snapshot(snapshot) => {
                // 外观参数变了就把条子推倒重建，字体和贴法都能一次到位。
                let restyled = snapshot.bar != self.snapshot.bar;
                self.snapshot = *snapshot;
                self.toast = None;
                unsafe { KillTimer(self.host, TIMER_TOAST) };
                if restyled {
                    self.bar = None;
                }
                self.refresh_bar();
                self.sync_tray();
                self.resync_theme();
                // 行情台开着的话它跟着自选走：周期、分组和选中项都对齐一遍。
                self.board.adopt(self.snapshot.period);
                self.board.adopt_chart(&self.snapshot.chart);
                if let Some(secid) = self.board.sync(&self.snapshot.rows, &self.snapshot.groups) {
                    self.send(Command::WatchDetail(Some(secid)));
                }
                // 设置是在那张表里改的，改完把输入框里的数字也对齐。
                let live = self.sheet_live();
                self.settings.fill(&live, false);
                let source = self.snapshot.source_label.clone();
                let brief = self.board_status();
                let alert = self.snapshot.error.is_some();
                self.board.set_status(&brief, &source, alert);
            }
            UiUpdate::Toast(message) => {
                let source = self.snapshot.source_label.clone();
                self.board.set_status(&message, &source, false);
                self.toast = Some(message);
                unsafe { SetTimer(self.host, TIMER_TOAST, TOAST_MS, None) };
                self.refresh_bar();
            }
            UiUpdate::SearchResults { query, hits } => {
                // 只认最后一次输入对应的结果，慢到的响应直接丢掉。
                if self.board.query().trim() == query.trim() {
                    self.board.fill_results(hits);
                }
            }
            UiUpdate::Detail(quote) => {
                if self.board.created() {
                    self.board.update(quote);
                }
            }
            UiUpdate::Klines(klines) => self.board.update_klines(klines),
        }
    }

    /// 行情台和设置窗口共用一套配色，跟 `[bar] theme` 走。
    fn palette(&self) -> theme::Theme {
        theme::Theme::of(theme::is_dark(&self.snapshot.bar.theme))
    }

    /// 配色变了就立刻把两个窗口刷过来。
    ///
    /// 不这么捅一下的话，两边平时只做局部失效（行情台只重画中间那栏），换主题要
    /// 等到下一次自选增删或者窗口缩放才会跟上，看着像半天没反应。系统主题也可能
    /// 在心跳里变（`auto` 模式），所以这条路同时给设置和心跳用。
    fn resync_theme(&mut self) {
        let dark = theme::is_dark(&self.snapshot.bar.theme);
        if dark == self.dark {
            return;
        }
        self.dark = dark;
        self.board.restyle(dark);
        self.settings.restyle(dark);
    }

    /// 行情条上一帧真正排成什么样：（行 × 列、宽度）。宽度是 96 DPI 下的像素，
    /// 和配置里的单位一致。条子还没建出来就按配置报。
    fn bar_metrics(&self) -> ((u32, u32), u32) {
        match &self.bar {
            Some(bar) => (bar.grid(), bar.dip_width()),
            None => ((self.snapshot.bar.rows, self.snapshot.bar.columns), 0),
        }
    }

    /// 打开设置窗口（行情台标题栏的齿轮和右键菜单都走这里）。
    /// 设置窗口要用的一整套当前取值。画那张表和做命中测试都得先要一份。
    fn sheet_live(&self) -> settings::Live {
        let (grid, bar_width) = self.bar_metrics();
        settings::Live {
            bar: self.snapshot.bar.clone(),
            interval_secs: self.snapshot.interval_secs,
            slow_when_closed: self.snapshot.slow_when_closed,
            tray: self.snapshot.show_tray_icon,
            topmost: self.snapshot.board.topmost,
            period: self.board.period(),
            chart: self.snapshot.chart.clone(),
            board: self.snapshot.board.clone(),
            groups: self.snapshot.groups.clone(),
            grid,
            bar_width,
        }
    }

    fn open_settings(&mut self) {
        let state = self.state;
        let dark = theme::is_dark(&self.snapshot.bar.theme);
        let live = self.sheet_live();
        self.settings.open(state, &live, dark);
    }

    /// 「应用」或输入框里的回车：把填进去的数字读回来，只把真的变了的发出去。
    fn apply_settings(&mut self) {
        if !self.settings.created() {
            return;
        }
        let live = self.sheet_live();
        let next = self.settings.parsed(&live);
        if next.bar != self.snapshot.bar {
            self.send(Command::SetBar(next.bar));
        }
        if next.interval_secs != self.snapshot.interval_secs {
            self.send(Command::SetInterval(next.interval_secs));
        }
        if next.chart != self.snapshot.chart {
            self.send(Command::SetChart(next.chart));
        }
        if next.board != self.snapshot.board {
            // 存一份，同时把开着的窗口现在就拉成这么大——不然「填完按应用」
            // 要等下次重开才见效。
            self.resize_board(next.board.width, next.board.height);
            self.send(Command::SetBoardWindow(next.board));
        }
    }

    /// 设置窗口里点了什么。热区是那边算的，动作在这儿做。
    fn on_sheet_hit(&mut self, hit: settings::Hit) {
        match hit {
            settings::Hit::Close => self.settings.hide(),
            settings::Hit::Apply => self.apply_settings(),
            settings::Hit::Reset => self.tune(Tweak::Reset),
            settings::Hit::Chip(tweak) => self.tune(tweak),
            settings::Hit::Pick(section) => {
                let live = self.sheet_live();
                self.settings.show_section(section, &live);
            }
            settings::Hit::BoardHome => self.reset_board_geometry(),
            settings::Hit::GroupCommit => self.commit_group(),
            settings::Hit::GroupCancel => self.settings.clear_group_name(),
            settings::Hit::GroupRename(index) => {
                if let Some(name) = self.snapshot.groups.get(index).cloned() {
                    self.settings.start_rename(&name);
                }
            }
            settings::Hit::GroupRemove(index) => {
                if let Some(name) = self.snapshot.groups.get(index).cloned() {
                    self.send(Command::RemoveGroup(name));
                }
            }
            settings::Hit::GroupMove(index, delta) => {
                if let Some(name) = self.snapshot.groups.get(index).cloned() {
                    let to = (index as i32 + delta).max(0) as usize;
                    self.send(Command::MoveGroup { name, to });
                }
            }
        }
    }

    /// 分组那一节的主按钮：正在改名就保存，否则新建。名字是空的就当放弃。
    fn commit_group(&mut self) {
        let (renaming, name) = self.settings.pending_group();
        if name.is_empty() {
            self.settings.clear_group_name();
            return;
        }
        match renaming {
            Some(from) if from != name => self.send(Command::RenameGroup { from, to: name }),
            // 名字没改，什么都不用发。
            Some(_) => {}
            None => self.send(Command::AddGroup(name)),
        }
        self.settings.clear_group_name();
    }

    fn on_sheet_key(&mut self, key: u16) {
        match key {
            // 分组那一节的回车是「保存这个组」，别顺手把整张表应用一遍。
            VK_RETURN if self.settings.in_groups() => self.commit_group(),
            VK_RETURN => self.apply_settings(),
            // 正在改名就先退出改名，再按一次才收窗口。
            VK_ESCAPE if self.settings.cancel_rename() => {}
            VK_ESCAPE => self.settings.hide(),
            _ => {}
        }
    }
    /// 把开着的行情台拉成这么大（96 DPI 下的尺寸），位置不动。
    fn resize_board(&self, width: u32, height: u32) {
        let hwnd = self.board.hwnd();
        if hwnd.is_null() {
            return;
        }
        let dpi = w32::dpi_for(hwnd);
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                w32::scale(width as i32, dpi),
                w32::scale(height as i32, dpi),
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }

    /// 行情台回到默认大小，重新摆到工作区中间偏上。
    fn reset_board_geometry(&mut self) {
        let mut window = crate::config::WindowConfig {
            topmost: self.snapshot.board.topmost,
            ..Default::default()
        };
        window.normalize();
        let hwnd = self.board.hwnd();
        if !hwnd.is_null() {
            let dpi = w32::dpi_for(hwnd);
            let (width, height) = (
                w32::scale(window.width as i32, dpi),
                w32::scale(window.height as i32, dpi),
            );
            let work = w32::work_area(hwnd);
            let x = work.left + (work.right - work.left - width).max(0) / 2;
            let y = work.top + ((work.bottom - work.top - height) / 3).max(0);
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE,
                )
            };
        }
        self.snapshot.board = window.clone();
        self.send(Command::SetBoardWindow(window));
        self.settings.repaint();
    }

    /// 收起行情台：K 线和详情都不用再拉了。
    fn close_board(&mut self) {
        self.board.hide();
        self.send(Command::SetPeriod(None));
        self.resync_watch();
    }

    /// 业务侧那一个「正在看谁」跟着行情台走：窗口关了就让那边歇着。
    fn resync_watch(&mut self) {
        let wanted = self.board.watching();
        self.send(Command::WatchDetail(wanted));
    }

    /// 行情台现在的几何，带上配置里的置顶开关一起报回去。
    fn board_geometry(&self) -> Option<crate::config::WindowConfig> {
        self.board.geometry(self.snapshot.board.topmost)
    }

    /// 翻转置顶：立刻生效，同时写回配置。
    fn toggle_topmost(&mut self) {
        let mut window = self.snapshot.board.clone();
        window.topmost = !window.topmost;
        self.board.set_topmost(window.topmost);
        self.snapshot.board = window.clone();
        self.send(Command::SetBoardWindow(window));
        // 设置窗口开着的话，那颗药丸要立刻跟着亮起来 / 暗下去。
        self.settings.repaint();
    }

    fn status_line(&self) -> String {
        if let Some(err) = &self.snapshot.error {
            format!("拉取失败：{err}")
        } else if let Some(at) = &self.snapshot.updated_at {
            format!(
                "更新于 {at} · 每 {} 秒刷新 · 共 {} 只",
                self.snapshot.interval_secs,
                self.snapshot.rows.len()
            )
        } else {
            "正在获取行情…".to_string()
        }
    }

    /// 行情台那一行短一点：自选只数在列表标题旁边已经写了。
    fn board_status(&self) -> String {
        if let Some(err) = &self.snapshot.error {
            format!("拉取失败：{err}")
        } else if let Some(at) = &self.snapshot.updated_at {
            format!("更新于 {at} · 每 {} 秒刷新", self.snapshot.interval_secs)
        } else {
            "正在获取行情…".to_string()
        }
    }

    /// Windows 的 tooltip 上限约 128 个 UTF-16 字符，这里保守截断。
    fn tooltip(&self) -> String {
        let mut lines: Vec<String> = self
            .snapshot
            .rows
            .iter()
            .take(4)
            .map(|row| row.tooltip_line())
            .collect();

        if lines.is_empty() {
            lines.push("StockBar · 自选列表为空".to_string());
        }
        if let Some(err) = &self.snapshot.error {
            lines.push(format!("⚠ {err}"));
        } else if let Some(at) = &self.snapshot.updated_at {
            lines.push(format!("更新于 {at}"));
        }

        let text = lines.join("\n");
        if text.chars().count() > 118 {
            text.chars().take(118).collect()
        } else {
            text
        }
    }

    fn sync_tray(&mut self) {
        if !(self.snapshot.show_tray_icon || self.force_tray) {
            self.tray.remove();
            return;
        }
        let key = (
            self.snapshot.headline_trend(),
            (self.snapshot.headline_pct() * 100.0) as i32,
        );
        if key != self.icon_key || self.icon.is_null() {
            let pixels = icon::rgba(key.0, self.snapshot.headline_pct());
            let icon = w32::icon_from_rgba(&pixels, icon::SIZE);
            if !icon.is_null() {
                if !self.icon.is_null() {
                    unsafe { DestroyIcon(self.icon) };
                }
                self.icon = icon;
                self.icon_key = key;
            }
        }
        let tooltip = self.tooltip();
        self.tray.apply(true, self.icon, &tooltip);
    }
}

impl Ui {
    fn build_menu(&self) -> Option<w32::Menu<Action>> {
        let mut menu = w32::Menu::<Action>::new()?;
        let root = menu.root();

        menu.item(root, "行情台…", Action::OpenBoard);
        menu.item(root, "全部设置…", Action::OpenSettings);
        menu.item(root, "立即刷新", Action::Refresh);
        let intervals = menu.submenu(root, "刷新间隔");
        for secs in INTERVALS {
            menu.item_with(
                intervals,
                &format!("{secs} 秒"),
                Action::SetInterval(*secs),
                true,
                *secs == self.snapshot.interval_secs,
            );
        }
        menu.separator(root);

        menu.item(root, "从剪贴板添加", Action::AddFromClipboard);
        let presets = menu.submenu(root, "快速添加指数");
        for (name, secid) in PRESETS {
            let owned = self.snapshot.contains(secid);
            let label = if owned {
                format!("{name}  ✓")
            } else {
                (*name).to_string()
            };
            menu.item_with(presets, &label, Action::Add(secid), !owned, false);
        }
        menu.separator(root);

        let bar = &self.snapshot.bar;
        let look = menu.submenu(root, "行情条外观");

        let rows = menu.submenu(look, "上下几行");
        for count in 1..=3u32 {
            menu.item_with(
                rows,
                &format!("{count} 行"),
                Action::Tune(Tweak::Rows(count)),
                true,
                count == bar.rows,
            );
        }
        let columns = menu.submenu(look, "每行几列");
        for count in 1..=6u32 {
            menu.item_with(
                columns,
                &format!("{count} 列"),
                Action::Tune(Tweak::Columns(count)),
                true,
                count == bar.columns,
            );
        }
        let sizes = menu.submenu(look, "字号");
        for size in FONT_SIZES {
            menu.item_with(
                sizes,
                &format!("{size} px"),
                Action::Tune(Tweak::FontSize(*size)),
                true,
                *size == bar.font_size,
            );
        }
        menu.separator(look);

        let width = if bar.max_width == 0 {
            "自动".to_string()
        } else {
            format!("{}px", bar.max_width)
        };
        menu.caption(look, &format!("· 最大宽度 {width}"));
        menu.item(look, "加宽", Action::Tune(Tweak::Widen(60)));
        menu.item(look, "收窄", Action::Tune(Tweak::Widen(-60)));
        menu.item(look, "宽度自动", Action::Tune(Tweak::MaxWidth(0)));
        menu.caption(look, &format!("· 水平偏移 {}", bar.offset_x));
        menu.item(look, "左移", Action::Tune(Tweak::Nudge(-20)));
        menu.item(look, "右移", Action::Tune(Tweak::Nudge(20)));
        menu.separator(look);

        menu.item_with(
            look,
            "圆角底板",
            Action::Tune(Tweak::Backdrop),
            true,
            bar.backdrop,
        );
        menu.item_with(
            look,
            "显示涨跌额",
            Action::Tune(Tweak::ShowChange),
            true,
            bar.show_change,
        );
        menu.item_with(
            look,
            "自动轮播",
            Action::Tune(Tweak::Scroll),
            true,
            bar.scroll,
        );
        let scrolls = menu.submenu(look, "轮播间隔");
        for secs in [2u32, 3, 5, 10] {
            menu.item_with(
                scrolls,
                &format!("{secs} 秒"),
                Action::Tune(Tweak::ScrollSecs(secs)),
                true,
                secs == bar.scroll_secs,
            );
        }
        let speeds = menu.submenu(look, "滚动速度");
        for (label, ms) in [("关闭", 0u32), ("快", 120), ("中", 220), ("慢", 360)] {
            menu.item_with(
                speeds,
                label,
                Action::Tune(Tweak::ScrollMs(ms)),
                true,
                ms == bar.scroll_ms,
            );
        }
        menu.item(look, "恢复默认外观", Action::Tune(Tweak::Reset));

        menu.item_with(
            root,
            "显示托盘图标",
            Action::ToggleTray,
            true,
            self.snapshot.show_tray_icon,
        );
        menu.item(root, "编辑 config.toml…", Action::EditConfig);
        menu.item(root, "打开配置目录", Action::OpenConfigDir);
        menu.separator(root);

        menu.caption(root, &format!("· {}", self.status_line()));
        menu.item(root, "退出 StockBar", Action::Quit);
        Some(menu)
    }

    /// 自选行的右键菜单：置顶、删除，加一节分组。
    ///
    /// 一层平铺，没有子菜单：分组那一节就是「移出分组」、每个组、新建，读起来
    /// 和左栏的标签条是同一件事。
    fn build_watch_menu(&self, secid: &str) -> menu::Menu<Side> {
        let mut sheet = menu::Menu::<Side>::new();
        let row = self.snapshot.rows.iter().find(|row| row.secid == secid);
        if let Some(name) = row
            .map(|row| row.name.clone())
            .filter(|name| !name.is_empty())
        {
            sheet.header(&name);
        }
        sheet.item("置顶", Side::Pin(secid.to_string()));
        sheet.item("删除", Side::Remove(secid.to_string()));

        // 分组：先「移出」，再按配置里的顺序列一遍，最后是新建。当前所在的那一项
        // 打勾并且点不动。
        let current = row.map(|row| row.group.clone()).unwrap_or_default();
        sheet.rule();
        sheet.header("分组");
        sheet.item_with(
            "移出分组",
            Side::SetGroup {
                secid: secid.to_string(),
                group: String::new(),
            },
            !current.is_empty(),
            current.is_empty(),
        );
        for group in &self.snapshot.groups {
            sheet.item_with(
                group,
                Side::SetGroup {
                    secid: secid.to_string(),
                    group: group.clone(),
                },
                *group != current,
                *group == current,
            );
        }
        sheet.item(
            "新建分组…",
            Side::NewGroup {
                secid: secid.to_string(),
            },
        );
        sheet
    }

    /// 分组标签的右键菜单。「全部」不是真的分组，只给它新建那一项。
    fn build_group_menu(&self, group: &str) -> menu::Menu<Side> {
        let mut sheet = menu::Menu::<Side>::new();
        if !group.is_empty() {
            sheet.header(group);
        }
        sheet.item(
            "新建分组…",
            Side::NewGroup {
                secid: String::new(),
            },
        );
        if !group.is_empty() {
            sheet.rule();
            sheet.item("重命名分组…", Side::RenameGroup(group.to_string()));
            sheet.item("删除分组", Side::RemoveGroup(group.to_string()));
        }
        sheet
    }

    fn dispatch_side(&mut self, action: Side) {
        match action {
            Side::Pin(secid) => self.send(Command::Pin(secid)),
            Side::Remove(secid) => self.send(Command::Remove(secid)),
            Side::SetGroup { secid, group } => self.send(Command::SetGroup { secid, group }),
            // 新建和改名都要一个名字，这个窗口只有搜索框能打字，借它一用。
            Side::NewGroup { secid } => self.board.start_naming("", &secid),
            Side::RenameGroup(from) => self.board.start_naming(&from, ""),
            Side::RemoveGroup(name) => self.send(Command::RemoveGroup(name)),
        }
    }

    /// 分组名输完了（搜索框里那一下回车）。返回 true 表示这一下回车是给它的。
    fn finish_naming(&mut self) -> bool {
        let Some(naming) = self.board.take_naming() else {
            return false;
        };
        // 名字空着就当取消：一个没名字的标签点出来也不知道是什么。
        if naming.name.is_empty() {
            return true;
        }
        if naming.from.is_empty() {
            self.send(Command::AddGroup(naming.name.clone()));
            if !naming.secid.is_empty() {
                self.send(Command::SetGroup {
                    secid: naming.secid,
                    group: naming.name.clone(),
                });
            }
        } else {
            self.send(Command::RenameGroup {
                from: naming.from,
                to: naming.name.clone(),
            });
        }
        // 新建 / 改完名的那一组直接切过去，不然看不出刚才发生了什么。
        if let Some(secid) = self.board.show_group(&naming.name) {
            self.send(Command::WatchDetail(Some(secid)));
        }
        true
    }

    fn dispatch(&mut self, action: Action) {
        match action {
            Action::OpenBoard => self.toggle_board(),
            Action::OpenSettings => self.open_settings(),
            Action::Refresh => self.send(Command::Refresh),
            Action::SetInterval(secs) => self.send(Command::SetInterval(secs)),
            Action::Add(secid) => self.send(Command::Add(secid.to_string())),
            Action::AddFromClipboard => self.send(Command::AddFromClipboard),
            Action::Tune(tweak) => self.tune(tweak),
            Action::EditConfig => self.send(Command::EditConfig),
            Action::OpenConfigDir => self.send(Command::OpenConfigDir),
            Action::ToggleTray => self.send(Command::SetTrayIcon(!self.snapshot.show_tray_icon)),
            Action::Quit => unsafe { PostQuitMessage(0) },
        }
    }

    /// 改一项设置。落在 `[bar]` 里的整套发回业务侧，那边会夹紧、落盘、再推回
    /// 快照；其余几项各走自己的命令。
    fn tune(&mut self, tweak: Tweak) {
        // 这几项不在 `[bar]` 里，各走各的命令。
        match tweak {
            Tweak::Interval(secs) => {
                if secs != self.snapshot.interval_secs {
                    self.send(Command::SetInterval(secs));
                }
                return;
            }
            Tweak::SlowWhenClosed => {
                self.send(Command::SetSlowWhenClosed(!self.snapshot.slow_when_closed));
                return;
            }
            Tweak::Tray => {
                self.send(Command::SetTrayIcon(!self.snapshot.show_tray_icon));
                return;
            }
            Tweak::Topmost => {
                self.toggle_topmost();
                return;
            }
            Tweak::Period(period) => {
                self.set_period(period);
                return;
            }
            // 图表那两项在 `[chart]` 里，整套发回去。
            Tweak::Ma(list) => {
                let mut chart = self.snapshot.chart.clone();
                chart.ma = list
                    .split(',')
                    .filter_map(|token| token.trim().parse().ok())
                    .collect();
                self.send(Command::SetChart(chart));
                return;
            }
            Tweak::Candles(count) => {
                let mut chart = self.snapshot.chart.clone();
                chart.candles = count;
                self.send(Command::SetChart(chart));
                return;
            }
            _ => {}
        }
        let mut bar = self.snapshot.bar.clone();
        match tweak {
            Tweak::Rows(rows) => bar.rows = rows,
            Tweak::Columns(columns) => bar.columns = columns,
            Tweak::FontSize(size) => bar.font_size = size,
            Tweak::MaxWidth(width) => bar.max_width = width,
            // 加宽 / 收窄：宽度是「自动」时，从当前实际宽度接着调，
            // 不然收窄第一下会从 0 跳到一个莫名其妙的值。
            Tweak::Widen(delta) => {
                if bar.max_width == 0 && delta > 0 {
                    // 已经不限宽了，再加也没意义。
                } else {
                    let base = if bar.max_width == 0 {
                        self.bar_metrics().1
                    } else {
                        bar.max_width
                    };
                    bar.max_width = (base as i32 + delta).max(120) as u32;
                }
            }
            Tweak::Offset(offset) => bar.offset_x = offset,
            Tweak::Nudge(delta) => bar.offset_x += delta,
            Tweak::Theme(name) => bar.theme = name.to_string(),
            Tweak::Backdrop => bar.backdrop = !bar.backdrop,
            Tweak::ShowPrice => bar.show_price = !bar.show_price,
            Tweak::ShowChange => bar.show_change = !bar.show_change,
            Tweak::ShowPct => bar.show_pct = !bar.show_pct,
            Tweak::Enabled => bar.enabled = !bar.enabled,
            Tweak::Embed => bar.embed = !bar.embed,
            Tweak::Scroll => bar.scroll = !bar.scroll,
            Tweak::ScrollSecs(secs) => bar.scroll_secs = secs,
            Tweak::ScrollMs(ms) => bar.scroll_ms = ms,
            // 上面已经单独处理过了。
            Tweak::Interval(_)
            | Tweak::SlowWhenClosed
            | Tweak::Tray
            | Tweak::Topmost
            | Tweak::Period(_)
            | Tweak::Ma(_)
            | Tweak::Candles(_) => return,
            // 只还原外观，别把「贴不贴任务栏」和主题偏好也一起冲掉。
            Tweak::Reset => {
                bar = crate::config::BarConfig {
                    enabled: bar.enabled,
                    embed: bar.embed,
                    theme: bar.theme,
                    ..Default::default()
                };
            }
        }
        self.send(Command::SetBar(bar));
    }

    fn toggle_board(&mut self) {
        if self.board.visible() {
            self.close_board();
            return;
        }
        let state = self.state;
        let dark = theme::is_dark(&self.snapshot.bar.theme);
        let window = self.snapshot.board.clone();
        self.board.show(state, &window, dark, self.snapshot.period);
        if let Some(secid) = self.board.sync(&self.snapshot.rows, &self.snapshot.groups) {
            self.send(Command::WatchDetail(Some(secid)));
        } else if let Some(secid) = self.board.watching() {
            // 窗口重新打开，接着看上次那只。
            self.send(Command::WatchDetail(Some(secid)));
        }
        // 告诉业务侧行情台开着、在看哪个周期，K 线才会跟着行情一起刷。
        self.send(Command::SetPeriod(Some(self.board.period())));
        let status = self.board_status();
        let source = self.snapshot.source_label.clone();
        let alert = self.snapshot.error.is_some();
        self.board.set_status(&status, &source, alert);
    }

    /// 行情台换了周期：本地先改（别等业务侧回来才动），再让那边去拉。
    fn set_period(&mut self, period: Period) {
        if !self.board.set_period(period) {
            debug!("周期没变，还是{}", period.label());
            return;
        }
        debug!("切到{}，去要一段 K 线", period.label());
        self.send(Command::SetPeriod(Some(period)));
    }

    /// 左右键在周期之间走一格，首尾相接。
    fn step_period(&mut self, delta: i32) {
        let all = Period::ALL;
        let current = all
            .iter()
            .position(|period| *period == self.board.period())
            .unwrap_or(0) as i32;
        let next = (current + delta).rem_euclid(all.len() as i32) as usize;
        self.set_period(all[next]);
    }
}

impl Ui {
    fn on_board_command(&mut self, id: usize, code: u32) {
        match (id, code) {
            (board::ID_SEARCH, EN_CHANGE) => {
                // 删空了就把自选放回左栏，不用等搜索请求回来。
                self.board.on_query_changed();
                unsafe { SetTimer(self.board.hwnd(), TIMER_SEARCH, SEARCH_DEBOUNCE_MS, None) };
            }
            (board::ID_LIST, LBN_SELCHANGE) => {
                if let Some(secid) = self.board.on_select() {
                    self.send(Command::WatchDetail(Some(secid)));
                }
            }
            (board::ID_LIST, LBN_DBLCLK) => self.add_board_hit(),
            _ => {}
        }
    }

    fn on_board_key(&mut self, key: u16, id: usize) {
        match key {
            // 正在输分组名就先作废它；再往下才是「清搜索框」和「收窗口」。
            VK_ESCAPE => {
                if self.board.cancel_naming() {
                    return;
                }
                if !self.board.clear_search() {
                    self.close_board();
                }
                return;
            }
            VK_LEFT => return self.step_period(-1),
            VK_RIGHT => return self.step_period(1),
            VK_DOWN | VK_UP if id == board::ID_SEARCH => return self.board.focus_list(),
            VK_RETURN => {}
            _ => return,
        }
        match id {
            // 搜索框里直接回车：先看是不是在给分组起名，否则交给业务侧解析，
            // 代码和中文名都能认。
            board::ID_SEARCH => {
                if !self.finish_naming() {
                    self.add_from_board();
                }
            }
            board::ID_LIST => self.add_board_hit(),
            _ => {}
        }
    }

    fn run_board_search(&mut self) {
        // 搜索框正被借去输分组名，这时候里面的字不是搜索词。
        if self.board.naming() {
            return;
        }
        let query = self.board.query().trim().to_string();
        if query.is_empty() {
            self.board.fill_results(Vec::new());
            return;
        }
        self.send(Command::Search(query));
    }

    fn add_from_board(&mut self) {
        if let Some(hit) = self.board.selected_hit() {
            self.send(Command::AddItem(hit));
            return;
        }
        let query = self.board.query().trim().to_string();
        if !query.is_empty() {
            self.send(Command::Add(query));
        }
    }

    fn add_board_hit(&mut self) {
        if let Some(hit) = self.board.selected_hit() {
            self.send(Command::AddItem(hit));
        }
    }
}

/// 把 `CreateWindowEx` 传进来的状态指针挪到窗口的 `GWLP_USERDATA` 里。
///
/// 界面状态和自绘菜单的状态都走这一份——它只搬指针，不认里面是什么。
fn adopt_state(hwnd: HWND, lparam: LPARAM) {
    let create = lparam as *const CREATESTRUCTW;
    if create.is_null() {
        return;
    }
    let state = unsafe { (*create).lpCreateParams } as isize;
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state) };
}

/// 借出界面状态。借不到说明正在重入（比如菜单的模态循环里），丢掉这条消息。
fn with_ui<R>(hwnd: HWND, body: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut UiCell;
    if raw.is_null() {
        return None;
    }
    match unsafe { &*raw }.try_borrow_mut() {
        Ok(mut ui) => Some(body(&mut ui)),
        Err(_) => {
            debug!("界面状态重入，丢弃一条消息");
            None
        }
    }
}

/// 弹右键菜单。`TrackPopupMenu` 自带模态循环，所以菜单构建完就先把状态还回去，
/// 免得循环期间所有消息都因为借不到状态而被丢掉。
fn popup_menu_for(hwnd: HWND) {
    let Some((host, Some(menu))) = with_ui(hwnd, |ui| (ui.host, ui.build_menu())) else {
        return;
    };
    let mut cursor = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut cursor) };
    if let Some(action) = menu.track(host, cursor.x, cursor.y) {
        with_ui(hwnd, |ui| ui.dispatch(action));
    }
}

/// 自选行的右键菜单。`list` 是列表控件，`y` 是它客户区里的纵坐标
/// （`None` = 键盘上的菜单键，对着选中行弹）。
///
/// 和 `popup_menu_for` 一个规矩：菜单一建好就把状态还回去，再进那个模态循环。
/// 这个菜单是自绘的（见 `menu`），循环也是它自己跑的。
fn popup_watch_menu(list: HWND, y: Option<i32>) {
    let board = unsafe { GetParent(list) };
    let built = with_ui(board, |ui| {
        // 菜单是对着鼠标底下那一行的，先让它成为选中行、也成为正在看的那只。
        let secid = ui.board.aim(y)?;
        if let Some(changed) = ui.board.on_select() {
            ui.send(Command::WatchDetail(Some(changed)));
        }
        Some((
            theme::is_dark(&ui.snapshot.bar.theme),
            ui.build_watch_menu(&secid),
        ))
    });
    // 搜索结果、空列表上没有「这一行」这回事，右键当没按——行情台里改行情条的
    // 入口在标题栏的齿轮上，不必在这儿再开一个。
    let Some(Some((dark, sheet))) = built else {
        return;
    };
    let mut cursor = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut cursor) };
    if let Some(action) = sheet.track(board, cursor.x, cursor.y, dark) {
        with_ui(board, |ui| ui.dispatch_side(action));
    }
}

/// 分组标签的右键菜单。`slot` 是标签条上的第几个。
fn popup_group_menu(hwnd: HWND, slot: usize) {
    let built = with_ui(hwnd, |ui| {
        let group = ui.board.group_at(slot)?;
        Some((
            theme::is_dark(&ui.snapshot.bar.theme),
            ui.build_group_menu(&group),
        ))
    });
    let Some(Some((dark, sheet))) = built else {
        return;
    };
    let mut cursor = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut cursor) };
    if let Some(action) = sheet.track(hwnd, cursor.x, cursor.y, dark) {
        with_ui(hwnd, |ui| ui.dispatch_side(action));
    }
}

/// explorer 重启后 shell 会广播这条消息，只有顶层窗口收得到。
fn taskbar_created() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w32::wide("TaskbarCreated").as_ptr()) })
}

fn init_common_controls() {
    let init = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_STANDARD_CLASSES,
    };
    unsafe { InitCommonControlsEx(&init) };
}

fn register_classes() {
    unsafe {
        let name = w32::wide(HOST_CLASS);
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(host_proc);
        class.hInstance = w32::instance();
        class.lpszClassName = name.as_ptr();
        RegisterClassW(&class);
    }
    bar::register();
    board::register();
    menu::register();
    settings::register();
}

unsafe extern "system" fn host_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCREATE => adopt_state(hwnd, lparam),
            WM_UPDATE => {
                // 先把所有权收回来，借不到状态时才不会漏内存。
                let update = *Box::from_raw(lparam as *mut UiUpdate);
                with_ui(hwnd, |ui| ui.on_update(update));
                return 0;
            }
            WM_TRAY => {
                match lparam as u32 {
                    WM_LBUTTONUP => {
                        with_ui(hwnd, |ui| ui.toggle_board());
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => popup_menu_for(hwnd),
                    _ => {}
                }
                return 0;
            }
            WM_TIMER => {
                match wparam {
                    TIMER_MAINTAIN => {
                        with_ui(hwnd, |ui| ui.maintain());
                    }
                    TIMER_TOAST => {
                        KillTimer(hwnd, TIMER_TOAST);
                        with_ui(hwnd, |ui| ui.clear_toast());
                    }
                    TIMER_SCROLL => {
                        with_ui(hwnd, |ui| ui.tick_bar());
                    }
                    _ => {}
                }
                return 0;
            }
            // 分辨率、DPI、主题变化都可能改变贴条的位置和配色，立刻重排一次。
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_THEMECHANGED | WM_SETTINGCHANGE => {
                with_ui(hwnd, |ui| ui.maintain());
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return 0;
            }
            other if other == taskbar_created() => {
                with_ui(hwnd, |ui| ui.on_taskbar_created());
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
