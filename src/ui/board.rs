//! 行情台：一屏看完一只标的。左边自选，中间图表（分时 / 日 K / 周 K / 月 K /
//! 5 分钟 / 60 分钟），右边五档盘口和逐笔明细，顶上一条自绘标题栏。
//!
//! 位置和大小记在配置的 `[board]` 里。画法上的规矩：只有搜索框和自选列表是系统
//! 控件，其余都画在离屏位图上；版面每次按客户区尺寸算一份 `Frame`，画和点都只
//! 看它，两边不会算歪。

use chrono::Local;
use tracing::warn;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, EM_SETCUEBANNER, EM_SETSEL, WM_MOUSELEAVE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_ESCAPE, VK_LBUTTON,
    VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::app::{Command, Row};
use crate::config::{ChartConfig, WatchItem, WindowConfig};
use crate::market::session::Session;
use crate::market::{self, Detail as Quote, Klines, Level, Period, StatGroup, Trade, lots_text};

use super::chart::{self, Face, Faces, Plot};
use super::kline::{self, Axis, Bar, Range, Tip};
use super::paint::{self, Rect, Text};
use super::theme::Theme;
use super::w32::{
    self, Canvas, colorref, create_font, dpi_for, point_of, scale, text_width, utf16, wide,
    window_text, work_area,
};
use super::widget::{self, Ink, blit, control, grip_at, item_size, place, zorder};

pub const CLASS: &str = "StockBarBoard";

pub const ID_SEARCH: usize = 3001;
pub const ID_LIST: usize = 3002;

/// 长按拖动的计时器，挂在自选列表那个控件上（和窗口上的那几个不冲突）。
const TIMER_DRAG: usize = 4;
/// 按下多久算长按。短了普通点击会被当成拖动，长了拖起来发黏。
const DRAG_DELAY_MS: u32 = 240;
/// 进了拖动之后每隔这么久看一眼指针在不在列表边上，是就滚一行。
const DRAG_EDGE_MS: u32 = 90;

/// 标题栏右边那个配色分段控件：配置值 + 段上的字。
const THEMES: [(&str, &str); 3] = [("light", "浅"), ("dark", "深"), ("auto", "自动")];

const TITLE: &str = "StockBar";
const SUBTITLE: &str = "行情台";

/// 分组标签条最前面那个不是真的分组：它是「不过滤」。
const GROUP_ALL: &str = "全部";
/// 搜索框平时的提示语。
const SEARCH_HINT: &str = "搜索名称 / 代码 / 拼音";
/// 搜索框被借去输分组名时的提示语。
const NAME_HINT: &str = "分组名 · 回车确定 · Esc 取消";

/// 统计分类块的项数：`Detail::stat_groups()` 的前四块恒在，条数也是定的。
///
/// 不去数真的分组：那一趟要造出三十来个字符串，而版面在第一份行情到达之前就得
/// 把高度算出来、鼠标动一下还要重算一遍。`stat_counts_track_the_real_groups`
/// 盯着这份和数据层别走散。
const STAT_ROOM: [usize; 4] = [7, 5, 4, 9];
/// 「盘前盘后」那一块的项数。只有美股给得出数据，别的市场整块不出现。
const STAT_EXTRA: usize = 6;

/// 给标题栏右边那串时间留位置时按这个最长的写法量。
///
/// 不能按当前那串量：时段的字数会变（「实时」→「集合竞价」），版面跟着变，
/// 而搜索框是个系统控件、只在 `WM_SIZE` 时摆一次，画出来的圆角框就会和里面的
/// 输入框错开十几像素。留最宽的那种，版面在两次缩放之间就是稳的。
const CLOCK_ROOM: &str = "00:00:00 · 集合竞价";

// 版面尺寸，单位是 96 DPI 下的像素。窗口大小由用户定，这里只有固定的那几段。
const PAD: i32 = 18;
const GAP: i32 = 16;
/// 自绘标题栏：左边图标和标题，中间搜索框，右边时钟、设置、配色、关闭红点。
const TITLE_H: i32 = 56;
const LOGO: i32 = 26;
const FIELD_H: i32 = 30;
const SEARCH_W: i32 = 300;
/// 配色分段控件里一段多宽。
const SEG_W: i32 = 34;
/// 标题栏上那个「全部设置」入口（三条推子）的边长。
const GEAR: i32 = 20;
const DOT: i32 = 12;
const DOT_RIGHT: i32 = 16;
/// 左栏（自选）宽度。
const SIDE_W: i32 = 236;
const ROW_H: i32 = 34;
const CARD_INSET: i32 = 6;
const CARD_RADIUS: i32 = 12;
const FIELD_RADIUS: i32 = 9;
const PILL_RADIUS: i32 = 8;
/// 列表项和卡片里的左右内边距。
const ROW_PAD: i32 = 12;
const PCT_SLOT: i32 = 58;
const PRICE_SLOT: i32 = 62;
/// 分组标签条：药丸多高、左右各留多少、彼此隔多远。
const GROUP_H: i32 = 22;
const GROUP_PAD: i32 = 9;
const GROUP_GAP: i32 = 6;
/// 中间顶部那块：名称 + 代码在左，大价格在右。
const HEAD_H: i32 = 58;
/// 周期切换那一行，以及两个周期之间的间距。
const TABS_H: i32 = 28;
const TAB_GAP: i32 = 20;
/// 统计块里一列至少要这么宽：够写下「流通市值 1.23万亿」这种最长的一对。
const STAT_CELL: i32 = 100;
/// 统计块的内边距。块与块之间也留这么多。
const STAT_PAD: i32 = 10;
/// 右栏（盘口 + 明细）宽度。
const BOOK_W: i32 = 290;
/// 窗口窄过这个数就不排右栏了，地方全给图表。
const NARROW: i32 = 1010;
/// 图表卡片再挤也要留这么高，统计区不许把它压没。
const MIN_CARD_H: i32 = 190;
/// 量柱那条副图最高多少。
const VOLUME_H: i32 = 92;
/// 分时横轴上每隔多少个点标一个钟点。A 股一天 240 分钟，60 就是一小时一个。
const TREND_TICK: usize = 60;
/// 滚轮能把一屏缩到多少根、放到多少根。和 `ChartConfig::normalize` 那边一致。
const ZOOM_MIN: i32 = 20;
const ZOOM_MAX: i32 = 1000;

// 没有系统标题栏；WS_THICKFRAME 只为了能拉大小，边框在 WM_NCCALCSIZE 里吃掉。
const STYLE: u32 = WS_POPUP | WS_THICKFRAME | WS_SYSMENU | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_TOOLWINDOW;

/// 左栏列表现在装的是自选还是搜索结果。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Watch,
    Search,
}

/// 标题栏和周期条上自己画的热区。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spot {
    Close,
    /// 「全部设置」的入口（标题栏右边那三条推子）。
    Settings,
    /// 搜索框的边框是画的，点在输入框外面那一圈也该聚焦。
    Search,
    /// 配色分段里的一段，值是配置里的写法。
    Theme(&'static str),
    Tab(Period),
    /// 左栏的分组标签，值是标签条上的第几个（0 是「全部」）。
    Group(usize),
}

/// 算版面要用到的、和窗口尺寸无关的几个量。
struct Metrics {
    /// （小字, 正文, 半粗）的行高。统计区和列表的高度都按真实字号算。
    text: (i32, i32, i32),
    /// 图表左右要留的刻度位，按真正要画的数字量出来。
    gutters: (f32, f32),
    /// 周期切换那一行每个词多宽。
    tabs: Vec<(Period, i32)>,
    /// 标题那几个字多宽，搜索框要给它让位。
    title: i32,
    /// 时钟那一串多宽。
    clock: i32,
    /// 统计区每一块有几项，顺序和 `Detail::stat_groups()` 一致。
    stats: Vec<usize>,
    /// 分组标签条上每颗药丸多宽（第一颗是「全部」）。
    groups: Vec<i32>,
    /// 有五档吗。指数和板块没有，那一栏整个让给成交明细。
    book: bool,
}

/// 统计区排好的版面：就一张卡，里头一格一项。
///
/// 上一版是一块分类一张小卡，四五张排在一起。看着太碎，所以合成一张：分类只决定
/// 项的先后，不再各占一个框。
struct Stats {
    /// 那张卡。一项都排不下时是个空矩形。
    card: Rect,
    /// 卡里排几列、几行。
    grid: (usize, usize),
    /// 一格多宽。
    column: f32,
    /// 统计区的底，周期条紧跟着它排。一项都排不下时就是盒子的顶。
    bottom: i32,
    /// 排它时用的那套尺寸。画字的那一趟照这份走，两边不会算歪。
    style: StatStyle,
}

impl Stats {
    /// 卡里装得下几项。排不下的项直接不画。
    fn slots(&self) -> usize {
        self.grid.0 * self.grid.1
    }
}

/// 排统计区要用到的几个尺寸，都是算好的物理像素。
#[derive(Clone, Copy)]
struct StatStyle {
    /// 一行「标签 值」多高。
    row: i32,
    /// 卡的内边距，四边一样。
    pad: i32,
    /// 一格至少要这么宽，不够就少排几列。
    cell: i32,
}

/// 把统计项排进 `box_` 里：一张圆角卡，卡里一格一项，从左到右、一行满了换下一行。
///
/// 列数由「一格至少 `cell` 宽」定，所以窗口越宽排得越开、越窄列越少；行数按项数
/// 算，可盒子的高度是硬上限（图表那张卡片的 `MIN_CARD_H` 就是靠它让出来的），
/// 排不下的行整行不画，不会把一行字切一半留在边上。
fn stat_grid(box_: Rect, total: usize, style: &StatStyle) -> Stats {
    let inner = box_.width() - 2.0 * style.pad as f32;
    let columns = ((inner / style.cell.max(1) as f32) as usize).clamp(1, total.max(1));
    // 盒子里能塞下几行「标签 值」。上下内边距是卡片自己的，先扣掉。
    let room = ((box_.height() as i32 - 2 * style.pad) / style.row.max(1)).max(0) as usize;
    let rows = total.div_ceil(columns).min(room);
    if rows == 0 {
        return Stats {
            card: Rect::new(box_.left as i32, box_.top as i32, 0, 0),
            grid: (columns, 0),
            column: 0.0,
            bottom: box_.top as i32,
            style: *style,
        };
    }
    let height = 2 * style.pad + rows as i32 * style.row;
    let card = Rect {
        bottom: box_.top + height as f32,
        ..box_
    };
    Stats {
        card,
        grid: (columns, rows),
        column: inner / columns as f32,
        bottom: card.bottom as i32,
        style: *style,
    }
}

/// 统计区每一块有几项。
///
/// 前四块恒在，没有行情时也按它们留位置——切标的时版面才不会跳。「盘前盘后」
/// 只有拿得到盘前 / 盘后价的标的（美股）才有那一块。
fn stat_counts(quote: Option<&Quote>) -> Vec<usize> {
    let mut counts = STAT_ROOM.to_vec();
    if quote.is_some_and(|quote| quote.pre_market.is_some() || quote.post_market.is_some()) {
        counts.push(STAT_EXTRA);
    }
    counts
}

/// 当前分组下列表里装着自选里的哪几只，值是在 `rows` 里的下标。空组名 = 全部。
fn visible_rows(rows: &[Row], group: &str) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| group.is_empty() || row.group == group)
        .map(|(index, _)| index)
        .collect()
}

/// 把列表里的落点换成 `Command::Move` 要的全局下标。
///
/// 分组标签开着时列表里只有这一组的几只，槽位和全局下标不是一回事——被过滤掉的
/// 那些照样占着全局位置。往上拖要落在目标那只前面、往下拖要落在它后面，而
/// `Config::move_item` 是「先摘下再插入」：往下拖时摘掉自己会让目标整体上移一格，
/// 插在它后面正好还是目标原来的下标；往上拖时摘的是目标后面的东西，目标的下标没
/// 动，插在它前面也正是这个数。两个方向算出来是同一个值，所以这里只查一次表。
///
/// 槽位越界（拖过列表尽头）时按最后一只算，空列表没有落点。
fn move_target(shown: &[usize], slot: usize) -> Option<usize> {
    let last = shown.len().checked_sub(1)?;
    shown.get(slot.min(last)).copied()
}

/// 分组标签条：药丸从左往右摆，一行排不下就换行。返回（各药丸, 整条的底）。
///
/// 左栏只有 236px 宽，分组一多准排不下一行。换行比横向滚动省事——不用记滚到哪
/// 儿了，每个组也都一直点得到；单个名字宽过一整行的，量宽度那一步已经截过。
fn group_tabs(
    left: i32,
    top: i32,
    width: i32,
    widths: &[i32],
    height: i32,
    gap: i32,
) -> (Vec<Rect>, i32) {
    let mut tabs = Vec::with_capacity(widths.len());
    let (mut x, mut y) = (left, top);
    for want in widths {
        let tab = (*want).min(width).max(1);
        if x > left && x + tab > left + width {
            x = left;
            y += height + gap;
        }
        tabs.push(Rect::new(x, y, tab, height));
        x += tab + gap;
    }
    let bottom = if tabs.is_empty() { top } else { y + height };
    (tabs, bottom)
}

/// 一屏的版面。窗口尺寸变了就重算一份，画和点都只看它。
struct Frame {
    width: i32,
    height: i32,
    logo: Rect,
    search: Rect,
    /// 「全部设置」的入口。
    settings: Rect,
    /// 配色分段的三段，顺序和 `THEMES` 一致。
    themes: [Rect; 3],
    /// 时钟右对齐到这个横坐标。
    clock: i32,
    close: Rect,
    /// 左栏卡片、分组标签条和里面列表控件的位置。
    side: Rect,
    groups: Vec<Rect>,
    list: RECT,
    /// 中间：顶部信息、统计分类块、周期条。
    head: Rect,
    stats: Stats,
    tabs: Vec<(Rect, Period)>,
    plot: Plot,
    /// 量柱能占的那块（上面还有一行「成交量」，下面是时间轴）。
    volume: Rect,
    /// 右栏。窗口太窄时两块都不排；没有五档时盘口那块让给明细。
    book: Option<Rect>,
    tape: Option<Rect>,
}

impl Frame {
    fn of(width: i32, height: i32, dpi: u32, m: &Metrics) -> Self {
        let dip = |value: i32| scale(value, dpi);
        let (small, body, strong) = m.text;
        let (pad, gap) = (dip(PAD), dip(GAP));
        let top = dip(TITLE_H);
        let field_h = dip(FIELD_H);
        let field_top = (top - field_h) / 2;
        let dot = dip(DOT);

        // 标题栏。配色分段贴着关闭红点，设置和时钟依次往左排，搜索框摆在标题和
        // 时钟之间的正中间。
        let logo = Rect::new(pad, (top - dip(LOGO)) / 2, dip(LOGO), dip(LOGO));
        let close = Rect::new(width - dip(DOT_RIGHT) - dot / 2, (top - dot) / 2, dot, dot);
        let seg = dip(SEG_W);
        let pill = Rect::new(
            close.left as i32 - dip(14) - 3 * seg,
            field_top + dip(3),
            3 * seg,
            field_h - dip(6),
        );
        let themes = std::array::from_fn(|index| {
            Rect::new(
                pill.left as i32 + index as i32 * seg,
                pill.top as i32,
                seg,
                pill.height() as i32,
            )
        });
        let gear = dip(GEAR);
        let settings = Rect::new(
            pill.left as i32 - dip(10) - gear,
            (top - gear) / 2,
            gear,
            gear,
        );
        let clock = settings.left as i32 - gap;
        let room = (
            logo.right as i32 + dip(10) + m.title + gap,
            clock - m.clock - dip(12),
        );
        let search_w = dip(SEARCH_W).min((room.1 - room.0).max(0));
        let search = Rect::new(
            room.0 + (room.1 - room.0 - search_w).max(0) / 2,
            field_top,
            search_w,
            field_h,
        );

        // 竖向：标题栏 / 内容。内容整块到底，没有状态行——更新时间写在左栏。
        let body_top = top;
        let body_bottom = height - pad;

        // 左栏：卡片一直到底，列表高度取整数行。卡片里先给标题、「更新于」和分组
        // 标签条留位置，剩下多少就排多少行自选。
        let inset = dip(CARD_INSET);
        let side = Rect::new(
            pad,
            body_top,
            dip(SIDE_W),
            (body_bottom - body_top).max(dip(96)),
        );
        let (groups, strip_bottom) = group_tabs(
            side.left as i32 + inset,
            side.top as i32 + dip(12) + strong + dip(2) + small + dip(10),
            side.width() as i32 - 2 * inset,
            &m.groups,
            dip(GROUP_H),
            dip(GROUP_GAP),
        );
        let list_top = strip_bottom + dip(8);
        let rows = ((side.bottom as i32 - list_top - inset) / dip(ROW_H)).max(1);
        let list = RECT {
            left: side.left as i32 + inset,
            top: list_top,
            right: side.right as i32 - inset,
            bottom: list_top + rows * dip(ROW_H),
        };

        // 横向：左栏 / 图表 / 右栏。窄窗口下右栏整列收起来——挤成一条的五档
        // 谁也看不清，不如把地方全给图表。
        let pane_left = pad + dip(SIDE_W) + gap;
        let pane_right = width - pad;
        let pane_w = pane_right - pane_left;
        let column_w = if width >= dip(NARROW) {
            dip(BOOK_W).min(pane_w / 3)
        } else {
            0
        };
        let chart_w = if column_w > 0 {
            pane_w - column_w - gap
        } else {
            pane_w
        };

        let head = Rect::new(pane_left, body_top + dip(2), chart_w, dip(HEAD_H));
        let stat_top = head.bottom as i32 + dip(2);
        let tabs_h = dip(TABS_H);
        // 矮窗口下统计区会一路排到窗口外面，所以先按「图表至少留 MIN_CARD_H」框
        // 出一个盒子，卡只在盒子里排，排不下的行不画。
        let stat_room = body_bottom - dip(16) - tabs_h - dip(MIN_CARD_H) - stat_top;
        let style = StatStyle {
            row: strong + dip(9),
            pad: dip(STAT_PAD),
            cell: dip(STAT_CELL),
        };
        let stats = stat_grid(
            Rect::new(pane_left, stat_top, chart_w, stat_room.max(0)),
            m.stats.iter().sum(),
            &style,
        );

        let tabs_top = stats.bottom + dip(8);
        let mut cursor = pane_left;
        let tabs = m
            .tabs
            .iter()
            .map(|(period, width)| {
                let rect = Rect::new(cursor, tabs_top, *width, tabs_h);
                cursor += width + dip(TAB_GAP);
                (rect, *period)
            })
            .collect();

        // 图表卡片竖着分三段：价格、量柱、时间轴。量柱和价格图共用横轴，
        // 所以两块的左右边界必须一样（都从 `plot.area` 来）。
        let card_top = tabs_top + tabs_h + dip(8);
        let card = Rect::new(
            pane_left,
            card_top,
            chart_w,
            (body_bottom - card_top).max(dip(120)),
        );
        let axis_h = small + dip(8);
        let label_h = small + dip(4);
        let volume_h = ((card.height() as i32 - axis_h - label_h) * 3 / 10)
            .clamp(dip(40), dip(VOLUME_H))
            .max(dip(20));
        let plot = Plot::new(
            card,
            m.gutters.0,
            m.gutters.1,
            dip(16) as f32,
            (label_h + volume_h + axis_h) as f32,
        );
        let volume = Rect {
            left: plot.area.left,
            top: plot.area.bottom + label_h as f32,
            right: plot.area.right,
            bottom: plot.area.bottom + (label_h + volume_h) as f32,
        };

        // 右栏：盘口在上、明细在下。没有五档的（指数、板块）整列都给明细。
        let (book, tape) = if column_w > 0 {
            let column = Rect::new(
                pane_right - column_w,
                body_top,
                column_w,
                body_bottom - body_top,
            );
            // 盘口想要的高度：上下内边距 + 标题 + 表头 + 十档 + 最新价那行。
            let want =
                (2 * dip(ROW_PAD) + 2 * small + dip(14) + 10 * (small + dip(6)) + body + dip(10))
                    as f32;
            if m.book {
                let split = column.top + want.min(column.height() * 0.68);
                (
                    Some(Rect {
                        bottom: split,
                        ..column
                    }),
                    Some(Rect {
                        top: split + gap as f32,
                        ..column
                    }),
                )
            } else {
                (None, Some(column))
            }
        } else {
            (None, None)
        };

        Self {
            width,
            height,
            logo,
            search,
            settings,
            themes,
            clock,
            close,
            side,
            groups,
            list,
            head,
            stats,
            tabs,
            plot,
            volume,
            book,
            tape,
        }
    }
}

/// 自选列表上的长按拖动。
struct Drag {
    /// 拖的是哪一只。按槽位回查不保险：拖的这半秒里可能来一份快照。
    secid: String,
    /// 按下时压在第几行（列表里的槽位，不是自选里的全局下标）。
    from: usize,
    /// 现在要落到第几行。
    to: usize,
    /// 长按够时候了、真的在拖了吗。没到点就松手只算普通点击。
    live: bool,
}

/// 搜索框被借去输分组名这件事。
///
/// 改的是哪个组（空串 = 新建一个）、建完顺手把哪只放进去（空串 = 只建组），以及
/// 输进去的名字——输的过程中它是空的，`Board::take_naming` 交出去时才填上。
pub struct Naming {
    pub from: String,
    pub secid: String,
    pub name: String,
}

pub struct Board {
    hwnd: HWND,
    search: HWND,
    list: HWND,
    dpi: u32,
    /// 小字、正文、半粗、名称、大价格。
    small: Face,
    body: Face,
    strong: Face,
    title: Face,
    huge: Face,
    /// 只用来量字。
    probe: Canvas,
    canvas: Option<Canvas>,
    mask: Option<Canvas>,
    /// 画列表项用的小画布。
    scratch: Option<Canvas>,
    scratch_mask: Option<Canvas>,
    /// 控件底色刷，配色换了才重建。
    brushes: Option<(bool, HBRUSH, HBRUSH)>,
    /// 列表控件最后一项下面那块空白的底色，挂在子类上自己擦。
    list_tint: Option<u32>,
    mode: Mode,
    /// 标题栏和周期条上鼠标压着的热区。
    hover: Option<Spot>,
    /// 图上压着第几个点（分时是第几分钟，K 线是第几根）。
    hover_index: Option<usize>,
    hits: Vec<WatchItem>,
    /// 自选列表（快照的副本，画列表项要用）。
    watch: Vec<Row>,
    /// 分组标签条上有哪几组，顺序归配置说了算。
    groups: Vec<String>,
    /// 左栏正在看哪一组，空串 = 全部。
    group: String,
    /// 正在拖的那一行。
    drag: Option<Drag>,
    /// 正在输分组名吗。
    naming: Option<Naming>,
    /// 正在看谁。
    watching: String,
    quote: Option<Box<Quote>>,
    klines: Option<Box<Klines>>,
    period: Period,
    /// 上一次快照里的周期。配置被外部改动时才跟着走，自己点的不算——否则
    /// 刚点的周期会被随后到达的旧快照拽回去。
    seen: Period,
    /// 均线周期和一屏根数。滚轮改的是后者，改完写回配置。
    chart: ChartConfig,
    status: String,
    source: String,
    /// 状态那行是不是错误（红着写）。
    alert: bool,
    positioned: bool,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            search: std::ptr::null_mut(),
            list: std::ptr::null_mut(),
            dpi: w32::BASE_DPI,
            small: (std::ptr::null_mut(), 14),
            body: (std::ptr::null_mut(), 16),
            strong: (std::ptr::null_mut(), 16),
            title: (std::ptr::null_mut(), 22),
            huge: (std::ptr::null_mut(), 36),
            probe: Canvas::new(1, 1).expect("离屏画布创建失败"),
            canvas: None,
            mask: None,
            scratch: None,
            scratch_mask: None,
            brushes: None,
            list_tint: None,
            mode: Mode::Watch,
            hover: None,
            hover_index: None,
            hits: Vec::new(),
            watch: Vec::new(),
            groups: Vec::new(),
            group: String::new(),
            drag: None,
            naming: None,
            watching: String::new(),
            quote: None,
            klines: None,
            period: Period::default(),
            seen: Period::default(),
            chart: ChartConfig::default(),
            status: String::new(),
            source: String::new(),
            alert: false,
            positioned: false,
        }
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        self.destroy();
    }
}

// 窗口生命周期：句柄和开关、创建窗口和控件、量字体、算版面、位置和大小。
impl Board {
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn created(&self) -> bool {
        !self.hwnd.is_null()
    }

    pub fn visible(&self) -> bool {
        self.created() && unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    /// 正在看的标的，`None` = 窗口没开或还没选。
    pub fn watching(&self) -> Option<String> {
        (self.visible() && !self.watching.is_empty()).then(|| self.watching.clone())
    }

    pub fn period(&self) -> Period {
        self.period
    }

    pub fn destroy(&mut self) {
        if self.created() {
            unsafe { DestroyWindow(self.hwnd) };
            self.hwnd = std::ptr::null_mut();
        }
        for face in [self.small, self.body, self.strong, self.title, self.huge] {
            if !face.0.is_null() {
                unsafe { DeleteObject(face.0 as HGDIOBJ) };
            }
        }
        self.small.0 = std::ptr::null_mut();
        self.body.0 = std::ptr::null_mut();
        self.strong.0 = std::ptr::null_mut();
        self.title.0 = std::ptr::null_mut();
        self.huge.0 = std::ptr::null_mut();
        if let Some((_, field, card)) = self.brushes.take() {
            unsafe {
                DeleteObject(field as HGDIOBJ);
                DeleteObject(card as HGDIOBJ);
            }
        }
    }

    pub fn hide(&self) {
        if self.created() {
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    pub fn show(
        &mut self,
        state: *mut super::UiCell,
        window: &WindowConfig,
        dark: bool,
        period: Period,
    ) {
        // 打开时按配置里记的周期来，之后就听窗口里点的。
        self.period = period;
        self.seen = period;
        if !self.create(state, window, dark) {
            return;
        }
        w32::polish_window(self.hwnd, dark, Theme::of(dark).window);
        self.set_topmost(window.topmost);
        unsafe {
            ShowWindow(self.hwnd, SW_SHOW);
            SetForegroundWindow(self.hwnd);
            SetFocus(self.list);
            InvalidateRect(self.hwnd, std::ptr::null(), 1);
        }
    }

    fn create(&mut self, state: *mut super::UiCell, window: &WindowConfig, dark: bool) -> bool {
        if self.created() {
            return true;
        }
        let hwnd = unsafe {
            CreateWindowExW(
                EX_STYLE,
                wide(CLASS).as_ptr(),
                wide("StockBar · 行情台").as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                scale(window.width as i32, w32::BASE_DPI),
                scale(window.height as i32, w32::BASE_DPI),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                w32::instance(),
                state.cast(),
            )
        };
        if hwnd.is_null() {
            warn!("创建行情台窗口失败");
            return false;
        }
        self.hwnd = hwnd;
        self.dpi = dpi_for(hwnd);
        self.small = self.face(11, FW_NORMAL);
        self.body = self.face(13, FW_NORMAL);
        self.strong = self.face(13, FW_SEMIBOLD);
        self.title = self.face(19, FW_SEMIBOLD);
        self.huge = self.face(30, FW_SEMIBOLD);
        w32::polish_window(hwnd, dark, Theme::of(dark).window);
        self.build_controls();
        if !self.positioned {
            self.reposition(window);
            self.positioned = true;
        }
        self.layout();
        // 窗口没开的这段时间自选照样在更新，列表是空的，这里补齐。
        self.refill();
        true
    }

    fn face(&self, size: i32, weight: u32) -> Face {
        let font = create_font(scale(size, self.dpi), weight);
        unsafe { SelectObject(self.probe.dc, font as HGDIOBJ) };
        (font, w32::line_height(self.probe.dc))
    }

    fn build_controls(&mut self) {
        let parent = self.hwnd;
        let font = self.body.0;

        // 输入框不要边框：外面那圈圆角是自己画的。搜索框一直露在标题栏上。
        self.search = control(
            parent,
            "EDIT",
            "",
            WS_TABSTOP | ES_AUTOHSCROLL as u32,
            ID_SEARCH,
            font,
        );
        self.list = control(parent, "LISTBOX", "", widget::list_style(), ID_LIST, font);

        unsafe {
            let hint = wide(SEARCH_HINT);
            SendMessageW(self.search, EM_SETCUEBANNER, 1, hint.as_ptr() as LPARAM);
            SendMessageW(
                self.list,
                LB_SETITEMHEIGHT,
                0,
                scale(ROW_H, self.dpi) as LPARAM,
            );
            // 让回车 / Esc / Tab / 左右键、滚轮和长按拖动在控件里也能用。
            SetWindowSubclass(self.search, Some(control_proc), ID_SEARCH, 0);
            SetWindowSubclass(self.list, Some(control_proc), ID_LIST, 0);
        }
    }

    fn client_size(&self) -> (i32, i32) {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe { GetClientRect(self.hwnd, &mut rect) };
        (rect.right.max(1), rect.bottom.max(1))
    }

    /// 当前窗口的版面。
    fn frame(&self) -> Frame {
        let (width, height) = self.client_size();
        let dip = |value: i32| scale(value, self.dpi);
        let probe = self.probe.dc;
        // 周期用半粗量：选中的那个是半粗，宽一点，按它留位置才不会跳。
        let tabs = Period::ALL
            .iter()
            .map(|period| (*period, chart::measure(probe, period.label(), self.strong)))
            .collect();
        let groups = self
            .group_labels()
            .iter()
            .map(|label| chart::measure(probe, label, self.small) + 2 * dip(GROUP_PAD))
            .collect();
        let metrics = Metrics {
            text: (self.small.1, self.body.1, self.strong.1),
            gutters: self.gutters(),
            tabs,
            title: chart::measure(probe, TITLE, self.strong)
                + chart::measure(probe, SUBTITLE, self.small)
                + dip(10),
            clock: chart::measure(probe, CLOCK_ROOM, self.small),
            stats: stat_counts(self.quote.as_deref()),
            groups,
            book: self
                .quote
                .as_deref()
                .is_some_and(|quote| !quote.book.is_empty()),
        };
        Frame::of(width, height, self.dpi, &metrics)
    }

    /// 分组标签条上的那几个词：「全部」在最前，后面按配置里的顺序。
    ///
    /// 太长的名字先截一截，一个组名不至于把整条标签撑破。量宽度和画字都读这一
    /// 份，两边不会算歪。
    fn group_labels(&self) -> Vec<String> {
        let room = scale(SIDE_W - 2 * CARD_INSET - 2 * GROUP_PAD, self.dpi);
        std::iter::once(GROUP_ALL)
            .chain(self.groups.iter().map(String::as_str))
            .map(|name| elide(self.probe.dc, name, self.small, room))
            .collect()
    }

    /// 纵轴刻度要占多宽。指数的价位是五位数，按个股的宽度留位置会被卡片边缘
    /// 切掉，所以按真正要画的数字量一遍。
    fn gutters(&self) -> (f32, f32) {
        let floor = (scale(34, self.dpi), scale(40, self.dpi));
        if self.period == Period::Trend {
            return chart::gutters(self.quote.as_deref(), self.probe.dc, self.small, floor);
        }
        let Some(klines) = self.klines.as_deref() else {
            return (floor.0 as f32 + 14.0, floor.1 as f32 + 12.0);
        };
        // 用整段的最高价估：刻度只要够宽就行，差一位不影响。
        let widest = klines
            .candles
            .iter()
            .map(|candle| candle.high)
            .fold(0.0f64, f64::max);
        let price = chart::measure(
            self.probe.dc,
            &format!("{widest:.*}", klines.decimals),
            self.small,
        );
        let pct = chart::measure(self.probe.dc, "+00.00%", self.small);
        (
            price.max(floor.0) as f32 + 14.0,
            pct.max(floor.1) as f32 + 12.0,
        )
    }

    /// 标题栏右边那串时间：本机时钟 + 时段（A 股才判得出来）。
    fn clock_text(&self) -> String {
        let now = Local::now().format("%H:%M:%S").to_string();
        match self.session() {
            Some(session) => format!("{now} · {}", session_text(session)),
            None => now,
        }
    }

    /// 正在看的标的现在处于哪个时段。非 A 股标的没有判断依据。
    fn session(&self) -> Option<Session> {
        let quote = self.quote.as_deref()?;
        market::session::session_of(&quote.secid, Local::now())
    }

    /// 控件跟着版面走。窗口一缩放就要重来一遍。
    fn layout(&self) {
        if !self.created() {
            return;
        }
        let frame = self.frame();
        let inset = scale(5, self.dpi);
        place(
            self.search,
            frame.search.left as i32 + scale(28, self.dpi),
            frame.search.top as i32 + inset,
            frame.search.width() as i32 - scale(36, self.dpi),
            frame.search.height() as i32 - 2 * inset,
        );
        place(
            self.list,
            frame.list.left,
            frame.list.top,
            frame.list.right - frame.list.left,
            frame.list.bottom - frame.list.top,
        );
    }

    /// 第一次打开：配置里记过位置就用它，没有就摆到工作区正中间偏上。
    fn reposition(&self, window: &WindowConfig) {
        let dip = |value: i32| scale(value, self.dpi);
        let (width, height) = (dip(window.width as i32), dip(window.height as i32));
        let work = work_area(self.hwnd);
        let (x, y) = match (window.x, window.y) {
            (Some(x), Some(y)) => (x, y),
            _ => (
                work.left + (work.right - work.left - width).max(0) / 2,
                work.top + ((work.bottom - work.top - height) / 3).max(0),
            ),
        };
        unsafe {
            SetWindowPos(
                self.hwnd,
                zorder(window.topmost),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE,
            )
        };
    }

    /// 把窗口挪到（或挪出）置顶层。位置和大小都不动。
    pub fn set_topmost(&self, topmost: bool) {
        if !self.created() {
            return;
        }
        unsafe {
            SetWindowPos(
                self.hwnd,
                zorder(topmost),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }

    /// 拖完 / 拉完之后把位置和大小报回去存档。
    pub fn geometry(&self, topmost: bool) -> Option<WindowConfig> {
        if !self.created() {
            return None;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(self.hwnd, &mut rect) } == 0 {
            return None;
        }
        // 配置里存的是 96 DPI 下的尺寸，换算回去。
        let back =
            |value: i32| (value as i64 * w32::BASE_DPI as i64 / self.dpi.max(1) as i64) as i32;
        Some(WindowConfig {
            width: back(rect.right - rect.left).max(0) as u32,
            height: back(rect.bottom - rect.top).max(0) as u32,
            x: Some(rect.left),
            y: Some(rect.top),
            topmost,
        })
    }
}

// 数据同步：自选、搜索结果、详情、K 线和周期进来之后各归各位，改完顺手把
// 该重画的那一块标脏。
impl Board {
    /// 自选变了。返回该改看谁（没变就是 `None`）。
    pub fn sync(&mut self, rows: &[Row], groups: &[String]) -> Option<String> {
        let before = self.listed();
        let strip = self.groups != groups;
        self.watch = rows.to_vec();
        self.groups = groups.to_vec();
        // 快照里没有正在看的这个组名：要么用户刚把它删了，要么它是刚新建的、快照
        // 还没追上来。前者必须退回「全部」，否则列表会一直空着；后者组里已经有货
        // 了，等下一份快照就好。
        if !self.group.is_empty()
            && !self.groups.contains(&self.group)
            && !self.watch.iter().any(|row| row.group == self.group)
        {
            self.group.clear();
        }
        let changed = self.listed() != before;
        if !self.created() {
            return None;
        }
        if strip {
            self.invalidate_side();
        }
        if self.mode == Mode::Watch {
            if changed {
                self.refill();
            } else {
                unsafe { InvalidateRect(self.list, std::ptr::null(), 0) };
            }
        }
        // 跟着选中行走；一条都没选就默认看列表里第一只。
        let wanted = self.selected_watch().or_else(|| {
            let first = self.listed().first().cloned()?;
            if self.mode == Mode::Watch {
                unsafe { SendMessageW(self.list, LB_SETCURSEL, 0, 0) };
            }
            Some(first)
        });
        match wanted {
            Some(secid) if secid != self.watching => {
                self.watching = secid.clone();
                self.quote = None;
                self.klines = None;
                self.hover_index = None;
                self.invalidate_pane();
                Some(secid)
            }
            _ => {
                self.invalidate_pane();
                None
            }
        }
    }

    /// 列表里现在装着自选里的哪几只（按当前分组过滤），值是在 `watch` 里的下标。
    fn shown(&self) -> Vec<usize> {
        visible_rows(&self.watch, &self.group)
    }

    /// 同上，但取的是 secid：判断列表内容有没有变、以及找「第一只」时用它。
    fn listed(&self) -> Vec<String> {
        self.shown()
            .iter()
            .filter_map(|index| self.watch.get(*index))
            .map(|row| row.secid.clone())
            .collect()
    }

    /// 当前分组是标签条上的第几个。找不着（刚被删掉）就当「全部」。
    fn group_slot(&self) -> usize {
        if self.group.is_empty() {
            return 0;
        }
        self.groups
            .iter()
            .position(|name| *name == self.group)
            .map_or(0, |index| index + 1)
    }

    /// 标签条上第 `slot` 个是哪个分组（「全部」是空串）。
    pub fn group_at(&self, slot: usize) -> Option<String> {
        match slot.checked_sub(1) {
            None => Some(String::new()),
            Some(index) => self.groups.get(index).cloned(),
        }
    }

    /// 点了标签条上的第 `slot` 个。返回该改看谁。
    fn pick_slot(&mut self, slot: usize) -> Option<String> {
        let wanted = self.group_at(slot)?;
        self.pick_group(&wanted)
    }

    /// 换到某个分组（空串 = 全部）。返回该改看谁（组里还看得见原来那只就是
    /// `None`）。
    fn pick_group(&mut self, group: &str) -> Option<String> {
        if self.group == group {
            return None;
        }
        self.group = group.to_string();
        self.cancel_drag();
        self.refill();
        self.invalidate_side();
        // 这一组里没有正在看的那只，就跟到组里第一只上。
        let listed = self.listed();
        if listed.contains(&self.watching) {
            return None;
        }
        let first = listed.first()?.clone();
        self.watching = first.clone();
        self.quote = None;
        self.klines = None;
        self.hover_index = None;
        self.invalidate_pane();
        Some(first)
    }

    /// 切到某个分组，顺手把组名记上。
    ///
    /// 新建 / 改名之后立刻切过去，可那会儿快照还没回来，`groups` 里还没有这个
    /// 名字——先自己记上，标签条马上就画得出来。
    pub fn show_group(&mut self, name: &str) -> Option<String> {
        if !name.is_empty() && !self.groups.iter().any(|group| group == name) {
            self.groups.push(name.to_string());
        }
        self.pick_group(name)
    }

    /// 按当前模式把列表项重建一遍（列表项内容自己画，这里只管条数）。
    fn refill(&self) {
        if !self.created() {
            return;
        }
        let listed = self.listed();
        let count = match self.mode {
            Mode::Watch => listed.len(),
            Mode::Search => self.hits.len(),
        };
        unsafe {
            let selected = SendMessageW(self.list, LB_GETCURSEL, 0, 0);
            SendMessageW(self.list, WM_SETREDRAW, 0, 0);
            SendMessageW(self.list, LB_RESETCONTENT, 0, 0);
            for _ in 0..count {
                SendMessageW(self.list, LB_ADDSTRING, 0, 0);
            }
            let keep = match self.mode {
                // 自选重建后停在正在看的那只上，实在找不到就守住原来的行号。
                Mode::Watch => listed
                    .iter()
                    .position(|secid| *secid == self.watching)
                    .map(|index| index as LRESULT)
                    .or_else(|| (selected >= 0 && (selected as usize) < count).then_some(selected))
                    .unwrap_or(-1),
                Mode::Search if count > 0 => 0,
                _ => -1,
            };
            if keep >= 0 {
                SendMessageW(self.list, LB_SETCURSEL, keep as WPARAM, 0);
            }
            SendMessageW(self.list, WM_SETREDRAW, 1, 0);
            InvalidateRect(self.list, std::ptr::null(), 1);
        }
    }

    pub fn fill_results(&mut self, hits: Vec<WatchItem>) {
        self.hits = hits;
        if self.mode == Mode::Search {
            self.refill();
            self.invalidate_side();
        }
    }

    /// 详情来了。只认当前正在看的那只。
    pub fn update(&mut self, quote: Box<Quote>) {
        if quote.secid != self.watching {
            return;
        }
        self.quote = Some(quote);
        self.invalidate_pane();
    }

    /// K 线来了。标的或周期对不上的（切换途中的旧响应）直接丢掉。
    pub fn update_klines(&mut self, klines: Box<Klines>) {
        if klines.secid != self.watching || klines.period != self.period {
            // 切标的 / 切周期途中到达的旧响应。这条路是静默的，所以出问题时
            // 「拉到了却不显示」只有日志看得见。
            tracing::debug!(
                "丢掉一段 K 线：{} {} 到了，可现在在看 {} {}",
                klines.secid,
                klines.period.label(),
                self.watching,
                self.period.label()
            );
            return;
        }
        tracing::debug!(
            "收下 {} {} 共 {} 根",
            klines.secid,
            klines.period.label(),
            klines.candles.len()
        );
        self.klines = Some(klines);
        self.invalidate_pane();
    }

    /// 换周期。返回 true 表示真的换了，得重新去拉一段。
    pub fn set_period(&mut self, period: Period) -> bool {
        if self.period == period {
            return false;
        }
        self.period = period;
        self.klines = None;
        self.hover_index = None;
        self.invalidate_pane();
        true
    }

    /// 跟上配置里的周期。只认「和上次快照不一样」的那种变化——刚点过的周期
    /// 不能被随后到达的旧快照拽回去。
    pub fn adopt(&mut self, period: Period) {
        if period == self.seen {
            return;
        }
        self.seen = period;
        self.set_period(period);
    }

    /// 跟上配置里的图表设置（均线、一屏根数）。滚轮改完也会绕一圈从这儿回来。
    pub fn adopt_chart(&mut self, chart: &ChartConfig) {
        if self.chart == *chart {
            return;
        }
        self.chart = chart.clone();
        self.invalidate_pane();
    }

    /// 一屏画多少根。0 = 按窗口宽度自动。
    fn zoom(&self) -> usize {
        self.chart.candles as usize
    }

    /// 滚轮在图上滚一格：改一屏的根数，返回要写回配置的那一份（没变就是 `None`）。
    ///
    /// 从「自动」开始滚时先把这一屏实际的根数落成一个具体值，不然第一下会从 0 跳到
    /// 一个莫名其妙的数。步长按当前根数的两成走，密的时候滚得快、稀的时候滚得细。
    pub fn zoom_by(&mut self, delta: i16, x: i32, y: i32) -> Option<ChartConfig> {
        // 分时没有「几根」这回事，它是一天一条线。
        if self.period == Period::Trend {
            return None;
        }
        let frame = self.frame();
        if !frame.plot.card.contains(x, y, 0.0) {
            return None;
        }
        let unit = self.dpi as f32 / w32::BASE_DPI as f32;
        let total = self
            .klines
            .as_deref()
            .map_or(0, |klines| klines.candles.len());
        let now = Axis::zoomed(total, &frame.plot, unit, self.zoom()).count as i32;
        let step = (now / 5).max(2);
        // 往前推是放大：少画几根、每根更宽。
        let want = (now - if delta > 0 { step } else { -step }).clamp(ZOOM_MIN, ZOOM_MAX) as u32;
        if want == self.chart.candles {
            return None;
        }
        self.chart.candles = want;
        // 根数变了，原来压着的那一根就不是那一根了。
        self.hover_index = None;
        self.invalidate_pane();
        Some(self.chart.clone())
    }

    pub fn set_status(&mut self, text: &str, source: &str, alert: bool) {
        if self.status == text && self.source == source && self.alert == alert {
            return;
        }
        self.status = text.to_string();
        self.source = source.to_string();
        self.alert = alert;
        self.invalidate_side();
    }

    pub fn query(&self) -> String {
        if self.created() {
            window_text(self.search)
        } else {
            String::new()
        }
    }

    /// 只重画中间和右边：价格每几秒动一次，左边的列表不用跟着闪。
    fn invalidate_pane(&self) {
        if !self.created() {
            return;
        }
        let frame = self.frame();
        let area = RECT {
            left: frame.head.left as i32 - 2,
            top: frame.head.top as i32 - 2,
            right: frame.width,
            bottom: frame.height,
        };
        unsafe { InvalidateRect(self.hwnd, &area, 0) };
    }

    /// 左栏那张卡片（标题、更新时间、列表下面的空白）。
    fn invalidate_side(&self) {
        if !self.created() {
            return;
        }
        let frame = self.frame();
        let area = RECT {
            left: 0,
            top: 0,
            right: frame.side.right as i32 + 2,
            bottom: frame.height,
        };
        unsafe { InvalidateRect(self.hwnd, &area, 0) };
    }

    fn invalidate_title(&self) {
        if !self.created() {
            return;
        }
        let area = RECT {
            left: 0,
            top: 0,
            right: self.client_size().0,
            bottom: scale(TITLE_H, self.dpi),
        };
        unsafe { InvalidateRect(self.hwnd, &area, 0) };
    }

    /// 周期条那一行。
    fn invalidate_tabs(&self) {
        if !self.created() {
            return;
        }
        let frame = self.frame();
        let Some((first, _)) = frame.tabs.first() else {
            return;
        };
        let area = RECT {
            left: first.left as i32 - 2,
            top: first.top as i32 - 2,
            right: frame.width,
            bottom: first.bottom as i32 + 2,
        };
        unsafe { InvalidateRect(self.hwnd, &area, 0) };
    }
}

// 选中项和搜索：列表里停在哪一行、看的是哪一只，以及搜索框和自选之间怎么换。
impl Board {
    fn selection(&self) -> Option<usize> {
        if !self.created() {
            return None;
        }
        let index = unsafe { SendMessageW(self.list, LB_GETCURSEL, 0, 0) };
        (index >= 0).then_some(index as usize)
    }

    /// 选中的自选行。搜索模式下列表里装的是结果，这时看的还是原来那只。
    pub fn selected_watch(&self) -> Option<String> {
        if self.mode != Mode::Watch {
            return (!self.watching.is_empty()).then(|| self.watching.clone());
        }
        let slot = self.selection()?;
        self.watch
            .get(*self.shown().get(slot)?)
            .map(|row| row.secid.clone())
    }

    pub fn selected_hit(&self) -> Option<WatchItem> {
        (self.mode == Mode::Search)
            .then(|| self.hits.get(self.selection()?).cloned())
            .flatten()
    }

    /// 列表换行了：自选模式下跟着换标的。
    pub fn on_select(&mut self) -> Option<String> {
        if self.mode != Mode::Watch {
            return None;
        }
        let secid = self.selected_watch()?;
        if secid == self.watching {
            return None;
        }
        self.watching = secid.clone();
        self.quote = None;
        self.klines = None;
        self.hover_index = None;
        self.invalidate_pane();
        Some(secid)
    }

    /// 搜索框里的字变了。删空就把自选放回列表。
    pub fn on_query_changed(&mut self) {
        // 搜索框正被借去输分组名，这时候的每一下键都不是在搜东西。
        if self.naming.is_some() {
            return;
        }
        let wanted = if self.query().trim().is_empty() {
            Mode::Watch
        } else {
            Mode::Search
        };
        if self.mode == wanted {
            return;
        }
        self.mode = wanted;
        // 换一批内容进列表，上一轮的搜索结果不能留着。
        self.hits.clear();
        self.cancel_drag();
        self.refill();
        if wanted == Mode::Watch {
            self.select_watching();
        }
        self.invalidate_side();
    }

    /// 清掉搜索框，列表换回自选。返回 true 表示确实清了（Esc 要据此决定是不是
    /// 关窗）。
    pub fn clear_search(&mut self) -> bool {
        if !self.created() || self.query().is_empty() {
            return false;
        }
        unsafe { SetWindowTextW(self.search, wide("").as_ptr()) };
        self.mode = Mode::Watch;
        self.hits.clear();
        self.refill();
        self.select_watching();
        unsafe { SetFocus(self.list) };
        self.invalidate_side();
        true
    }

    /// 让列表停在正在看的那只上。
    fn select_watching(&self) {
        if let Some(index) = self
            .listed()
            .iter()
            .position(|secid| *secid == self.watching)
        {
            unsafe { SendMessageW(self.list, LB_SETCURSEL, index as WPARAM, 0) };
        }
    }

    /// 搜索框里按下 / 上键：跳到列表里挑结果。
    pub fn focus_list(&self) {
        if !self.created() {
            return;
        }
        unsafe {
            if self.selection().is_none() && !self.hits.is_empty() {
                SendMessageW(self.list, LB_SETCURSEL, 0, 0);
            }
            SetFocus(self.list);
        }
    }
}

// 自选列表上的长按拖动，和借搜索框输分组名。
impl Board {
    /// 鼠标压在列表的第几行。行高是 `LB_SETITEMHEIGHT` 定死的，所以直接除；
    /// 拖到列表尽头外面就按最后一行算。
    fn slot_at(&self, y: i32) -> Option<usize> {
        let count = unsafe { SendMessageW(self.list, LB_GETCOUNT, 0, 0) };
        if count <= 0 {
            return None;
        }
        let top = unsafe { SendMessageW(self.list, LB_GETTOPINDEX, 0, 0) }.max(0) as usize;
        let height = scale(ROW_H, self.dpi).max(1);
        Some((top + (y.max(0) / height) as usize).min(count as usize - 1))
    }

    /// 列表上按下了：先记着，等长按计时器来叫。搜索结果不许拖。
    fn press(&mut self, y: i32) -> bool {
        if self.mode != Mode::Watch {
            return false;
        }
        let Some(slot) = self.slot_at(y) else {
            return false;
        };
        // 连 secid 一起记下来：拖的这半秒里可能来一份快照把列表重建掉，届时按槽位
        // 回查就是另一只了。
        let Some(secid) = self
            .shown()
            .get(slot)
            .and_then(|index| self.watch.get(*index))
            .map(|row| row.secid.clone())
        else {
            return false;
        };
        self.drag = Some(Drag {
            secid,
            from: slot,
            to: slot,
            live: false,
        });
        true
    }

    /// 按下还没松手吗（含还在等长按那会儿）。这期间不让列表自己按鼠标改选中行。
    fn pressing(&self) -> bool {
        self.drag.is_some()
    }

    fn dragging(&self) -> bool {
        self.drag.as_ref().is_some_and(|drag| drag.live)
    }

    /// 长按到点了：真的进入拖动。返回 true 表示这一下才刚进来。
    fn arm(&mut self) -> bool {
        let Some(drag) = &mut self.drag else {
            return false;
        };
        if drag.live {
            return false;
        }
        drag.live = true;
        unsafe { InvalidateRect(self.list, std::ptr::null(), 0) };
        true
    }

    /// 拖动中指针挪到了 `y`：换个落点。
    fn drag_to(&mut self, y: i32) {
        let slot = self.slot_at(y);
        let Some(drag) = &mut self.drag else {
            return;
        };
        let Some(slot) = slot.filter(|slot| drag.live && drag.to != *slot) else {
            return;
        };
        drag.to = slot;
        unsafe { InvalidateRect(self.list, std::ptr::null(), 0) };
    }

    /// 指针压在列表上下边缘外面时滚一行。光靠 `WM_MOUSEMOVE` 不行——手停在边上
    /// 不动就再也不会来消息了，所以这一步挂在计时器上。
    fn drag_edge(&mut self) {
        if !self.dragging() {
            return;
        }
        let mut point = POINT { x: 0, y: 0 };
        let mut area = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            GetCursorPos(&mut point);
            ScreenToClient(self.list, &mut point);
            GetClientRect(self.list, &mut area);
        }
        let step = if point.y < 0 {
            -1
        } else if point.y >= area.bottom {
            1
        } else {
            0
        };
        if step != 0 {
            let top = unsafe { SendMessageW(self.list, LB_GETTOPINDEX, 0, 0) } as i32;
            unsafe { SendMessageW(self.list, LB_SETTOPINDEX, (top + step).max(0) as WPARAM, 0) };
        }
        self.drag_to(point.y);
    }

    /// 松手：拖动真的挪过位置才发命令，原地放下当没发生。
    fn drop_drag(&mut self) -> Option<Command> {
        let drag = self.drag.take()?;
        unsafe { InvalidateRect(self.list, std::ptr::null(), 0) };
        if !drag.live || drag.to == drag.from {
            return None;
        }
        Some(Command::Move {
            secid: drag.secid,
            to: move_target(&self.shown(), drag.to)?,
        })
    }

    /// 拖动作废（Esc、捕获被抢走、焦点丢了）。返回 true 表示确实取消了一次。
    fn cancel_drag(&mut self) -> bool {
        if self.drag.take().is_none() {
            return false;
        }
        if !self.list.is_null() {
            unsafe { InvalidateRect(self.list, std::ptr::null(), 0) };
        }
        true
    }

    /// 右键落在哪一行：把它变成选中行，返回它是哪一只。搜索结果没有这套菜单。
    ///
    /// `y` 是列表客户区里的纵坐标；`None` 是键盘上的菜单键，那时候就对着选中行。
    pub fn aim(&mut self, y: Option<i32>) -> Option<String> {
        if self.mode != Mode::Watch {
            return None;
        }
        let slot = match y {
            Some(y) => self.slot_at(y)?,
            None => self.selection()?,
        };
        unsafe { SendMessageW(self.list, LB_SETCURSEL, slot as WPARAM, 0) };
        self.watch
            .get(*self.shown().get(slot)?)
            .map(|row| row.secid.clone())
    }

    /// 借搜索框输分组名。
    ///
    /// 这个窗口只有搜索框一个能打字的地方，新建和改名都走它：字预先填上、光标全
    /// 选，左栏的说明行会写清楚在哪儿输，回车确认、Esc 作废。
    pub fn start_naming(&mut self, from: &str, secid: &str) {
        if !self.created() {
            return;
        }
        self.naming = Some(Naming {
            from: from.to_string(),
            secid: secid.to_string(),
            name: String::new(),
        });
        self.mode = Mode::Watch;
        self.hits.clear();
        unsafe {
            SetWindowTextW(self.search, wide(from).as_ptr());
            let hint = wide(NAME_HINT);
            SendMessageW(self.search, EM_SETCUEBANNER, 1, hint.as_ptr() as LPARAM);
            SetFocus(self.search);
            // 全选：改名时直接打字就顶掉旧名字。
            SendMessageW(self.search, EM_SETSEL, 0, -1);
        }
        self.invalidate_side();
    }

    pub fn naming(&self) -> bool {
        self.naming.is_some()
    }

    /// 回车确认：把输进去的名字连着「改哪个组、带上哪只」一起交出去。
    pub fn take_naming(&mut self) -> Option<Naming> {
        let mut naming = self.naming.take()?;
        naming.name = self.query().trim().to_string();
        self.restore_search();
        Some(naming)
    }

    /// Esc：作废这次输名字。返回 true 表示这一下 Esc 用掉了。
    pub fn cancel_naming(&mut self) -> bool {
        if self.naming.take().is_none() {
            return false;
        }
        self.restore_search();
        true
    }

    /// 把搜索框从「输分组名」还原成搜索框。
    fn restore_search(&mut self) {
        unsafe {
            SetWindowTextW(self.search, wide("").as_ptr());
            let hint = wide(SEARCH_HINT);
            SendMessageW(self.search, EM_SETCUEBANNER, 1, hint.as_ptr() as LPARAM);
            SetFocus(self.list);
        }
        self.mode = Mode::Watch;
        self.hits.clear();
        self.refill();
        self.select_watching();
        self.invalidate_side();
    }
}

// 绘制：整窗那一趟离屏绘制，加上它要先算好的量柱和悬停气泡。
impl Board {
    /// 整窗重画：底色、标题栏、左栏卡片、中间（头部 + 统计块 + 周期 + 图表）、
    /// 右栏（盘口 + 明细）。列表项是系统控件，在 WM_DRAWITEM 里另画。
    fn paint(&mut self, dc: HDC, palette: &Theme, theme: &str) {
        let (width, height) = self.client_size();
        self.tint_list(palette.card);
        let stale = self
            .canvas
            .as_ref()
            .is_none_or(|canvas| canvas.width != width || canvas.height != height);
        if stale {
            self.canvas = Canvas::new(width, height);
            self.mask = Canvas::new(width, height);
        }

        let dpi = self.dpi;
        let dip = |value: i32| scale(value, dpi);
        let unit = dpi as f32 / w32::BASE_DPI as f32;
        let probe = self.probe.dc;
        let faces = Faces {
            title: self.title,
            huge: self.huge,
            body: self.body,
            small: self.small,
        };
        let strong = self.strong;
        let frame = self.frame();
        let period = self.period;
        let zoom = self.zoom();
        let ma = self.chart.ma.clone();
        let quote = self.quote.clone();
        let klines = self.klines.clone();
        let session = self.session();
        let hover = self.hover;
        let searching = self.mode == Mode::Search;
        let naming = self.naming.is_some();
        let (watched, found) = (self.watch.len(), self.hits.len());
        let (status, source, alert) = (self.status.clone(), self.source.clone(), self.alert);
        let clock = self.clock_text();
        let (labels, active) = (self.group_labels(), self.group_slot());
        // 统计块的标题和值：还没有行情时按一份空详情画，四块的格子和 `--` 都在，
        // 行情到了就地填上，版面不动。
        let groups = match quote.as_deref() {
            Some(quote) => quote.stat_groups(),
            None => Quote::default().stat_groups(),
        };
        let pad = dip(10);
        // 量柱和气泡的形状都得在文字之前画，所以先算好。
        let bars = self.bars(&frame);
        let tip = self.tip(&frame, probe, &faces, palette, pad);
        let (canvas, mask) = match (&mut self.canvas, &mut self.mask) {
            (Some(canvas), Some(mask)) => (canvas, mask),
            _ => return,
        };

        canvas.fill(0xFF00_0000 | palette.window);
        // 标题栏：图标、搜索框、设置、配色分段、关闭红点。
        logo_mark(canvas, frame.logo, palette, unit);
        let field_radius = dip(FIELD_RADIUS) as f32;
        paint::fill_round_rect(canvas, frame.search, field_radius, palette.field, 255);
        paint::stroke_round_rect(canvas, frame.search, field_radius, 1.0, palette.border, 220);
        paint::magnifier(canvas, frame.search, unit, palette.subtle, true);
        let gear_hot = hover == Some(Spot::Settings);
        if gear_hot {
            let plate = frame.settings.inset(-2.0 * unit, -2.0 * unit);
            paint::fill_round_rect(canvas, plate, plate.height() * 0.5, palette.hover, 255);
        }
        paint::sliders(
            canvas,
            frame.settings,
            unit,
            if gear_hot {
                palette.text
            } else {
                palette.subtle
            },
        );
        theme_pill(canvas, &frame, palette, theme, hover, unit);
        paint::close_dot(
            canvas,
            frame.close,
            palette.close,
            hover == Some(Spot::Close),
            unit,
        );

        // 四张卡片：左栏、图表、盘口、明细。
        let radius = dip(CARD_RADIUS) as f32;
        for card in [
            Some(frame.side),
            Some(frame.plot.card),
            frame.book,
            frame.tape,
        ]
        .into_iter()
        .flatten()
        {
            paint::fill_round_rect(canvas, card, radius, palette.card, 255);
            paint::stroke_round_rect(canvas, card, radius, 1.0, palette.border, 200);
        }
        // 统计分类块也是一张张小卡，画在中间那一栏上半部分。
        stat_shapes(canvas, &frame.stats, palette, radius);
        // 分组标签条：当前那颗填强调色，鼠标压着的填弱高亮。
        for (index, rect) in frame.groups.iter().enumerate() {
            let fill = match (index == active, hover == Some(Spot::Group(index))) {
                (true, _) => Some(palette.accent),
                (false, true) => Some(palette.hover),
                (false, false) => None,
            };
            if let Some(fill) = fill {
                paint::fill_round_rect(canvas, *rect, rect.height() * 0.5, fill, 255);
            }
        }
        // 选中的那个周期底下画一条强调色的短线。
        if let Some((rect, _)) = frame.tabs.iter().find(|(_, tab)| *tab == period) {
            let line = Rect {
                left: rect.left,
                top: rect.bottom - 2.0 * unit,
                right: rect.right,
                bottom: rect.bottom,
            };
            paint::fill_round_rect(canvas, line, unit, palette.accent, 255);
        }

        // 图表：分时走折线，别的周期都是蜡烛。
        match (period, quote.as_deref(), klines.as_deref()) {
            (Period::Trend, Some(quote), _) => {
                chart::plot_shapes(canvas, &frame.plot, quote, palette, unit.max(1.0), session);
            }
            (_, _, Some(klines)) if period != Period::Trend => {
                let axis = Axis::zoomed(klines.candles.len(), &frame.plot, unit, zoom);
                if let Some(range) = Range::of(klines, &axis) {
                    kline::candle_shapes(canvas, &frame.plot, klines, &axis, &range, palette, unit);
                    kline::ma_shapes(canvas, &frame.plot, klines, &axis, &range, &ma, unit);
                }
            }
            _ => {}
        }
        kline::volume_shapes(canvas, frame.volume, &bars.0, bars.1, palette);
        if let Some(tip) = &tip {
            // 竖线要一路贯到量柱底下，横着看得出这一分钟量大不大。
            let span = Rect {
                bottom: frame.volume.bottom,
                ..frame.plot.area
            };
            kline::tip_shapes(canvas, tip, span, palette, unit);
        }
        if let Some(quote) = quote.as_deref() {
            let inset = dip(ROW_PAD) as f32;
            let pill = dip(PILL_RADIUS) as f32;
            if let Some(area) = frame.book {
                book_shapes(canvas, area, quote, palette, &faces, inset, strong.1, pill);
            }
            if let Some(area) = frame.tape {
                tape_shapes(canvas, area, quote, palette, &faces, inset, pill);
            }
        }

        let Some(mut text) = Text::new(canvas, mask) else {
            return;
        };
        // 标题栏的字：名字、时钟、配色分段。
        let title_x = frame.logo.right as i32 + dip(10);
        let small_top = (dip(TITLE_H) - faces.small.1) / 2;
        let used = chart::draw_text(
            &mut text,
            probe,
            title_x,
            (dip(TITLE_H) - strong.1) / 2,
            TITLE,
            strong,
            palette.text,
        );
        chart::draw_text(
            &mut text,
            probe,
            title_x + used + dip(8),
            small_top + 1,
            SUBTITLE,
            faces.small,
            palette.faint,
        );
        chart::right_text(
            &mut text,
            probe,
            frame.clock,
            small_top,
            &clock,
            faces.small,
            palette.subtle,
        );
        for (rect, (key, label)) in frame.themes.iter().zip(THEMES) {
            let ink = match (theme == key, hover == Some(Spot::Theme(key))) {
                (true, _) => palette.on_accent,
                (false, true) => palette.text,
                (false, false) => palette.subtle,
            };
            chart::center_text(
                &mut text,
                probe,
                (rect.left + rect.right) / 2.0,
                rect.top as i32 + (rect.height() as i32 - faces.small.1) / 2,
                label,
                faces.small,
                ink,
            );
        }

        // 左栏抬头：自选 / 搜索结果，下面一行是更新时间（出错时红着写）。
        let side_x = frame.side.left as i32 + dip(ROW_PAD);
        let side_y = frame.side.top as i32 + dip(12);
        let (label, count) = if searching {
            ("搜索结果", found)
        } else {
            ("自选股", watched)
        };
        chart::draw_text(
            &mut text,
            probe,
            side_x,
            side_y,
            label,
            strong,
            palette.text,
        );
        chart::right_text(
            &mut text,
            probe,
            frame.side.right as i32 - dip(ROW_PAD),
            side_y + (strong.1 - faces.small.1) / 2,
            &count.to_string(),
            faces.small,
            palette.faint,
        );
        let note = if naming {
            "在上面的搜索框里输入分组名，回车确定".to_string()
        } else {
            match (searching, found) {
                (true, 0) => "中文名 / 拼音 / 代码都能搜".to_string(),
                (true, found) => format!("{found} 条 · 回车加入自选"),
                (false, _) if status.is_empty() => "正在获取行情…".to_string(),
                (false, _) => status,
            }
        };
        chart::draw_text(
            &mut text,
            probe,
            side_x,
            side_y + strong.1 + dip(2),
            &note,
            faces.small,
            if alert && !searching {
                palette.up
            } else {
                palette.subtle
            },
        );
        // 分组标签条上的字。
        for ((index, rect), label) in frame.groups.iter().enumerate().zip(&labels) {
            let ink = match (index == active, hover == Some(Spot::Group(index))) {
                (true, _) => palette.on_accent,
                (false, true) => palette.text,
                (false, false) => palette.subtle,
            };
            chart::center_text(
                &mut text,
                probe,
                (rect.left + rect.right) / 2.0,
                rect.top as i32 + (rect.height() as i32 - faces.small.1) / 2,
                label,
                faces.small,
                ink,
            );
        }

        // 中间：头部、统计块、周期条。
        if let Some(quote) = quote.as_deref() {
            head_block(
                &mut text, probe, &faces, quote, palette, frame.head, &source,
            );
        }
        stat_labels(
            &mut text,
            probe,
            &faces,
            strong,
            palette,
            &groups,
            &frame.stats,
        );
        for (rect, tab) in &frame.tabs {
            let on = *tab == period;
            let face = if on { strong } else { faces.body };
            let ink = if on || hover == Some(Spot::Tab(*tab)) {
                palette.text
            } else {
                palette.subtle
            };
            chart::center_text(
                &mut text,
                probe,
                (rect.left + rect.right) / 2.0,
                rect.top as i32 + (rect.height() as i32 - face.1) / 2 - 1,
                tab.label(),
                face,
                ink,
            );
        }

        // 图表的刻度和时间轴。一根都画不出来时在中间写一句，别留一张空卡片。
        let plotted = match (period, quote.as_deref(), klines.as_deref()) {
            (Period::Trend, Some(quote), _) if quote.trend.len() >= 2 => {
                kline::trend_axis(
                    &mut text,
                    probe,
                    &faces,
                    &frame.plot,
                    quote,
                    palette,
                    session,
                    TREND_TICK,
                );
                true
            }
            (_, _, Some(klines)) if period != Period::Trend => {
                let axis = Axis::zoomed(klines.candles.len(), &frame.plot, unit, zoom);
                match Range::of(klines, &axis) {
                    Some(range) => {
                        kline::candle_labels(
                            &mut text,
                            probe,
                            &faces,
                            &frame.plot,
                            klines,
                            &axis,
                            &range,
                            palette,
                        );
                        // 均线图例贴在绘图区左上角，颜色和线一一对应。
                        kline::ma_legend(
                            &mut text,
                            probe,
                            faces.small,
                            &ma,
                            (
                                frame.plot.area.left as i32 + 4,
                                frame.plot.area.top as i32 + 2,
                            ),
                            dip(8),
                        );
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        };

        if plotted {
            // 副图的抬头：左边写「成交量」，右边写这一屏最大的一根。
            let y = frame.plot.area.bottom as i32 + 2;
            chart::draw_text(
                &mut text,
                probe,
                frame.plot.area.left as i32,
                y,
                "成交量",
                faces.small,
                palette.subtle,
            );
            if let Some(peak) = kline::peak_of(&bars.0) {
                chart::right_text(
                    &mut text,
                    probe,
                    frame.plot.area.right as i32,
                    y,
                    &lots_text(Some(peak)),
                    faces.small,
                    palette.faint,
                );
            }
        } else {
            chart::center_text(
                &mut text,
                probe,
                (frame.plot.card.left + frame.plot.card.right) / 2.0,
                ((frame.plot.area.top + frame.plot.area.bottom) / 2.0) as i32 - faces.body.1 / 2,
                waiting_text(watched, period),
                faces.body,
                palette.subtle,
            );
        }
        if let Some(tip) = &tip {
            kline::tip_labels(&mut text, probe, &faces, tip, palette, pad);
        }

        // 右栏的字。
        if let Some(quote) = quote.as_deref() {
            if let Some(area) = frame.book {
                book_labels(
                    &mut text,
                    probe,
                    &faces,
                    strong,
                    area,
                    quote,
                    palette,
                    dip(ROW_PAD),
                    session,
                );
            }
            if let Some(area) = frame.tape {
                tape_labels(&mut text, probe, &faces, area, quote, palette, dip(ROW_PAD));
            }
        }

        unsafe { BitBlt(dc, 0, 0, width, height, canvas.dc, 0, 0, SRCCOPY) };
    }

    /// 副图要画的量柱和柱子宽度。形状和文字两趟用同一份。
    fn bars(&self, frame: &Frame) -> (Vec<Bar>, f32) {
        let unit = self.dpi as f32 / w32::BASE_DPI as f32;
        match (self.period, self.quote.as_deref(), self.klines.as_deref()) {
            (Period::Trend, Some(quote), _) => match chart::Scale::of(quote) {
                Some(scale) => (
                    Bar::of_trend(quote, &scale, &frame.plot),
                    (scale.step(&frame.plot) * 0.62).max(1.0),
                ),
                None => (Vec::new(), 1.0),
            },
            (period, _, Some(klines)) if period != Period::Trend => {
                let axis = Axis::zoomed(klines.candles.len(), &frame.plot, unit, self.zoom());
                (Bar::of_klines(klines, &axis), axis.body())
            }
            _ => (Vec::new(), 1.0),
        }
    }

    /// 悬停时的十字线和气泡。分时按分钟、K 线按根。
    fn tip(
        &self,
        frame: &Frame,
        probe: HDC,
        faces: &Faces,
        palette: &Theme,
        pad: i32,
    ) -> Option<Tip> {
        let index = self.hover_index?;
        match self.period {
            Period::Trend => self.trend_tip(frame, index, probe, faces, palette, pad),
            _ => self.candle_tip(frame, index, probe, faces, palette, pad),
        }
    }

    /// 分时的气泡：时间、价、涨跌幅，有均价和量的话一起写上。
    fn trend_tip(
        &self,
        frame: &Frame,
        index: usize,
        probe: HDC,
        faces: &Faces,
        palette: &Theme,
        pad: i32,
    ) -> Option<Tip> {
        let quote = self.quote.as_deref()?;
        let scale = chart::Scale::of(quote)?;
        let price = *quote.trend.get(index)?;
        let change = price - scale.prev;
        let color = trend_color(change, palette);
        let money = |value: f64| format!("{value:.*}", quote.decimals);
        let mut rows = vec![
            (
                "时间".to_string(),
                quote.times.get(index).cloned().unwrap_or_default(),
                palette.text,
            ),
            ("价格".to_string(), money(price), color),
            (
                "涨跌".to_string(),
                format!("{:+.2}%", change / scale.prev * 100.0),
                color,
            ),
        ];
        if let Some(average) = quote.average.get(index) {
            rows.push(("均价".to_string(), money(*average), chart::AVERAGE));
        }
        if let Some(volume) = quote.volumes.get(index) {
            rows.push(("成交".to_string(), lots_text(Some(*volume)), palette.subtle));
        }
        let (x, y) = (
            scale.x_of(index, &frame.plot),
            scale.y_of(price, &frame.plot),
        );
        let mut tip = kline::tip_of(&frame.plot, x, rows, probe, faces, pad);
        tip.y = Some(y);
        tip.dot = Some((x, y, color));
        Some(tip)
    }

    /// K 线的气泡：这一根的时间、开高低收、涨跌幅和量。
    fn candle_tip(
        &self,
        frame: &Frame,
        index: usize,
        probe: HDC,
        faces: &Faces,
        palette: &Theme,
        pad: i32,
    ) -> Option<Tip> {
        let klines = self.klines.as_deref()?;
        let candle = klines.candles.get(index)?;
        let unit = self.dpi as f32 / w32::BASE_DPI as f32;
        let axis = Axis::zoomed(klines.candles.len(), &frame.plot, unit, self.zoom());
        let range = Range::of(klines, &axis)?;
        let color = trend_color(candle.change_pct, palette);
        let money = |value: f64| format!("{value:.*}", klines.decimals);
        let rows = vec![
            ("时间".to_string(), candle.time.clone(), palette.text),
            ("开".to_string(), money(candle.open), palette.text),
            ("高".to_string(), money(candle.high), palette.up),
            ("低".to_string(), money(candle.low), palette.down),
            ("收".to_string(), money(candle.close), color),
            (
                "涨跌".to_string(),
                format!("{:+.2}%", candle.change_pct),
                color,
            ),
            (
                "成交".to_string(),
                lots_text(Some(candle.volume)),
                palette.subtle,
            ),
        ];
        let mut tip = kline::tip_of(&frame.plot, axis.x_of(index), rows, probe, faces, pad);
        tip.y = Some(range.y_of(candle.close, &frame.plot));
        Some(tip)
    }
}

/// 标题栏左边那个小图标：圆角方块里三根往上走的柱子。
fn logo_mark(canvas: &mut Canvas, area: Rect, palette: &Theme, unit: f32) {
    paint::fill_round_rect(canvas, area, area.width() * 0.28, palette.text, 240);
    let step = area.width() / 4.0;
    for (index, tall) in [0.32f32, 0.52, 0.70].into_iter().enumerate() {
        let left = area.left + step * (index as f32 + 0.62);
        let bar = Rect {
            left,
            top: area.bottom - area.height() * (tall + 0.22),
            right: left + step * 0.5,
            bottom: area.bottom - area.height() * 0.22,
        };
        paint::fill_round_rect(canvas, bar, unit, palette.window, 235);
    }
}

/// 配色分段：整条是一颗药丸，当前那一段填强调色，鼠标压着的填弱高亮。
fn theme_pill(
    canvas: &mut Canvas,
    frame: &Frame,
    palette: &Theme,
    theme: &str,
    hover: Option<Spot>,
    unit: f32,
) {
    let whole = Rect {
        left: frame.themes[0].left,
        top: frame.themes[0].top,
        right: frame.themes[2].right,
        bottom: frame.themes[2].bottom,
    };
    let round = whole.height() * 0.5;
    paint::fill_round_rect(canvas, whole, round, palette.card, 255);
    paint::stroke_round_rect(canvas, whole, round, 1.0, palette.border, 210);
    for (rect, (key, _)) in frame.themes.iter().zip(THEMES) {
        let fill = match (theme == key, hover == Some(Spot::Theme(key))) {
            (true, _) => Some(palette.accent),
            (false, true) => Some(palette.hover),
            (false, false) => None,
        };
        if let Some(fill) = fill {
            paint::fill_round_rect(canvas, rect.inset(unit, unit), round, fill, 255);
        }
    }
}

/// 中间顶部：名称 + 代码 + 市场在左，大价格和涨跌在右。
fn head_block(
    text: &mut Text,
    probe: HDC,
    faces: &Faces,
    quote: &Quote,
    palette: &Theme,
    area: Rect,
    source: &str,
) {
    let (left, top) = (area.left as i32, area.top as i32);
    let name = if quote.name.is_empty() {
        "--"
    } else {
        &quote.name
    };
    let used = chart::draw_text(text, probe, left, top, name, faces.title, palette.text);
    let code = if quote.code.is_empty() {
        crate::config::code_of(&quote.secid).to_string()
    } else {
        quote.code.clone()
    };
    chart::draw_text(
        text,
        probe,
        left + used + 10,
        top + faces.title.1 - faces.small.1 - 1,
        &code,
        faces.small,
        palette.subtle,
    );
    // 第二行：哪个市场、这份数据是谁给的。
    let feed = if quote.source.is_empty() {
        source
    } else {
        quote.source
    };
    let mut tags = venue_of(&quote.secid).to_string();
    if !feed.is_empty() {
        tags.push_str(" · ");
        tags.push_str(feed);
    }
    chart::draw_text(
        text,
        probe,
        left,
        top + faces.title.1 + 4,
        &tags,
        faces.small,
        palette.faint,
    );

    let color = palette.trend(quote.trend_direction());
    let right = area.right as i32;
    chart::right_text(
        text,
        probe,
        right,
        top - 4,
        &quote.price_text(),
        faces.huge,
        color,
    );
    chart::right_text(
        text,
        probe,
        right,
        top - 4 + faces.huge.1,
        &format!("{}   {}", quote.change_text(), quote.pct_text()),
        faces.body,
        color,
    );
}

/// secid 属于哪个市场，写在名称下面那行。认不出来的就写「行情」。
fn venue_of(secid: &str) -> &'static str {
    let Some((market, code)) = secid.split_once('.') else {
        return "行情";
    };
    match market {
        "1" if code.starts_with("000") => "上证指数",
        "1" => "沪市",
        "0" if code.starts_with('4') || code.starts_with('8') => "北交所",
        "0" if code.starts_with("399") => "深证指数",
        "0" => "深市",
        "90" => "板块",
        "116" | "128" => "港股",
        "105" | "106" | "107" => "美股",
        "100" | "124" => "国际指数",
        _ => "行情",
    }
}

/// 图上一根都画不出来时中间写的那句话。
fn waiting_text(watched: usize, period: Period) -> &'static str {
    match (watched, period) {
        (0, _) => "还没有自选 · 在上面的搜索框里搜一只",
        (_, Period::Trend) => "正在获取分时…",
        _ => "正在获取 K 线…",
    }
}

/// 时钟后面那半句：这会儿是什么时段。非 A 股标的判不出来，就只有时间。
fn session_text(session: Session) -> &'static str {
    match session {
        Session::OpenAuction => "集合竞价",
        Session::PreOpen => "待开盘",
        Session::Continuous => "实时",
        Session::Break => "午休",
        Session::CloseAuction => "收盘竞价",
        Session::Closed => "休市",
    }
}

/// 涨红、跌绿、平盘用灰。
fn trend_color(change: f64, palette: &Theme) -> u32 {
    if change > 0.0 {
        palette.up
    } else if change < 0.0 {
        palette.down
    } else {
        palette.flat
    }
}

/// 统计区的底：一张圆角卡，和左右那几张卡片一套画法。
fn stat_shapes(canvas: &mut Canvas, stats: &Stats, palette: &Theme, radius: f32) {
    if stats.grid.1 == 0 {
        return;
    }
    paint::fill_round_rect(canvas, stats.card, radius, palette.card, 255);
    paint::stroke_round_rect(canvas, stats.card, radius, 1.0, palette.border, 200);
}

/// 统计区的字：所有项按分类的先后摊平，从左到右填，一行满了换下一行。
///
/// 值右对齐到格子的右沿，一列数字才对得齐；标签左对齐，挤不下就截。窄窗口下格子
/// 会缩到写不全「流通市值」那种四字标签，截一下总比两段字叠在一起好看。
fn stat_labels(
    text: &mut Text,
    probe: HDC,
    faces: &Faces,
    strong: Face,
    palette: &Theme,
    groups: &[StatGroup],
    stats: &Stats,
) {
    let (columns, rows) = stats.grid;
    if rows == 0 {
        return;
    }
    let style = stats.style;
    let gutter = style.pad / 2;
    let column = stats.column as i32;
    let left = stats.card.left as i32 + style.pad;
    let top = stats.card.top as i32 + style.pad;
    let items = groups.iter().flat_map(|group| &group.items);
    for (index, (label, value)) in items.take(stats.slots()).enumerate() {
        let x = left + (index % columns) as i32 * column;
        let y = top + (index / columns) as i32 * style.row;
        let room = column - gutter - chart::measure(probe, value, strong);
        chart::draw_text(
            text,
            probe,
            x,
            y + (strong.1 - faces.small.1) / 2,
            &elide(probe, label, faces.small, room),
            faces.small,
            palette.subtle,
        );
        chart::right_text(
            text,
            probe,
            x + column - gutter,
            y,
            value,
            strong,
            palette.text,
        );
    }
}

/// 按像素宽度截断，超出的用省略号收尾。列表项和统计块都靠它不让字撑破格子。
fn elide(probe: HDC, content: &str, face: Face, room: i32) -> String {
    if content.is_empty() || room <= 0 {
        return String::new();
    }
    if chart::measure(probe, content, face) <= room {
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
        if chart::measure(probe, &short, face) <= room {
            return short;
        }
    }
    "…".to_string()
}

/// 盘口的一行：第几档、是不是卖盘、占的地方。
type BookRow = (usize, bool, Rect);

/// 卖五在上、买五在下，中间留一行写最新价。返回（各行, 中间那行）。
///
/// `area` 是整张卡片，四边都按 `pad` 收进来再排——十档要是一路排到卡片边上，买五
/// 那条量条就压在圆角上了，看着像漏出去一截。
fn book_rows(area: Rect, faces: &Faces, price_h: i32, pad: f32) -> (Vec<BookRow>, Rect) {
    let inner = area.inset(pad, pad);
    let head = faces.small.1 as f32 + 6.0;
    let columns = faces.small.1 as f32 + 8.0;
    let price = price_h as f32 + 10.0;
    let top = inner.top + head + columns;
    let row = ((inner.height() - head - columns - price) / 10.0).max(1.0);
    let mut rows = Vec::with_capacity(10);
    // 卖五 -> 卖一，价格从高到低往下排。
    for (slot, index) in (0..5).rev().enumerate() {
        let y = top + slot as f32 * row;
        rows.push((
            index,
            true,
            Rect {
                top: y,
                bottom: y + row,
                ..inner
            },
        ));
    }
    let middle = Rect {
        top: top + row * 5.0,
        bottom: top + row * 5.0 + price,
        ..inner
    };
    for index in 0..5 {
        let y = middle.bottom + index as f32 * row;
        rows.push((
            index,
            false,
            Rect {
                top: y,
                bottom: y + row,
                ..inner
            },
        ));
    }
    (rows, middle)
}

/// 第 `index` 档。缺档的返回空档位。
fn level_at(quote: &Quote, ask: bool, index: usize) -> Level {
    let side = if ask {
        &quote.book.asks
    } else {
        &quote.book.bids
    };
    side.get(index).copied().unwrap_or_default()
}

/// 委差带正负号：正的是买盘压着，负的是卖盘压着，光看数字看不出方向。
///
/// 正负号自己写、数值按绝对值交给 `lots_text`：那边只给非负数缩写，直接把负数丢
/// 进去，卖盘压着的时候会写成一长串「-230000」，和另一边的「23.0万」不成对。
fn diff_text(diff: f64) -> String {
    let sign = if diff > 0.0 {
        "+"
    } else if diff < 0.0 {
        "-"
    } else {
        ""
    };
    format!("委差 {sign}{}", lots_text(Some(diff.abs())))
}

/// 盘口的底：委托量条（从「数量」那一侧长出来）+ 最新价那行的上下分割线。
#[allow(clippy::too_many_arguments)]
fn book_shapes(
    canvas: &mut Canvas,
    area: Rect,
    quote: &Quote,
    palette: &Theme,
    faces: &Faces,
    pad: f32,
    price_h: i32,
    radius: f32,
) {
    if quote.book.is_empty() {
        return;
    }
    let inner = area.inset(pad, pad);
    let (rows, middle) = book_rows(area, faces, price_h, pad);
    // 量条按这一屏里最大的一档归一，能看出哪一档压着。
    let peak = rows
        .iter()
        .filter_map(|(index, ask, _)| level_at(quote, *ask, *index).volume)
        .fold(0.0f64, f64::max);
    for (index, ask, rect) in &rows {
        let Some(volume) = level_at(quote, *ask, *index).volume.filter(|_| peak > 0.0) else {
            continue;
        };
        let ratio = (volume / peak).clamp(0.0, 1.0) as f32;
        let bar = Rect {
            left: rect.left,
            top: rect.top + 1.0,
            right: rect.left + rect.width() * ratio,
            bottom: rect.bottom - 1.0,
        };
        let color = if *ask { palette.down } else { palette.up };
        paint::fill_round_rect(canvas, bar, radius, color, 26);
    }
    for y in [middle.top, middle.bottom] {
        paint::fill_rect(
            canvas,
            Rect {
                left: inner.left,
                top: y - 0.5,
                right: inner.right,
                bottom: y + 0.5,
            },
            palette.border,
            190,
        );
    }
}

/// 盘口的字：标题 + 委比 / 委差，一行表头，然后「数量 价格 档位」十档，中间夹着
/// 最新价那一行。
#[allow(clippy::too_many_arguments)]
fn book_labels(
    text: &mut Text,
    probe: HDC,
    faces: &Faces,
    strong: Face,
    area: Rect,
    quote: &Quote,
    palette: &Theme,
    pad: i32,
    session: Option<Session>,
) {
    let auction = session.is_some_and(Session::is_auction);
    let inner = area.inset(pad as f32, pad as f32);
    let head_y = inner.top as i32;
    let title = chart::draw_text(
        text,
        probe,
        inner.left as i32,
        head_y,
        session.and_then(Session::tag).unwrap_or("盘口"),
        faces.small,
        if auction {
            chart::AVERAGE
        } else {
            palette.subtle
        },
    );
    // 竞价时段的五档只有虚拟开盘参考价有意义，委比先让位给它。
    let note = match (
        auction
            .then(|| chart::auction_reference(&quote.book))
            .flatten(),
        quote.book.ratio.filter(|_| !auction),
    ) {
        (Some(price), _) => Some((
            format!("参考 {price:.*}", quote.decimals),
            palette.trend(quote.trend_direction()),
        )),
        (None, Some(ratio)) => Some((format!("委比 {ratio:+.1}%"), trend_color(ratio, palette))),
        _ => None,
    };
    let mut tail = inner.right as i32;
    if let Some((note, color)) = note {
        tail -= chart::right_text(text, probe, tail, head_y, &note, faces.small, color) + pad;
    }
    // 委差跟在委比左边，抬头挤不下就不写——一行三段字叠在一起更难认。
    if let Some(value) = quote.book.diff.filter(|_| !auction) {
        let label = diff_text(value);
        let room = tail - inner.left as i32 - title - pad;
        if chart::measure(probe, &label, faces.small) <= room {
            chart::right_text(
                text,
                probe,
                tail,
                head_y,
                &label,
                faces.small,
                trend_color(value, palette),
            );
        }
    }

    // 表头：数量在左、价格居中偏右、档位靠右，和下面每一行对齐。
    let columns_y = head_y + faces.small.1 + 6;
    let price_right = inner.left + inner.width() * 0.66;
    for (x, label, align_right) in [
        (inner.left, "数量", false),
        (price_right, "价格", true),
        (inner.right, "档位", true),
    ] {
        if align_right {
            chart::right_text(
                text,
                probe,
                x as i32,
                columns_y,
                label,
                faces.small,
                palette.faint,
            );
        } else {
            chart::draw_text(
                text,
                probe,
                x as i32,
                columns_y,
                label,
                faces.small,
                palette.faint,
            );
        }
    }

    let (rows, middle) = book_rows(area, faces, strong.1, pad as f32);
    for (index, ask, rect) in rows {
        let level = level_at(quote, ask, index);
        let y = rect.top as i32 + (rect.height() as i32 - faces.small.1) / 2;
        chart::draw_text(
            text,
            probe,
            inner.left as i32,
            y,
            &lots_text(level.volume),
            faces.small,
            palette.subtle,
        );
        let price = match level.price {
            Some(price) => format!("{price:.*}", quote.decimals),
            None => "--".to_string(),
        };
        chart::right_text(
            text,
            probe,
            price_right as i32,
            y,
            &price,
            faces.small,
            level_color(level.price, quote.prev_close, palette),
        );
        let label = if ask {
            ["卖1", "卖2", "卖3", "卖4", "卖5"][index]
        } else {
            ["买1", "买2", "买3", "买4", "买5"][index]
        };
        chart::right_text(
            text,
            probe,
            inner.right as i32,
            y,
            label,
            faces.small,
            palette.faint,
        );
    }

    // 中间那行是最新价，十档的锚点。
    let color = palette.trend(quote.trend_direction());
    let y = middle.top as i32 + (middle.height() as i32 - strong.1) / 2;
    chart::draw_text(
        text,
        probe,
        inner.left as i32,
        y,
        &quote.price_text(),
        strong,
        color,
    );
    chart::right_text(
        text,
        probe,
        inner.right as i32,
        y + (strong.1 - faces.small.1) / 2,
        &quote.pct_text(),
        faces.small,
        color,
    );
}

/// 一档报价的颜色：和昨收比。缺档用占位色。
fn level_color(price: Option<f64>, prev: Option<f64>, palette: &Theme) -> u32 {
    match (price, prev) {
        (Some(price), Some(prev)) if price > prev => palette.up,
        (Some(price), Some(prev)) if price < prev => palette.down,
        (Some(_), _) => palette.text,
        (None, _) => palette.faint,
    }
}

/// 明细里画得下的几笔：最新的排最前，装不下的不画。
fn tape_rows<'a>(inner: Rect, faces: &Faces, trades: &'a [Trade]) -> Vec<(&'a Trade, Rect)> {
    let head = (faces.small.1 * 2) as f32 + 14.0;
    let row = faces.small.1 as f32 + 6.0;
    let room = ((inner.height() - head) / row).max(0.0) as usize;
    trades
        .iter()
        .rev()
        .take(room.min(trades.len()))
        .enumerate()
        .map(|(slot, trade)| {
            let top = inner.top + head + slot as f32 * row;
            (
                trade,
                Rect {
                    top,
                    bottom: top + row,
                    ..inner
                },
            )
        })
        .collect()
}

/// 明细的底：每笔按手数画一条量条，从右边（数量那一侧）长出来。
fn tape_shapes(
    canvas: &mut Canvas,
    area: Rect,
    quote: &Quote,
    palette: &Theme,
    faces: &Faces,
    pad: f32,
    radius: f32,
) {
    let rows = tape_rows(area.inset(pad, pad), faces, &quote.trades);
    let peak = rows
        .iter()
        .map(|(trade, _)| trade.lots)
        .fold(0.0f64, f64::max);
    if peak <= 0.0 {
        return;
    }
    for (trade, rect) in rows {
        let ratio = (trade.lots / peak).clamp(0.0, 1.0) as f32;
        let bar = Rect {
            left: rect.right - rect.width() * ratio,
            top: rect.top + 1.0,
            bottom: rect.bottom - 1.0,
            ..rect
        };
        paint::fill_round_rect(
            canvas,
            bar,
            radius,
            chart::side_color(trade.side, palette),
            24,
        );
    }
}

/// 明细的字：标题、一行表头，然后每笔「时间 价格 数量」。
fn tape_labels(
    text: &mut Text,
    probe: HDC,
    faces: &Faces,
    area: Rect,
    quote: &Quote,
    palette: &Theme,
    pad: i32,
) {
    let inner = area.inset(pad as f32, pad as f32);
    let head_y = inner.top as i32;
    chart::draw_text(
        text,
        probe,
        inner.left as i32,
        head_y,
        "成交明细",
        faces.small,
        palette.subtle,
    );
    let columns_y = head_y + faces.small.1 + 6;
    let price_right = inner.left + inner.width() * 0.66;
    chart::draw_text(
        text,
        probe,
        inner.left as i32,
        columns_y,
        "时间",
        faces.small,
        palette.faint,
    );
    chart::right_text(
        text,
        probe,
        price_right as i32,
        columns_y,
        "价格",
        faces.small,
        palette.faint,
    );
    chart::right_text(
        text,
        probe,
        inner.right as i32,
        columns_y,
        "数量",
        faces.small,
        palette.faint,
    );

    if quote.trades.is_empty() {
        chart::center_text(
            text,
            probe,
            (area.left + area.right) / 2.0,
            ((area.top + area.bottom) / 2.0) as i32 - faces.small.1 / 2,
            "暂无成交",
            faces.small,
            palette.faint,
        );
        return;
    }
    for (trade, rect) in tape_rows(inner, faces, &quote.trades) {
        let y = rect.top as i32;
        chart::draw_text(
            text,
            probe,
            inner.left as i32,
            y,
            &trade.time,
            faces.small,
            palette.faint,
        );
        chart::right_text(
            text,
            probe,
            price_right as i32,
            y,
            &format!("{:.*}", quote.decimals, trade.price),
            faces.small,
            chart::side_color(trade.side, palette),
        );
        chart::right_text(
            text,
            probe,
            inner.right as i32,
            y,
            &lots_text(Some(trade.lots)),
            faces.small,
            palette.subtle,
        );
    }
}

// 系统控件那一半：底色刷、列表底色，以及列表项那张小画布。
impl Board {
    /// 配色换了：重贴系统边框、把控件底色和自绘部分整块刷新。
    pub fn restyle(&mut self, dark: bool) {
        if !self.created() {
            return;
        }
        w32::polish_window(self.hwnd, dark, Theme::of(dark).window);
        self.tint_list(Theme::of(dark).card);
        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
            InvalidateRect(self.list, std::ptr::null(), 1);
        }
    }

    /// 列表控件的底色。最后一项下面那块空白不归 `WM_DRAWITEM` 管，得由控件
    /// 自己擦，所以把颜色挂到子类的 `dwRefData` 上。
    fn tint_list(&mut self, color: u32) {
        if self.list.is_null() || self.list_tint == Some(color) {
            return;
        }
        self.list_tint = Some(color);
        unsafe {
            SetWindowSubclass(self.list, Some(control_proc), ID_LIST, color as usize);
            InvalidateRect(self.list, std::ptr::null(), 1);
        }
    }

    /// 控件底色刷。深浅换了才重建，别每条 WM_CTLCOLOR 都造一个。
    fn ensure_brushes(&mut self, palette: &Theme) -> (HBRUSH, HBRUSH) {
        if let Some((dark, field, card)) = self.brushes {
            if dark == palette.dark {
                return (field, card);
            }
            unsafe {
                DeleteObject(field as HGDIOBJ);
                DeleteObject(card as HGDIOBJ);
            }
        }
        let field = unsafe { CreateSolidBrush(colorref(palette.field)) };
        let card = unsafe { CreateSolidBrush(colorref(palette.card)) };
        self.brushes = Some((palette.dark, field, card));
        (field, card)
    }

    /// 系统控件的底色由我们指定，它们才能融进画出来的圆角卡片里。
    pub fn ctl_color(&mut self, dc: HDC, control: HWND, palette: &Theme) -> HBRUSH {
        let (field, card) = self.ensure_brushes(palette);
        let editing = control == self.search;
        let back = if editing { palette.field } else { palette.card };
        unsafe {
            SetBkMode(dc, OPAQUE as i32);
            SetBkColor(dc, colorref(back));
            SetTextColor(dc, colorref(palette.text));
        }
        if editing { field } else { card }
    }

    /// 画一个列表项用的小画布，尺寸变了才重建。
    fn offscreen(&mut self, width: i32, height: i32) -> Option<(&mut Canvas, &mut Canvas)> {
        let (width, height) = (width.max(1), height.max(1));
        let stale = self
            .scratch
            .as_ref()
            .is_none_or(|canvas| canvas.width != width || canvas.height != height);
        if stale {
            self.scratch = Canvas::new(width, height);
            self.scratch_mask = Canvas::new(width, height);
        }
        match (&mut self.scratch, &mut self.scratch_mask) {
            (Some(canvas), Some(mask)) => Some((canvas, mask)),
            _ => None,
        }
    }

    /// 量一段文字的宽度。
    fn measure(&self, content: &str, face: Face) -> i32 {
        if content.is_empty() {
            return 0;
        }
        unsafe { SelectObject(self.probe.dc, face.0 as HGDIOBJ) };
        text_width(self.probe.dc, &utf16(content))
    }

    /// 按像素宽度截断，超出的用省略号收尾。
    fn fit(&self, content: &str, face: Face, room: i32) -> String {
        elide(self.probe.dc, content, face, room)
    }

    /// 列表项自己画。
    pub fn draw_item(&mut self, palette: &Theme, draw: &DRAWITEMSTRUCT) {
        // 空列表也会来一条 itemID 为 -1 的通知。
        if draw.itemID == u32::MAX {
            return;
        }
        let index = draw.itemID as usize;
        match self.mode {
            Mode::Watch => self.draw_watch(palette, draw, index),
            Mode::Search => self.draw_hit(palette, draw, index),
        }
    }

    /// 自选的一行：名称在左，价格和涨跌幅靠右。拖动中的落点那行还带一条插入线。
    fn draw_watch(&mut self, palette: &Theme, draw: &DRAWITEMSTRUCT, index: usize) {
        let Some(row) = self
            .shown()
            .get(index)
            .and_then(|global| self.watch.get(*global))
            .cloned()
        else {
            return;
        };
        let dpi = self.dpi;
        let dip = |value: i32| scale(value, dpi);
        let unit = dpi as f32 / w32::BASE_DPI as f32;
        let pad = dip(ROW_PAD);
        let (width, height) = item_size(draw);
        let body = self.body;
        let room = width - 2 * pad - dip(PCT_SLOT) - dip(PRICE_SLOT);
        let name = self.fit(&row.name, body, room);
        // 往下拖画在这一行的下沿、往上拖画在上沿：线在哪儿，松手就落在哪儿。
        let insert = self
            .drag
            .as_ref()
            .filter(|drag| drag.live && drag.to == index && drag.to != drag.from)
            .map(|drag| drag.to > drag.from);

        let ink = Ink::of(palette, draw.itemState);
        // 压在强调色上时红绿都糊，直接用反色文字。
        let trend = if ink.inverted {
            ink.text
        } else {
            palette.trend(row.trend)
        };
        let probe = self.probe.dc;
        let accent = palette.accent;
        let Some((canvas, mask)) = self.offscreen(width, height) else {
            return;
        };
        canvas.fill(0xFF00_0000 | palette.card);
        ink.plate(canvas, width, height, dip(PILL_RADIUS) as f32);
        if let Some(below) = insert {
            let thick = (2.0 * unit).max(1.0);
            let line = Rect {
                left: pad as f32,
                top: if below { height as f32 - thick } else { 0.0 },
                right: (width - pad) as f32,
                bottom: if below { height as f32 } else { thick },
            };
            paint::fill_round_rect(canvas, line, thick * 0.5, accent, 255);
        }
        let Some(mut text) = Text::new(canvas, mask) else {
            return;
        };
        let y = (height - body.1) / 2;
        chart::draw_text(&mut text, probe, pad, y, &name, body, ink.text);
        chart::right_text(
            &mut text,
            probe,
            width - pad - dip(PCT_SLOT),
            y,
            &row.price,
            body,
            ink.text,
        );
        chart::right_text(&mut text, probe, width - pad, y, &row.pct, body, trend);
        blit(draw, canvas, width, height);
    }

    /// 搜索结果的一行：名称 + 代码，已经在自选里的给个标记。
    fn draw_hit(&mut self, palette: &Theme, draw: &DRAWITEMSTRUCT, index: usize) {
        let Some(hit) = self.hits.get(index).cloned() else {
            return;
        };
        let owned = self.watch.iter().any(|row| row.secid == hit.secid);
        let note = if owned { "已在自选" } else { "" };
        let code = hit.code().to_string();
        let name = hit.display_name();

        let dpi = self.dpi;
        let dip = |value: i32| scale(value, dpi);
        let pad = dip(ROW_PAD);
        let (width, height) = item_size(draw);
        let (body, small) = (self.body, self.small);
        let tail = self.measure(note, small) + self.measure(&code, small);
        let name = self.fit(&name, body, width - 2 * pad - tail - dip(14));

        let ink = Ink::of(palette, draw.itemState);
        let probe = self.probe.dc;
        let Some((canvas, mask)) = self.offscreen(width, height) else {
            return;
        };
        canvas.fill(0xFF00_0000 | palette.card);
        ink.plate(canvas, width, height, dip(PILL_RADIUS) as f32);
        let Some(mut text) = Text::new(canvas, mask) else {
            return;
        };
        let y = (height - body.1) / 2;
        let low = y + body.1 - small.1;
        let used = chart::draw_text(&mut text, probe, pad, y, &name, body, ink.text);
        chart::draw_text(
            &mut text,
            probe,
            pad + used + dip(6),
            low,
            &code,
            small,
            ink.subtle,
        );
        chart::right_text(&mut text, probe, width - pad, low, note, small, ink.subtle);
        blit(draw, canvas, width, height);
    }
}

// 命中测试：鼠标压在哪个热区、哪儿算标题栏、图上压着第几个点。
impl Board {
    /// 标题栏、分组标签和周期条上鼠标压着的热区。空手返回 `None`，标题栏那里按下
    /// 就是拖窗口。
    fn spot_at(&self, x: i32, y: i32) -> Option<Spot> {
        let frame = self.frame();
        let grow = scale(4, self.dpi) as f32;
        if frame.close.contains(x, y, grow) {
            return Some(Spot::Close);
        }
        if frame.settings.contains(x, y, grow) {
            return Some(Spot::Settings);
        }
        if frame.search.contains(x, y, 0.0) {
            return Some(Spot::Search);
        }
        for (rect, (key, _)) in frame.themes.iter().zip(THEMES) {
            if rect.contains(x, y, 0.0) {
                return Some(Spot::Theme(key));
            }
        }
        if let Some(slot) = frame
            .groups
            .iter()
            .position(|rect| rect.contains(x, y, 0.0))
        {
            return Some(Spot::Group(slot));
        }
        frame
            .tabs
            .iter()
            .find(|(rect, _)| rect.contains(x, y, 0.0))
            .map(|(_, period)| Spot::Tab(*period))
    }

    /// 标题栏空白处按下就是拖窗口。
    fn in_title(&self, y: i32) -> bool {
        y < scale(TITLE_H, self.dpi)
    }

    /// 鼠标动一下：更新热区高亮和图上的十字线。
    fn on_mouse_move(&mut self, x: i32, y: i32) {
        let spot = self.spot_at(x, y);
        if spot != self.hover {
            let old = self.hover;
            self.hover = spot;
            self.invalidate_title();
            if matches!(spot, Some(Spot::Tab(_))) || matches!(old, Some(Spot::Tab(_))) {
                self.invalidate_tabs();
            }
            // 分组标签在左栏卡片上，标题栏那一块刷不到它。
            if matches!(spot, Some(Spot::Group(_))) || matches!(old, Some(Spot::Group(_))) {
                self.invalidate_side();
            }
        }
        let index = self.index_at(x, y);
        if index != self.hover_index {
            self.hover_index = index;
            self.invalidate_pane();
        }
        w32::track_mouse_leave(self.hwnd);
    }

    fn clear_hover(&mut self) {
        if let Some(spot) = self.hover.take() {
            self.invalidate_title();
            if matches!(spot, Spot::Tab(_)) {
                self.invalidate_tabs();
            }
            if matches!(spot, Spot::Group(_)) {
                self.invalidate_side();
            }
        }
        if self.hover_index.take().is_some() {
            self.invalidate_pane();
        }
    }

    /// 鼠标横坐标对应的下标：分时是第几分钟，K 线是第几根。
    fn index_at(&self, x: i32, y: i32) -> Option<usize> {
        let frame = self.frame();
        if !frame.plot.card.contains(x, y, 0.0) {
            return None;
        }
        match self.period {
            Period::Trend => {
                let quote = self.quote.as_deref()?;
                if quote.trend.len() < 2 {
                    return None;
                }
                chart::Scale::of(quote)?.index_at(x as f32, &frame.plot, quote.trend.len())
            }
            _ => {
                let klines = self.klines.as_deref()?;
                let unit = self.dpi as f32 / w32::BASE_DPI as f32;
                Axis::zoomed(klines.candles.len(), &frame.plot, unit, self.zoom())
                    .index_at(x as f32)
            }
        }
    }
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
            // 客户区吃掉整个窗口：WS_THICKFRAME 只留能拉的边，不画系统边框。
            WM_NCCALCSIZE if wparam == 1 => return 0,
            WM_NCPAINT => return 0,
            WM_NCACTIVATE => return DefWindowProcW(hwnd, msg, wparam, -1),
            WM_NCHITTEST => {
                let dpi = super::with_ui(hwnd, |ui| ui.board.dpi).unwrap_or(w32::BASE_DPI);
                let (x, y) = point_of(lparam);
                return grip_at(hwnd, x, y, dpi);
            }
            WM_GETMINMAXINFO => {
                let info = lparam as *mut MINMAXINFO;
                if !info.is_null() {
                    let dpi = w32::dpi_for(hwnd);
                    (*info).ptMinTrackSize = POINT {
                        x: scale(WindowConfig::MIN_WIDTH as i32, dpi),
                        y: scale(WindowConfig::MIN_HEIGHT as i32, dpi),
                    };
                    // 别让 Aero Snap 把窗口铺到任务栏上面去。
                    let work = work_area(hwnd);
                    (*info).ptMaxTrackSize = POINT {
                        x: work.right - work.left,
                        y: work.bottom - work.top,
                    };
                }
                return 0;
            }
            // 整窗自己画，别让系统再刷一遍底色，否则会闪。
            WM_ERASEBKGND => return 1,
            WM_SIZE => {
                super::with_ui(hwnd, |ui| ui.board.layout());
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }
            // 拖完 / 拉完才落盘，拖动过程中不写配置文件。
            WM_EXITSIZEMOVE => {
                if let Some(Some(window)) = super::with_ui(hwnd, |ui| ui.board_geometry()) {
                    super::with_ui(hwnd, |ui| {
                        ui.send(crate::app::Command::SetBoardWindow(window))
                    });
                }
                return 0;
            }
            WM_PAINT => {
                let mut info: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(hwnd, &mut info);
                super::with_ui(hwnd, |ui| {
                    let palette = ui.palette();
                    let theme = ui.snapshot.bar.theme.clone();
                    ui.board.paint(dc, &palette, &theme);
                });
                EndPaint(hwnd, &info);
                return 0;
            }
            // 借不到界面状态时不要返回空刷子，交给 DefWindowProc 用系统默认色。
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let brush = super::with_ui(hwnd, |ui| {
                    let palette = ui.palette();
                    ui.board.ctl_color(wparam as HDC, lparam as HWND, &palette)
                });
                if let Some(brush) = brush.filter(|brush| !brush.is_null()) {
                    return brush as LRESULT;
                }
            }
            WM_DRAWITEM => {
                let draw = lparam as *const DRAWITEMSTRUCT;
                if !draw.is_null() {
                    super::with_ui(hwnd, |ui| {
                        let palette = ui.palette();
                        ui.board.draw_item(&palette, &*draw);
                    });
                }
                return 1;
            }
            WM_COMMAND => {
                let id = wparam & 0xFFFF;
                let code = (wparam >> 16) as u32;
                super::with_ui(hwnd, |ui| ui.on_board_command(id, code));
                return 0;
            }
            super::WM_BOARD_KEY => {
                super::with_ui(hwnd, |ui| ui.on_board_key(wparam as u16, lparam as usize));
                return 0;
            }
            WM_TIMER if wparam == super::TIMER_SEARCH => {
                KillTimer(hwnd, super::TIMER_SEARCH);
                super::with_ui(hwnd, |ui| ui.run_board_search());
                return 0;
            }
            // 热区高亮和图上的十字线都得自己盯着鼠标。
            WM_MOUSEMOVE => {
                let (x, y) = point_of(lparam);
                super::with_ui(hwnd, |ui| ui.board.on_mouse_move(x, y));
                return 0;
            }
            WM_MOUSELEAVE => {
                super::with_ui(hwnd, |ui| ui.board.clear_hover());
                return 0;
            }
            // 滚轮在图上滚就是放大缩小。`lParam` 是屏幕坐标，换回客户区再判。
            WM_MOUSEWHEEL => {
                let delta = (wparam >> 16) as i16;
                let (x, y) = point_of(lparam);
                let mut point = POINT { x, y };
                ScreenToClient(hwnd, &mut point);
                super::with_ui(hwnd, |ui| {
                    if let Some(chart) = ui.board.zoom_by(delta, point.x, point.y) {
                        ui.send(crate::app::Command::SetChart(chart));
                    }
                });
                return 0;
            }
            WM_LBUTTONDOWN => {
                let (x, y) = point_of(lparam);
                let hit = super::with_ui(hwnd, |ui| (ui.board.spot_at(x, y), ui.board.in_title(y)));
                match hit {
                    Some((Some(Spot::Close), _)) => {
                        super::with_ui(hwnd, |ui| ui.close_board());
                    }
                    Some((Some(Spot::Settings), _)) => {
                        super::with_ui(hwnd, |ui| ui.open_settings());
                    }
                    Some((Some(Spot::Search), _)) => {
                        super::with_ui(hwnd, |ui| SetFocus(ui.board.search));
                    }
                    Some((Some(Spot::Theme(name)), _)) => {
                        super::with_ui(hwnd, |ui| ui.tune(super::Tweak::Theme(name)));
                    }
                    Some((Some(Spot::Tab(period)), _)) => {
                        super::with_ui(hwnd, |ui| ui.set_period(period));
                    }
                    Some((Some(Spot::Group(slot)), _)) => {
                        super::with_ui(hwnd, |ui| {
                            if let Some(secid) = ui.board.pick_slot(slot) {
                                ui.send(Command::WatchDetail(Some(secid)));
                            }
                        });
                    }
                    // 借出去的状态已经还回来了，这才敢进系统的拖动循环。
                    Some((None, true)) => w32::start_drag(hwnd),
                    _ => {}
                }
                return 0;
            }
            // 右键只在自选那一栏有菜单：列表行归 `control_proc`，分组标签归这儿。
            // 别处一概不弹——设置在右上角，改行情条不该靠右键去猜。
            WM_RBUTTONUP => {
                let (x, y) = point_of(lparam);
                if let Some(Some(Spot::Group(slot))) =
                    super::with_ui(hwnd, |ui| ui.board.spot_at(x, y))
                {
                    super::popup_group_menu(hwnd, slot);
                }
                return 0;
            }
            // 窗口自己拿着焦点时：搜索框里有字就先清掉，否则收窗口。
            WM_KEYDOWN => {
                let key = wparam as u16;
                if matches!(key, VK_ESCAPE | VK_LEFT | VK_RIGHT) {
                    super::with_ui(hwnd, |ui| ui.on_board_key(key, 0));
                    return 0;
                }
            }
            // 关掉只是收起来，下次打开还是这个窗口。
            WM_CLOSE => {
                super::with_ui(hwnd, |ui| ui.close_board());
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// 输入框和自选列表的子类过程：把回车 / Esc / Tab / 方向键、滚轮、长按拖动和右键
/// 菜单接过来。
///
/// 左右键在这儿是切周期用的。
unsafe extern "system" fn control_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    extra: usize,
) -> LRESULT {
    unsafe {
        match msg {
            // 列表最后一项下面那块空白：系统会按 `COLOR_WINDOW` 刷成白的，
            // 深色主题下很扎眼。底色由 `Board::tint_list` 挂在 `extra` 上。
            WM_ERASEBKGND if id == ID_LIST => {
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(hwnd, &mut rect);
                let brush = CreateSolidBrush(colorref(extra as u32));
                FillRect(wparam as HDC, &rect, brush);
                DeleteObject(brush as HGDIOBJ);
                return 1;
            }
            WM_KEYDOWN => {
                let key = wparam as u16;
                // 拖动中的 Esc 只作废这一次拖动，不往上传（那边会去关窗口）。
                if key == VK_ESCAPE
                    && id == ID_LIST
                    && super::with_ui(GetParent(hwnd), |ui| ui.board.cancel_drag()) == Some(true)
                {
                    KillTimer(hwnd, TIMER_DRAG);
                    ReleaseCapture();
                    return 0;
                }
                if key == VK_TAB {
                    let back = GetKeyState(VK_SHIFT as i32) < 0;
                    let next = GetNextDlgTabItem(GetParent(hwnd), hwnd, back.into());
                    if !next.is_null() {
                        SetFocus(next);
                    }
                    return 0;
                }
                // 左右键切周期；搜索框里的上下键跳到结果列表里挑。
                let wanted = matches!(key, VK_RETURN | VK_ESCAPE | VK_LEFT | VK_RIGHT)
                    || (matches!(key, VK_DOWN | VK_UP) && id == ID_SEARCH);
                if wanted {
                    PostMessageW(
                        GetParent(hwnd),
                        super::WM_BOARD_KEY,
                        key as WPARAM,
                        id as LPARAM,
                    );
                    return 0;
                }
            }
            // 回车 / Esc / Tab 落到 EDIT 里会响系统提示音，直接吞掉。
            WM_CHAR if matches!(wparam as u16, 0x0D | 0x1B | 0x09) => return 0,
            WM_MOUSEWHEEL if id == ID_LIST => {
                let delta = (wparam >> 16) as i16 as i32;
                let top = SendMessageW(hwnd, LB_GETTOPINDEX, 0, 0) as i32;
                // 滚轮往前推是正数，对应列表往上走。
                let step = -delta / 120 * 3;
                SendMessageW(hwnd, LB_SETTOPINDEX, (top + step).max(0) as WPARAM, 0);
                return 0;
            }
            // 按下先记着，剩下的交给长按计时器。这一条照旧往下传：选中行还是由
            // 列表自己换，快速点击的手感一点不变。
            WM_LBUTTONDOWN if id == ID_LIST => {
                let (_, y) = point_of(lparam);
                if super::with_ui(GetParent(hwnd), |ui| ui.board.press(y)) == Some(true) {
                    SetTimer(hwnd, TIMER_DRAG, DRAG_DELAY_MS, None);
                }
            }
            WM_MOUSEMOVE if id == ID_LIST => {
                let (_, y) = point_of(lparam);
                let pressing = super::with_ui(GetParent(hwnd), |ui| {
                    ui.board.drag_to(y);
                    ui.board.pressing()
                });
                // 按着不放的这一路都别往下传：列表自己会跟着鼠标改选中行，一路划
                // 过十行就是十条 LBN_SELCHANGE，每条都去拉一次详情。
                if pressing == Some(true) {
                    return 0;
                }
            }
            WM_TIMER if id == ID_LIST && wparam == TIMER_DRAG => {
                // 按键早松了（比如松手那条消息被丢了）就别再进拖动。
                if GetKeyState(VK_LBUTTON as i32) >= 0 {
                    KillTimer(hwnd, TIMER_DRAG);
                    super::with_ui(GetParent(hwnd), |ui| ui.board.cancel_drag());
                    return 0;
                }
                let armed = super::with_ui(GetParent(hwnd), |ui| {
                    let armed = ui.board.arm();
                    ui.board.drag_edge();
                    armed
                });
                if armed == Some(true) {
                    // 进了拖动就把这个计时器改成短周期的：手停在列表边上不动时，
                    // 靠它一行一行地滚。
                    SetTimer(hwnd, TIMER_DRAG, DRAG_EDGE_MS, None);
                    // 列表按下时自己抓了捕获，这里只是把它确认下来——同一个窗口
                    // 重抓一次会招来一条 `WM_CAPTURECHANGED`，那正是取消路径。
                    if GetCapture() != hwnd {
                        SetCapture(hwnd);
                    }
                }
                return 0;
            }
            WM_LBUTTONUP if id == ID_LIST => {
                KillTimer(hwnd, TIMER_DRAG);
                // 先把拖动收尾（`drop_drag` 会清掉状态），再松捕获：顺序反了的话
                // `WM_CAPTURECHANGED` 会先把这次拖动当成「被打断」作废掉。
                let done = super::with_ui(GetParent(hwnd), |ui| {
                    (ui.board.dragging(), ui.board.drop_drag())
                });
                if let Some((dragging, command)) = done {
                    if let Some(command) = command {
                        super::with_ui(GetParent(hwnd), |ui| ui.send(command));
                    }
                    if dragging {
                        // 这一下已经处理完了，别让列表再把选中行挪到落点上去。
                        ReleaseCapture();
                        return 0;
                    }
                }
            }
            // 捕获被别人抢走、或者焦点丢了：拖动整个作废，一条命令都不发。
            WM_CAPTURECHANGED | WM_KILLFOCUS if id == ID_LIST => {
                KillTimer(hwnd, TIMER_DRAG);
                super::with_ui(GetParent(hwnd), |ui| ui.board.cancel_drag());
            }
            // 右键落在列表这个子窗口上，窗口那一级的右键菜单收不到，自己转出去。
            WM_RBUTTONUP if id == ID_LIST => {
                let (_, y) = point_of(lparam);
                super::popup_watch_menu(hwnd, Some(y));
                return 0;
            }
            // 键盘上的菜单键：`lParam` 是屏幕坐标，(-1, -1) 表示「对着选中行弹」。
            WM_CONTEXTMENU if id == ID_LIST => {
                let (x, y) = point_of(lparam);
                let at = (x != -1 || y != -1).then(|| {
                    let mut point = POINT { x, y };
                    ScreenToClient(hwnd, &mut point);
                    point.y
                });
                super::popup_watch_menu(hwnd, at);
                return 0;
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 排版是浮点算的，差这么一点点也算贴着。
    const EPS: f32 = 0.01;

    /// 版面只按行高排，字体句柄用不上——所以这几支测试一路不碰 GDI。
    fn faces(small: i32, body: i32) -> Faces {
        Faces {
            title: (std::ptr::null_mut(), body),
            huge: (std::ptr::null_mut(), body),
            body: (std::ptr::null_mut(), body),
            small: (std::ptr::null_mut(), small),
        }
    }

    fn trade(time: &str, lots: f64) -> Trade {
        Trade {
            time: time.to_string(),
            price: 10.0,
            lots,
            side: market::Side::Buy,
        }
    }

    /// 统计区的尺寸：真实字号下半粗 17，算出来就是这几个数。
    fn style() -> StatStyle {
        StatStyle {
            row: 26,
            pad: STAT_PAD,
            cell: STAT_CELL,
        }
    }

    /// 量字的活儿全在 `Board::frame` 里干完了，`Frame::of` 只认这些数——所以版面
    /// 那几支测试一路不碰 GDI。
    fn metrics() -> Metrics {
        Metrics {
            text: (15, 17, 17),
            gutters: (48.0, 52.0),
            tabs: Period::ALL.iter().map(|period| (*period, 40)).collect(),
            title: 90,
            clock: 120,
            stats: STAT_ROOM.to_vec(),
            groups: vec![44],
            book: true,
        }
    }

    fn row(secid: &str, group: &str) -> Row {
        Row {
            secid: secid.to_string(),
            name: secid.to_string(),
            price: "10.00".to_string(),
            change: "+0.10".to_string(),
            pct: "+1.00%".to_string(),
            trend: market::Trend::Up,
            pct_value: 1.0,
            group: group.to_string(),
        }
    }

    /// 两块地方叠上了吗。
    fn overlaps(a: Rect, b: Rect) -> bool {
        a.left < b.right - EPS
            && b.left < a.right - EPS
            && a.top < b.bottom - EPS
            && b.top < a.bottom - EPS
    }

    /// 名称下面那行的市场标签全靠 secid 前缀认：认错了就会把深市写成沪市、
    /// 把指数写成个股，而这一段全是靠代码开头的几位分出来的。
    #[test]
    fn venue_reads_the_secid_prefix() {
        assert_eq!(venue_of("1.600519"), "沪市");
        // 沪市里 000 开头的是指数，不是个股。
        assert_eq!(venue_of("1.000001"), "上证指数");
        assert_eq!(venue_of("0.300750"), "深市");
        assert_eq!(venue_of("0.399001"), "深证指数");
        // 4 / 8 开头（含 899 的北证指数）都归北交所，别掉到深市里。
        assert_eq!(venue_of("0.430047"), "北交所");
        assert_eq!(venue_of("0.899050"), "北交所");
        assert_eq!(venue_of("90.BK0459"), "板块");
        assert_eq!(venue_of("116.00700"), "港股");
        assert_eq!(venue_of("105.AAPL"), "美股");
        assert_eq!(venue_of("100.HSI"), "国际指数");
        // 不带市场号的认不出来，兜底写「行情」。
        assert_eq!(venue_of("600519"), "行情");
    }

    /// 空自选时写「正在获取」会让人干等，所以这句和加载中那两句必须分得开。
    #[test]
    fn waiting_text_tells_an_empty_watchlist_from_loading() {
        for period in Period::ALL {
            assert_eq!(
                waiting_text(0, period),
                "还没有自选 · 在上面的搜索框里搜一只",
                "自选为空时不管哪个周期都该劝人先搜一只"
            );
        }
        assert_eq!(waiting_text(3, Period::Trend), "正在获取分时…");
        // 分时之外的周期走 K 线接口，等的是另一份数据。
        assert_eq!(waiting_text(3, Period::Day), "正在获取 K 线…");
        assert_eq!(waiting_text(3, Period::Min5), "正在获取 K 线…");
    }

    /// 五档的红绿是拿档位价和昨收比出来的，比反了一整列价格的颜色都是错的；
    /// 缺档还得和「平盘」分开，不然没开盘的一片 `--` 会看着像有价。
    #[test]
    fn level_color_compares_each_quote_with_prev_close() {
        let palette = Theme::of(false);
        assert_eq!(level_color(Some(10.1), Some(10.0), &palette), palette.up);
        assert_eq!(level_color(Some(9.9), Some(10.0), &palette), palette.down);
        assert_eq!(level_color(Some(10.0), Some(10.0), &palette), palette.text);
        // 缺档用占位色。
        assert_eq!(level_color(None, Some(10.0), &palette), palette.faint);
        assert_eq!(level_color(None, None, &palette), palette.faint);
        // 昨收都没拿到时只能按正文色写，不许瞎猜涨跌。
        assert_eq!(level_color(Some(10.0), None, &palette), palette.text);
    }

    /// 盘口的规矩是「卖五在最上、卖一贴着中间那行最新价、买一紧跟在下面」。
    /// 档位顺序或上下方向写反了画面照样是十行，只有钉住顺序才抓得到。
    ///
    /// 底下那段留白也在这儿钉住：十档以前一路排到卡片下沿，买五那条量条压在圆角
    /// 上，看着像漏出去一截。
    #[test]
    fn book_rows_stack_five_asks_above_five_bids() {
        let faces = faces(14, 16);
        let price_h = 16;
        let pad = 12.0;
        let card = Rect::new(0, 0, 200, 396);
        let inner = card.inset(pad, pad);
        let (rows, middle) = book_rows(card, &faces, price_h, pad);
        assert_eq!(rows.len(), 10, "五档就是十行");

        // 前五行是卖盘，从卖五数到卖一。
        let asks: Vec<usize> = rows[..5].iter().map(|(index, _, _)| *index).collect();
        assert_eq!(asks, [4, 3, 2, 1, 0]);
        assert!(rows[..5].iter().all(|(_, ask, _)| *ask), "前五行该是卖盘");
        // 后五行是买盘，从买一往下数到买五。
        let bids: Vec<usize> = rows[5..].iter().map(|(index, _, _)| *index).collect();
        assert_eq!(bids, [0, 1, 2, 3, 4]);
        assert!(rows[5..].iter().all(|(_, ask, _)| !*ask), "后五行该是买盘");

        // 十行都得待在内框里，还要一行接一行往下排。
        for (index, ask, rect) in &rows {
            assert!(
                rect.top >= inner.top && rect.bottom <= inner.bottom + EPS,
                "第 {index} 档（卖盘 {ask}）跑出卡片了"
            );
        }
        for pair in rows.windows(2) {
            assert!(pair[0].2.bottom <= pair[1].2.top + EPS, "两行叠一起了");
        }

        // 上下都要留出真的边距：买五下面至少一个内边距，卖五上面还得腾出标题和
        // 表头两行。
        assert!(
            card.bottom - rows[9].2.bottom >= pad - EPS,
            "买五贴着卡片下沿了，量条会压在圆角上"
        );
        assert!(
            rows[0].2.top - card.top >= pad + 2.0 * faces.small.1 as f32,
            "卖五上面没给标题和表头留够"
        );
        // 左右也是同一个内边距，四边读起来才匀。
        assert!((rows[0].2.left - card.left - pad).abs() < EPS);
        assert!((card.right - rows[0].2.right - pad).abs() < EPS);

        // 最新价那行正好夹在卖一和买一之间，高度是行高加上下各 5 的留白。
        assert!(rows[4].2.bottom <= middle.top + EPS, "卖一该在最新价上面");
        assert!(middle.bottom <= rows[5].2.top + EPS, "买一该在最新价下面");
        assert!((middle.height() - (price_h as f32 + 10.0)).abs() < EPS);
    }

    /// 委差要看得出方向：正的是买盘压着、负的是卖盘压着，光一串数字看不出来。
    #[test]
    fn diff_text_carries_the_sign() {
        assert_eq!(diff_text(1200.0), "委差 +1200");
        assert_eq!(diff_text(-1200.0), "委差 -1200");
        // 过万缩写，正负号照旧在最前面。
        assert_eq!(diff_text(23000.0), "委差 +2.3万");
        assert_eq!(diff_text(-23000.0), "委差 -2.3万");
        // 两边一样多就是 0，不写正号。
        assert_eq!(diff_text(0.0), "委差 0");
    }

    /// 明细拿的是 `.rev()`：最新一笔排最前。少了这一下就成了一屏最早的成交，
    /// 而且卡片矮下来时得先丢旧的，不能让行溢出到卡片外面。
    #[test]
    fn tape_rows_put_the_latest_trade_on_top() {
        let faces = faces(14, 16);
        let trades: Vec<Trade> = ["09:30:00", "09:30:03", "09:30:06", "09:30:09"]
            .into_iter()
            .enumerate()
            .map(|(index, time)| trade(time, index as f64 + 1.0))
            .collect();

        let area = Rect::new(0, 0, 200, 200);
        let rows = tape_rows(area, &faces, &trades);
        assert_eq!(rows.len(), trades.len(), "地方够就四笔全排上");
        assert_eq!(rows[0].0.time, "09:30:09", "最新一笔在最上面");
        assert_eq!(rows[3].0.time, "09:30:00");
        for (trade, rect) in &rows {
            assert!(
                rect.top >= area.top && rect.bottom <= area.bottom + EPS,
                "{} 那行跑出明细区了",
                trade.time
            );
        }
        for pair in rows.windows(2) {
            assert!(pair[0].1.bottom <= pair[1].1.top + EPS, "两行叠一起了");
        }

        // 卡片矮到只排得下两行时，留下的是最新那两笔，也不许挤出卡片。
        let short = Rect::new(0, 0, 200, 100);
        let tight = tape_rows(short, &faces, &trades);
        assert_eq!(tight.len(), 2);
        assert_eq!(tight[0].0.time, "09:30:09");
        assert_eq!(tight[1].0.time, "09:30:06");
        assert!(tight[1].1.bottom <= short.bottom + EPS);

        // 一笔成交都没有时不该凭空排出行来。
        assert!(tape_rows(area, &faces, &[]).is_empty());
    }

    /// 统计区留位置靠的是这份常量，可值是从数据层那边抄来的：那边加一项、这边
    /// 不知道，版面就会少一格或者把一块画到卡片外面。
    #[test]
    fn stat_counts_track_the_real_groups() {
        let blank = Quote::default();
        let real: Vec<usize> = blank
            .stat_groups()
            .iter()
            .map(|group| group.items.len())
            .collect();
        assert_eq!(stat_counts(Some(&blank)), real);
        // 一份行情都还没到时，也按恒在的那四块留位置——切标的时版面才不会跳。
        assert_eq!(stat_counts(None), real);

        // 盘前盘后只有美股给得出数据，那时候多出一块来。
        let us = Quote {
            pre_market: Some(1.0),
            ..Quote::default()
        };
        let real: Vec<usize> = us
            .stat_groups()
            .iter()
            .map(|group| group.items.len())
            .collect();
        assert_eq!(stat_counts(Some(&us)), real);
        assert_eq!(real.len(), STAT_ROOM.len() + 1);
    }

    /// 统计区就一张卡，得整整齐齐待在给它的盒子里：探出去就压着周期条，格子算错
    /// 就有字叠在一起。地方够时每一项都要有格子可放。
    #[test]
    fn stat_grid_fills_one_card_inside_the_box() {
        let total: usize = STAT_ROOM.iter().sum();
        let box_ = Rect::new(270, 120, 606, 332);
        let stats = stat_grid(box_, total, &style());

        assert!(stats.slots() >= total, "地方够就得装得下全部项");
        assert!(
            stats.card.left >= box_.left - EPS
                && stats.card.right <= box_.right + EPS
                && stats.card.top >= box_.top - EPS
                && stats.card.bottom <= box_.bottom + EPS,
            "卡片跑出统计区了"
        );
        // 底要报到卡片的下沿：周期条紧跟着它排。
        assert!((stats.bottom as f32 - stats.card.bottom).abs() < 1.0);
        // 每一格都得够宽，不然「流通市值 1.23万亿」会挤成一条。
        assert!(stats.column >= STAT_CELL as f32, "格子挤成一条了");
        // 卡片高度就是内边距加整数行，不留半行。
        let rows = stats.grid.1 as i32;
        assert_eq!(
            stats.card.height() as i32,
            2 * STAT_PAD + rows * style().row
        );
    }

    /// 矮窗口下要整行整行地丢，不能把一行字切一半留在卡片边上——图表那张卡片的
    /// 底线（`MIN_CARD_H`）就是靠这个让出来的。
    #[test]
    fn stat_grid_drops_whole_rows_when_the_window_is_short() {
        let total: usize = STAT_ROOM.iter().sum();
        let box_ = Rect::new(270, 120, 606, 100);
        let stats = stat_grid(box_, total, &style());

        assert!(stats.grid.1 > 0, "再矮也该画得下一行");
        assert!(stats.slots() < total, "这么矮不可能全画下");
        assert!(stats.card.bottom <= box_.bottom + EPS, "卡片被切了一半");
        assert!(stats.bottom as f32 <= box_.bottom + EPS);

        // 一点地方都没有时整片不画，也不许算出个负的底来。
        let none = stat_grid(Rect::new(270, 120, 606, 0), total, &style());
        assert_eq!(none.grid.1, 0);
        assert_eq!(none.slots(), 0);
        assert_eq!(none.bottom, 120);
    }

    /// 「盘前盘后」只有美股有。它一冒出来，卡片得跟着长高，不能把多出来的项挤掉。
    #[test]
    fn stat_grid_grows_when_the_extra_group_shows_up() {
        let box_ = Rect::new(270, 120, 606, 332);
        let four: usize = STAT_ROOM.iter().sum();
        let five = four + STAT_EXTRA;
        let short = stat_grid(box_, four, &style());
        let tall = stat_grid(box_, five, &style());

        assert!(tall.slots() >= five, "五块的项也得都有格子");
        assert!(tall.grid.1 >= short.grid.1, "多了一块却没长高");
        assert!(tall.card.bottom <= box_.bottom + EPS);
        // 窄窗口下列数跟着缩，但至少留一列。
        let narrow = stat_grid(Rect::new(270, 120, 80, 332), five, &style());
        assert_eq!(narrow.grid.0, 1);
    }

    /// 左栏只有 236px 宽，分组一多就得换行：谁探出右边就被卡片切掉，谁跟前一颗
    /// 挤在一行就是两颗药丸叠着。
    #[test]
    fn group_tabs_wrap_inside_the_column() {
        let (left, top, width) = (24, 100, 224);
        let (height, gap) = (22, 6);
        let widths = [44, 60, 60, 60, 60];
        let (tabs, bottom) = group_tabs(left, top, width, &widths, height, gap);

        assert_eq!(tabs.len(), widths.len(), "一个组都不许丢");
        for (slot, tab) in tabs.iter().enumerate() {
            assert!(
                tab.left >= left as f32 - EPS && tab.right <= (left + width) as f32 + EPS,
                "第 {slot} 颗药丸探出左栏了"
            );
            assert!((tab.height() - height as f32).abs() < EPS);
            for other in &tabs[slot + 1..] {
                assert!(!overlaps(*tab, *other), "第 {slot} 颗和别人叠了");
            }
        }
        // 前三颗排在第一行，剩下的换到第二行，底跟着长一截。
        assert_eq!(tabs[0].top as i32, top);
        assert_eq!(tabs[2].top as i32, top);
        assert_eq!(tabs[3].top as i32, top + height + gap);
        assert_eq!(tabs[3].left as i32, left);
        assert_eq!(bottom, top + 2 * height + gap);

        // 一个名字宽过一整行的，夹到一行宽——它自己一行，也不会顶出去。
        let (wide, _) = group_tabs(left, top, width, &[999], height, gap);
        assert!((wide[0].width() - width as f32).abs() < EPS);
        // 一个分组都没有的时候不该凭空占一条的高度（「全部」总在，这只是兜底）。
        assert_eq!(group_tabs(left, top, width, &[], height, gap).1, top);
    }

    /// 分组标签一开，列表里就只剩这一组的几只，可它们在自选里的位置没变。拿槽位
    /// 当全局下标用，删一只就删错人、拖一只就拖到别处去。
    #[test]
    fn visible_rows_keep_the_global_order() {
        let rows = [
            row("1.600519", "核心"),
            row("1.000001", ""),
            row("0.399006", "核心"),
            row("105.AAPL", "海外"),
        ];
        // 空组名 = 全部，一只不落。
        assert_eq!(visible_rows(&rows, ""), [0, 1, 2, 3]);
        assert_eq!(visible_rows(&rows, "核心"), [0, 2]);
        assert_eq!(visible_rows(&rows, "海外"), [3]);
        // 组名对不上（比如刚被删掉）就是空的，不是「全部」。
        assert!(visible_rows(&rows, "不存在").is_empty());
        assert!(visible_rows(&[], "核心").is_empty());
    }

    /// 拖动落点要换算成 `Command::Move` 的全局下标。分组过滤掉的那几只在中间占着
    /// 位置，差多少都有可能——按槽位发出去就是把它拖到一个莫名其妙的地方。
    #[test]
    fn move_target_translates_the_visible_slot() {
        let rows = [
            row("1.600519", "核心"),
            row("1.000001", ""),
            row("0.399006", "核心"),
            row("105.AAPL", "核心"),
        ];
        let shown = visible_rows(&rows, "核心");
        assert_eq!(shown, [0, 2, 3]);
        // 往下拖：落在目标那只当前的全局下标上，中间被过滤掉的那只自动跳过。
        assert_eq!(move_target(&shown, 1), Some(2));
        assert_eq!(move_target(&shown, 2), Some(3));
        // 往上拖：同一个数——`move_item` 是先摘下再插入，两个方向正好都对得上。
        assert_eq!(move_target(&shown, 0), Some(0));
        // 拖过列表尽头按最后一只算。
        assert_eq!(move_target(&shown, 9), Some(3));
        // 「全部」下槽位就是全局下标。
        assert_eq!(move_target(&visible_rows(&rows, ""), 2), Some(2));
        // 空列表没有落点。
        assert_eq!(move_target(&[], 0), None);
    }

    /// 标题栏那一排热区互不相让：图标、搜索框、时钟、设置、配色、关闭红点从左到
    /// 右一字排开。谁叠上了，点一下就会走错命令。
    #[test]
    fn title_bar_hot_zones_never_overlap() {
        let m = metrics();
        let frame = Frame::of(1280, 760, w32::BASE_DPI, &m);
        let zones = [
            frame.logo,
            frame.search,
            frame.settings,
            frame.themes[0],
            frame.themes[1],
            frame.themes[2],
            frame.close,
        ];
        for (slot, zone) in zones.iter().enumerate() {
            assert!(
                zone.top >= 0.0 && zone.bottom <= scale(TITLE_H, w32::BASE_DPI) as f32,
                "第 {slot} 块热区超出标题栏了"
            );
            for other in &zones[slot + 1..] {
                assert!(!overlaps(*zone, *other), "第 {slot} 块热区和别人叠了");
            }
        }
        // 从左到右的次序是定的：设置在配色分段左边，配色又在关闭红点左边。
        assert!(frame.logo.right < frame.search.left);
        assert!(frame.settings.right <= frame.themes[0].left);
        assert!(frame.themes[2].right < frame.close.left);
        // 时钟右对齐到 `clock`，它和搜索框、设置都不许碰。
        assert!(frame.search.right as i32 <= frame.clock - m.clock);
        assert!(frame.clock <= frame.settings.left as i32);
    }

    /// 分类块比原先那张平铺的表格高得多，矮窗口下最容易把图表挤没。`MIN_CARD_H`
    /// 是底线：宁可少画几块统计，也不能让 K 线只剩一条缝。
    #[test]
    fn chart_card_keeps_its_floor_in_a_short_window() {
        let m = metrics();
        let floor = scale(MIN_CARD_H, w32::BASE_DPI) as f32;
        for height in [WindowConfig::MIN_HEIGHT as i32, 560, 640, 760, 900, 1200] {
            let frame = Frame::of(1280, height, w32::BASE_DPI, &m);
            assert!(
                frame.plot.card.height() >= floor,
                "{height} 高的窗口把图表压到 {} 了",
                frame.plot.card.height()
            );
            // 统计块和周期条也不许骑到图表卡片上。
            assert!(frame.stats.bottom as f32 <= frame.plot.card.top);
            for (rect, _) in &frame.tabs {
                assert!(rect.bottom <= frame.plot.card.top + EPS);
            }
        }
    }
}
