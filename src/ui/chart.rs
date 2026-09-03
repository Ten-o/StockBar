//! 分时图和五档盘口的画法。窗口只管把矩形交过来，这里负责往里画。
//!
//! 形状和文字要分两趟：`paint::Text` 会独占画布，所以每块都拆成
//! `*_shapes`（先画）和 `*_labels`（后画）两半。

use windows_sys::Win32::Graphics::Gdi::{HDC, HFONT};

use super::paint::{self, Rect, Text};
use super::theme::Theme;
use super::w32::{Canvas, text_width, utf16};
use crate::market::session::Session;
use crate::market::{Book, Detail as Quote, Side};

/// 均价线用橙色，和涨跌色区分开。
pub const AVERAGE: u32 = 0xE8912D;

/// 字体 + 行高。`Text` 每次换字体都要这两个值。
pub type Face = (HFONT, i32);

/// 画一屏行情要用到的四号字。
pub struct Faces {
    pub title: Face,
    pub huge: Face,
    pub body: Face,
    pub small: Face,
}

/// 分时图的绘图区，四边各留出一条给刻度和时间。
pub struct Plot {
    pub card: Rect,
    pub area: Rect,
}

impl Plot {
    pub fn new(card: Rect, left: f32, right: f32, top: f32, bottom: f32) -> Self {
        Self {
            card,
            area: Rect {
                left: card.left + left,
                top: card.top + top,
                right: card.right - right,
                bottom: card.bottom - bottom,
            },
        }
    }
}

/// 纵轴刻度要占多宽：（左边价格位, 右边百分比位）。
///
/// 不能写死——指数和板块的价位是五位数（`58308.34`），按个股的宽度留位置会
/// 被卡片边缘切掉，只看得见后半截。所以按真正要画的那三行数字量一遍。
pub fn gutters(quote: Option<&Quote>, probe: HDC, face: Face, floor: (i32, i32)) -> (f32, f32) {
    let (mut price, mut pct) = (0, 0);
    if let Some((quote, scale)) = quote.and_then(|quote| Some((quote, Scale::of(quote)?))) {
        for value in [scale.prev + scale.span, scale.prev, scale.prev - scale.span] {
            price = price.max(measure(
                probe,
                &format!("{:.*}", quote.decimals, value),
                face,
            ));
            let share = (value - scale.prev) / scale.prev * 100.0;
            pct = pct.max(measure(probe, &format!("{share:+.2}%"), face));
        }
    }
    // 刻度贴着绘图区外侧 6px 画，再给卡片边缘留一点余量。
    (
        price.max(floor.0) as f32 + 14.0,
        pct.max(floor.1) as f32 + 12.0,
    )
}

/// 纵轴以昨收为中心对称展开，这样基准线永远在正中间，和券商软件一致。
pub struct Scale {
    pub prev: f64,
    pub span: f64,
    total: usize,
}

/// 分时的头几个点是不是集合竞价撮出来的。
///
/// 东财在 09:25 之后会在分时最前面多给一个集合竞价点。它不占连续竞价的那 240
/// 分钟，得单独排一列——否则整条线会往左挪一格，收盘那个点落不到右边缘上。
/// 腾讯那份是从 09:30 起的，没有这一格，那就按 0 算；`HH:MM` 解析不出来（或者根本
/// 不是 A 股作息）时同样按 0 算，走原来的排法。所以这里只看时间戳，不认数据源。
fn auction_lead(times: &[String]) -> usize {
    times
        .iter()
        .take_while(|time| minute_of(time).is_some_and(|minute| minute < 9 * 60 + 30))
        .count()
}

/// `"09:25"` -> `565`。
fn minute_of(time: &str) -> Option<u32> {
    let (hour, minute) = time.split_once(':')?;
    Some(hour.parse::<u32>().ok()? * 60 + minute.parse::<u32>().ok()?)
}

impl Scale {
    pub fn of(quote: &Quote) -> Option<Self> {
        let prev = quote.prev_close.or_else(|| quote.trend.first().copied())?;
        if !prev.is_finite() || prev == 0.0 {
            return None;
        }
        let mut span = 0.0f64;
        for value in quote.trend.iter().chain(quote.average.iter()) {
            span = span.max((value - prev).abs());
        }
        for value in [quote.high, quote.low, quote.price].into_iter().flatten() {
            span = span.max((value - prev).abs());
        }
        if span <= 0.0 {
            span = (prev.abs() * 0.005).max(0.01);
        }
        let lead = auction_lead(&quote.times);
        Some(Self {
            prev,
            span: span * 1.12,
            // 至少按一整天的横轴排，盘中就不会把半天的线拉满全宽；竞价点在这
            // 240 分钟之外，要另外加出来。
            total: (quote.trend.len().saturating_sub(lead)).max(240) + lead,
        })
    }

    pub fn y_of(&self, value: f64, plot: &Plot) -> f32 {
        let low = self.prev - self.span;
        let ratio = ((value - low) / (2.0 * self.span)).clamp(0.0, 1.0) as f32;
        plot.area.bottom - ratio * plot.area.height()
    }

    pub fn x_of(&self, index: usize, plot: &Plot) -> f32 {
        let last = (self.total.max(2) - 1) as f32;
        plot.area.left + index as f32 * plot.area.width() / last
    }

    /// 相邻两个分时点之间隔多远。量柱的宽度按它算，两张图才对得齐。
    pub fn step(&self, plot: &Plot) -> f32 {
        plot.area.width() / (self.total.max(2) - 1) as f32
    }

    /// 鼠标横坐标落在第几个分时点上。
    pub fn index_at(&self, x: f32, plot: &Plot, len: usize) -> Option<usize> {
        if len == 0 {
            return None;
        }
        let ratio = ((x - plot.area.left) / plot.area.width().max(1.0)).clamp(0.0, 1.0);
        let index = (ratio * (self.total.max(2) - 1) as f32).round() as usize;
        Some(index.min(len - 1))
    }
}

/// 画分时：昨收虚线、渐变面积、价格线、均价线。
///
/// 集合竞价还没撮出成交时接口一个分时点都不给，画不出线；这时候把参考价当成
/// 最左边那一列的一个点画出来，至少能看出高开还是低开。
pub fn plot_shapes(
    canvas: &mut Canvas,
    plot: &Plot,
    quote: &Quote,
    palette: &Theme,
    unit: f32,
    session: Option<Session>,
) {
    let Some(scale) = Scale::of(quote) else {
        return;
    };
    // 昨收基准线 + 上下各一条淡网格。
    for (value, alpha) in [
        (scale.prev, 200),
        (scale.prev + scale.span * 0.5, 90),
        (scale.prev - scale.span * 0.5, 90),
    ] {
        paint::dashed_line(
            canvas,
            scale.y_of(value, plot),
            plot.area.left,
            plot.area.right,
            palette.border,
            alpha,
        );
    }

    if quote.trend.len() < 2 {
        let dot = session
            .filter(|session| session.is_auction())
            .and(quote.price)
            .filter(|price| price.is_finite());
        if let Some(price) = dot {
            let radius = 2.6 * unit;
            let (x, y) = (plot.area.left, scale.y_of(price, plot));
            paint::fill_round_rect(
                canvas,
                Rect {
                    left: x - radius,
                    top: y - radius,
                    right: x + radius,
                    bottom: y + radius,
                },
                radius,
                palette.trend(quote.trend_direction()),
                255,
            );
        }
        return;
    }
    let color = palette.trend(quote.trend_direction());
    let line: Vec<(f32, f32)> = quote
        .trend
        .iter()
        .enumerate()
        .map(|(index, value)| (scale.x_of(index, plot), scale.y_of(*value, plot)))
        .collect();
    paint::area_under(canvas, &line, plot.area.bottom, color, 54, 0);
    paint::polyline(canvas, &line, 1.6 * unit, color, 255);

    if quote.average.len() == quote.trend.len() {
        let average: Vec<(f32, f32)> = quote
            .average
            .iter()
            .enumerate()
            .map(|(index, value)| (scale.x_of(index, plot), scale.y_of(*value, plot)))
            .collect();
        paint::polyline(canvas, &average, 1.2 * unit, AVERAGE, 205);
    }
}

/// 图两侧的一行刻度：左边价格，右边相对 `base` 的涨跌幅。分时和 K 线共用。
///
/// 拿不到参考价（或者它是 0）时右边那一列不画——除以它只会得出一串 inf。
#[allow(clippy::too_many_arguments)]
pub fn tick_row(
    text: &mut Text,
    probe: HDC,
    plot: &Plot,
    face: Face,
    y: i32,
    value: f64,
    base: Option<f64>,
    decimals: usize,
    color: u32,
) {
    right_text(
        text,
        probe,
        plot.area.left as i32 - 6,
        y,
        &format!("{value:.decimals$}"),
        face,
        color,
    );
    let Some(base) = base.filter(|base| base.is_finite() && *base != 0.0) else {
        return;
    };
    draw_text(
        text,
        probe,
        plot.area.right as i32 + 6,
        y,
        &format!("{:+.2}%", (value - base) / base * 100.0),
        face,
        color,
    );
}

/// 集合竞价撮出来的虚拟开盘参考价：买一和卖一同价时就是它。
///
/// 竞价时段的五档只有这一档有意义（另一边的量是未匹配量），所以两个界面都拿
/// 它替掉委比。不是竞价时段、或者两边不同价，就没有参考价这回事。
pub fn auction_reference(book: &Book) -> Option<f64> {
    match (book.bids.first()?.price, book.asks.first()?.price) {
        (Some(bid), Some(ask)) if (bid - ask).abs() < f64::EPSILON => Some(bid),
        _ => None,
    }
}

/// 主动买红、主动卖绿，中性盘（指数和板块只有这一种）用正文色。
pub fn side_color(side: Side, palette: &Theme) -> u32 {
    match side {
        Side::Buy => palette.up,
        Side::Sell => palette.down,
        Side::Even => palette.text,
    }
}

/// 量一段文字的宽度。`probe` 里的字体由这里选好，调用方不用管。
pub fn measure(probe: HDC, content: &str, face: Face) -> i32 {
    let utf = utf16(content);
    if utf.is_empty() {
        return 0;
    }
    unsafe { windows_sys::Win32::Graphics::Gdi::SelectObject(probe, face.0 as _) };
    text_width(probe, &utf)
}

/// 画一段文字，返回宽度。
pub fn draw_text(
    text: &mut Text,
    probe: HDC,
    x: i32,
    y: i32,
    content: &str,
    face: Face,
    color: u32,
) -> i32 {
    let utf = utf16(content);
    if utf.is_empty() {
        return 0;
    }
    let width = measure(probe, content, face);
    text.font(face.0, face.1);
    text.draw(x, y, &utf, width, color, 255);
    width
}

/// 右对齐，`right` 是右边界。
pub fn right_text(
    text: &mut Text,
    probe: HDC,
    right: i32,
    y: i32,
    content: &str,
    face: Face,
    color: u32,
) -> i32 {
    let width = measure(probe, content, face);
    if width == 0 {
        return 0;
    }
    draw_text(text, probe, right - width, y, content, face, color)
}

/// 居中，`center` 是中线。
pub fn center_text(
    text: &mut Text,
    probe: HDC,
    center: f32,
    y: i32,
    content: &str,
    face: Face,
    color: u32,
) {
    let width = measure(probe, content, face);
    if width == 0 {
        return;
    }
    draw_text(
        text,
        probe,
        center as i32 - width / 2,
        y,
        content,
        face,
        color,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(times: &[&str]) -> Quote {
        Quote {
            prev_close: Some(10.0),
            trend: vec![10.0; times.len()],
            times: times.iter().map(|time| time.to_string()).collect(),
            ..Quote::default()
        }
    }

    #[test]
    fn counts_the_auction_points_up_front() {
        assert_eq!(auction_lead(&[]), 0);
        // 东财在竞价撮完之后会在最前面多给一个 09:25 的点。
        assert_eq!(auction_lead(&["09:25".into(), "09:30".into()]), 1);
        assert_eq!(auction_lead(&["09:30".into(), "09:31".into()]), 0);
        // 只数开头连着的那几个，盘中的点不会被当成竞价。
        assert_eq!(auction_lead(&["09:30".into(), "09:25".into()]), 0);
        // 港股 / 美股的时间照样解析得出来，不早于 09:30 就是 0。
        assert_eq!(auction_lead(&["坏时间".into()]), 0);
    }

    /// 竞价点要占横轴最左边单独一列，剩下的 240 分钟不能被它挤掉——否则收盘
    /// 那个点落不到右边缘上，整条线看着短一截。
    #[test]
    fn auction_column_sits_outside_the_240_minutes() {
        let plain = Scale::of(&quote(&["09:30", "09:31"])).expect("按昨收算得出刻度");
        assert_eq!(plain.total, 240);

        let with_auction = Scale::of(&quote(&["09:25", "09:30"])).expect("按昨收算得出刻度");
        assert_eq!(with_auction.total, 241);

        let plot = Plot::new(
            Rect {
                left: 0.0,
                top: 0.0,
                right: 241.0,
                bottom: 100.0,
            },
            0.0,
            0.0,
            0.0,
            0.0,
        );
        // 竞价点贴左边缘，一整天排满时最后一个点正好落到右边缘。
        assert_eq!(with_auction.x_of(0, &plot), 0.0);
        assert_eq!(with_auction.x_of(240, &plot), 241.0);
        // 没有竞价点时，240 个分钟点自己撑满全宽。
        assert_eq!(plain.x_of(239, &plot), 241.0);
    }
}
