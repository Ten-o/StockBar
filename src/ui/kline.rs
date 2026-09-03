//! K 线（日 / 周 / 月 / 分钟）和成交量副图的画法。
//!
//! 和分时一样分两趟：`*_shapes` 先画形状、`*_labels` 后画字，因为
//! `paint::Text` 会独占画布。横轴统一由 `Axis` 说了算——蜡烛和下面那排量柱
//! 共用它，两张图才对得齐；纵轴归 `Range`，只按画出来的那几根取最高最低。

use windows_sys::Win32::Graphics::Gdi::HDC;

use super::chart::{self, AVERAGE, Face, Faces, Plot};
use super::paint::{self, Rect, Text};
use super::theme::Theme;
use super::w32::Canvas;
use crate::market::session::Session;
use crate::market::{Candle, Detail as Quote, Klines, Period};

/// 一根蜡烛至少占这么宽（96 DPI 下的像素），再密就看不出实体了。
const MIN_STEP: f32 = 3.2;
/// 实体最宽多少。只有十几根时不加限制会长成一堵墙。
const MAX_BODY: f32 = 15.0;

/// 横轴：一段 K 线里真正画出来的那几根，以及它们的横坐标。
pub struct Axis {
    /// 第一根在 `Klines::candles` 里的下标。画的永远是最近的那几根。
    pub first: usize,
    pub count: usize,
    step: f32,
    body: f32,
    left: f32,
}

impl Axis {
    /// 按可用宽度决定画多少根：一根至少 `MIN_STEP` 宽，排不下的从最早的丢。
    ///
    /// `want` 是「一屏就要这么多根」（0 = 按宽度自动），放大缩小就是调它。宽度那条
    /// 线仍然说了算：要得比排得下的还多就按宽度截，否则蜡烛糊成一片；要得再少也
    /// 至少留一根。
    pub fn zoomed(total: usize, plot: &Plot, unit: f32, want: usize) -> Self {
        let width = plot.area.width().max(1.0);
        let room = (width / (MIN_STEP * unit)).floor().max(1.0) as usize;
        let count = match want {
            0 => total.min(room),
            want => total.min(want.min(room)),
        }
        .max(1);
        Self {
            first: total.saturating_sub(count),
            count,
            step: width / count as f32,
            body: (width / count as f32 * 0.68).clamp(1.0, MAX_BODY * unit),
            left: plot.area.left,
        }
    }

    /// 第 `index` 根（`Klines::candles` 里的下标）的中心横坐标。
    pub fn x_of(&self, index: usize) -> f32 {
        let slot = index.saturating_sub(self.first) as f32;
        self.left + (slot + 0.5) * self.step
    }

    /// 鼠标横坐标压在哪一根上。不在画出来的那一段里就是 `None`。
    pub fn index_at(&self, x: f32) -> Option<usize> {
        let slot = ((x - self.left) / self.step.max(0.01)).floor();
        (slot >= 0.0 && (slot as usize) < self.count).then(|| self.first + slot as usize)
    }

    pub fn body(&self) -> f32 {
        self.body
    }

    /// 画出来的那一段。
    pub fn range(&self) -> std::ops::Range<usize> {
        self.first..self.first + self.count
    }
}

/// 纵轴：只按画出来的那几根取最高最低，上下各留一点余量。
pub struct Range {
    pub low: f64,
    pub high: f64,
    /// 这一屏第一根之前的收盘价，右边那列涨跌幅按它算。
    pub base: Option<f64>,
}

impl Range {
    pub fn of(klines: &Klines, axis: &Axis) -> Option<Self> {
        let shown = klines.candles.get(axis.range())?;
        let (mut low, mut high) = (f64::MAX, f64::MIN);
        for candle in shown {
            low = low.min(candle.low);
            high = high.max(candle.high);
        }
        if !low.is_finite() || !high.is_finite() || high < low {
            return None;
        }
        // 一字板那种上下一样高的也要撑开一点，否则线正好压在边框上。
        let pad = ((high - low) * 0.06).max(high.abs() * 0.001).max(0.01);
        Some(Self {
            low: low - pad,
            high: high + pad,
            base: klines.base_of(axis.first),
        })
    }

    pub fn y_of(&self, value: f64, plot: &Plot) -> f32 {
        let span = self.high - self.low;
        if span <= 0.0 {
            return (plot.area.top + plot.area.bottom) * 0.5;
        }
        // NaN 会顺着 clamp 一路传成 NaN 坐标，而 NaN 比不过任何数：拿它当矩形的上
        // 边，`paint` 那边 floor 完当成 0，影线就从画布最顶上糊下来。缺价的那一根按
        // 最低点画，看着就是没有。（inf 不用管，clamp 会把它收到上下界上。）
        if value.is_nan() {
            return plot.area.bottom;
        }
        let ratio = ((value - self.low) / span).clamp(0.0, 1.0) as f32;
        plot.area.bottom - ratio * plot.area.height()
    }
}

/// 均线的颜色，按顺序取：橙、蓝、紫、青。都躲开了涨跌的红绿，四条挤在一张图上
/// 也分得清谁是谁。最多就这几条，`ChartConfig::normalize` 那边也按这个数封顶。
pub const MA_COLORS: [u32; 4] = [0xE8912D, 0x3E8BFF, 0xB566D8, 0x1FB6A6];

/// 一条 `period` 根均线：第 i 根的值是它和前 `period - 1` 根收盘价的均值，
/// 凑不满周期的那几根没有值。
///
/// 滑动窗口一遍算完，几百根也不心疼——每次重画都要算一遍。
pub fn ma_of(candles: &[Candle], period: usize) -> Vec<Option<f64>> {
    let period = period.max(1);
    let mut out = Vec::with_capacity(candles.len());
    let mut sum = 0.0;
    for (index, candle) in candles.iter().enumerate() {
        sum += candle.close;
        if index >= period {
            sum -= candles[index - period].close;
        }
        out.push((index + 1 >= period).then(|| sum / period as f64));
    }
    out
}

/// 画均线。凑不满周期的那一段本来就没有值，所以一条线中间不会断，一段折线画完。
pub fn ma_shapes(
    canvas: &mut Canvas,
    plot: &Plot,
    klines: &Klines,
    axis: &Axis,
    range: &Range,
    periods: &[u32],
    unit: f32,
) {
    for (slot, period) in periods.iter().take(MA_COLORS.len()).enumerate() {
        let series = ma_of(&klines.candles, *period as usize);
        let points: Vec<(f32, f32)> = axis
            .range()
            .filter_map(|index| {
                let value = (*series.get(index)?)?;
                Some((axis.x_of(index), range.y_of(value, plot)))
            })
            .collect();
        if points.len() >= 2 {
            paint::polyline(canvas, &points, 1.3 * unit, MA_COLORS[slot], 235);
        }
    }
}

/// 均线图例：`MA5 MA10 MA20` 挨着写，各用自己那条线的颜色。返回写到哪儿为止。
pub fn ma_legend(
    text: &mut Text,
    probe: HDC,
    face: Face,
    periods: &[u32],
    at: (i32, i32),
    gap: i32,
) -> i32 {
    let (mut x, y) = at;
    for (slot, period) in periods.iter().take(MA_COLORS.len()).enumerate() {
        let used = chart::draw_text(
            text,
            probe,
            x,
            y,
            &format!("MA{period}"),
            face,
            MA_COLORS[slot],
        );
        x += used + gap;
    }
    x
}
/// 这一根是阳线吗。按收盘和开盘比——和券商软件一致，不是和昨收比。
fn rising(candle: &Candle) -> bool {
    candle.close >= candle.open
}

/// 横向的三条淡网格：上下边界和中线。
fn grid(canvas: &mut Canvas, plot: &Plot, palette: &Theme) {
    for ratio in [0.0, 0.5, 1.0] {
        let alpha = if ratio == 0.5 { 150 } else { 110 };
        paint::dashed_line(
            canvas,
            plot.area.top + plot.area.height() * ratio,
            plot.area.left,
            plot.area.right,
            palette.border,
            alpha,
        );
    }
}

/// 画 K 线：网格 + 每根的影线和实体。
pub fn candle_shapes(
    canvas: &mut Canvas,
    plot: &Plot,
    klines: &Klines,
    axis: &Axis,
    range: &Range,
    palette: &Theme,
    unit: f32,
) {
    grid(canvas, plot, palette);
    let body = axis.body() * 0.5;
    let wick = unit.max(1.0);
    for index in axis.range() {
        let Some(candle) = klines.candles.get(index) else {
            continue;
        };
        let color = if rising(candle) {
            palette.up
        } else {
            palette.down
        };
        let x = axis.x_of(index);
        paint::fill_rect(
            canvas,
            Rect {
                left: x - wick * 0.5,
                top: range.y_of(candle.high, plot),
                right: x + wick * 0.5,
                bottom: range.y_of(candle.low, plot),
            },
            color,
            235,
        );
        // 实体在开收之间。平盘（十字星）只剩一条线，给它一个像素的厚度。
        let top = range.y_of(candle.open.max(candle.close), plot);
        let bottom = range
            .y_of(candle.open.min(candle.close), plot)
            .max(top + wick);
        paint::fill_rect(
            canvas,
            Rect {
                left: x - body,
                top,
                right: x + body,
                bottom,
            },
            color,
            255,
        );
    }
}

/// K 线的刻度：左边价格、右边相对参考价的涨跌幅，底部几个日期。
#[allow(clippy::too_many_arguments)]
pub fn candle_labels(
    text: &mut Text,
    probe: HDC,
    faces: &Faces,
    plot: &Plot,
    klines: &Klines,
    axis: &Axis,
    range: &Range,
    palette: &Theme,
) {
    let line = faces.small.1;
    let middle = ((plot.area.top + plot.area.bottom) / 2.0) as i32 - line / 2;
    let rows = [
        (range.high, palette.up, plot.area.top as i32),
        ((range.high + range.low) / 2.0, palette.subtle, middle),
        (range.low, palette.down, plot.area.bottom as i32 - line),
    ];
    for (value, color, y) in rows {
        chart::tick_row(
            text,
            probe,
            plot,
            faces.small,
            y,
            value,
            range.base,
            klines.decimals,
            color,
        );
    }

    // 底部日期：头尾各贴一边，中间再补一个，够看出这一屏是哪一段。
    let y = plot.card.bottom as i32 - line - 3;
    let last = axis.first + axis.count.saturating_sub(1);
    let stamp = |index: usize| {
        klines
            .candles
            .get(index)
            .map(|candle| stamp_of(&candle.time, klines.period))
    };
    if let Some(tail) = stamp(last) {
        chart::right_text(
            text,
            probe,
            plot.area.right as i32,
            y,
            &tail,
            faces.small,
            palette.faint,
        );
    }
    if last == axis.first {
        return;
    }
    if let Some(head) = stamp(axis.first) {
        chart::draw_text(
            text,
            probe,
            plot.area.left as i32,
            y,
            &head,
            faces.small,
            palette.faint,
        );
    }
    // 中间那个只在够宽时画：三个日期挤在一起不如两个清楚。
    let center = axis.first + axis.count / 2;
    if axis.count > 8
        && let Some(middle) = stamp(center)
    {
        chart::center_text(
            text,
            probe,
            axis.x_of(center),
            y,
            &middle,
            faces.small,
            palette.faint,
        );
    }
}

/// 横轴上的时间戳。分钟线的 `2026-09-02 13:45` 太长，去掉年份。
fn stamp_of(time: &str, period: Period) -> String {
    if !period.intraday() {
        return time.to_string();
    }
    match time.split_once(' ') {
        Some((date, clock)) => {
            let day = date.split_once('-').map_or(date, |(_, rest)| rest);
            format!("{day} {clock}")
        }
        None => time.to_string(),
    }
}

/// 副图里的一根量柱：中心横坐标、成交量、这一根是涨还是跌。
pub struct Bar {
    pub x: f32,
    pub value: f64,
    pub up: bool,
}

impl Bar {
    /// 一段 K 线的量柱。
    pub fn of_klines(klines: &Klines, axis: &Axis) -> Vec<Bar> {
        axis.range()
            .filter_map(|index| {
                let candle = klines.candles.get(index)?;
                Some(Bar {
                    x: axis.x_of(index),
                    value: candle.volume,
                    up: rising(candle),
                })
            })
            .collect()
    }

    /// 分时的量柱。价格比上一分钟高就算红的，第一根和昨收比。
    ///
    /// 东财和腾讯的分时报文都带每分钟成交量（腾讯发的是累计值，`market` 那边已经
    /// 相减过），两边都没给的时候是空的，那就不画这一排。
    pub fn of_trend(quote: &Quote, scale: &chart::Scale, plot: &Plot) -> Vec<Bar> {
        quote
            .volumes
            .iter()
            .enumerate()
            .map(|(index, volume)| {
                let previous = match index.checked_sub(1) {
                    Some(previous) => quote.trend.get(previous).copied(),
                    None => Some(scale.prev),
                };
                let price = quote.trend.get(index).copied();
                Bar {
                    x: scale.x_of(index, plot),
                    value: *volume,
                    up: match (price, previous) {
                        (Some(price), Some(previous)) => price >= previous,
                        _ => true,
                    },
                }
            })
            .collect()
    }
}

/// 这一屏最大的一根量。空的（或者全是 0）时返回 `None`。
pub fn peak_of(bars: &[Bar]) -> Option<f64> {
    let peak = bars.iter().map(|bar| bar.value).fold(0.0f64, f64::max);
    (peak > 0.0).then_some(peak)
}

/// 量柱。`band` 是副图里柱子能占的那块，柱子从底边往上长。
pub fn volume_shapes(canvas: &mut Canvas, band: Rect, bars: &[Bar], body: f32, palette: &Theme) {
    let Some(peak) = peak_of(bars) else {
        return;
    };
    let half = (body * 0.5).max(0.5);
    for bar in bars {
        let ratio = (bar.value / peak).clamp(0.0, 1.0) as f32;
        let color = if bar.up { palette.up } else { palette.down };
        paint::fill_rect(
            canvas,
            Rect {
                left: bar.x - half,
                top: band.bottom - (band.height() * ratio).max(1.0),
                right: bar.x + half,
                bottom: band.bottom,
            },
            color,
            210,
        );
    }
}

/// 悬停气泡：几行「标签 值」，值的颜色各自定。位置在这里算好，画的时候直接用。
pub struct Tip {
    pub card: Rect,
    /// 竖线的横坐标。
    pub x: f32,
    /// 横线的纵坐标。
    pub y: Option<f32>,
    /// 折线上的那颗光点（分时才有）：位置和颜色。
    pub dot: Option<(f32, f32, u32)>,
    rows: Vec<(String, String, u32)>,
}

/// 量好一个气泡。`rows` 是（标签, 值, 值的颜色）。
pub fn tip_of(
    plot: &Plot,
    x: f32,
    rows: Vec<(String, String, u32)>,
    probe: HDC,
    faces: &Faces,
    pad: i32,
) -> Tip {
    let widest = |pick: fn(&(String, String, u32)) -> &String| {
        rows.iter()
            .map(|row| chart::measure(probe, pick(row), faces.small))
            .max()
            .unwrap_or(0)
    };
    let card_w = (3 * pad + widest(|row| &row.0) + widest(|row| &row.1)) as f32;
    let card_h = (2 * pad + rows.len() as i32 * faces.small.1) as f32;
    // 默认贴在竖线右边，右边放不下就翻到左边。
    let left = if x + pad as f32 + card_w <= plot.area.right {
        x + pad as f32
    } else {
        x - pad as f32 - card_w
    }
    .max(plot.card.left + 2.0);
    let top = plot.area.top;
    Tip {
        card: Rect {
            left,
            top,
            right: left + card_w,
            bottom: top + card_h,
        },
        x,
        y: None,
        dot: None,
        rows,
    }
}

/// 十字线、光点和气泡的底。`span` 是竖线要贯穿的范围（含下面的量柱）。
pub fn tip_shapes(canvas: &mut Canvas, tip: &Tip, span: Rect, palette: &Theme, unit: f32) {
    paint::fill_rect(
        canvas,
        Rect {
            left: tip.x - 0.5,
            top: span.top,
            right: tip.x + 0.5,
            bottom: span.bottom,
        },
        palette.subtle,
        120,
    );
    if let Some(y) = tip.y {
        paint::fill_rect(
            canvas,
            Rect {
                left: span.left,
                top: y - 0.5,
                right: span.right,
                bottom: y + 0.5,
            },
            palette.subtle,
            70,
        );
    }
    if let Some((x, y, color)) = tip.dot {
        let radius = 3.0 * unit;
        let point = Rect {
            left: x - radius,
            top: y - radius,
            right: x + radius,
            bottom: y + radius,
        };
        paint::fill_round_rect(canvas, point, radius, color, 255);
        paint::stroke_round_rect(canvas, point, radius, 1.2 * unit, palette.card, 230);
    }
    let round = 6.0 * unit;
    paint::fill_round_rect(canvas, tip.card, round, palette.window, 244);
    paint::stroke_round_rect(canvas, tip.card, round, 1.0, palette.border, 225);
}

/// 气泡里的每一行：标签靠左，值靠右。
pub fn tip_labels(
    text: &mut Text,
    probe: HDC,
    faces: &Faces,
    tip: &Tip,
    palette: &Theme,
    pad: i32,
) {
    let left = tip.card.left as i32 + pad;
    let right = tip.card.right as i32 - pad;
    let mut y = tip.card.top as i32 + pad;
    for (label, value, color) in &tip.rows {
        chart::draw_text(text, probe, left, y, label, faces.small, palette.subtle);
        chart::right_text(text, probe, right, y, value, faces.small, *color);
        y += faces.small.1;
    }
}

/// 分时的刻度：两侧的价格 / 涨跌幅，左上角的时段提示，底部几个钟点。
///
/// 横轴上只标首尾两个钟点显得空，所以每隔 `every` 个点补一个。
#[allow(clippy::too_many_arguments)]
pub fn trend_axis(
    text: &mut Text,
    probe: HDC,
    faces: &Faces,
    plot: &Plot,
    quote: &Quote,
    palette: &Theme,
    session: Option<Session>,
    every: usize,
) {
    let Some(scale) = chart::Scale::of(quote) else {
        return;
    };
    let line = faces.small.1;
    let middle = ((plot.area.top + plot.area.bottom) / 2.0) as i32 - line / 2;
    let rows = [
        (scale.prev + scale.span, palette.up, plot.area.top as i32),
        (scale.prev, palette.subtle, middle),
        (
            scale.prev - scale.span,
            palette.down,
            plot.area.bottom as i32 - line,
        ),
    ];
    for (value, color, y) in rows {
        chart::tick_row(
            text,
            probe,
            plot,
            faces.small,
            y,
            value,
            Some(scale.prev),
            quote.decimals,
            color,
        );
    }
    if let Some(tag) = session.and_then(Session::tag) {
        chart::draw_text(
            text,
            probe,
            plot.area.left as i32 + 4,
            plot.area.top as i32 + 2,
            tag,
            faces.small,
            AVERAGE,
        );
    }

    let y = plot.card.bottom as i32 - line - 3;
    for (left, stamp) in time_ticks(&quote.times, probe, faces.small, &scale, plot, every) {
        chart::draw_text(
            text,
            probe,
            left as i32,
            y,
            stamp,
            faces.small,
            palette.faint,
        );
    }
}

/// 底部钟点：首尾各贴一边，中间每隔 `every` 个点标一个，挤不下的不画。
///
/// 末尾那个是「现在几点」，最该留，所以它先占位，别的往它前面塞。
fn time_ticks<'a>(
    times: &'a [String],
    probe: HDC,
    face: Face,
    scale: &chart::Scale,
    plot: &Plot,
    every: usize,
) -> Vec<(f32, &'a str)> {
    let Some(last) = times.len().checked_sub(1) else {
        return Vec::new();
    };
    let width = |stamp: &str| chart::measure(probe, stamp, face) as f32;
    let tail_left = plot.area.right - width(&times[last]);
    let mut out: Vec<(f32, f32, &str)> = Vec::new();
    let head_right = plot.area.left + width(&times[0]);
    if last > 0 && head_right + 8.0 <= tail_left {
        out.push((plot.area.left, head_right, &times[0]));
    }
    let every = every.max(1);
    for index in (every..last).step_by(every) {
        let half = width(&times[index]) * 0.5;
        let (left, right) = (
            scale.x_of(index, plot) - half,
            scale.x_of(index, plot) + half,
        );
        let clear = out.last().is_none_or(|(_, taken, _)| left >= taken + 8.0);
        if clear && right + 8.0 <= tail_left {
            out.push((left, right, &times[index]));
        }
    }
    out.push((tail_left, plot.area.right, &times[last]));
    out.into_iter()
        .map(|(left, _, stamp)| (left, stamp))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plot(width: f32) -> Plot {
        Plot::new(
            Rect {
                left: 0.0,
                top: 0.0,
                right: width,
                bottom: 100.0,
            },
            0.0,
            0.0,
            0.0,
            0.0,
        )
    }

    fn candle(open: f64, close: f64, high: f64, low: f64) -> Candle {
        Candle {
            time: "2026-09-02".into(),
            open,
            close,
            high,
            low,
            volume: 100.0,
            turnover: 0.0,
            change_pct: 0.0,
        }
    }

    fn segment(candles: Vec<Candle>) -> Klines {
        Klines {
            candles,
            prev_close: Some(10.0),
            decimals: 2,
            ..Klines::default()
        }
    }

    /// 排不下的从最早的丢：看的永远是最近那几根。
    #[test]
    fn axis_keeps_the_latest_candles() {
        let axis = Axis::zoomed(500, &plot(100.0), 1.0, 0);
        assert_eq!(axis.count, (100.0 / MIN_STEP) as usize);
        assert_eq!(axis.first + axis.count, 500);
        // 根数少于能排下的数量时全画，实体也不会宽得离谱。
        let few = Axis::zoomed(3, &plot(300.0), 1.0, 0);
        assert_eq!((few.first, few.count), (0, 3));
        assert!(few.body() <= MAX_BODY);
    }

    #[test]
    fn axis_maps_between_index_and_x() {
        let axis = Axis::zoomed(10, &plot(100.0), 1.0, 0);
        // 十根排满 100px，第一根的中心在半格处。
        assert_eq!(axis.x_of(0), 5.0);
        assert_eq!(axis.x_of(9), 95.0);
        assert_eq!(axis.index_at(0.0), Some(0));
        assert_eq!(axis.index_at(99.0), Some(9));
        // 图外面不算命中。
        assert_eq!(axis.index_at(-1.0), None);
        assert_eq!(axis.index_at(101.0), None);
    }

    /// 纵轴只看画出来的那几根：被丢掉的历史高点不该把这一屏压扁。
    #[test]
    fn range_only_spans_the_visible_candles() {
        let klines = Klines {
            candles: vec![
                candle(50.0, 99.0, 100.0, 49.0),
                candle(10.0, 11.0, 12.0, 9.0),
                candle(11.0, 10.5, 11.5, 10.0),
            ],
            prev_close: Some(48.0),
            decimals: 2,
            ..Klines::default()
        };
        let mut axis = Axis::zoomed(3, &plot(100.0), 1.0, 0);
        axis.first = 1;
        axis.count = 2;
        let range = Range::of(&klines, &axis).expect("两根算得出纵轴");
        assert!(range.high > 12.0 && range.high < 12.3);
        assert!(range.low < 9.0 && range.low > 8.8);
        // 参考价是这一屏第一根之前的那根收盘，不是整段的昨收。
        assert_eq!(range.base, Some(99.0));
        // 上下端各落在绘图区的边上。
        let area = plot(100.0);
        assert!((range.y_of(range.high, &area) - 0.0).abs() < 0.01);
        assert!((range.y_of(range.low, &area) - 100.0).abs() < 0.01);
    }

    #[test]
    fn candle_colour_follows_close_against_open() {
        assert!(rising(&candle(10.0, 10.5, 10.6, 9.9)));
        assert!(!rising(&candle(10.5, 10.0, 10.6, 9.9)));
        // 平盘算阳线，和券商软件一致。
        assert!(rising(&candle(10.0, 10.0, 10.0, 10.0)));
    }

    #[test]
    fn trims_the_year_from_intraday_stamps() {
        assert_eq!(stamp_of("2026-09-02", Period::Day), "2026-09-02");
        assert_eq!(stamp_of("2026-09-02 13:45", Period::Min5), "09-02 13:45");
        // 认不出来的写法原样留着，别把日期吃掉。
        assert_eq!(stamp_of("13:45", Period::Min60), "13:45");
        // 畸形写法也只是原样留着，不许 panic、也不许只剩半截。
        assert_eq!(stamp_of("", Period::Min5), "");
        assert_eq!(stamp_of("20260902 0935", Period::Min5), "20260902 0935");
        assert_eq!(
            stamp_of("2026-09-02 09:35:00", Period::Min5),
            "09-02 09:35:00"
        );
    }

    /// 量柱的颜色看这一分钟比上一分钟涨没涨，第一根和昨收比。
    #[test]
    fn trend_bars_follow_the_minute_over_minute_move() {
        let quote = Quote {
            prev_close: Some(10.0),
            trend: vec![9.9, 10.2, 10.1],
            volumes: vec![100.0, 300.0, 200.0],
            ..Quote::default()
        };
        let area = plot(240.0);
        let scale = chart::Scale::of(&quote).expect("按昨收算得出刻度");
        let bars = Bar::of_trend(&quote, &scale, &area);
        assert_eq!(bars.len(), 3);
        assert!(!bars[0].up, "开盘低于昨收");
        assert!(bars[1].up);
        assert!(!bars[2].up);
        assert_eq!(peak_of(&bars), Some(300.0));
        // 没有量的渠道不画量柱。
        assert_eq!(peak_of(&[]), None);
    }

    /// 一段 K 线还没到（0 根）时横轴不能算出 0 / 负的步长，也不能凭空画出一根。
    #[test]
    fn axis_survives_an_empty_segment() {
        let axis = Axis::zoomed(0, &plot(100.0), 1.0, 0);
        assert_eq!(axis.first, 0);
        // step 是拿 count 去除宽度算的，count 落到 0 就会算出 inf 坐标。
        assert!(axis.x_of(0).is_finite() && axis.x_of(1) > axis.x_of(0));
        assert!(axis.body() >= 1.0);
        // 一根都没有就没有纵轴可算，图上写一句「还没有数据」，不画歪图。
        let empty = Klines::default();
        assert!(Range::of(&empty, &axis).is_none());
        assert!(Bar::of_klines(&empty, &axis).is_empty());
    }

    /// 窗口拉到极窄（绘图区宽度 0，甚至左右反过来）时横轴退化成一格，不出 inf。
    #[test]
    fn axis_holds_up_in_a_sliver_of_a_plot() {
        for width in [0.0, -50.0] {
            let axis = Axis::zoomed(300, &plot(width), 1.0, 0);
            assert_eq!((axis.first, axis.count), (299, 1));
            assert!(axis.x_of(299).is_finite());
            assert!(axis.body() >= 1.0);
            // 只剩一格：落在这一格里的算最后一根，格子外面还是不算。
            assert_eq!(axis.index_at(0.5), Some(299));
            assert_eq!(axis.index_at(-2.0), None);
        }
    }

    /// 图外面的横坐标一律不命中——负得离谱的那些 floor 完转 usize 会饱和成 0，
    /// 所以必须先判负。
    #[test]
    fn index_at_ignores_anything_off_the_plot() {
        let axis = Axis::zoomed(10, &plot(100.0), 1.0, 0);
        assert_eq!(axis.index_at(-0.001), None);
        assert_eq!(axis.index_at(-1e9), None);
        assert_eq!(axis.index_at(1e9), None);
        assert_eq!(axis.index_at(f32::NAN), None);
        // 贴着左右边界的两下要命中头尾。
        assert_eq!(axis.index_at(0.0), Some(0));
        assert_eq!(axis.index_at(99.99), Some(9));
    }

    /// 一字板（最高 == 最低）也要撑出上下余量：否则线压在边框上，纵轴还会除零。
    #[test]
    fn flat_candles_still_get_a_band() {
        let klines = segment(vec![candle(10.0, 10.0, 10.0, 10.0); 2]);
        let axis = Axis::zoomed(2, &plot(100.0), 1.0, 0);
        let range = Range::of(&klines, &axis).expect("一字板也算得出纵轴");
        assert!(range.high > range.low);
        // 那条线落在正中间，上下都还留着余量。
        let area = plot(100.0);
        let y = range.y_of(10.0, &area);
        assert!(y > area.area.top && y < area.area.bottom);
    }

    /// 混着 NaN / inf 的价格算不出纵轴：全是 NaN 时 min / max 会把 NaN 让过去，
    /// 剩下的只有哨兵值，得认出来。
    #[test]
    fn range_refuses_prices_it_cannot_scale() {
        let axis = Axis::zoomed(1, &plot(100.0), 1.0, 0);
        let nan = f64::NAN;
        assert!(Range::of(&segment(vec![candle(nan, nan, nan, nan)]), &axis).is_none());
        // inf 会把上下界撑到无穷，同样不画。
        let wild = candle(10.0, 10.0, f64::INFINITY, 9.0);
        assert!(Range::of(&segment(vec![wild]), &axis).is_none());
    }

    /// 纵轴给出的坐标必须落在绘图区里：超出上下界的价、NaN、inf 都不例外。
    #[test]
    fn y_of_never_leaves_the_plot() {
        let klines = segment(vec![candle(10.0, 11.0, 12.0, 9.0)]);
        let axis = Axis::zoomed(1, &plot(100.0), 1.0, 0);
        let range = Range::of(&klines, &axis).expect("一根也算得出纵轴");
        let area = plot(100.0);
        for value in [
            -1e9,
            0.0,
            10.5,
            1e9,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let y = range.y_of(value, &area);
            assert!(
                y >= area.area.top && y <= area.area.bottom,
                "{value} 画到了 {y}"
            );
        }
    }

    /// 缺价的那一根不许把影线从画布最顶上糊下来：NaN 坐标比不过任何数，
    /// 画矩形那边会把它当成 0。
    #[test]
    fn a_broken_candle_stays_inside_the_plot() {
        // 拿不到离屏 DC（GDI 用不上）就不测这一条。
        let Some(mut canvas) = Canvas::new(64, 64) else {
            return;
        };
        canvas.fill(0xFF00_0000);
        let area = Plot::new(
            Rect {
                left: 0.0,
                top: 0.0,
                right: 64.0,
                bottom: 64.0,
            },
            4.0,
            4.0,
            20.0,
            4.0,
        );
        // 一根好的撑起纵轴，另一根只有最低价能用（最高价是 NaN）。
        let klines = segment(vec![
            candle(10.0, 10.0, f64::NAN, 9.5),
            candle(10.0, 11.0, 12.0, 9.0),
        ]);
        let axis = Axis::zoomed(2, &area, 1.0, 0);
        let range = Range::of(&klines, &axis).expect("好的那一根撑得起纵轴");
        let palette = Theme::of(true);
        candle_shapes(&mut canvas, &area, &klines, &axis, &range, &palette, 1.0);
        // 绘图区上边那条网格压在 y=19.5，往上不该有任何一笔。
        let pixels = canvas.pixels();
        for y in 0..19 {
            for x in 0..64 {
                assert_eq!(pixels[y * 64 + x], 0xFF00_0000, "({x}, {y}) 被画到了");
            }
        }
    }

    /// 量柱：拿不出正的峰值（全 0 / 负数 / NaN）时一根都不画，别拉出满格的柱子。
    #[test]
    fn volume_bars_need_a_positive_peak() {
        let bar = |value: f64| Bar {
            x: 10.0,
            value,
            up: true,
        };
        assert_eq!(peak_of(&[bar(0.0), bar(0.0)]), None);
        assert_eq!(peak_of(&[bar(-5.0)]), None);
        assert_eq!(peak_of(&[bar(f64::NAN)]), None);
        // 混着 NaN 时按剩下的算，NaN 那根当 0。
        assert_eq!(peak_of(&[bar(f64::NAN), bar(300.0)]), Some(300.0));
    }

    /// `volumes` 和 `trend` 长度对不上时不许越界，颜色还是各自和上一分钟比。
    #[test]
    fn trend_bars_tolerate_a_ragged_volume_column() {
        let area = plot(240.0);
        let ragged = |trend: Vec<f64>, volumes: Vec<f64>| {
            let quote = Quote {
                prev_close: Some(10.0),
                trend,
                volumes,
                ..Quote::default()
            };
            let scale = chart::Scale::of(&quote).expect("按昨收算得出刻度");
            Bar::of_trend(&quote, &scale, &area)
        };
        // 量比价多：多出来的那几根没有价可比，但不能越界、也不能算出 NaN 坐标。
        let long = ragged(vec![9.9, 10.2], vec![100.0, 300.0, 200.0]);
        assert_eq!(long.len(), 3);
        assert!(long.iter().all(|bar| bar.x.is_finite()));
        // 量比价少：只画有量的那几根，颜色仍按自己那一分钟算。
        let short = ragged(vec![9.9, 10.2], vec![100.0]);
        assert_eq!(short.len(), 1);
        assert!(!short[0].up, "第一根和昨收比，9.9 低于 10.0");
    }

    /// 底部钟点：只剩一个时间点时也要画得出来——末尾那个「现在几点」最该留。
    #[test]
    fn time_ticks_always_keep_the_last_stamp() {
        // 量字要一个 DC，拿不到就不测这一条。
        let Some(canvas) = Canvas::new(8, 8) else {
            return;
        };
        let (probe, face) = (canvas.dc, (std::ptr::null_mut(), 14));
        let quote = Quote {
            prev_close: Some(10.0),
            trend: vec![10.0, 10.1],
            ..Quote::default()
        };
        let scale = chart::Scale::of(&quote).expect("按昨收算得出刻度");
        let area = plot(600.0);
        let one = ["14:57".to_string()];
        let ticks = time_ticks(&one, probe, face, &scale, &area, 60);
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].1, "14:57");
        // 右对齐到绘图区右边缘，整个标签还在图里。
        assert!(ticks[0].0 >= area.area.left && ticks[0].0 < area.area.right);
        // 一个时间点都没有时什么都不画。
        assert!(time_ticks(&[], probe, face, &scale, &area, 60).is_empty());
        // 一整天的点：首尾必留，中间按 every 补，从左到右不回头（挤不下的不画）。
        let day: Vec<String> = (0..240)
            .map(|minute| format!("{:02}:{:02}", 9 + (30 + minute) / 60, (30 + minute) % 60))
            .collect();
        let many = time_ticks(&day, probe, face, &scale, &area, 60);
        assert!(many.len() >= 3);
        assert_eq!(many[0].1, "09:30");
        assert_eq!(many[many.len() - 1].1, "13:29");
        assert!(many.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    /// 「一屏就要这么多根」得真的说得上话，否则滚轮放大缩小是白按的；可它又不能
    /// 越过「一根至少 `MIN_STEP` 宽」那条线，不然蜡烛糊成一片还看不出来。
    #[test]
    fn zoomed_axis_honours_the_wanted_count() {
        let area = plot(300.0);
        // 要 40 根就给 40 根，而且是最近的 40 根。
        let close = Axis::zoomed(500, &area, 1.0, 40);
        assert_eq!(close.count, 40);
        assert_eq!(close.first + close.count, 500);
        // 要得比排得下的还多：按宽度截。
        let room = (300.0 / MIN_STEP) as usize;
        let far = Axis::zoomed(500, &area, 1.0, 500);
        assert_eq!(far.count, room);
        // 0 就是老样子——按宽度自动。
        assert_eq!(Axis::zoomed(500, &area, 1.0, 0).count, room);
        // 手上根数不够时要几根也只有这么多，而且至少留一根。
        assert_eq!(Axis::zoomed(7, &area, 1.0, 40).count, 7);
        assert_eq!(Axis::zoomed(0, &area, 1.0, 40).count, 1);
        // 放大之后每根更宽：滚轮的手感就是靠这个。
        assert!(close.body() > far.body());
    }

    /// 均线是滑动窗口算的，差一格就是整条线错位。凑不满周期的那几根必须没有值——
    /// 拿 0 顶上会从图的底边拉一条线上来。
    #[test]
    fn ma_only_starts_once_the_window_is_full() {
        let closes = [10.0, 11.0, 12.0, 13.0, 14.0];
        let candles: Vec<Candle> = closes
            .iter()
            .map(|close| candle(*close, *close, *close, *close))
            .collect();

        let three = ma_of(&candles, 3);
        assert_eq!(three.len(), candles.len());
        assert_eq!(three[0], None);
        assert_eq!(three[1], None);
        assert_eq!(three[2], Some(11.0));
        assert_eq!(three[3], Some(12.0));
        assert_eq!(three[4], Some(13.0));

        // 周期是 1 就是收盘价自己；周期比根数还长则一根都算不出来。
        assert_eq!(ma_of(&candles, 1)[0], Some(10.0));
        assert!(ma_of(&candles, 9).iter().all(Option::is_none));
        // 0 当 1 用，别除以零。
        assert_eq!(ma_of(&candles, 0)[4], Some(14.0));
        assert!(ma_of(&[], 5).is_empty());
    }

    /// 气泡：右边放不下就翻到竖线左边；翻过去也不许越过卡片左沿。一行都没有时
    /// 剩下的是个小空框，不该塌成一条线。
    #[test]
    fn tip_stays_on_the_card() {
        let Some(canvas) = Canvas::new(8, 8) else {
            return;
        };
        let probe = canvas.dc;
        let face = (std::ptr::null_mut(), 14);
        let faces = Faces {
            title: face,
            huge: face,
            body: face,
            small: face,
        };
        let rows = vec![("时间".to_string(), "2026-09-02 13:45".to_string(), 0)];
        let card = |right: f32| Rect {
            left: 0.0,
            top: 0.0,
            right,
            bottom: 120.0,
        };
        // 图够宽时：贴着右边的那一下翻到左边，整张卡片留在绘图区里。
        let wide = Plot::new(card(300.0), 40.0, 40.0, 0.0, 0.0);
        let x = wide.area.right - 1.0;
        let tip = tip_of(&wide, x, rows.clone(), probe, &faces, 10);
        assert!(tip.card.right <= wide.area.right);
        assert!(tip.card.left >= wide.card.left);
        // 图窄得放不下气泡时宁可露出右边，也不能盖掉左边的价格列。
        let narrow = Plot::new(card(120.0), 40.0, 40.0, 0.0, 0.0);
        let squeezed = tip_of(&narrow, narrow.area.right - 1.0, rows, probe, &faces, 10);
        assert!(
            squeezed.card.width() > narrow.area.width(),
            "这一屏放不下气泡"
        );
        assert!(squeezed.card.left >= narrow.card.left + 2.0);
        // 一行都没有时只剩内边距，但还是个框。
        let bare = tip_of(&wide, 150.0, Vec::new(), probe, &faces, 10);
        assert!(bare.card.width() > 0.0 && bare.card.height() > 0.0);
    }
}
