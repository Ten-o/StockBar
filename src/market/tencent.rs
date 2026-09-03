//! 腾讯，图上那条线（分时和 K 线）都从这里来。
//!
//! 东财那两台历史行情机（`push2his` / `push2`）时不时整段整段地掐连接（rustls 报
//! `peer closed connection without sending TLS close_notify`），一坏就是好几分钟，
//! 那阵子界面只能干等着「正在获取 K 线…」。别的接口走 `push2delay`、一直好着，所以
//! 数字那一片仍旧归东财——它的字段比谁都全——只把画线要的两段挪到腾讯这边来：
//! 腾讯这条一直稳，东财留着当备胎，见 [`super::MarketClient::klines`]。
//!
//! K 线：日 / 周 / 月走前复权的 `fqkline`，5 / 60 分钟走 `mkline`。报文的列序和东财
//! 一样是「开收高低」——照直觉按「开高低收」读会把每根蜡烛都画反，所以 `candle_of`
//! 那儿钉了测试。腾讯不给每根的涨跌幅，逐根拿上一根的收盘算。
//!
//! 分时：按市场分了三个路径，量和额都是**累计**值，得逐行相减，均价也要自己算。
//!
//! 只认能换出 `sh600519` 那类写法的标的：A 股（含北交所）、港股、美股，以及
//! `INDEXES` 里那几个国际指数。板块（`90.BK…`）、日经、韩国腾讯没有，那些直接走
//! 东财。

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use super::{Candle, Klines, Period, Resend, Series, split_secid};

/// 日 / 周 / 月：前复权。
const KLINE_URL: &str = "https://web.ifzq.gtimg.cn/appstock/app/fqkline/get";
/// 分钟线走另一个地址，而且没有复权一说。
const MINUTE_URL: &str = "https://ifzq.gtimg.cn/appstock/app/kline/mkline";
const REFERER: &str = "https://gu.qq.com/";

/// 东财的国际指数代码换成腾讯的写法。日经、韩国腾讯没有，不在表里。
const INDEXES: [(&str, &str); 5] = [
    ("DJIA", "usDJI"),
    ("SPX", "usINX"),
    ("NDX", "usIXIC"),
    ("HSI", "hkHSI"),
    ("HSCEI", "hkHSCEI"),
];

/// 分时接口按市场分了三条路径（K 线不分），量的单位也随市场变。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Venue {
    Cn,
    Hk,
    Us,
}

impl Venue {
    /// 当日分时的地址。路径里的大小写照抄浏览器，写错了它回
    /// `Can't load controller:XxxController`。
    fn trend_url(self) -> &'static str {
        match self {
            Venue::Cn => "https://web.ifzq.gtimg.cn/appstock/app/minute/query",
            Venue::Hk => "https://web.ifzq.gtimg.cn/appstock/app/hkMinute/query",
            Venue::Us => "https://web.ifzq.gtimg.cn/appstock/app/usMinute/query",
        }
    }

    /// 一「手」几股：分时的成交量 A 股按手发、港股美股按股发（和东财各市场的口径
    /// 一致，所以量本身照抄不动），可累计额都是元，算均价得先换成股数。
    fn lot(self) -> f64 {
        match self {
            Venue::Cn => 100.0,
            Venue::Hk | Venue::Us => 1.0,
        }
    }
}

/// 看前缀认市场。`ticker_of` 造出来的写法只有这三种开头。
fn venue_of(ticker: &str) -> Venue {
    match &ticker[..2.min(ticker.len())] {
        "hk" => Venue::Hk,
        "us" => Venue::Us,
        _ => Venue::Cn,
    }
}

/// secid -> 腾讯的写法。换不出来的返回 `None`，那种标的只能等东财。
fn ticker_of(secid: &str) -> Option<String> {
    let (market, code) = split_secid(secid)?;
    let lower = code.to_ascii_lowercase();
    match market {
        "1" => Some(format!("sh{lower}")),
        // 北交所在东财也归 0，但腾讯要写 bj。
        "0" if lower.starts_with('4') || lower.starts_with('8') => Some(format!("bj{lower}")),
        "0" => Some(format!("sz{lower}")),
        // 港股代码统一补到 5 位。
        "116" | "128" => Some(format!("hk{lower:0>5}")),
        // 105 / 106 / 107 = 纳斯达克 / 纽交所 / 美交所。
        "105" | "106" | "107" => Some(format!("us{}", code.to_ascii_uppercase())),
        "100" => INDEXES
            .iter()
            .find(|(east, _)| east.eq_ignore_ascii_case(code))
            .map(|(_, ticker)| (*ticker).to_string()),
        _ => None,
    }
}

/// 这只标的的这一档腾讯给不给。给不了就别拿它当首选，省得白赔一次请求，也免得把
/// 「不支持」报成失败原因。
pub fn covers(secid: &str, period: Period) -> bool {
    let Some(ticker) = ticker_of(secid) else {
        return false;
    };
    match venue_of(&ticker) {
        Venue::Cn => true,
        // 港股的分钟线腾讯没有：`mkline` 换成 hk 前缀就回 `param error`，
        // `hkfqkline` 认 `day` 但换成 `m5` 回 `bad params`。日 / 周 / 月是好的。
        Venue::Hk => !matches!(period, Period::Min5 | Period::Min60),
        // 美股只有分时能用。K 线那一段腾讯整个是坏的：`lmt` 要多少根都只回一两行
        //（2026-09-03 拿 usAAPL / usTSLA / usINX / usDJI 各试过，分别是 2 / 2 / 1 /
        // 1 行，最早那行还是 2011 年的），不带 `qfq` 连 `day` 那一段都不给。
        Venue::Us => period == Period::Trend,
    }
}

/// 周期在腾讯这边叫什么。分时不走这条路。
fn slot_of(period: Period) -> Option<&'static str> {
    match period {
        Period::Trend => None,
        Period::Min5 => Some("m5"),
        Period::Min60 => Some("m60"),
        Period::Day => Some("day"),
        Period::Week => Some("week"),
        Period::Month => Some("month"),
    }
}

/// 一次拉多少根。和东财要一样多，界面按可用宽度决定画几根。
fn limit_of(period: Period) -> usize {
    period.limit().parse().unwrap_or(320)
}

/// 一段 K 线（日 / 周 / 月 / 分钟）。
pub async fn klines(http: &reqwest::Client, secid: &str, period: Period) -> Result<Klines> {
    let ticker = ticker_of(secid).ok_or_else(|| anyhow!("腾讯没有 {secid} 的行情"))?;
    let slot = slot_of(period).ok_or_else(|| anyhow!("{}不是 K 线周期", period.label()))?;
    // 多要一根：最早那根不画，只拿它的收盘当第一根的参考价（东财是另给一个
    // `preKPrice`，腾讯没有这一项）。
    let limit = limit_of(period) + 1;
    // 分钟线的参数少一节，而且没有复权。
    let (url, param) = if period.intraday() {
        (MINUTE_URL, format!("{ticker},{slot},,{limit}"))
    } else {
        (KLINE_URL, format!("{ticker},{slot},,,{limit},qfq"))
    };
    tracing::debug!("拉 {} {secid}：腾讯 param={param}", period.label());
    let body = get_json(http, url, &[("param", param.as_str())], "K 线").await?;

    let stock = only_stock(&body)?;
    // 前复权那一段叫 `qfqday`，没有复权数据时退回不带前缀的 `day`；分钟线本来就
    // 只有 `m5` / `m60`。
    let rows = [format!("qfq{slot}"), slot.to_string()]
        .iter()
        .filter_map(|key| stock.get(key))
        .find_map(Value::as_array)
        .ok_or_else(|| anyhow!("腾讯 K 线报文里没有 {slot} 那一段"))?;
    let klines = parse_klines(rows, secid, period);
    // 有行却一根都解析不出来，多半是列序或格式变了。这里也得报错，不然又是一次
    // 「成功但零根」，界面照样干等着。
    if klines.candles.is_empty() {
        bail!("腾讯 K 线报文里 {} 行没有一根能解析出来", rows.len());
    }
    tracing::debug!(
        "{} {secid}：腾讯给了 {} 根，{} → {}，昨收 {:?}，小数位 {}",
        period.label(),
        klines.candles.len(),
        klines.candles.first().map_or("", |candle| &candle.time),
        klines.candles.last().map_or("", |candle| &candle.time),
        klines.prev_close,
        klines.decimals,
    );
    Ok(klines)
}

/// 把 K 线那一段装成 `Klines`。
///
/// 多要的那一根在最前面，把它摘下来当参考价——只有真多出来的时候才摘，上市不满
/// 一屏的新股就那么几根，一根都不能丢。腾讯不给每根的涨跌幅，顺着链子自己算。
fn parse_klines(rows: &[Value], secid: &str, period: Period) -> Klines {
    let mut candles: Vec<Candle> = rows
        .iter()
        .filter_map(|row| candle_of(row, period))
        .collect();
    let prev_close = (candles.len() > limit_of(period)).then(|| candles.remove(0).close);

    let mut base = prev_close;
    for candle in &mut candles {
        if let Some(previous) = base.filter(|previous| *previous > 0.0) {
            candle.change_pct = (candle.close - previous) / previous * 100.0;
        }
        base = Some(candle.close);
    }
    Klines {
        secid: secid.to_string(),
        period,
        candles,
        prev_close,
        decimals: decimals_of(rows),
    }
}

/// K 线的一行是 `[时间, 开, 收, 高, 低, 成交量, …]`。
///
/// 注意第 2 列是**收盘**不是最高：腾讯这里和东财一样是「开收高低」，照直觉按
/// 「开高低收」读会把每根蜡烛都画反。后面还可能挂着一个对象（日线是当天的分红回购
/// 公告，分钟线是个空壳），不用管。成交量的单位随市场：A 股是手，港股美股是股，
/// 和东财各市场的口径一致。成交额腾讯这两个接口都不给。
fn candle_of(row: &Value, period: Period) -> Option<Candle> {
    let parts = row.as_array()?;
    let number = |index: usize| -> Option<f64> {
        parts
            .get(index)?
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
    };
    Some(Candle {
        time: stamp_of(parts.first()?.as_str()?, period),
        open: number(1)?,
        close: number(2)?,
        high: number(3)?,
        low: number(4)?,
        volume: number(5).unwrap_or(0.0),
        turnover: 0.0,
        // 上一根的收盘要等整段都解析完才知道，`parse_klines` 里补。
        change_pct: 0.0,
    })
}

/// 时间戳统一成东财的写法。
///
/// 日 / 周 / 月腾讯本来就发 `2026-09-03`，分钟线发的是 `202609031405`，要拆成
/// `2026-09-03 14:05`——横轴标签和悬浮提示都按「空格分日期和时分」切。
fn stamp_of(raw: &str, period: Period) -> String {
    if !period.intraday() || raw.len() != 12 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return raw.to_string();
    }
    format!(
        "{}-{}-{} {}:{}",
        &raw[0..4],
        &raw[4..6],
        &raw[6..8],
        &raw[8..10],
        &raw[10..12]
    )
}

/// 小数位照报文里写的算：A 股发两位、港股三位。腾讯不像东财那样单独给一个
/// `decimal`，只能数收盘价的小数位。挑最后一行——早年的老数据位数可能不一样。
fn decimals_of(rows: &[Value]) -> usize {
    rows.iter()
        .rev()
        .filter_map(|row| row.as_array()?.get(2)?.as_str())
        .find_map(|close| close.split_once('.').map(|(_, frac)| frac.len()))
        .unwrap_or(2)
        .clamp(2, 4)
}

/// 当日分时。
pub async fn trends(http: &reqwest::Client, secid: &str) -> Result<Series> {
    let ticker = ticker_of(secid).ok_or_else(|| anyhow!("腾讯没有 {secid} 的行情"))?;
    let venue = venue_of(&ticker);
    let body = get_json(
        http,
        venue.trend_url(),
        &[("code", ticker.as_str())],
        "分时",
    )
    .await?;

    let rows = only_stock(&body)?
        .pointer("/data/data")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("腾讯分时报文里没有点位"))?;
    let series = parse_trends(rows, venue);
    // 一个点都没有当失败算，好让上层退回东财：停牌、还没开盘都是这样，装作
    // 成功的话界面上就是一条空图。
    if series.price.is_empty() {
        bail!("腾讯分时接口没有返回点位");
    }
    tracing::debug!("分时 {secid}：腾讯给了 {} 个点", series.price.len());
    Ok(series)
}

/// 分时的一行是 `时分 价 累计量 累计额`，美股只有前三列。
///
/// 量和额都是**累计**值，画量柱要的是每分钟的增量，所以逐行相减；均价同样得自己
/// 算，累计额 / 累计股数。美股没有额那一列，均价整列作废（长度对不上，`Series`
/// 收尾时会丢掉），宁可不画也不能拿收盘价冒充均价——那会画出一条紧贴价格的假均线。
///
/// 指数这一列除得出数，但除出来不是点位：那两个累计数是全市场成分股的，商是「一股
/// 平均多少钱」。也不在这儿挡——认指数要一张市场加代码前缀的表，还容易漏——交给
/// `Series::apply` 那道 `plausible_average` 按值判，见那儿的注释。
fn parse_trends(rows: &[Value], venue: Venue) -> Series {
    let mut series = Series::default();
    let mut running = 0.0;
    for row in rows {
        let Some(line) = row.as_str() else { continue };
        let mut parts = line.split_whitespace();
        let (Some(stamp), Some(price)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(price) = price.parse::<f64>() else {
            continue;
        };
        let number = |text: Option<&str>| -> Option<f64> {
            text?.parse::<f64>().ok().filter(|value| value.is_finite())
        };
        let volume = number(parts.next()).unwrap_or(running);
        series.price.push(price);
        series.times.push(clock_of(stamp));
        // 累计值理应只增不减，真遇上倒退的报文按 0 算，别画出一根负的量柱。
        series.volume.push((volume - running).max(0.0));
        if let Some(turnover) = number(parts.next()).filter(|_| volume > 0.0) {
            series.average.push(turnover / (volume * venue.lot()));
        }
        running = volume;
    }
    if series.average.len() != series.price.len() {
        series.average.clear();
    }
    series
}

/// `0930` -> `09:30`。港股是港股时间，美股是美东时间，腾讯发什么就是什么。
fn clock_of(raw: &str) -> String {
    if raw.len() == 4 && raw.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("{}:{}", &raw[0..2], &raw[2..4])
    } else {
        raw.to_string()
    }
}

/// 发个 GET 把 JSON 拿回来。腾讯只有一台，没有东财那套换主机的逻辑。
async fn get_json(
    http: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
    what: &str,
) -> Result<Value> {
    http.get(url)
        .query(query)
        .header(reqwest::header::REFERER, REFERER)
        .send_retrying()
        .await
        .with_context(|| format!("请求腾讯{what}接口失败"))?
        .error_for_status()
        .with_context(|| format!("腾讯{what}接口返回错误状态"))?
        .json()
        .await
        .with_context(|| format!("解析腾讯{what}响应失败"))
}

/// 报文都是 `{"code":0,"data":{"<ticker>":{…}}}`，键就是请求里的 ticker。
///
/// 不按 ticker 去取而是拿 `data` 底下唯一的那一项：一次只问一只标的，而键的大小写
/// 是腾讯照抄请求参数拼的，不值得为它赌一把。出错时 `data` 是空字符串（比如路径
/// 写错，它回 `{"code":11,"data":"","msg":"Can't load controller:…"}`），取不到就报错。
fn only_stock(body: &Value) -> Result<&Value> {
    body.get("data")
        .and_then(Value::as_object)
        .and_then(|map| map.values().next())
        .ok_or_else(|| {
            let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let msg = body.get("msg").and_then(Value::as_str).unwrap_or("");
            anyhow!("腾讯报文里没有数据（code={code} {msg}）")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一行 K 线，列序和腾讯发的一样：时间, 开, 收, 高, 低, 量。
    fn row(time: &str, open: f64, close: f64, high: f64, low: f64, volume: f64) -> Value {
        Value::Array(vec![
            Value::from(time),
            Value::from(format!("{open}")),
            Value::from(format!("{close}")),
            Value::from(format!("{high}")),
            Value::from(format!("{low}")),
            Value::from(format!("{volume}")),
        ])
    }

    #[test]
    fn maps_secids_to_tencent_tickers() {
        assert_eq!(ticker_of("1.600519").as_deref(), Some("sh600519"));
        assert_eq!(ticker_of("0.000636").as_deref(), Some("sz000636"));
        assert_eq!(ticker_of("1.000001").as_deref(), Some("sh000001"));
        // 北交所在东财也归 0，腾讯要写 bj。
        assert_eq!(ticker_of("0.430047").as_deref(), Some("bj430047"));
        assert_eq!(ticker_of("0.899050").as_deref(), Some("bj899050"));
        // 港股补到 5 位。
        assert_eq!(ticker_of("116.00700").as_deref(), Some("hk00700"));
        assert_eq!(ticker_of("116.700").as_deref(), Some("hk00700"));
        // 美股要大写。
        assert_eq!(ticker_of("105.aapl").as_deref(), Some("usAAPL"));
        assert_eq!(ticker_of("106.BRK_A").as_deref(), Some("usBRK_A"));
        assert_eq!(ticker_of("100.HSI").as_deref(), Some("hkHSI"));
        assert_eq!(ticker_of("100.ndx").as_deref(), Some("usIXIC"));
        // 板块、日经、韩国腾讯没有，那些直接走东财。
        assert!(ticker_of("90.BK0475").is_none());
        assert!(ticker_of("100.N225").is_none());
        assert!(ticker_of("100.KOSPI").is_none());
        assert!(ticker_of("600519").is_none());
        assert!(!covers("90.BK0475", Period::Day));
        assert!(covers("1.600519", Period::Day));
    }

    /// 腾讯给不了的那几档要如实报「不认」，好让上层直接走东财，别白赔一次请求。
    #[test]
    fn covers_only_what_tencent_really_serves() {
        // 分时三个市场都给。
        for secid in ["0.000636", "116.00700", "105.AAPL", "100.HSI", "100.NDX"] {
            assert!(covers(secid, Period::Trend), "{secid}");
        }
        // A 股每一档都给。
        for period in Period::ALL {
            assert!(covers("0.000636", period), "{}", period.label());
            assert!(covers("0.430047", period), "{}", period.label());
        }
        // 港股的日 / 周 / 月给，分钟线没有。
        for period in [Period::Day, Period::Week, Period::Month] {
            assert!(covers("116.00700", period), "{}", period.label());
            assert!(covers("100.HSI", period), "{}", period.label());
        }
        for period in [Period::Min5, Period::Min60] {
            assert!(!covers("116.00700", period), "{}", period.label());
            assert!(!covers("100.HSI", period), "{}", period.label());
        }
        // 美股的 K 线一档都不能用，只剩分时。
        for period in Period::ALL.into_iter().filter(|p| *p != Period::Trend) {
            assert!(!covers("105.AAPL", period), "{}", period.label());
            assert!(!covers("100.NDX", period), "{}", period.label());
        }
        // 板块这类腾讯根本没有的，哪一档都不认。
        for period in Period::ALL {
            assert!(!covers("90.BK0475", period), "{}", period.label());
        }
    }

    #[test]
    fn picks_the_trend_path_by_market() {
        assert_eq!(venue_of("sz000636"), Venue::Cn);
        assert_eq!(venue_of("bj430047"), Venue::Cn);
        assert_eq!(venue_of("hk00700"), Venue::Hk);
        assert_eq!(venue_of("usAAPL"), Venue::Us);
        assert_eq!(venue_of(""), Venue::Cn);
        assert!(Venue::Hk.trend_url().ends_with("hkMinute/query"));
        // A 股的分时量按手发，算均价要先乘 100 换成股数。
        assert_eq!(Venue::Cn.lot(), 100.0);
        assert_eq!(Venue::Us.lot(), 1.0);
    }

    /// 列序是「开收高低」。按「开高低收」读的话，下面这根阴线会变成阳线——这一条
    /// 错了满屏的蜡烛都是反的，所以拿真实报文钉住。
    #[test]
    fn reads_open_close_high_low_in_that_order() {
        let raw: Value = serde_json::from_str(
            r#"["2026-09-02","439.000","438.200","441.400","435.000","21341328.000",
                {"cqr":"2026-09-02","HGcontent":"回购22.90万股"}]"#,
        )
        .unwrap();
        let candle = candle_of(&raw, Period::Day).expect("这一行该能解析出来");
        assert_eq!(candle.time, "2026-09-02");
        assert_eq!(candle.open, 439.0);
        assert_eq!(candle.close, 438.2);
        assert_eq!(candle.high, 441.4);
        assert_eq!(candle.low, 435.0);
        assert_eq!(candle.volume, 21341328.0);
        // 收 < 开，是根阴线。
        assert!(candle.close < candle.open);
        // 腾讯不给成交额，也不给每根的涨跌幅（涨跌幅在 `parse_klines` 里补）。
        assert_eq!(candle.turnover, 0.0);
        assert_eq!(candle.change_pct, 0.0);

        // 缺列的行整行丢掉，不能拿 0 顶上去画一根贴地的蜡烛。
        let short: Value = serde_json::from_str(r#"["2026-09-02","439.000"]"#).unwrap();
        assert!(candle_of(&short, Period::Day).is_none());
        assert!(candle_of(&Value::from("2026-09-02,439.0"), Period::Day).is_none());
    }

    /// 分钟线的时间戳要拆成东财那个格式，横轴和提示都按空格切。
    #[test]
    fn normalizes_minute_stamps() {
        let raw: Value = serde_json::from_str(
            r#"["202609031405","50.91","51.09","51.09","50.91","6931.00",{}]"#,
        )
        .unwrap();
        let candle = candle_of(&raw, Period::Min5).expect("分钟线这一行该能解析");
        assert_eq!(candle.time, "2026-09-03 14:05");
        assert_eq!(candle.volume, 6931.0);
        // 日线本来就是 `2026-09-03`，别去动它。
        assert_eq!(stamp_of("2026-09-03", Period::Day), "2026-09-03");
        // 分钟线周期但格式不认得，原样交出去，总比拼出个错日期好。
        assert_eq!(stamp_of("2026-09-03", Period::Min5), "2026-09-03");
        assert_eq!(stamp_of("20260903140", Period::Min5), "20260903140");
    }

    /// 涨跌幅顺着上一根的收盘算，第一根用摘下来的那根参考价。
    #[test]
    fn chains_change_pct_from_the_previous_close() {
        let rows = vec![
            row("2026-09-01", 10.0, 10.0, 10.2, 9.9, 100.0),
            row("2026-09-02", 10.1, 11.0, 11.1, 10.0, 200.0),
            row("2026-09-03", 11.0, 9.9, 11.2, 9.8, 300.0),
        ];
        // 三根远不到一屏（日线要 320 根），一根都不该被当成参考价摘走。
        let klines = parse_klines(&rows, "0.000636", Period::Day);
        assert_eq!(klines.candles.len(), 3);
        assert_eq!(klines.prev_close, None);
        // 第一根没有参考价，涨跌幅只能是 0。
        assert_eq!(klines.candles[0].change_pct, 0.0);
        assert!((klines.candles[1].change_pct - 10.0).abs() < 1e-9);
        assert!((klines.candles[2].change_pct + 10.0).abs() < 1e-9);
        assert_eq!(klines.secid, "0.000636");
        assert_eq!(klines.period, Period::Day);
    }

    /// 多要的那一根只当参考价，不进画面。
    #[test]
    fn spare_row_becomes_the_reference_price() {
        let want = limit_of(Period::Month);
        let rows: Vec<Value> = (0..=want)
            .map(|index| {
                let close = 10.0 + index as f64;
                row("2026-09-01", close, close, close, close, 1.0)
            })
            .collect();
        let klines = parse_klines(&rows, "0.000636", Period::Month);
        assert_eq!(klines.candles.len(), want);
        // 摘走的是最早那一根，它的收盘就是第一根画出来的蜡烛的参考价。
        assert_eq!(klines.prev_close, Some(10.0));
        assert_eq!(klines.candles[0].close, 11.0);
        // 有了参考价，第一根的涨跌幅就算得出来了。
        assert!((klines.candles[0].change_pct - 10.0).abs() < 1e-9);
    }

    /// 小数位数收盘价里写着：A 股两位、港股三位。
    #[test]
    fn counts_decimals_from_the_last_row() {
        let a = vec![row("2026-09-03", 50.35, 50.85, 51.7, 49.39, 845160.0)];
        assert_eq!(decimals_of(&a), 2);
        let hk: Vec<Value> = serde_json::from_str(
            r#"[["2026-09-02","439.000","438.200","441.400","435.000","21341328.000"]]"#,
        )
        .unwrap();
        assert_eq!(decimals_of(&hk), 3);
        // 一行都没有、或者收盘价没小数点，按两位算。
        assert_eq!(decimals_of(&[]), 2);
        let flat: Vec<Value> =
            serde_json::from_str(r#"[["2026-09-02","439","438","441","435"]]"#).unwrap();
        assert_eq!(decimals_of(&flat), 2);
    }

    /// 分时的量和额都是累计值：量要逐行相减，均价 = 累计额 / 累计股数。
    #[test]
    fn trend_volume_is_a_running_total() {
        let rows: Vec<Value> = serde_json::from_str(
            r#"["0930 50.35 8137 40969795.00","0931 50.37 40924 206012783.82"]"#,
        )
        .unwrap();
        let series = parse_trends(&rows, Venue::Cn);
        assert_eq!(series.price, vec![50.35, 50.37]);
        assert_eq!(series.times, vec!["09:30", "09:31"]);
        // 第二分钟自己成交了 40924 − 8137 = 32787 手。
        assert_eq!(series.volume, vec![8137.0, 32787.0]);
        assert_eq!(series.average.len(), 2);
        assert!((series.average[0] - 50.3500).abs() < 1e-3);
        assert!((series.average[1] - 50.3403).abs() < 1e-3);

        // 累计值倒退（报文抽风）时按 0 算，不画负的量柱。
        let backwards: Vec<Value> =
            serde_json::from_str(r#"["0930 50.35 8137 40969795.00","0931 50.37 100 1.00"]"#)
                .unwrap();
        assert_eq!(
            parse_trends(&backwards, Venue::Cn).volume,
            vec![8137.0, 0.0]
        );
    }

    /// 美股那条只有三列，没有成交额就算不出均价——整列作废，不能拿收盘价冒充。
    #[test]
    fn us_trend_has_no_average_line() {
        let rows: Vec<Value> =
            serde_json::from_str(r#"["0930 327.45 614106","0931 327.45 1605102"]"#).unwrap();
        let series = parse_trends(&rows, Venue::Us);
        assert_eq!(series.price.len(), 2);
        assert_eq!(series.volume, vec![614106.0, 990996.0]);
        assert!(series.average.is_empty());

        // 港股四列都有，均价直接按股算（不乘 100）。
        let hk: Vec<Value> =
            serde_json::from_str(r#"["0930 444.200 1136454 500967205.000"]"#).unwrap();
        let hk = parse_trends(&hk, Venue::Hk);
        assert!((hk.average[0] - 440.816).abs() < 0.001, "{:?}", hk.average);
    }

    /// 出错时腾讯的 `data` 是个空字符串，得报错而不是当成空数据。
    #[test]
    fn reports_error_bodies() {
        let bad: Value = serde_json::from_str(
            r#"{"code":11,"data":"","msg":"Can't load controller:HkminuteController"}"#,
        )
        .unwrap();
        let err = only_stock(&bad).unwrap_err().to_string();
        assert!(err.contains("code=11"), "{err}");
        assert!(err.contains("HkminuteController"), "{err}");

        let good: Value =
            serde_json::from_str(r#"{"code":0,"data":{"sz000636":{"day":[]}}}"#).unwrap();
        assert!(only_stock(&good).unwrap().get("day").is_some());
    }

    /// 真去问一次腾讯：分时 + K 线的每一档，A 股 / 港股 / 美股各来一只。
    ///
    /// 默认不跑（`#[ignore]`），要网络。图上那条线现在是腾讯优先，所以这条是它的
    /// 体检：`cargo test -- --ignored live_tencent_chart --nocapture`。
    #[tokio::test]
    #[ignore = "要联网"]
    async fn live_tencent_chart() {
        let client = crate::market::MarketClient::new().expect("HTTP 客户端");
        let http = client.raw();
        for secid in ["0.000636", "116.00700", "105.AAPL"] {
            match trends(http, secid).await {
                Ok(series) => println!(
                    "{secid} 分时：{} 个点，{:?} → {:?}，均价 {} 个",
                    series.price.len(),
                    series.times.first(),
                    series.times.last(),
                    series.average.len(),
                ),
                Err(err) => panic!("{secid} 分时拉取失败：{err:#}"),
            }
            for period in Period::ALL
                .into_iter()
                .filter(|period| *period != Period::Trend)
            {
                if !covers(secid, period) {
                    println!("{secid} {}：腾讯没有，跳过", period.label());
                    continue;
                }
                match klines(http, secid, period).await {
                    Ok(klines) => println!(
                        "{secid} {}：{} 根，{} → {}，昨收 {:?}，小数位 {}",
                        period.label(),
                        klines.candles.len(),
                        klines.candles.first().map_or("", |candle| &candle.time),
                        klines.candles.last().map_or("", |candle| &candle.time),
                        klines.prev_close,
                        klines.decimals,
                    ),
                    Err(err) => panic!("{secid} {} 拉取失败：{err:#}", period.label()),
                }
            }
        }
    }
}
