//! 东方财富，全部行情都从这里来。
//!
//! 字段给得最全：小数位、振幅、换手、涨跌停、内外盘、估值一整组，板块
//! （`90.BK…`）、日经、韩国这些别处报不出来的它也有，美股还多给一份盘前盘后。
//!
//! 五档买卖要拿 `f531` 换，字段表里少了它整组不出现，缘由记在 `DETAIL_FIELDS`
//! 那儿。换来了也不是任何时段都有值，时段外整组都是 `-`，那时盘口就空着。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

use super::{
    Book, Candle, Detail, Klines, Level, Period, Quote, Resend, Series, Side, Trade, split_secid,
};
use crate::config::WatchItem;

/// 行情、详情这类快照接口的接入点。
static SNAPSHOT: Hosts = Hosts::new(&["push2delay.eastmoney.com"]);
/// 分时接口的接入点。`push2delay` 这条路径给得好好的，正好当 `push2his` 的兜底。
static TRENDS: Hosts = Hosts::new(&["push2his.eastmoney.com", "push2delay.eastmoney.com"]);
/// K 线接口的接入点。**必须**和分时分开两组，也**不能**放 `push2delay`。
///
/// `push2delay` 认这条路径，但它手上没有历史库：拿 200 回一句
/// `{"dktotal":0,"preKPrice":0.0,"klines":[]}`，一根都不给。两个接口共用一组接
/// 入点时，分时只要在 `push2delay` 上成功一次，偏好就挪了过去，之后每一次 K 线
/// 都稳稳地拿到一份空数组——没报错、也没数据，界面就永远停在「正在获取 K 线…」。
/// `<n>.push2delay` 那些编号镜像一模一样，别看着名字不同就往这儿加。
static KLINES: Hosts = Hosts::new(&["push2his.eastmoney.com"]);

const QUOTE_PATH: &str = "/api/qt/ulist.np/get";
const DETAIL_PATH: &str = "/api/qt/stock/get";
const TRENDS_PATH: &str = "/api/qt/stock/trends2/get";
const KLINE_PATH: &str = "/api/qt/stock/kline/get";
/// K 线一行要的列：时间、开收高低、量额、振幅、涨跌、换手。
const KLINE_FIELDS: &str = "f51,f52,f53,f54,f55,f56,f57,f58,f59,f60,f61";
const TRADES_PATH: &str = "/api/qt/stock/details/get";
/// 逐笔一次要多少笔。负数 = 从最新往回数，够填满一列就行。
const TRADES_POS: &str = "-32";
const SUGGEST_URL: &str = "https://searchapi.eastmoney.com/api/suggest/get";
const SUGGEST_TOKEN: &str = "D43BF722C8E33BDC906FB84D85E326E8";
const REFERER: &str = "https://quote.eastmoney.com/";

const FIELDS: &str = "f1,f2,f3,f4,f12,f13,f14";
/// 详情要的字段，按用途分组写，每一列都拿六个市场的真实报文对过：
///
/// 1. 名称代码小数位、四价、均价、涨跌、振幅、换手、量比；
/// 2. 涨停跌停（只有 A 股是这个含义）、52 周高低；
/// 3. 成交量额、内盘外盘（内 + 外 = 成交量，两只票上都是严丝合缝的）；
/// 4. 估值一组：总市值、流通市值、股本、市盈（动 / 静 / TTM）、市净、每股净资产；
/// 5. 五档 + 委比委差，领头的 `f531` 是把钥匙，见下；
/// 6. 盘前盘后，只有美股给，别的市场整组是 `-`。
///
/// `f531` 不是数据列——报文里从来不出现它，可字段表里少了它，五档那 20 列整组也
/// 不出现，剩下 39 列一切照常，谁都看不出少了什么。2026-09-03 连续竞价时段拿
/// `0.000636` 在同一台 `push2` 上对照过三遍：不带它，要 59 列回 39 列、没盘口；
/// 改带 `f107` 凑够 60 列，回 40 列、还是没盘口；带上它才回 59 列、五档齐全。东
/// 财自己的行情页也是把它夹在买盘那一段里发的。看它报文里没值就顺手删掉，盘口
/// 会一声不响地整块消失。
const DETAIL_FIELDS: &str = "f57,f58,f59,f43,f44,f45,f46,f60,f71,f169,f170,f171,f168,f50,\
                             f51,f52,f174,f175,\
                             f47,f48,f49,f161,\
                             f84,f85,f116,f117,f162,f163,f164,f167,f92,\
                             f531,f11,f12,f13,f14,f15,f16,f17,f18,f19,f20,\
                             f31,f32,f33,f34,f35,f36,f37,f38,f39,f40,f191,f192,\
                             f482,f483,f485,f486,f487,f489";

/// 一台接入点刚坏掉之后，多久之内不再去碰它。
///
/// 东财对连接频率很敏感：`interval_secs = 1` 时这几个接口一秒要问一两回，很快就
/// 会被掐掉——之后连 TLS 握手都被直接重置（`peer closed connection without sending
/// TLS close_notify`）。既然刚刚才失败，下一秒再问几乎一定还是失败：白赔一次握手，
/// 还让封禁一直续着。罚它一会儿，让还活着的那台顶上。
const PENALTY_MS: u64 = 20_000;
/// 一组最多几台。够用就行，`Hosts::new` 里断言住。
const MAX_HOSTS: usize = 4;

/// 一组提供同一套接口的接入点。
///
/// 东财会整段整段地只让其中几台工作：`push2` / `push2his` 一直回 502，或者干脆
/// 掐掉连接，同一时刻 `push2delay` 却好好的。挨个试过去，谁通就记住谁，下次先用
/// 它；刚坏掉的那台按 `PENALTY_MS` 坐一会儿冷板凳——不然每次刷新都要先赔上一整个
/// 连接超时，而且会把对端的封禁一直续下去。
struct Hosts {
    list: &'static [&'static str],
    /// 上次成功的那台在 `list` 里的下标。
    preferred: AtomicUsize,
    /// 每台「这个时刻之前别碰」，单位和 `now_ms` 一致。0 = 没被罚。
    until: [AtomicU64; MAX_HOSTS],
}

impl Hosts {
    const fn new(list: &'static [&'static str]) -> Self {
        assert!(list.len() <= MAX_HOSTS, "接入点比 MAX_HOSTS 还多");
        Self {
            list,
            preferred: AtomicUsize::new(0),
            until: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }

    /// 这次的尝试顺序：上次成功的那台排头，其余按原顺序接上，还在罚时里的挪到最后。
    ///
    /// 全都在罚时里也照样按顺序试一遍——一次网络抖动不该让所有接口一起哑掉。
    fn order(&self) -> Vec<(usize, &'static str)> {
        let first = self.preferred.load(Ordering::Relaxed);
        let now = now_ms();
        let (mut ready, mut benched) = (Vec::new(), Vec::new());
        for step in 0..self.list.len() {
            let index = (first + step) % self.list.len();
            let entry = (index, self.list[index]);
            if self.until[index].load(Ordering::Relaxed) > now {
                benched.push(entry);
            } else {
                ready.push(entry);
            }
        }
        ready.extend(benched);
        ready
    }

    fn win(&self, index: usize) {
        self.preferred.store(index, Ordering::Relaxed);
        self.until[index].store(0, Ordering::Relaxed);
    }

    /// 这台刚坏掉：罚它一段时间，这段时间里让别人先上。
    fn lose(&self, index: usize) {
        self.until[index].store(now_ms() + PENALTY_MS, Ordering::Relaxed);
    }
}

/// 只用来比先后的时钟，绝对值没有意义。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// 向这组接入点里还活着的那台发 GET，把 JSON 拿回来。
///
/// 换主机的门槛放得很宽：连不上、状态码不对、body 不是 JSON，都算这台不行。
/// 抽风时它回的是 nginx 那张 502 页面，光看连接层是拦不住的。
async fn get_json(
    http: &reqwest::Client,
    hosts: &Hosts,
    path: &str,
    query: &[(&str, &str)],
    what: &str,
) -> Result<Value> {
    get_json_checked(http, hosts, path, query, what, |_, _| Ok(())).await
}

/// 同上，外加一道「这份报文算不算数」的检查。
///
/// 有的接入点会拿 200 回一份空壳（`push2delay` 的 K 线就是），那种要当成这台不
/// 行、接着问下一台，不能当成成功——否则错误被咽掉，界面只看到「没有数据」。
async fn get_json_checked(
    http: &reqwest::Client,
    hosts: &Hosts,
    path: &str,
    query: &[(&str, &str)],
    what: &str,
    check: fn(&Value, &str) -> Result<()>,
) -> Result<Value> {
    let mut last: Option<anyhow::Error> = None;
    let order = hosts.order();
    let total = order.len();
    for (step, (index, host)) in order.into_iter().enumerate() {
        tracing::debug!("东财{what}：第 {} 台，问 https://{host}{path}", step + 1);
        match fetch(http, host, path, query, what)
            .await
            .and_then(|body| check(&body, host).map(|()| body))
        {
            Ok(body) => {
                hosts.win(index);
                tracing::debug!("东财{what}：{host} 给了");
                return Ok(body);
            }
            Err(err) => {
                hosts.lose(index);
                // 还有下一台可以试才在这儿喊一声，而且只在偏好的那台刚坏掉时会
                // 响：换过去之后就不再回头试它。最后一台也倒了的话错误原样交给
                // 调用方，由它记日志，这里不重复。
                if step + 1 < total {
                    tracing::warn!("东财{what}接口换一台：{err:#}");
                } else {
                    tracing::debug!("东财{what}：{host} 也不行：{err:#}");
                }
                last = Some(err);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("东财{what}接口没有可用的接入点")))
}

async fn fetch(
    http: &reqwest::Client,
    host: &str,
    path: &str,
    query: &[(&str, &str)],
    what: &str,
) -> Result<Value> {
    http.get(format!("https://{host}{path}"))
        .query(query)
        .header(reqwest::header::REFERER, REFERER)
        .send_retrying()
        .await
        .with_context(|| format!("请求东财{what}接口失败（{host}）"))?
        .error_for_status()
        .with_context(|| format!("东财{what}接口返回错误状态（{host}）"))?
        .json()
        .await
        .with_context(|| format!("解析东财{what}响应失败（{host}）"))
}

pub async fn quotes(http: &reqwest::Client, secids: &[String]) -> Result<Vec<Quote>> {
    let joined = secids.join(",");
    let body = get_json(
        http,
        &SNAPSHOT,
        QUOTE_PATH,
        &[
            ("fltt", "2"),
            ("invt", "2"),
            ("fields", FIELDS),
            ("secids", joined.as_str()),
        ],
        "行情",
    )
    .await?;

    Ok(parse_quotes(&body))
}

/// 拉一只标的的快照 + 逐笔。逐笔拿不到就只返回快照部分。
///
/// 分时不在这儿：它归 [`trends`]，由上层决定先问谁（现在是腾讯优先），拉回来的
/// `Series` 再装进这里返回的 `Detail`。
///
/// 两个接口互不依赖，一起发——串起来的话切一次标的要等两个往返，慢的网络下光是
/// 换只票就要好几秒才见到数字。
pub async fn detail(http: &reqwest::Client, secid: &str) -> Result<Detail> {
    let query = [
        ("fltt", "2"),
        ("invt", "2"),
        ("fields", DETAIL_FIELDS),
        ("secid", secid),
    ];
    let (body, trades) = tokio::join!(
        get_json(http, &SNAPSHOT, DETAIL_PATH, &query, "详情"),
        trades(http, secid),
    );
    let body = body?;

    let data = body
        .get("data")
        .filter(|data| !data.is_null())
        .ok_or_else(|| anyhow!("东财详情接口没有返回数据"))?;
    let mut detail = detail_from(data, secid);

    // 逐笔是另一个接口，它失败不影响上面的数字。
    match trades {
        Ok(trades) => detail.trades = trades,
        Err(err) => tracing::warn!("东财逐笔数据拉取失败：{err:#}"),
    }
    Ok(detail)
}

/// 把快照报文装成 `Detail`。
///
/// 每个字段号都拿六个市场（深市 / 沪市个股、指数、板块、港股、美股）的真实报文
/// 对过，能验算的都验过：内盘 + 外盘 = 成交量，均价 = 成交额 / 成交量，
/// 换手 = 成交量 / 流通股，市净 = 最新价 / 每股净资产。
fn detail_from(data: &Value, secid: &str) -> Detail {
    let decimals = data
        .get("f59")
        .and_then(num)
        .map(|value| value as usize)
        .unwrap_or(2)
        .min(6);
    let (limit_up, limit_down) = price_limits(data, secid);
    Detail {
        secid: secid.to_string(),
        name: text(data, "f58"),
        code: text(data, "f57"),
        price: data.get("f43").and_then(num),
        change: data.get("f169").and_then(num),
        change_pct: data.get("f170").and_then(num),
        open: data.get("f46").and_then(num),
        high: data.get("f44").and_then(num),
        low: data.get("f45").and_then(num),
        prev_close: data.get("f60").and_then(num),
        average_price: data.get("f71").and_then(num),
        limit_up,
        limit_down,
        year_high: data.get("f174").and_then(num),
        year_low: data.get("f175").and_then(num),
        volume: data.get("f47").and_then(num),
        turnover: data.get("f48").and_then(num),
        outer_volume: data.get("f49").and_then(num),
        inner_volume: data.get("f161").and_then(num),
        amplitude: data.get("f171").and_then(num),
        turnover_rate: data.get("f168").and_then(num),
        volume_ratio: data.get("f50").and_then(num),
        market_cap: data.get("f116").and_then(num),
        float_cap: data.get("f117").and_then(num),
        pe: data.get("f162").and_then(num),
        pe_static: data.get("f163").and_then(num),
        pe_ttm: data.get("f164").and_then(num),
        pb: data.get("f167").and_then(num),
        net_asset: data.get("f92").and_then(num),
        shares: data.get("f84").and_then(num),
        float_shares: data.get("f85").and_then(num),
        pre_market: data.get("f482").and_then(num),
        pre_market_pct: data.get("f483").and_then(num),
        pre_market_volume: data.get("f485").and_then(num),
        post_market: data.get("f486").and_then(num),
        post_market_pct: data.get("f487").and_then(num),
        post_market_volume: data.get("f489").and_then(num),
        decimals,
        book: parse_book(data),
        source: super::SOURCE,
        ..Detail::default()
    }
}

/// 涨停价 / 跌停价（f51 / f52）。只有 A 股读得出这个含义。
///
/// 港股和美股这两列返回的是 52 周高低——腾讯控股 f51/f52 = 677.7/411.0，苹果
/// = 344.3/224.89，和它们各自的 f174/f175 一个字都不差。照 A 股的口径当涨跌停
/// 显示就成了明摆着的假数据，所以按市场挑一下：东财的市场编号 0 = 深/北、
/// 1 = 沪，别的一律不认。指数和板块本来就回 `-`，落到哪条分支都是「没有」。
fn price_limits(data: &Value, secid: &str) -> (Option<f64>, Option<f64>) {
    if !matches!(split_secid(secid), Some(("0" | "1", _))) {
        return (None, None);
    }
    (data.get("f51").and_then(num), data.get("f52").and_then(num))
}

/// 最近 `TRADES` 笔成交。个股、指数、板块都给，板块只有中性盘。
async fn trades(http: &reqwest::Client, secid: &str) -> Result<Vec<Trade>> {
    let body = get_json(
        http,
        &SNAPSHOT,
        TRADES_PATH,
        &[
            ("secid", secid),
            ("fields1", "f1,f2,f3,f4"),
            ("fields2", "f51,f52,f53,f54,f55"),
            // 负数表示「从最新往回数这么多笔」。
            ("pos", TRADES_POS),
        ],
        "逐笔",
    )
    .await?;

    let rows = body
        .get("data")
        .and_then(|data| data.get("details"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("东财逐笔接口没有返回数据"))?;
    Ok(parse_trades(rows))
}

/// 一行是 `时间,价格,手数,笔数,性质`。
///
/// 性质 1 = 主动卖、2 = 主动买、其余中性——是反直觉的那个方向，别按 1 买 2 卖
/// 记。拿茅台连续 150 笔对过：标 1 的有 57 笔比上一笔跌、只有 10 笔涨，标 2 的
/// 46 笔涨、只有 3 笔跌。主动买吃在卖一价上会把价格顶上去，所以 2 才是买。
fn parse_trades(rows: &[Value]) -> Vec<Trade> {
    rows.iter()
        .filter_map(|row| {
            let parts: Vec<&str> = row.as_str()?.split(',').collect();
            if parts.len() < 3 {
                return None;
            }
            Some(Trade {
                time: parts[0].to_string(),
                price: parts[1].parse().ok()?,
                lots: parts[2].parse().unwrap_or(0.0),
                side: match parts.get(4).copied() {
                    Some("1") => Side::Sell,
                    Some("2") => Side::Buy,
                    _ => Side::Even,
                },
            })
        })
        .collect()
}

/// 一段 K 线（日 / 周 / 月 / 分钟）。
///
/// `fqt=1` 是前复权：除权那天的缺口会被抹平，看长期走势才不会凭空断一截。
/// `end` 给一个远期日期就是「到最新为止」，配合 `lmt` 从最新往回数。
pub async fn klines(http: &reqwest::Client, secid: &str, period: Period) -> Result<Klines> {
    let klt = period
        .klt()
        .ok_or_else(|| anyhow!("{}不是 K 线周期", period.label()))?;
    let lmt = period.limit();
    tracing::debug!("拉 {} {secid}：klt={klt} fqt=1 lmt={lmt}", period.label());
    let body = get_json_checked(
        http,
        &KLINES,
        KLINE_PATH,
        &[
            ("secid", secid),
            ("fields1", "f1,f2,f3,f4,f5,f6"),
            ("fields2", KLINE_FIELDS),
            ("klt", klt),
            ("fqt", "1"),
            ("end", "20500101"),
            ("lmt", lmt),
        ],
        "K 线",
        non_empty_klines,
    )
    .await?;

    let data = body
        .get("data")
        .filter(|data| !data.is_null())
        .ok_or_else(|| anyhow!("东财 K 线接口没有返回数据"))?;
    let klines = parse_klines(data, secid, period);
    // 有行却一根都解析不出来，多半是列序或格式变了。这里也得报错，不然又是一次
    // 「成功但零根」，界面照样干等着。
    if klines.candles.is_empty() {
        let rows = data
            .get("klines")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        return Err(anyhow!("东财 K 线报文里 {rows} 行没有一根能解析出来"));
    }
    tracing::debug!(
        "{} {secid}：{} 根，{} → {}，昨收 {:?}，小数位 {}",
        period.label(),
        klines.candles.len(),
        klines.candles.first().map_or("", |candle| &candle.time),
        klines.candles.last().map_or("", |candle| &candle.time),
        klines.prev_close,
        klines.decimals,
    );
    Ok(klines)
}

/// 一根都没有的 K 线报文当失败算，好让 `get_json_checked` 去问下一台。
///
/// 空数组是拿 200 送来的，不拦住的话 `parse_klines` 会一声不响地交出 0 根蜡烛，
/// 上层看这是一次成功的刷新，界面就永远停在「正在获取 K 线…」。真正一根都没有
/// 的标的（新股上市首日之类）也走这条路报错——比装作有数据要好认。
fn non_empty_klines(body: &Value, host: &str) -> Result<()> {
    let rows = body
        .get("data")
        .filter(|data| !data.is_null())
        .and_then(|data| data.get("klines"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if rows == 0 {
        return Err(anyhow!("东财 K 线接口没有返回数据（{host}）"));
    }
    Ok(())
}

/// K 线的一行是 `时间,开,收,高,低,成交量,成交额,振幅,涨跌幅,涨跌额,换手率`。
///
/// 注意第 2 列是**收盘**不是最高：东财这里的顺序是「开收高低」，照直觉按
/// 「开高低收」读会把每根蜡烛都画反。
fn parse_klines(data: &Value, secid: &str, period: Period) -> Klines {
    let candles = data
        .get("klines")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(candle_from).collect())
        .unwrap_or_default();
    Klines {
        secid: secid.to_string(),
        period,
        candles,
        prev_close: data.get("preKPrice").and_then(num),
        decimals: data
            .get("decimal")
            .and_then(num)
            .map(|value| value as usize)
            .unwrap_or(2)
            .min(6),
    }
}

fn candle_from(row: &Value) -> Option<Candle> {
    let parts: Vec<&str> = row.as_str()?.split(',').collect();
    // 时间 + 开收高低是画一根蜡烛的底线，缺了就丢掉这一行。
    if parts.len() < 5 {
        return None;
    }
    let value = |index: usize| -> Option<f64> {
        parts
            .get(index)?
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
    };
    Some(Candle {
        time: parts[0].to_string(),
        open: value(1)?,
        close: value(2)?,
        high: value(3)?,
        low: value(4)?,
        volume: value(5).unwrap_or(0.0),
        turnover: value(6).unwrap_or(0.0),
        change_pct: value(8).unwrap_or(0.0),
    })
}

/// 当日分时。腾讯那条不行时的兜底，见 `super::MarketClient::trend_series`。
pub async fn trends(http: &reqwest::Client, secid: &str) -> Result<Series> {
    let body = get_json(
        http,
        &TRENDS,
        TRENDS_PATH,
        &[
            ("secid", secid),
            ("fields1", "f1,f2,f3,f4,f5"),
            ("fields2", "f51,f52,f53,f54,f55,f56,f57,f58"),
            ("iscr", "0"),
            ("iscca", "0"),
            ("ndays", "1"),
        ],
        "分时",
    )
    .await?;

    let rows = body
        .get("data")
        .and_then(|data| data.get("trends"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("东财分时接口没有返回数据"))?;
    Ok(parse_trends(rows))
}

/// 分时的一行是 `时间,开,收,高,低,成交量,成交额,均价`。
fn parse_trends(rows: &[Value]) -> Series {
    let mut series = Series::default();
    for row in rows {
        let Some(line) = row.as_str() else { continue };
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() < 8 {
            continue;
        }
        let Ok(price) = parts[2].parse::<f64>() else {
            continue;
        };
        series.price.push(price);
        series
            .average
            .push(parts[7].parse::<f64>().unwrap_or(price));
        // 这一分钟的成交量（手），画分时下面那排量柱要用。
        series.volume.push(parts[5].parse::<f64>().unwrap_or(0.0));
        // "2026-08-28 14:57" -> "14:57"
        let time = parts[0]
            .split_once(' ')
            .map(|(_, time)| time)
            .unwrap_or(parts[0]);
        series.times.push(time.to_string());
    }
    series
}

/// 按关键字（代码或中文名）搜索标的。
pub async fn search(http: &reqwest::Client, keyword: &str) -> Result<Vec<WatchItem>> {
    let body: Value = http
        .get(SUGGEST_URL)
        .query(&[
            ("input", keyword),
            ("type", "14"),
            ("token", SUGGEST_TOKEN),
            ("count", "12"),
        ])
        .send_retrying()
        .await
        .context("请求东财搜索接口失败")?
        .error_for_status()
        .context("东财搜索接口返回错误状态")?
        .json()
        .await
        .context("解析东财搜索响应失败")?;

    Ok(parse_search(&body))
}

fn parse_search(body: &Value) -> Vec<WatchItem> {
    let mut hits: Vec<WatchItem> = Vec::new();
    let data = body
        .get("QuotationCodeTable")
        .and_then(|table| table.get("Data"));
    let Some(Value::Array(items)) = data else {
        return hits;
    };
    for item in items {
        let name = item
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let secid = match item.get("QuoteID").and_then(Value::as_str) {
            Some(quote_id) if quote_id.contains('.') => quote_id.to_string(),
            _ => {
                let code = item.get("Code").and_then(Value::as_str).unwrap_or_default();
                let market = item
                    .get("MktNum")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if code.is_empty() || market.is_empty() {
                    continue;
                }
                format!("{market}.{code}")
            }
        };
        // 同一只标的偶尔会重复出现（比如同时命中代码和简称）。
        if hits.iter().any(|hit| hit.secid == secid) {
            continue;
        }
        hits.push(WatchItem {
            secid,
            name,
            group: String::new(),
        });
    }
    hits
}

fn parse_quotes(body: &Value) -> Vec<Quote> {
    let diff = body.get("data").and_then(|data| data.get("diff"));
    let items: Vec<&Value> = match diff {
        Some(Value::Array(list)) => list.iter().collect(),
        // 少数接口会把 diff 返回成 {"0": {...}} 形式，一并兼容。
        Some(Value::Object(map)) => map.values().collect(),
        _ => Vec::new(),
    };
    items.into_iter().filter_map(quote_from).collect()
}

fn quote_from(item: &Value) -> Option<Quote> {
    let code = item.get("f12")?.as_str()?;
    let market = num(item.get("f13")?)? as i64;
    let decimals = item
        .get("f1")
        .and_then(num)
        .map(|value| value as usize)
        .unwrap_or(2)
        .min(6);

    Some(Quote {
        secid: format!("{market}.{code}"),
        name: text(item, "f14"),
        price: item.get("f2").and_then(num),
        change_pct: item.get("f3").and_then(num),
        change: item.get("f4").and_then(num),
        decimals,
    })
}

/// 五档：卖一~卖五是 f39/f37/f35/f33/f31，买一~买五是 f19/f17/f15/f13/f11，
/// 各自后面那个偶数号是委托量（手）。整组要 `DETAIL_FIELDS` 里的 `f531` 才换得
/// 出来，换出来了也可能整组是 `-`：指数板块没有盘口，个股在时段外也不给。
///
/// 末尾过一遍 `settle`：指数和板块没有盘口，可 f191 / f192 照样回 0 而不是 `-`，
/// 不折掉就会在界面上摆出「委比 0.00%」这种看着像真的假数字。
fn parse_book(data: &Value) -> Book {
    let level = |price: &str, volume: &str| Level {
        price: data.get(price).and_then(num),
        volume: data.get(volume).and_then(num),
    };
    Book {
        asks: [
            ("f39", "f40"),
            ("f37", "f38"),
            ("f35", "f36"),
            ("f33", "f34"),
            ("f31", "f32"),
        ]
        .map(|(price, volume)| level(price, volume))
        .to_vec(),
        bids: [
            ("f19", "f20"),
            ("f17", "f18"),
            ("f15", "f16"),
            ("f13", "f14"),
            ("f11", "f12"),
        ]
        .map(|(price, volume)| level(price, volume))
        .to_vec(),
        ratio: data.get("f191").and_then(num),
        diff: data.get("f192").and_then(num),
    }
    .settle()
}

fn text(item: &Value, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// 停牌或未开盘时字段可能是字符串 `"-"`，这里统一转成 `None`。
fn num(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => super::number(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_order_starts_from_last_winner() {
        static HOSTS: Hosts = Hosts::new(&["a", "b", "c"]);
        let names = || {
            HOSTS
                .order()
                .into_iter()
                .map(|(_, host)| host)
                .collect::<Vec<_>>()
        };

        // 没试过之前按原顺序，主站排头。
        assert_eq!(names(), ["a", "b", "c"]);
        // 主站挂了、备用站通了之后，下次先问备用站，剩下的仍按原顺序补齐。
        HOSTS.win(1);
        assert_eq!(names(), ["b", "c", "a"]);
        HOSTS.win(2);
        assert_eq!(names(), ["c", "a", "b"]);
        // 每台都只出现一次，不能因为轮转把哪台漏掉或试两遍。
        assert_eq!(HOSTS.order().len(), 3);
    }

    /// 刚坏掉的那台要坐一会儿冷板凳：`interval_secs = 1` 时，一秒一次地去戳一台
    /// 已经把我们掐了的主机，只会让封禁一直续着。罚时里它排最后，但仍然在队里
    /// ——全都被罚时也得有得试。
    #[test]
    fn a_failed_host_goes_to_the_back_of_the_queue() {
        static HOSTS: Hosts = Hosts::new(&["a", "b"]);
        let names = || {
            HOSTS
                .order()
                .into_iter()
                .map(|(_, host)| host)
                .collect::<Vec<_>>()
        };

        assert_eq!(names(), ["a", "b"]);
        // a 刚坏掉：这一段时间里让 b 先上，a 仍然留在队尾。
        HOSTS.lose(0);
        assert_eq!(names(), ["b", "a"]);
        // 两台都坏了也不能一台都不试。
        HOSTS.lose(1);
        assert_eq!(HOSTS.order().len(), 2);
        // 通了一次就把罚时清掉，下次它还是排头。
        HOSTS.win(0);
        assert_eq!(names()[0], "a");
    }

    /// 分时和 K 线各有一组接入点，各记各的偏好，谁也别动到谁。
    ///
    /// 这两个接口以前共用一组，于是分时在 `push2delay` 上成功一次就把偏好挪过去，
    /// 之后每次 K 线都落在那台上——而它的 K 线永远是一份空数组。
    #[test]
    fn trends_and_klines_keep_separate_preferences() {
        let before = KLINES.preferred.load(Ordering::Relaxed);
        TRENDS.win(TRENDS.list.len() - 1);
        assert_eq!(KLINES.preferred.load(Ordering::Relaxed), before);
        TRENDS.win(0);

        // `push2delay` 只该出现在分时那组里：K 线路径它也认，但拿 200 回
        // `{"dktotal":0,"klines":[]}`，进了轮转就是个不声不响的坑。
        assert!(TRENDS.list.contains(&"push2delay.eastmoney.com"));
        assert!(!KLINES.list.contains(&"push2delay.eastmoney.com"));
        assert!(!KLINES.list.is_empty());
    }

    /// 空的 `klines` 必须当失败算，不能解析成一段「成功但零根」的 K 线。
    ///
    /// `push2delay` 就是这么回的：HTTP 200、`rc` 是 0、`data` 也在，只有数组是空
    /// 的。放过去的话上层看到一次成功的刷新，界面就永远停在「正在获取 K 线…」。
    #[test]
    fn empty_klines_are_a_hard_error() {
        let body: Value = serde_json::from_str(
            r#"{"rc":0,"rt":17,"data":{"code":"000636","market":0,"name":"风华高科",
                "decimal":2,"dktotal":0,"preKPrice":0.0,"klines":[]}}"#,
        )
        .unwrap();
        let err =
            non_empty_klines(&body, "push2delay.eastmoney.com").expect_err("空数组必须是错误");
        // 报错里要带主机名，不然换了几台之后没法知道是哪台在骗人。
        assert!(err.to_string().contains("push2delay.eastmoney.com"));
        // 真放它过去的话，解析出来就是这么一段谁都看不出毛病的空 K 线。
        let data = body.get("data").unwrap();
        assert!(
            parse_klines(data, "0.000636", Period::Day)
                .candles
                .is_empty()
        );

        // `data` 整个是 null、或者压根没有 klines 这一列，一样算失败。
        let null: Value = serde_json::from_str(r#"{"rc":0,"data":null}"#).unwrap();
        assert!(non_empty_klines(&null, "host").is_err());
        let bare: Value = serde_json::from_str(r#"{"data":{"dktotal":0}}"#).unwrap();
        assert!(non_empty_klines(&bare, "host").is_err());

        // 有一根就算数。
        let one: Value = serde_json::from_str(
            r#"{"data":{"klines":["2026-09-02,50.04,50.49,51.30,48.87,936208,4673835078.49,4.68,-2.66,-1.38,8.16"]}}"#,
        )
        .unwrap();
        assert!(non_empty_klines(&one, "push2his.eastmoney.com").is_ok());
    }

    /// 涨停跌停只有 A 股读得出这个含义：港股和美股那两列返回的是 52 周高低，
    /// 照 A 股的口径显示就是明摆着的假数据。
    #[test]
    fn price_limits_only_apply_to_a_shares() {
        let a: Value = serde_json::from_str(r#"{"f51":57.06,"f52":46.68}"#).unwrap();
        assert_eq!(price_limits(&a, "0.000636"), (Some(57.06), Some(46.68)));
        assert_eq!(price_limits(&a, "1.600519"), (Some(57.06), Some(46.68)));
        // 苹果的 f51/f52 就是它的 f174/f175，一个字都不差。
        let us: Value = serde_json::from_str(r#"{"f51":344.3,"f52":224.89}"#).unwrap();
        assert_eq!(price_limits(&us, "105.AAPL"), (None, None));
        assert_eq!(price_limits(&us, "116.00700"), (None, None));
        assert_eq!(price_limits(&us, "90.BK0459"), (None, None));
        // 时段外这两列是 `-`，A 股也得给出「没有」。
        let closed: Value = serde_json::from_str(r#"{"f51":"-","f52":"-"}"#).unwrap();
        assert_eq!(price_limits(&closed, "0.000636"), (None, None));
    }

    /// 真去问一次东财，把 K 线的每一档都拿一遍。默认不跑（`#[ignore]`），要网络。
    ///
    /// 直接问 `east`，不走 `MarketClient`——那边现在是腾讯优先，东财坏着也照样返回
    /// 数据，拿它验不出这一头的死活。留着是因为「K 线拿不到」这个毛病查了很久，根子
    /// 在 HTTP 版本上：`push2his` / `push2` 在 ALPN 里答应 `h2`，然后它俩的 HTTP/2 一
    /// 说就崩，连接直接被掐，`MarketClient::new` 里那句 `.http1_only()` 就是为它加的。
    /// 跑 `cargo test -- --ignored live_east_klines --nocapture`。
    #[tokio::test]
    #[ignore = "要联网"]
    async fn live_east_klines() {
        let client = crate::market::MarketClient::new().expect("HTTP 客户端");
        for period in Period::ALL.into_iter().filter(|p| *p != Period::Trend) {
            match klines(client.raw(), "0.000636", period).await {
                Ok(klines) => println!(
                    "{}：{} 根，{} → {}",
                    period.label(),
                    klines.candles.len(),
                    klines.candles.first().map_or("", |candle| &candle.time),
                    klines.candles.last().map_or("", |candle| &candle.time),
                ),
                Err(err) => panic!("{} 拉取失败：{err:#}", period.label()),
            }
        }
    }

    #[test]
    fn parses_suspended_fields() {
        let body: Value = serde_json::from_str(
            r#"{"data":{"diff":[{"f1":2,"f2":"-","f3":"-","f12":"600519","f13":1,"f14":"贵州茅台"}]}}"#,
        )
        .unwrap();
        let quotes = parse_quotes(&body);
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].secid, "1.600519");
        assert_eq!(quotes[0].price_text(), "--");
        assert_eq!(quotes[0].trend(), crate::market::Trend::Flat);
    }

    #[test]
    fn formats_live_fields() {
        let body: Value = serde_json::from_str(
            r#"{"data":{"diff":[{"f1":2,"f2":3959.64,"f3":0.08,"f4":3.07,"f12":"000001","f13":1,"f14":"上证指数"}]}}"#,
        )
        .unwrap();
        let quote = &parse_quotes(&body)[0];
        assert_eq!(quote.secid, "1.000001");
        assert_eq!(quote.price_text(), "3959.64");
        assert_eq!(quote.change_text(), "+3.07");
        assert_eq!(quote.pct_text(), "+0.08%");
        assert_eq!(quote.trend(), crate::market::Trend::Up);
    }

    #[test]
    fn parses_five_levels_and_ignores_missing_ones() {
        let data: Value = serde_json::from_str(
            r#"{"f39":10.5,"f40":120,"f37":10.4,"f38":80,"f19":10.3,"f20":300,"f17":"-","f18":"-","f191":33.3}"#,
        )
        .unwrap();
        let book = parse_book(&data);
        assert_eq!(book.asks[0].price, Some(10.5));
        assert_eq!(book.asks[0].volume, Some(120.0));
        assert_eq!(book.bids[0].price, Some(10.3));
        // 没给的档位是空的，不能当成 0 价挂单。
        assert_eq!(book.bids[1].price, None);
        assert_eq!(book.ratio, Some(33.3));
        assert!(!book.is_empty());
    }

    #[test]
    fn missing_book_folds_to_empty() {
        let data: Value = serde_json::from_str(r#"{"f43":10.0}"#).unwrap();
        assert!(parse_book(&data).is_empty());
    }

    /// 五档的一份真实报文（2026-09-03 11:13 连续竞价时段，`push2delay` 上抓的，
    /// 字段表带了 `f531`）。
    ///
    /// 两边的号数都是倒着走的：卖一 f39 往回数到卖五 f31，买一 f19 往回数到买五
    /// f11。照号数从小到大读会把两把梯子一齐倒过来，倒过来还挺像真的，所以把整
    /// 把梯子钉在这儿：卖一最便宜、卖五最贵，买一最贵、买五最便宜，卖一恒高于买
    /// 一。委比委差是接口给的，正好拿两边的委托量验算一遍。
    #[test]
    fn parses_the_five_levels_in_ladder_order() {
        let data: Value = serde_json::from_str(
            r#"{"f11":51.09,"f12":3,"f13":51.1,"f14":47,"f15":51.11,"f16":1,
                "f17":51.12,"f18":45,"f19":51.14,"f20":1,
                "f31":51.2,"f32":656,"f33":51.19,"f34":128,"f35":51.18,"f36":238,
                "f37":51.17,"f38":221,"f39":51.16,"f40":6,
                "f191":-85.59,"f192":-1152,
                "f43":51.14,"f57":"000636","f58":"风华高科","f59":2}"#,
        )
        .unwrap();
        let book = detail_from(&data, "0.000636").book;

        // 头一档先钉死：卖一是 f39/f40，买一是 f19/f20。
        assert_eq!(book.asks[0].price, Some(51.16));
        assert_eq!(book.asks[0].volume, Some(6.0));
        assert_eq!(book.bids[0].price, Some(51.14));
        assert_eq!(book.bids[0].volume, Some(1.0));
        // 再钉整把梯子：卖盘从卖一往上抬，买盘从买一往下落。
        let prices =
            |side: &[Level]| -> Vec<f64> { side.iter().filter_map(|level| level.price).collect() };
        let lots =
            |side: &[Level]| -> Vec<f64> { side.iter().filter_map(|level| level.volume).collect() };
        assert_eq!(prices(&book.asks), [51.16, 51.17, 51.18, 51.19, 51.2]);
        assert_eq!(prices(&book.bids), [51.14, 51.12, 51.11, 51.1, 51.09]);
        assert_eq!(lots(&book.asks), [6.0, 221.0, 238.0, 128.0, 656.0]);
        assert_eq!(lots(&book.bids), [1.0, 45.0, 1.0, 47.0, 3.0]);
        // 卖一高于买一，两边读串了这一句先炸。
        assert!(book.asks[0].price > book.bids[0].price);

        // 委差 = 买 − 卖：买 97 手、卖 1249 手，和接口给的 f192 一手不差。
        let sum = |side: Vec<f64>| -> f64 { side.iter().sum() };
        let (bid, ask) = (sum(lots(&book.bids)), sum(lots(&book.asks)));
        assert_eq!((bid, ask), (97.0, 1249.0));
        assert_eq!(book.diff, Some(bid - ask));
        // 委比是同一对数算出来的百分比，f191 只是四舍五入到了两位。
        let ratio = (bid - ask) / (bid + ask) * 100.0;
        let given = book.ratio.expect("委比要有值");
        assert!((given - ratio).abs() < 0.01, "{given} vs {ratio}");
        assert!(!book.is_empty());
    }

    /// 「没有盘口」有三副面孔，谁都不许混成有盘口。
    ///
    /// 一副是字段表里少了 `f531`，五档那 20 列整组缺席（2026-09-03 11:23 抓的，
    /// 要 59 列只回来 39 列）；一副是指数那样列都在、值是 `-`（11:15 抓的）；还有
    /// 恒生指数，价格全是 `-`，f20 / f40 偏偏是两个九位数（11:32 抓的）。三份的委
    /// 比委差都照给：第一份是 -78.86 这种像真的真值，第二份是 0，第三份的 9.8 还
    /// 能和 f192 对上账。照单收下就是一张一档都排不出来、却写着「委比 -78.86%」的
    /// 盘口卡片，行情台上空着一大块。一档都没有就当没盘口，委比委差跟着折掉，卡
    /// 片整块不出现，那一列全让给成交明细——指数和板块一直是这么过来的。
    #[test]
    fn a_snapshot_without_the_levels_is_not_a_book() {
        let bare: Value = serde_json::from_str(
            r#"{"f43":51.33,"f44":51.7,"f45":49.39,"f46":50.35,"f47":643025,
                "f48":3251162594.96,"f57":"000636","f58":"风华高科","f59":2,
                "f60":49.78,"f71":50.56,"f191":-78.86,"f192":-194}"#,
        )
        .unwrap();
        let detail = detail_from(&bare, "0.000636");
        assert!(detail.book.is_empty());
        assert!(detail.book.asks.is_empty() && detail.book.bids.is_empty());
        assert_eq!((detail.book.ratio, detail.book.diff), (None, None));
        // 缺盘口不该带累别的列，行情台上的数字照旧。
        assert_eq!(detail.price, Some(51.33));
        assert_eq!(detail.average_price, Some(50.56));
        // 这一份就是把 `f531` 从字段表里拿掉的结果，那把钥匙一并钉在这儿。
        assert!(DETAIL_FIELDS.split(',').any(|field| field == "f531"));

        let index: Value = serde_json::from_str(
            r#"{"f11":"-","f12":"-","f13":"-","f14":"-","f15":"-","f16":"-",
                "f17":"-","f18":"-","f19":"-","f20":"-",
                "f31":"-","f32":"-","f33":"-","f34":"-","f35":"-","f36":"-",
                "f37":"-","f38":"-","f39":"-","f40":"-",
                "f191":0.0,"f192":0,
                "f43":3959.58,"f57":"000001","f58":"上证指数","f59":2}"#,
        )
        .unwrap();
        let book = detail_from(&index, "1.000001").book;
        assert!(book.is_empty());
        assert!(book.asks.is_empty() && book.bids.is_empty());
        assert_eq!((book.ratio, book.diff), (None, None));

        // 恒生指数最刁：价格一档没有，f20 / f40 却是买 40.34 亿、卖 33.14 亿两个
        // 九位数，差额正好是 f192。「有没有盘口」只认价格，跟着委托量走就要被这
        // 一份骗出一张五行全空的卡片。
        let hsi: Value = serde_json::from_str(
            r#"{"f11":"-","f12":"-","f13":"-","f14":"-","f15":"-","f16":"-",
                "f17":"-","f18":"-","f19":"-","f20":4034471360,
                "f31":"-","f32":"-","f33":"-","f34":"-","f35":"-","f36":"-",
                "f37":"-","f38":"-","f39":"-","f40":3314318336,
                "f191":9.8,"f192":720153024}"#,
        )
        .unwrap();
        assert!(parse_book(&hsi).is_empty());
    }

    /// 深市个股的一份真实快照（2026-09-02 收盘后抓的）。
    ///
    /// 能验算的都在这儿钉住：内盘 + 外盘 = 成交量，均价 = 成交额 / 成交量，
    /// 换手 = 成交量 × 100 / 流通股，市净 ≈ 最新价 / 每股净资产，涨跌停 = 昨收
    /// × 1.1 / 0.9。哪天东财把某一列挪了号，这些等式会第一个不成立。
    #[test]
    fn parses_a_shenzhen_snapshot() {
        let data: Value = serde_json::from_str(
            r#"{"f43":49.78,"f44":51.3,"f45":48.87,"f46":50.04,"f47":1136697,
                "f48":5677439349.59,"f49":591754,"f50":0.96,"f51":57.06,"f52":46.68,
                "f57":"000636","f58":"风华高科","f59":2,"f60":51.87,"f71":49.95,
                "f84":1147490419.0,"f85":1147489969.0,"f92":10.9360583,
                "f116":57122073057.82,"f117":57122050656.82,"f161":544943,
                "f162":98.38,"f163":201.62,"f164":140.42,"f167":4.51,"f168":9.91,
                "f169":-2.09,"f170":-4.03,"f171":4.68,"f174":83.9,"f175":13.88,
                "f191":69.83,"f192":5541,
                "f482":"-","f483":"-","f485":"-","f486":"-","f487":"-","f489":"-"}"#,
        )
        .unwrap();
        let detail = detail_from(&data, "0.000636");

        assert_eq!(detail.name, "风华高科");
        assert_eq!(detail.code, "000636");
        assert_eq!(detail.decimals, 2);
        assert_eq!(detail.price, Some(49.78));
        // 昨收 51.87 -> ±10%。
        assert_eq!(detail.limit_up, Some(57.06));
        assert_eq!(detail.limit_down, Some(46.68));
        // 均价 = 5677439349.59 / (1136697 × 100)。
        assert_eq!(detail.average_price, Some(49.95));
        // 内 + 外 = 成交量，一手不差。
        assert_eq!(
            detail
                .inner_volume
                .zip(detail.outer_volume)
                .map(|(a, b)| a + b),
            detail.volume
        );
        assert_eq!(detail.year_high, Some(83.9));
        assert_eq!(detail.year_low, Some(13.88));
        assert_eq!(detail.float_cap, Some(57122050656.82));
        assert_eq!(detail.float_shares, Some(1147489969.0));
        assert_eq!(
            (detail.pe, detail.pe_static, detail.pe_ttm),
            (Some(98.38), Some(201.62), Some(140.42))
        );
        assert_eq!(detail.pb, Some(4.51));
        assert_eq!(detail.net_asset, Some(10.9360583));
        // 收盘后这一份没有五档，盘口整个折掉，委比委差不能拿 0 顶上。
        assert!(detail.book.is_empty());
        assert_eq!(detail.book.ratio, None);
        // A 股没有盘前盘后，那一块不该出现。
        assert!(
            detail
                .stat_groups()
                .iter()
                .all(|group| group.items[0].0 != "盘前")
        );
    }

    /// 美股的一份真实快照（同一天抓的，当时正在盘前）。
    ///
    /// 美股这边有三处和 A 股不一样，都得钉住：f51/f52 不是涨跌停而是 52 周高低，
    /// 市盈率（动）整列缺席、只有静态和 TTM，另外多出 f482–f489 那组盘前盘后。
    #[test]
    fn parses_a_us_snapshot_with_pre_and_post_market() {
        let data: Value = serde_json::from_str(
            r#"{"f43":325.13,"f44":327.3,"f45":314.73,"f46":316.98,"f47":53167388,
                "f48":17230884864.0,"f49":23015948,"f50":1.54,"f51":344.3,"f52":224.89,
                "f57":"AAPL","f58":"苹果","f59":3,"f60":316.85,"f71":324.128,
                "f84":14594180000.0,"f85":14594180000.0,"f92":7.3673204,
                "f116":4745005743400.0,"f117":4745005743400.0,"f161":30151440,
                "f162":"-","f163":42.36,"f164":36.8,"f167":44.13,"f168":0.36,
                "f169":8.28,"f170":2.61,"f171":3.97,"f174":344.3,"f175":224.89,
                "f191":84.62,"f192":440,
                "f482":324.745,"f483":-0.12,"f485":47643,
                "f486":325.15,"f487":0.01,"f489":9386357}"#,
        )
        .unwrap();
        let detail = detail_from(&data, "105.AAPL");

        assert_eq!(detail.name, "苹果");
        assert_eq!(detail.decimals, 3);
        // f51/f52 和 f174/f175 一模一样，说明它们不是涨跌停，别当涨跌停用。
        assert_eq!((detail.limit_up, detail.limit_down), (None, None));
        assert_eq!(detail.year_high, Some(344.3));
        assert_eq!(detail.year_low, Some(224.89));
        // 美股不给动态市盈率，静态和 TTM 有。
        assert_eq!(detail.pe, None);
        assert_eq!((detail.pe_static, detail.pe_ttm), (Some(42.36), Some(36.8)));

        assert_eq!(detail.pre_market, Some(324.745));
        assert_eq!(detail.pre_market_pct, Some(-0.12));
        assert_eq!(detail.pre_market_volume, Some(47643.0));
        assert_eq!(detail.post_market, Some(325.15));
        assert_eq!(detail.post_market_pct, Some(0.01));
        assert_eq!(detail.post_market_volume, Some(9386357.0));
        // 涨跌幅是拿收盘价 325.13 当基准算的，两边都对得上。
        assert_eq!(
            detail
                .pre_market
                .zip(detail.price)
                .map(|(pre, last)| pre < last),
            Some(true)
        );

        let group = detail
            .stat_groups()
            .into_iter()
            .find(|group| group.items[0].0 == "盘前")
            .expect("美股要有盘前盘后这一块");
        assert_eq!(group.items[0], ("盘前", "324.745".to_string()));
        assert_eq!(group.items[1], ("盘前涨跌", "-0.12%".to_string()));
    }

    /// 解析器读的每一列都得真的向接口要过——漏一个的后果是那一格永远 `--`，
    /// 而报文里明明有，排查起来最费神。
    #[test]
    fn detail_fields_cover_every_column_we_read() {
        for field in [
            "f43", "f44", "f45", "f46", "f47", "f48", "f49", "f50", "f51", "f52", "f57", "f58",
            "f59", "f60", "f71", "f84", "f85", "f92", "f116", "f117", "f161", "f162", "f163",
            "f164", "f167", "f168", "f169", "f170", "f171", "f174", "f175", "f191", "f192", "f482",
            "f483", "f485", "f486", "f487", "f489",
        ] {
            assert!(
                DETAIL_FIELDS.split(',').any(|want| want == field),
                "{field} 漏在 DETAIL_FIELDS 外面了"
            );
        }
        // 五档那 20 列也在同一张表里。
        for field in 11..=20 {
            assert!(DETAIL_FIELDS.contains(&format!("f{field},")), "f{field}");
        }
    }

    #[test]
    fn parses_trend_rows() {
        let rows: Vec<Value> = serde_json::from_str(
            r#"["2026-08-28 09:30,10.0,10.1,10.2,9.9,100,1000,10.05",
                "2026-08-28 09:31,10.1,10.3,10.4,10.0,200,2000,10.15",
                "坏行"]"#,
        )
        .unwrap();
        let series = parse_trends(&rows);
        assert_eq!(series.price, vec![10.1, 10.3]);
        assert_eq!(series.average, vec![10.05, 10.15]);
        assert_eq!(series.times, vec!["09:30", "09:31"]);
        // 第 6 列是这一分钟的成交量，行情台的量柱按它画。
        assert_eq!(series.volume, vec![100.0, 200.0]);
    }

    #[test]
    fn parses_trade_rows() {
        let rows: Vec<Value> = serde_json::from_str(
            r#"["11:29:33,53.07,35,16,1",
                "11:29:36,53.05,102,33,2",
                "11:30:00,53.03,1177,0,4",
                "坏行",
                "11:30:02,坏价,85,0,2"]"#,
        )
        .unwrap();
        let trades = parse_trades(&rows);
        // 价格解析不出来的那两行直接丢掉。
        assert_eq!(trades.len(), 3);
        assert_eq!(trades[0].time, "11:29:33");
        assert_eq!(trades[0].price, 53.07);
        assert_eq!(trades[0].lots, 35.0);
        // 1 是主动卖、2 是主动买，别照直觉写反。
        assert_eq!(trades[0].side, Side::Sell);
        assert_eq!(trades[1].side, Side::Buy);
        // 中性盘（板块只有这一种）性质是 4。
        assert_eq!(trades[2].side, Side::Even);
        assert_eq!(trades[2].lots, 1177.0);
    }

    /// 报文里的列序是「开收高低」，不是直觉上的「开高低收」。读反了每根蜡烛
    /// 的实体都会上下颠倒，而且颠倒得很像真的，所以钉死在这里。
    #[test]
    fn parses_kline_rows_in_open_close_high_low_order() {
        let data: Value = serde_json::from_str(
            r#"{"decimal":2,"preKPrice":55.45,"klines":[
                "2026-09-01,55.59,51.87,56.09,51.87,1085287,5747719825.64,7.55,-7.18,-4.01,9.46",
                "2026-09-02,50.04,50.49,51.30,48.87,936208,4673835078.49,4.68,-2.66,-1.38,8.16",
                "坏行",
                "2026-09-03,坏价,1,2,3"]}"#,
        )
        .unwrap();
        let series = parse_klines(&data, "0.000636", Period::Day);

        // 解析不出来的两行丢掉，剩下的按报文顺序（早的在前）。
        assert_eq!(series.candles.len(), 2);
        assert_eq!(series.decimals, 2);
        assert_eq!(series.prev_close, Some(55.45));

        let candle = &series.candles[1];
        assert_eq!(candle.time, "2026-09-02");
        assert_eq!(candle.open, 50.04);
        assert_eq!(candle.close, 50.49);
        assert_eq!(candle.high, 51.30);
        assert_eq!(candle.low, 48.87);
        assert_eq!(candle.volume, 936208.0);
        assert_eq!(candle.change_pct, -2.66);
        // 高低必须真的包住开收，读反了这里会先炸。
        assert!(candle.high >= candle.open.max(candle.close));
        assert!(candle.low <= candle.open.min(candle.close));

        // 第一根的参考价来自 preKPrice，后面的看上一根收盘。
        assert_eq!(series.base_of(0), Some(55.45));
        assert_eq!(series.base_of(1), Some(51.87));
        assert_eq!(series.base_of(9), None);
    }

    /// 分钟线的时间戳带「时:分」，日线只有日期——横轴标签按这个分岔。
    #[test]
    fn keeps_the_intraday_timestamp() {
        let data: Value = serde_json::from_str(
            r#"{"klines":["2026-09-02 13:45,50.09,50.40,50.44,50.09,11766,59202805.00,0.70,0.62,0.31,0.10"]}"#,
        )
        .unwrap();
        let series = parse_klines(&data, "0.000636", Period::Min5);
        assert_eq!(series.candles[0].time, "2026-09-02 13:45");
        assert!(series.period.intraday());
        // 接口没给 preKPrice / decimal 时也要能用，不能整段解析失败。
        assert_eq!(series.prev_close, None);
        assert_eq!(series.decimals, 2);
    }

    #[test]
    fn reads_search_hits() {
        let body: Value = serde_json::from_str(
            r#"{"QuotationCodeTable":{"Data":[
                {"Name":"贵州茅台","Code":"600519","MktNum":"1","QuoteID":"1.600519"},
                {"Name":"贵州茅台","Code":"600519","MktNum":"1","QuoteID":"1.600519"},
                {"Name":"茅台转债","Code":"113050","MktNum":"1"}]}}"#,
        )
        .unwrap();
        let hits = parse_search(&body);
        // 重复的那条被丢掉，没有 QuoteID 的那条按市场号拼出来。
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].secid, "1.600519");
        assert_eq!(hits[1].secid, "1.113050");
    }
}
