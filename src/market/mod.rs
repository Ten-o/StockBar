//! 行情数据源：数字归东方财富，图上那条线归腾讯。
//!
//! 早先这里还挂着腾讯和新浪当全套备胎，可它俩每一项都比东财少：不给小数位、不给
//! 振幅换手、报不出板块和国际指数，还得把 secid 翻译成 `sh600519` 才认。一条链上
//! 三种口径，出问题先要猜是谁的口径变了，划不来，所以详情、盘口、逐笔、搜索还是
//! 只认东财一家。
//!
//! 例外是分时和 K 线：东财那两台历史行情机（`push2his` / `push2`）时不时整段整段
//! 地掐连接，一坏就是好几分钟，那阵子图上什么都没有。这两段改成腾讯优先、东财兜底
//! （见 `MarketClient::klines` / `trend_series`），腾讯认不出来的标的仍旧走东财。
//!
//! 标的 id 统一用东财的 secid（`<市场编号>.<代码>`），配置文件里存的也是它。
//! 报文解析都是纯函数，带样本单测——线上字段随时会变，坏了要一眼看出是哪一列变了。

mod east;
pub mod session;
mod tencent;

use anyhow::{Context, Result, anyhow, bail};

use crate::config::WatchItem;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// 写在窗口底部的那一行数据源。详情里的数字全是东财的；图上那条线可能来自腾讯，
/// 底部这一行说的是数字那一片。
const SOURCE: &str = "东方财富";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trend {
    Up,
    Down,
    Flat,
}

impl Trend {
    pub fn glyph(self) -> &'static str {
        match self {
            Trend::Up => "▲",
            Trend::Down => "▼",
            Trend::Flat => "—",
        }
    }

    /// 按涨跌幅（或涨跌额）定方向。
    fn of(change: Option<f64>) -> Self {
        match change {
            Some(value) if value > 0.0 => Trend::Up,
            Some(value) if value < 0.0 => Trend::Down,
            _ => Trend::Flat,
        }
    }
}

/// 一行行情。
#[derive(Debug, Clone)]
pub struct Quote {
    pub secid: String,
    pub name: String,
    pub price: Option<f64>,
    pub change: Option<f64>,
    pub change_pct: Option<f64>,
    pub decimals: usize,
}

impl Quote {
    pub fn price_text(&self) -> String {
        text_of(self.price, self.decimals)
    }

    pub fn change_text(&self) -> String {
        match self.change {
            Some(change) => format!("{:+.*}", self.decimals, change),
            None => "--".to_string(),
        }
    }

    pub fn pct_text(&self) -> String {
        signed_percent_text(self.change_pct)
    }

    pub fn trend(&self) -> Trend {
        Trend::of(self.change_pct.or(self.change))
    }
}

/// 盘口的一档。
#[derive(Debug, Clone, Copy, Default)]
pub struct Level {
    pub price: Option<f64>,
    /// 委托量，单位「手」。
    pub volume: Option<f64>,
}

impl Level {
    fn filled(&self) -> bool {
        self.price.is_some_and(|price| price > 0.0)
    }
}

/// 五档盘口。`asks[0]` 是卖一，`bids[0]` 是买一；指数没有盘口，两边都是空的。
#[derive(Debug, Clone, Default)]
pub struct Book {
    pub asks: Vec<Level>,
    pub bids: Vec<Level>,
    /// 委比（%）。接口不给就按两边的委托量自己算。
    pub ratio: Option<f64>,
    /// 委差 = 买盘委托量 − 卖盘委托量，单位和 `Level::volume` 一样。
    /// 接口不给同样自己算。
    pub diff: Option<f64>,
}

/// 图上画哪一种周期。分时不走 K 线接口，但它和 K 线是同一个切换器上的选项，
/// 所以并在一个枚举里，界面只认这一个类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Period {
    /// 当日分时（走 `Detail::trend`，不请求 K 线接口）。
    #[default]
    Trend,
    Min5,
    Min60,
    Day,
    Week,
    Month,
}

impl Period {
    /// 切换器上的顺序。
    pub const ALL: [Period; 6] = [
        Period::Trend,
        Period::Day,
        Period::Week,
        Period::Month,
        Period::Min5,
        Period::Min60,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Period::Trend => "分时",
            Period::Min5 => "5 分钟",
            Period::Min60 => "60 分钟",
            Period::Day => "日 K",
            Period::Week => "周 K",
            Period::Month => "月 K",
        }
    }

    /// 配置文件里的写法。
    pub fn key(self) -> &'static str {
        match self {
            Period::Trend => "trend",
            Period::Min5 => "min5",
            Period::Min60 => "min60",
            Period::Day => "day",
            Period::Week => "week",
            Period::Month => "month",
        }
    }

    pub fn of_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|period| period.key() == key)
    }

    /// 东财的 `klt`。分时不用这个接口，所以是 `None`。
    fn klt(self) -> Option<&'static str> {
        match self {
            Period::Trend => None,
            Period::Min5 => Some("5"),
            Period::Min60 => Some("60"),
            Period::Day => Some("101"),
            Period::Week => Some("102"),
            Period::Month => Some("103"),
        }
    }

    /// 一次拉多少根。多拉一些，画多少由界面按可用宽度决定。
    fn limit(self) -> &'static str {
        match self {
            // 月线一根一个月，几百根就是几十年，没那么多历史也没人看。
            Period::Month => "180",
            _ => "320",
        }
    }

    /// 这一档的时间戳里有没有「时:分」。日 / 周 / 月只有日期。
    pub fn intraday(self) -> bool {
        matches!(self, Period::Trend | Period::Min5 | Period::Min60)
    }
}

/// 一根 K 线。
#[derive(Debug, Clone, PartialEq)]
pub struct Candle {
    /// `2026-09-02` 或 `2026-09-02 13:45`。
    pub time: String,
    pub open: f64,
    pub close: f64,
    pub high: f64,
    pub low: f64,
    /// 成交量，手。
    pub volume: f64,
    /// 成交额，元。
    pub turnover: f64,
    pub change_pct: f64,
}

/// 一段 K 线。`prev_close` 是第一根之前的收盘价，第一根的涨跌要靠它算。
#[derive(Debug, Clone, Default)]
pub struct Klines {
    pub secid: String,
    pub period: Period,
    pub candles: Vec<Candle>,
    pub prev_close: Option<f64>,
    pub decimals: usize,
}

impl Klines {
    /// 第 `index` 根的参考价（上一根的收盘）。用来判断这一根是涨是跌。
    pub fn base_of(&self, index: usize) -> Option<f64> {
        match index.checked_sub(1) {
            Some(previous) => self.candles.get(previous).map(|candle| candle.close),
            None => self.prev_close,
        }
    }
}

/// 一笔成交。主动买还是主动卖决定它在明细里是红是绿。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
    Even,
}

/// 逐笔成交明细里的一行。
#[derive(Debug, Clone)]
pub struct Trade {
    /// `09:30:03`。
    pub time: String,
    pub price: f64,
    /// 成交量，手。
    pub lots: f64,
    pub side: Side,
}

impl Book {
    pub fn is_empty(&self) -> bool {
        !self.asks.iter().chain(&self.bids).any(Level::filled)
    }

    /// 收尾：没档位的清干净，委比委差缺了就补上。
    fn settle(mut self) -> Self {
        if self.is_empty() {
            return Book::default();
        }
        let sum = |side: &[Level]| -> f64 {
            side.iter()
                .filter(|level| level.filled())
                .filter_map(|level| level.volume)
                .sum()
        };
        let (bid, ask) = (sum(&self.bids), sum(&self.asks));
        if self.diff.is_none() {
            self.diff = Some(bid - ask);
        }
        if self.ratio.is_none() && bid + ask > 0.0 {
            self.ratio = Some((bid - ask) / (bid + ask) * 100.0);
        }
        self
    }
}

/// 统计区的一组「标签 值」。
///
/// 界面把各组按顺序摊平画进同一张卡片里，所以组名不出现在画面上——它只是这边
/// 分类和排序的依据，认哪一组看它第一项的标签。
#[derive(Debug, Clone)]
pub struct StatGroup {
    pub items: Vec<(&'static str, String)>,
}

/// 行情详情，够画一个本地的分时页面 + 五档盘口。
#[derive(Debug, Clone, Default)]
pub struct Detail {
    pub secid: String,
    pub name: String,
    pub code: String,
    pub price: Option<f64>,
    pub change: Option<f64>,
    pub change_pct: Option<f64>,
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub prev_close: Option<f64>,
    /// 当日均价 = 成交额 / 成交量。指数和板块没有。
    pub average_price: Option<f64>,
    /// 涨停价。只有 A 股有涨跌停，别的市场是 `None`。
    pub limit_up: Option<f64>,
    /// 跌停价。
    pub limit_down: Option<f64>,
    /// 52 周最高。个股、指数、板块、港股、美股都有。
    pub year_high: Option<f64>,
    /// 52 周最低。
    pub year_low: Option<f64>,
    /// 成交量，手。
    pub volume: Option<f64>,
    /// 成交额，元。
    pub turnover: Option<f64>,
    /// 外盘（主动买），单位和 `volume` 一致。外盘 + 内盘 = 成交量。
    pub outer_volume: Option<f64>,
    /// 内盘（主动卖）。
    pub inner_volume: Option<f64>,
    pub amplitude: Option<f64>,
    pub turnover_rate: Option<f64>,
    /// 量比。
    pub volume_ratio: Option<f64>,
    /// 总市值，元。
    pub market_cap: Option<f64>,
    /// 流通市值，元。
    pub float_cap: Option<f64>,
    /// 市盈率（动）。指数没有，港股美股也没有——那两个市场只给静态和 TTM。
    pub pe: Option<f64>,
    /// 市盈率（静）。指数和板块没有。
    pub pe_static: Option<f64>,
    /// 市盈率（TTM）。
    pub pe_ttm: Option<f64>,
    /// 市净率。
    pub pb: Option<f64>,
    /// 每股净资产。
    pub net_asset: Option<f64>,
    /// 总股本，股。
    pub shares: Option<f64>,
    /// 流通股，股。换手率就是按它算的。
    pub float_shares: Option<f64>,
    /// 盘前价。只有美股有，A 股和港股这一组整个是 `None`。
    pub pre_market: Option<f64>,
    /// 盘前涨跌幅（%），基准是上一个正常交易时段的收盘价。
    pub pre_market_pct: Option<f64>,
    /// 盘前成交量。
    pub pre_market_volume: Option<f64>,
    /// 盘后价。
    pub post_market: Option<f64>,
    /// 盘后涨跌幅（%）。
    pub post_market_pct: Option<f64>,
    /// 盘后成交量。
    pub post_market_volume: Option<f64>,
    pub decimals: usize,
    /// 分时价格序列（一分钟一个点）。
    pub trend: Vec<f64>,
    /// 对应的均价序列，长度和 `trend` 一致。
    pub average: Vec<f64>,
    /// 每个分时点的时间，形如 `09:30`，长度和 `trend` 一致。
    pub times: Vec<String>,
    /// 每个分时点的成交量（手），长度和 `trend` 一致。竞价还没撮出成交那会儿
    /// 报文里没有这一列，那时是空的。
    pub volumes: Vec<f64>,
    pub book: Book,
    /// 最近的逐笔成交，早的在前、最新的在最后。
    pub trades: Vec<Trade>,
    /// 这份数据是谁给的，窗口底部会写出来。
    pub source: &'static str,
}

impl Detail {
    /// 让分时的最后一个点跟上最新价。
    ///
    /// 分时是一分钟一根，接口给的最后一根是「这一分钟到此为止」的收盘价，可它
    /// 比快照价慢半拍：每次刷新头部的价格都在动，线却要等下一根分钟线出来才往
    /// 前走一格，看着就是数字跳了、线没跟上。把最后一个点按最新价改写，相当于
    /// 自己补上这一分钟进行中的收盘价，和券商软件的画法是一回事。
    ///
    /// 只改价、不动 `times`：时间轴仍旧由接口说了算，免得凭空造出一个接口还没
    /// 给的分钟——真要补那一格，靠本机时钟猜分钟边界比慢半拍错得更难看。
    fn track_live_price(&mut self) {
        let Some(price) = self.price.filter(|price| price.is_finite() && *price > 0.0) else {
            return;
        };
        if let Some(last) = self.trend.last_mut() {
            *last = price;
        }
    }

    pub fn trend_direction(&self) -> Trend {
        Trend::of(self.change_pct.or(self.change))
    }

    pub fn price_text(&self) -> String {
        text_of(self.price, self.decimals)
    }

    pub fn change_text(&self) -> String {
        match self.change {
            Some(value) => format!("{:+.*}", self.decimals, value),
            None => "--".to_string(),
        }
    }

    pub fn pct_text(&self) -> String {
        signed_percent_text(self.change_pct)
    }

    /// 分类后的统计项，界面按块画成圆角卡片。
    ///
    /// 分组照券商终端的习惯来：价格一块、幅度一块、成交一块、估值一块。前四块
    /// 恒在——某只标的没有的那几行显示 `--`，位置留着，切标的时版面不会跳。
    /// 「盘前盘后」只有美股给得出数据，别的市场整块不出现。
    pub fn stat_groups(&self) -> Vec<StatGroup> {
        let price = |value: Option<f64>| text_of(value, self.decimals);
        let mut groups = vec![
            StatGroup {
                items: vec![
                    ("今开", price(self.open)),
                    ("最高", price(self.high)),
                    ("最低", price(self.low)),
                    ("昨收", price(self.prev_close)),
                    ("均价", price(self.average_price)),
                    ("涨停", price(self.limit_up)),
                    ("跌停", price(self.limit_down)),
                ],
            },
            StatGroup {
                items: vec![
                    ("振幅", percent_text(self.amplitude)),
                    ("换手", percent_text(self.turnover_rate)),
                    ("量比", plain_text(self.volume_ratio)),
                    ("52周高", price(self.year_high)),
                    ("52周低", price(self.year_low)),
                ],
            },
            StatGroup {
                items: vec![
                    ("成交量", volume_text(self.volume)),
                    ("成交额", money_text(self.turnover)),
                    ("内盘", volume_text(self.inner_volume)),
                    ("外盘", volume_text(self.outer_volume)),
                ],
            },
            StatGroup {
                items: vec![
                    ("总市值", money_text(self.market_cap)),
                    ("流通市值", money_text(self.float_cap)),
                    ("市盈动", plain_text(self.pe)),
                    ("市盈静", plain_text(self.pe_static)),
                    ("市盈TTM", plain_text(self.pe_ttm)),
                    ("市净", plain_text(self.pb)),
                    ("每股净资产", plain_text(self.net_asset)),
                    ("总股本", shares_text(self.shares)),
                    ("流通股", shares_text(self.float_shares)),
                ],
            },
        ];
        if self.pre_market.is_some() || self.post_market.is_some() {
            groups.push(StatGroup {
                items: vec![
                    ("盘前", price(self.pre_market)),
                    ("盘前涨跌", signed_percent_text(self.pre_market_pct)),
                    ("盘前量", volume_text(self.pre_market_volume)),
                    ("盘后", price(self.post_market)),
                    ("盘后涨跌", signed_percent_text(self.post_market_pct)),
                    ("盘后量", volume_text(self.post_market_volume)),
                ],
            });
        }
        groups
    }
}

/// 一天的分时序列。几个数组一样长，下标一一对应。
#[derive(Debug, Default)]
struct Series {
    price: Vec<f64>,
    average: Vec<f64>,
    times: Vec<String>,
    /// 每分钟成交量（手）。竞价段的报文里没有这一列。
    volume: Vec<f64>,
}

impl Series {
    /// 装进详情里。均价和量对不上长度就不要——画图那边按下标取，短一个就越界。
    ///
    /// 均价还要再过一道「像不像均价」，见 [`plausible_average`]。
    fn apply(self, detail: &mut Detail) {
        detail.average = if self.average.len() == self.price.len()
            && plausible_average(&self.price, &self.average)
        {
            self.average
        } else {
            Vec::new()
        };
        detail.volumes = if self.volume.len() == self.price.len() {
            self.volume
        } else {
            Vec::new()
        };
        detail.trend = self.price;
        detail.times = self.times;
    }
}

/// 这一列到底是不是均价。
///
/// 均价是成交量的加权平均价，按定义落在当天价格的高低之间，越不出去。指数偏偏越得
/// 出去：腾讯的分时只发累计量和累计额，指数那两个数是全市场成分股的，除出来是「市场
/// 上一股平均多少钱」——2026-09-03 的上证指数是 16.37，而点位在 3941 上下。
///
/// 这么一列照收的话，纵轴要同时装下 16 和 3941（`chart::Scale::of` 按离昨收最远的
/// 那个值定跨度），整天的行情会被压成贴着昨收的一道直线：那天实际画出来的是 ±111%。
/// 一条画不出的均线远不如一张废掉的图值钱，所以宁可整列丢掉。
///
/// 余量放得比较宽：分时是分钟收盘价，日内真正的高低点可能落在任何一个收盘价之外，
/// 卡太死会把好数据判掉。口径不对的那种差着两个数量级，宽一点也照样拦得住。
fn plausible_average(price: &[f64], average: &[f64]) -> bool {
    let (Some(low), Some(high)) = (
        price.iter().copied().reduce(f64::min),
        price.iter().copied().reduce(f64::max),
    ) else {
        return false;
    };
    // 一天几乎没动时高低差接近 0，那时按价位本身给余量，不然一分钱的进位都能把
    // 整列判掉。
    let slack = (high - low).max(high.abs() * 0.02);
    average
        .iter()
        .all(|value| value.is_finite() && *value >= low - slack && *value <= high + slack)
}

fn text_of(value: Option<f64>, decimals: usize) -> String {
    match value {
        Some(value) => format!("{:.*}", decimals, value),
        None => "--".to_string(),
    }
}

/// 振幅、换手这类恒非负的百分比。
fn percent_text(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}%"),
        None => "--".to_string(),
    }
}

/// 涨跌幅这类要看得出方向的百分比，带正负号。
fn signed_percent_text(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:+.2}%"),
        None => "--".to_string(),
    }
}

/// 量比、市盈率这种没有单位的倍数。负的市盈率（亏损）照实显示。
fn plain_text(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}"),
        None => "--".to_string(),
    }
}

/// 股本按「股」进来，按亿股 / 万股显示。
fn shares_text(value: Option<f64>) -> String {
    match value {
        Some(value) if value >= 1e8 => format!("{:.2}亿股", value / 1e8),
        Some(value) if value >= 1e4 => format!("{:.2}万股", value / 1e4),
        Some(value) => format!("{value:.0}股"),
        None => "--".to_string(),
    }
}

/// 成交量按「手」算，过万按万手、过亿按亿手。
fn volume_text(value: Option<f64>) -> String {
    match value {
        Some(value) if value >= 1e8 => format!("{:.2}亿手", value / 1e8),
        Some(value) if value >= 1e4 => format!("{:.2}万手", value / 1e4),
        Some(value) => format!("{value:.0}手"),
        None => "--".to_string(),
    }
}

/// 成交额、市值这类金额，过万按万、过亿按亿。
fn money_text(value: Option<f64>) -> String {
    match value {
        Some(value) if value >= 1e12 => format!("{:.2}万亿", value / 1e12),
        Some(value) if value >= 1e8 => format!("{:.2}亿", value / 1e8),
        Some(value) if value >= 1e4 => format!("{:.2}万", value / 1e4),
        Some(value) => format!("{value:.0}"),
        None => "--".to_string(),
    }
}
/// 委托量按「手」显示，盘口那一列宽度有限，过万就缩写。
pub fn lots_text(value: Option<f64>) -> String {
    match value {
        Some(value) if value >= 1e8 => format!("{:.1}亿", value / 1e8),
        Some(value) if value >= 1e4 => format!("{:.1}万", value / 1e4),
        Some(value) => format!("{value:.0}"),
        None => "--".to_string(),
    }
}

/// 报文里的一个数字。停牌、未开盘、这个市场没这一项时东财写的是 `-` 或者空串，
/// 一并算「没有」；`0` 同样算没有——五档、委比这些列在没有盘口的标的上就是 0，
/// 当成真值会在界面上摆出一堆看着像真的假数字。
fn number(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() || text == "-" {
        return None;
    }
    let value = text.parse::<f64>().ok()?;
    (value.is_finite() && value != 0.0).then_some(value)
}

/// 发请求，连接层出错就换一条连接重来一次。
///
/// 行情接口全是 GET，重发是安全的。东财会悄悄掐掉空闲连接，池子里那条再拿来
/// 用就撞上 rustls 的 `peer closed connection without sending TLS close_notify`
/// ——这类错误重来一次基本都好，不该让整只标的的详情直接失败。
trait Resend {
    fn send_retrying(
        self,
    ) -> impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>> + Send;
}

impl Resend for reqwest::RequestBuilder {
    async fn send_retrying(self) -> Result<reqwest::Response, reqwest::Error> {
        let again = self.try_clone();
        match (self.send().await, again) {
            (Err(err), Some(again)) if worth_retry(&err) => again.send().await,
            (result, _) => result,
        }
    }
}

/// 只重试连接层的错误：请求根本没发出去 / 连接中途断了 / 超时。
/// 服务端已经开始回内容（4xx、5xx、解析失败）就别再打扰它了。
fn worth_retry(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_request() || err.is_timeout()
}

/// `1.600519` -> `("1", "600519")`。
fn split_secid(secid: &str) -> Option<(&str, &str)> {
    let (market, code) = secid.split_once('.')?;
    (!market.is_empty() && !code.is_empty()).then_some((market, code))
}

/// 克隆很便宜：`reqwest::Client` 内部是 `Arc`，共用连接池。
#[derive(Clone)]
pub struct MarketClient {
    http: reqwest::Client,
}

/// 环境变量里已经写了代理时交给 reqwest 自己处理；否则看看 Windows 的
/// 「系统代理」有没有打开——Clash 这类工具打开系统代理时只写注册表，而
/// reqwest 这边关掉了默认特性，不会自己去读。
fn configured_proxy() -> Option<String> {
    const VARS: [&str; 6] = [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    if VARS.iter().any(|name| std::env::var_os(name).is_some()) {
        return None;
    }
    system_proxy()
}

/// 解析注册表里的 `ProxyServer`：可能是 `host:port`，也可能是
/// `http=host:port;https=host:port;ftp=...` 这种按协议列出的写法。
fn parse_proxy_server(raw: &str) -> Option<String> {
    let mut http = None;
    let mut https = None;
    let mut plain = None;
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('=') {
            Some((scheme, value)) if scheme.trim().eq_ignore_ascii_case("http") => {
                http = Some(value.trim().to_string());
            }
            Some((scheme, value)) if scheme.trim().eq_ignore_ascii_case("https") => {
                https = Some(value.trim().to_string());
            }
            Some(_) => {}
            None => plain = Some(part.to_string()),
        }
    }
    let host = http.or(https).or(plain)?;
    if host.is_empty() {
        return None;
    }
    Some(if host.contains("://") {
        host
    } else {
        format!("http://{host}")
    })
}

#[cfg(windows)]
fn system_proxy() -> Option<String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read(key: &[u16], name: &str, kind: u32, buffer: &mut [u8]) -> Option<u32> {
        let name = wide(name);
        let mut size = buffer.len() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                kind,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        (status == ERROR_SUCCESS).then_some(size)
    }

    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut flag = [0u8; 4];
    let enabled = read(&key, "ProxyEnable", RRF_RT_REG_DWORD, &mut flag)
        .is_some_and(|size| size >= 4 && u32::from_ne_bytes(flag) != 0);

    let mut buffer = vec![0u8; 1024];
    let bytes = read(&key, "ProxyServer", RRF_RT_REG_SZ, &mut buffer)?;
    let units: Vec<u16> = buffer[..bytes as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_ne_bytes(*pair))
        .collect();
    let raw = String::from_utf16_lossy(&units);
    let proxy = parse_proxy_server(raw.trim_matches(char::from(0)))?;
    if enabled || local_proxy_alive(&proxy) {
        Some(proxy)
    } else {
        None
    }
}

/// 系统代理开关关着，但 `ProxyServer` 里往往还留着上一次的本地代理地址
/// （Clash 这类工具关闭系统代理时不会清掉它）。指向本机而且端口确实在听的
/// 话，就说明那个代理正跑着，直接用上比直连被东财掐死强。
#[cfg(windows)]
fn local_proxy_alive(proxy: &str) -> bool {
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let Some(host) = proxy.strip_prefix("http://") else {
        return false;
    };
    let host = host.split('/').next().unwrap_or(host);
    let name = host.rsplit_once(':').map(|(name, _)| name).unwrap_or(host);
    if !matches!(name, "127.0.0.1" | "localhost" | "[::1]") {
        return false;
    }
    let Some(addr) = host
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
    else {
        return false;
    };
    let addr: SocketAddr = addr;
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

#[cfg(not(windows))]
fn system_proxy() -> Option<String> {
    None
}

impl MarketClient {
    pub fn new() -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            // 只说 HTTP/1.1，这一行是 K 线一直拿不到的解药。
            //
            // `push2his` / `push2` 在 ALPN 里是会答应 `h2` 的，可它俩的 HTTP/2 一说
            // 就崩：请求发出去之后连接直接被掐，rustls 报 `peer closed connection
            // without sending TLS close_notify`。同一时刻同一台机器上，只会 HTTP/1.1
            // 的 curl 和浏览器（抓包里也是 HTTP/1.1）都拿得到 320 根。
            //
            // 别的接口一直好着是因为它们走 `push2delay`——那台根本不做 ALPN 协商
            // （curl 报 `server did not agree on a protocol`），于是自动落回 1.1，
            // 正好躲过了这个坑。所以「只有 K 线坏」不是 K 线接口的毛病，是那两台
            // 的 h2 的毛病。
            .http1_only()
            .timeout(std::time::Duration::from_secs(8))
            .connect_timeout(std::time::Duration::from_secs(5))
            // 连接留太久会被对端先掐掉，再拿来用就是一次必败的请求。
            .pool_idle_timeout(std::time::Duration::from_secs(20));
        if let Some(proxy) = configured_proxy() {
            match reqwest::Proxy::all(&proxy) {
                Ok(proxy) => builder = builder.proxy(proxy),
                Err(err) => tracing::warn!("忽略无法解析的代理 {proxy}: {err}"),
            }
        }
        let http = builder.build().context("构建 HTTP 客户端失败")?;
        Ok(Self { http })
    }

    /// 数据是谁给的，写在窗口底部。
    pub fn source_label(&self) -> String {
        SOURCE.to_string()
    }

    /// 底层的 HTTP 客户端。只给联网的测试用：直接问某一家，绕开上面挑数据源那一层。
    #[cfg(test)]
    fn raw(&self) -> &reqwest::Client {
        &self.http
    }
}

impl MarketClient {
    /// 一次请求批量取多只标的。接口不保证返回顺序，也会静默丢弃不认识的
    /// secid，所以调用方要按自己的列表去 map 结果。
    pub async fn quotes(&self, secids: &[String]) -> Result<Vec<Quote>> {
        if secids.is_empty() {
            return Ok(Vec::new());
        }
        let list = east::quotes(&self.http, secids).await?;
        if list.is_empty() {
            bail!("{SOURCE}没有返回行情");
        }
        Ok(list)
    }

    /// 一只标的的详情 + 当日分时 + 五档盘口。
    ///
    /// 分时和详情一起发，不串起来等：分时优先问腾讯（东财那台时不时把连接整段掐
    /// 掉），它不认这只标的或者没给就退回东财。两边都没给也只是图上少一条线，
    /// 数字那一片照旧。
    pub async fn detail(&self, secid: &str) -> Result<Detail> {
        let (detail, series) =
            tokio::join!(east::detail(&self.http, secid), self.trend_series(secid),);
        let mut detail = detail?;
        match series {
            Ok(series) => series.apply(&mut detail),
            Err(err) => tracing::warn!("分时数据拉取失败：{err:#}"),
        }
        // 分时是分钟线，末端比快照价慢半拍，收尾时对齐一下。
        detail.track_live_price();
        Ok(detail)
    }

    /// 当日分时：腾讯优先，理由和 [`Self::klines`] 一样。
    async fn trend_series(&self, secid: &str) -> Result<Series> {
        if tencent::covers(secid, Period::Trend) {
            match tencent::trends(&self.http, secid).await {
                Ok(series) => return Ok(series),
                Err(err) => tracing::warn!("腾讯分时不行，改问东财：{err:#}"),
            }
        }
        east::trends(&self.http, secid).await
    }

    /// 一只标的的一段 K 线。分时不该走到这里，它在 `Detail` 里。
    ///
    /// 腾讯优先，东财兜底。东财那两台历史行情机（`push2his` / `push2`）一坏就是好
    /// 几分钟，而且坏法是把连接整段掐掉（`peer closed connection without sending
    /// TLS close_notify`），每次刷新都要先白赔一个超时；腾讯这条一直稳。腾讯给不了
    /// 的（板块、日经、韩国，还有港股美股的分钟线）直接走东财。
    pub async fn klines(&self, secid: &str, period: Period) -> Result<Klines> {
        if period == Period::Trend {
            bail!("分时不走 K 线接口");
        }
        if !tencent::covers(secid, period) {
            return east::klines(&self.http, secid, period).await;
        }
        match tencent::klines(&self.http, secid, period).await {
            Ok(klines) => Ok(klines),
            Err(err) => {
                tracing::warn!("腾讯 K 线不行，改问东财：{err:#}");
                east::klines(&self.http, secid, period)
                    .await
                    .with_context(|| format!("腾讯也不行：{err:#}"))
            }
        }
    }

    /// 按关键字（代码或中文名）搜索标的。搜不到不算错，让界面显示「没有结果」。
    pub async fn search(&self, keyword: &str) -> Result<Vec<WatchItem>> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(Vec::new());
        }
        east::search(&self.http, keyword).await
    }

    /// 把任意用户输入解析成一个确定存在的标的。
    ///
    /// 先当代码解析并用行情接口验证；验证不过（比如裸 `000300` 会被推断成
    /// 不存在的 `0.000300`）就退回搜索。
    pub async fn resolve(&self, input: &str) -> Result<WatchItem> {
        let input = input.trim();
        if input.is_empty() {
            bail!("输入为空");
        }
        if input.chars().count() > 32 {
            bail!("输入过长，请只粘贴代码或名称");
        }

        if let Some(secid) = normalize_secid(input) {
            // 这里的失败无所谓，后面还有搜索兜底。
            if let Ok(list) = self.quotes(&[secid]).await
                && let Some(quote) = list.into_iter().next()
            {
                return Ok(WatchItem {
                    name: quote.name,
                    secid: quote.secid,
                    group: String::new(),
                });
            }
        }

        self.search(input)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("未找到「{input}」"))
    }
}

/// 把用户输入的各种写法规范化成 secid。识别不了返回 `None`。
pub fn normalize_secid(input: &str) -> Option<String> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }

    if let Some((head, tail)) = raw.split_once('.') {
        // 600519.SH / 000001.SZ / 600519.SS
        //
        // 必须先判后缀形式：它比下面的 <市场>.<代码> 更具体，否则 "600519.SH"
        // 会被误当成「市场 600519、代码 SH」。真实代码至少 4 位，借此排除
        // "1.SH" 这类歧义输入。
        if head.len() >= 4
            && is_code_like(head)
            && let Some(market) = market_of_suffix(tail)
        {
            return Some(format!("{market}.{}", head.to_ascii_uppercase()));
        }
        // 1.600519 / 100.HSI —— 市场编号目前都不超过 3 位。
        if head.len() <= 3 && is_all_digits(head) && is_code_like(tail) {
            return Some(format!("{head}.{}", tail.to_ascii_uppercase()));
        }
        return None;
    }

    // sh600519 / SZ000001 / bj430047
    let lower = raw.to_ascii_lowercase();
    for (prefix, market) in [("sh", "1"), ("ss", "1"), ("sz", "0"), ("bj", "0")] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && is_code_like(rest)
        {
            return Some(format!("{market}.{}", rest.to_ascii_uppercase()));
        }
    }

    // 裸 6 位数字，按首位推断交易所。
    if raw.len() == 6 && is_all_digits(raw) {
        let market = match raw.as_bytes()[0] {
            b'6' | b'5' | b'9' => "1",
            b'0' | b'1' | b'2' | b'3' | b'4' | b'8' => "0",
            _ => return None,
        };
        return Some(format!("{market}.{raw}"));
    }

    None
}

fn is_all_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

fn is_code_like(text: &str) -> bool {
    !text.is_empty() && text.len() <= 12 && text.chars().all(|c| c.is_ascii_alphanumeric())
}

fn market_of_suffix(suffix: &str) -> Option<&'static str> {
    match suffix.to_ascii_lowercase().as_str() {
        "sh" | "ss" => Some("1"),
        "sz" | "bj" => Some("0"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ProxyServer` 的两种写法都要能解析成 reqwest 的代理地址。
    #[test]
    fn parses_system_proxy_server() {
        assert_eq!(
            parse_proxy_server("127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            parse_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            parse_proxy_server("ftp=127.0.0.1:21;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(parse_proxy_server("  "), None);
        assert_eq!(parse_proxy_server("ftp=127.0.0.1:21"), None);
    }

    #[test]
    fn normalizes_common_inputs() {
        assert_eq!(normalize_secid("600519").as_deref(), Some("1.600519"));
        assert_eq!(normalize_secid("300750").as_deref(), Some("0.300750"));
        assert_eq!(normalize_secid("899050").as_deref(), Some("0.899050"));
        assert_eq!(normalize_secid("sh000001").as_deref(), Some("1.000001"));
        assert_eq!(normalize_secid("SZ399001").as_deref(), Some("0.399001"));
        assert_eq!(normalize_secid("600519.SH").as_deref(), Some("1.600519"));
        assert_eq!(normalize_secid("100.hsi").as_deref(), Some("100.HSI"));
        assert_eq!(normalize_secid("1.600519").as_deref(), Some("1.600519"));
        assert_eq!(normalize_secid("116.03750").as_deref(), Some("116.03750"));
        assert_eq!(normalize_secid("  sz300750  ").as_deref(), Some("0.300750"));
    }

    /// `600519.SH` 两条分支都能匹配，必须解析成沪市个股而不是「市场 600519」。
    #[test]
    fn suffix_form_wins_over_market_prefix_form() {
        assert_eq!(normalize_secid("600519.SH").as_deref(), Some("1.600519"));
        assert_eq!(normalize_secid("000001.sz").as_deref(), Some("0.000001"));
        // 反过来，点号后面不是市场后缀时才按 <市场>.<代码> 解释。
        assert_eq!(normalize_secid("0.000001").as_deref(), Some("0.000001"));
        assert_eq!(normalize_secid("124.HSTECH").as_deref(), Some("124.HSTECH"));
    }

    #[test]
    fn rejects_free_text() {
        assert!(normalize_secid("贵州茅台").is_none());
        assert!(normalize_secid("").is_none());
        assert!(normalize_secid("12345").is_none());
    }

    #[test]
    fn reads_numbers() {
        assert_eq!(number(" 1297.40 "), Some(1297.40));
        // 东财这几种写法都是「没有这一项」。
        assert_eq!(number("-"), None);
        assert_eq!(number(""), None);
        assert_eq!(number("0.000"), None);
    }

    /// 分组和组里的行都不许是空的——界面按项数给卡片留高度，空组就是一片留白。
    /// 另外没行情时每一格都要是 `--`，不能拿 0 顶上。
    #[test]
    fn stat_groups_are_never_empty_and_default_to_dashes() {
        let blank = Detail::default();
        let groups = blank.stat_groups();
        assert!(!groups.is_empty());
        for (slot, group) in groups.iter().enumerate() {
            assert!(!group.items.is_empty(), "第 {slot} 组是空的");
            for (label, value) in &group.items {
                assert!(!label.is_empty(), "第 {slot} 组有个没名字的项");
                assert_eq!(value, "--", "第 {slot} 组 / {label}");
            }
        }
        // 前四组恒在，顺序就是画出来的顺序；「盘前盘后」只有美股才长出来。
        let heads: Vec<&str> = groups.iter().map(|group| group.items[0].0).collect();
        assert_eq!(heads, ["今开", "振幅", "成交量", "总市值"]);
    }

    /// 盘前盘后只有美股给得出来，别的市场那一块整个不该出现。
    #[test]
    fn pre_and_post_market_group_only_shows_up_with_data() {
        let us = Detail {
            decimals: 2,
            pre_market: Some(324.66),
            pre_market_pct: Some(-0.14),
            pre_market_volume: Some(46139.0),
            post_market: Some(325.15),
            post_market_pct: Some(0.01),
            post_market_volume: Some(9386357.0),
            ..Detail::default()
        };
        let group = us
            .stat_groups()
            .into_iter()
            .find(|group| group.items[0].0 == "盘前")
            .expect("美股应当有盘前盘后一组");
        assert_eq!(group.items[0], ("盘前", "324.66".to_string()));
        // 涨跌幅要带正负号，不然看不出方向。
        assert_eq!(group.items[1], ("盘前涨跌", "-0.14%".to_string()));
        assert_eq!(group.items[4], ("盘后涨跌", "+0.01%".to_string()));
        assert_eq!(group.items[5], ("盘后量", "938.64万手".to_string()));
    }

    /// 涨跌停只有 A 股有，港股美股那两列是 52 周高低，读成涨跌停就是假数据。
    /// 解析时已经按市场挑过，这里盯住「没有就显示 `--`」这一头。
    #[test]
    fn missing_limits_render_as_dashes() {
        let hk = Detail {
            decimals: 2,
            year_high: Some(677.7),
            year_low: Some(411.0),
            ..Detail::default()
        };
        let price = hk.stat_groups().into_iter().next().expect("价格那一组恒在");
        assert_eq!(price.items[5], ("涨停", "--".to_string()));
        assert_eq!(price.items[6], ("跌停", "--".to_string()));
    }

    #[test]
    fn book_computes_ratio_and_folds_empty() {
        let level = |price: f64, volume: f64| Level {
            price: Some(price),
            volume: Some(volume),
        };
        let book = Book {
            asks: vec![level(10.1, 100.0)],
            bids: vec![level(10.0, 300.0)],
            ratio: None,
            diff: None,
        }
        .settle();
        // 买 300、卖 100 -> 委比 +50%、委差 +200。
        assert_eq!(book.ratio, Some(50.0));
        assert_eq!(book.diff, Some(200.0));
        assert!(!book.is_empty());

        // 指数那种全空的盘口要折成「没有」。
        let empty = Book {
            asks: vec![Level::default(); 5],
            bids: vec![Level::default(); 5],
            // 指数的这两列回的是 0 而不是 `-`，一起折掉，不然界面上会摆出
            // 「委比 0.00%」这种看着像真的假数字。
            ratio: Some(0.0),
            diff: Some(0.0),
        }
        .settle();
        assert!(empty.is_empty());
        assert!(empty.asks.is_empty() && empty.ratio.is_none() && empty.diff.is_none());
    }

    #[test]
    fn last_trend_point_follows_the_live_price() {
        let mut detail = Detail {
            price: Some(10.5),
            trend: vec![10.0, 10.2],
            average: vec![10.0, 10.1],
            times: vec!["09:30".into(), "09:31".into()],
            ..Detail::default()
        };
        detail.track_live_price();
        // 只动最后一格，前面的分钟线是定了的。
        assert_eq!(detail.trend, vec![10.0, 10.5]);
        // 时间轴归接口管，不能凭空长出一分钟。
        assert_eq!(detail.times, vec!["09:30", "09:31"]);
        // 均价另算，别拿最新价冒充。
        assert_eq!(detail.average, vec![10.0, 10.1]);
    }

    /// 均价和量的长度和价格对不上就整列丢掉：画图那边按下标取，短一个就越界。
    #[test]
    fn series_drops_columns_that_do_not_line_up() {
        let mut detail = Detail::default();
        Series {
            price: vec![10.0, 10.2],
            average: vec![10.0, 10.1],
            times: vec!["09:30".into(), "09:31".into()],
            volume: vec![100.0],
        }
        .apply(&mut detail);
        assert_eq!(detail.trend.len(), 2);
        assert_eq!(detail.average.len(), 2);
        // 量的长度对不上，整列丢掉，量柱就不画。
        assert!(detail.volumes.is_empty());
    }

    /// 指数的「均价」不是均价，整列必须丢掉。
    ///
    /// 数字取的是 2026-09-03 收盘的上证指数：腾讯的分时给了 8198.82 亿的累计额和
    /// 4.97 亿手的累计量，除出来 16.37——那是全市场一股平均多少钱，不是点位。留着
    /// 它纵轴要连 16 一起装，3941 上下那点波动就被压平了。
    #[test]
    fn index_style_average_is_dropped() {
        let mut detail = Detail::default();
        Series {
            price: vec![3952.79, 3967.91, 3930.51, 3942.09],
            average: vec![16.37, 16.41, 16.39, 16.40],
            times: vec![
                "09:30".into(),
                "10:30".into(),
                "13:30".into(),
                "15:00".into(),
            ],
            volume: vec![100.0, 200.0, 300.0, 400.0],
        }
        .apply(&mut detail);
        assert_eq!(detail.trend.len(), 4);
        assert!(detail.average.is_empty(), "指数的均价列应当整列丢掉");
        // 只判均价那一列，价格和量照旧。
        assert_eq!(detail.volumes.len(), 4);

        // 个股的均价在当天高低之间，照收。
        let mut stock = Detail::default();
        Series {
            price: vec![50.35, 51.70, 49.39, 50.62],
            average: vec![50.35, 50.88, 50.41, 50.58],
            times: vec![
                "09:30".into(),
                "10:30".into(),
                "13:30".into(),
                "15:00".into(),
            ],
            volume: vec![100.0, 200.0, 300.0, 400.0],
        }
        .apply(&mut stock);
        assert_eq!(stock.average.len(), 4);

        // 分时是分钟收盘价，日内真实的高低点可能落在收盘价之外，差一点点的不能判掉。
        assert!(plausible_average(&[10.0, 10.2], &[9.99, 10.21]));
        // 差两个数量级的照样拦住。
        assert!(!plausible_average(&[3941.0, 3942.0], &[16.4, 16.4]));
    }

    /// 周期的键是配置文件里存的东西，和 `of_key` 必须对得上；分时不该有 `klt`
    /// ——它走详情里的分时序列，不请求 K 线接口。
    #[test]
    fn period_keys_round_trip() {
        for period in Period::ALL {
            assert_eq!(Period::of_key(period.key()), Some(period));
            assert!(!period.label().is_empty());
            assert_eq!(period == Period::Trend, period.klt().is_none());
        }
        assert_eq!(Period::of_key("季K"), None);
        assert_eq!(Period::default(), Period::Trend);
        // 只有分时和分钟线的时间戳带「时:分」，横轴标签按这个分岔。
        for period in [Period::Trend, Period::Min5, Period::Min60] {
            assert!(period.intraday(), "{}", period.label());
        }
        for period in [Period::Day, Period::Week, Period::Month] {
            assert!(!period.intraday(), "{}", period.label());
        }
    }

    /// 真跑一遍挑数据源那一层：详情（含分时）+ K 线的每一档，A 股和美股各来一只。
    ///
    /// 默认不跑（`#[ignore]`），要网络。腾讯和东财各自的体检在两边的模块里，这条盯
    /// 的是接缝：该走腾讯的走了腾讯，腾讯给不了的（美股 K 线）自己退回东财。
    /// 跑 `cargo test -- --ignored live_chart_sources --nocapture`。
    #[tokio::test]
    #[ignore = "要联网"]
    async fn live_chart_sources() {
        let client = MarketClient::new().expect("HTTP 客户端");
        for secid in ["0.000636", "105.AAPL"] {
            let detail = client.detail(secid).await.expect("详情");
            println!(
                "{secid} {}：分时 {} 个点（均价 {} 个、量 {} 个），逐笔 {} 笔，盘口{}",
                detail.name,
                detail.trend.len(),
                detail.average.len(),
                detail.volumes.len(),
                detail.trades.len(),
                if detail.book.is_empty() { "空" } else { "有" },
            );
            assert!(!detail.trend.is_empty(), "{secid} 一个分时点都没拿到");
            for period in Period::ALL.into_iter().filter(|p| *p != Period::Trend) {
                let picked = if tencent::covers(secid, period) {
                    "腾讯优先"
                } else {
                    "只走东财"
                };
                match client.klines(secid, period).await {
                    Ok(klines) => println!(
                        "  {}：{} 根，{} → {}（{picked}）",
                        period.label(),
                        klines.candles.len(),
                        klines.candles.first().map_or("", |candle| &candle.time),
                        klines.candles.last().map_or("", |candle| &candle.time),
                    ),
                    // 只能走东财的那几档（美股 K 线）会跟着东财一起抽风——它一被掐
                    // 就是整段时间谁都连不上，那不是这条测试要盯的东西，报一声就算。
                    // 该走腾讯的那几档要是失败了，那才是真出事，必须红。
                    Err(err) => {
                        assert!(
                            !tencent::covers(secid, period),
                            "{} 拉取失败：{err:#}",
                            period.label()
                        );
                        println!("  {}（{picked}）：{err:#}", period.label());
                    }
                }
            }
        }
    }

    #[test]
    fn live_price_never_invents_a_point() {
        // 竞价还没撮出成交时一个分时点都没有，不能凭最新价造出一根线。
        let mut empty = Detail {
            price: Some(10.5),
            ..Detail::default()
        };
        empty.track_live_price();
        assert!(empty.trend.is_empty());

        // 停牌那种拿不到价的，保持接口给的分时不动。
        let mut halted = Detail {
            price: None,
            trend: vec![10.0],
            ..Detail::default()
        };
        halted.track_live_price();
        assert_eq!(halted.trend, vec![10.0]);
    }
}
