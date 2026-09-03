//! 异步业务核心：定时抓行情、处理界面命令、维护自选列表。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use chrono::{Datelike, Local, Timelike, Weekday};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{MissedTickBehavior, interval};
use tracing::{debug, info, warn};

use crate::config::{self, BarConfig, ChartConfig, Config, WatchItem, WindowConfig};
use crate::market::{Detail, Klines, MarketClient, Period, Quote, Trend};

/// 业务侧往界面推送更新的出口。搜索会 spawn 出去，所以要求 `Send + Sync`。
pub type UiSink = Arc<dyn Fn(UiUpdate) + Send + Sync>;

/// 界面 -> 业务。
#[derive(Debug, Clone)]
pub enum Command {
    Refresh,
    /// 任意文本（代码或名称），走解析 + 搜索。
    Add(String),
    /// 已经确定的标的，通常来自搜索结果，不用再解析一遍。
    AddItem(WatchItem),
    AddFromClipboard,
    Remove(String),
    /// 拖动排序：把这只移到自选列表里第 `to` 个位置（全局下标，界面负责换算）。
    Move {
        secid: String,
        to: usize,
    },
    /// 置顶：移到列表最前面。第一只决定托盘图标和行情条的排头。
    Pin(String),
    /// 改分组，空串 = 移出分组。
    SetGroup {
        secid: String,
        group: String,
    },
    /// 新建分组，重名忽略。
    AddGroup(String),
    RenameGroup {
        from: String,
        to: String,
    },
    /// 删掉分组，组里的标的回到未分组。
    RemoveGroup(String),
    /// 分组排序：把这个组挪到标签条上第 `to` 个位置。
    MoveGroup {
        name: String,
        to: usize,
    },
    Search(String),
    SetInterval(u64),
    SetTrayIcon(bool),
    SetSlowWhenClosed(bool),
    /// 换一整套行情条外观：行列数、字号、宽度、水平偏移都走这条。
    SetBar(BarConfig),
    /// 换一整套图表参数：均线周期和一屏根数。
    SetChart(ChartConfig),
    /// 记住行情台拖到哪、拉成多大。
    SetBoardWindow(WindowConfig),
    /// 行情台在看哪个周期。`Some` 会跟着行情一起刷 K 线，并把选择记进配置；
    /// `None` = 行情台关了，别再拉 K 线。
    SetPeriod(Option<Period>),
    /// 盯住某只标的的详情（`None` = 行情台关了，别再拉了）。
    WatchDetail(Option<String>),
    EditConfig,
    OpenConfigDir,
}

/// 业务 -> 界面。
#[derive(Debug, Clone)]
pub enum UiUpdate {
    /// 整套界面状态。和下面两个一样 `Box` 一下：它是最大的那一个，
    /// 不装箱整个枚举都得按它的大小算。
    Snapshot(Box<Snapshot>),
    Toast(String),
    /// 带上 query，界面可以据此丢掉过期的搜索结果。
    SearchResults {
        query: String,
        hits: Vec<WatchItem>,
    },
    /// 详情窗口的数据。`Box` 一下，别让整个枚举跟着变大。
    Detail(Box<Detail>),
    /// 行情台的 K 线。同样 `Box`，一段能有几百根。
    Klines(Box<Klines>),
}

/// 一行可直接渲染的行情，UI 层不需要再做任何格式化。
#[derive(Debug, Clone)]
pub struct Row {
    pub secid: String,
    pub name: String,
    pub price: String,
    pub change: String,
    pub pct: String,
    pub trend: Trend,
    pub pct_value: f64,
    /// 所属分组，空串 = 未分组。行情台的分组标签按它过滤列表。
    pub group: String,
}

impl Row {
    pub fn tooltip_line(&self) -> String {
        format!("{} {} {}", self.name, self.price, self.pct)
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub rows: Vec<Row>,
    pub interval_secs: u64,
    pub updated_at: Option<String>,
    pub error: Option<String>,
    pub bar: BarConfig,
    /// 行情台的几何。
    pub board: WindowConfig,
    /// 行情台图表的均线和一屏根数。
    pub chart: ChartConfig,
    /// 行情台正在看的周期。
    pub period: Period,
    /// 分组顺序，界面照这个排标签。
    pub groups: Vec<String>,
    /// 行情来自哪儿，写在窗口顶上。只有东方财富一家，所以它是个定值。
    pub source_label: String,
    pub show_tray_icon: bool,
    pub slow_when_closed: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            interval_secs: config::DEFAULT_INTERVAL,
            updated_at: None,
            error: None,
            bar: BarConfig::default(),
            board: WindowConfig::default(),
            chart: ChartConfig::default(),
            period: Period::default(),
            groups: Vec::new(),
            source_label: String::new(),
            show_tray_icon: false,
            slow_when_closed: true,
        }
    }
}

impl Snapshot {
    pub fn contains(&self, secid: &str) -> bool {
        self.rows.iter().any(|row| row.secid == secid)
    }

    pub fn headline_trend(&self) -> Trend {
        self.rows
            .first()
            .map(|row| row.trend)
            .unwrap_or(Trend::Flat)
    }

    pub fn headline_pct(&self) -> f64 {
        self.rows.first().map(|row| row.pct_value).unwrap_or(0.0)
    }
}

pub async fn run(mut commands: UnboundedReceiver<Command>, ui: UiSink) {
    let cfg = match Config::load_or_init().await {
        Ok(cfg) => cfg,
        Err(err) => {
            warn!("读取配置失败，改用默认自选：{err:#}");
            Config::seeded()
        }
    };

    // 数据源只有东方财富一家，客户端本身不再挑源。
    let client = match MarketClient::new() {
        Ok(client) => client,
        Err(err) => {
            ui(UiUpdate::Toast(format!(
                "HTTP 客户端初始化失败：{}",
                brief(&err)
            )));
            return;
        }
    };

    let mut core = Core {
        client,
        cfg,
        quotes: HashMap::new(),
        updated_at: None,
        error: None,
        last_mtime: config::modified_at().await,
        detail: None,
        chart: None,
        klines: None,
        ui,
    };
    // 先把配置里的自选推上去，界面不用等第一次网络往返才有内容。
    core.push();

    // 两个独立的 ticker：一个抓行情，一个盯配置文件 mtime。
    let mut tick_interval = 0u64;
    let mut ticker = interval(Duration::from_secs(1));
    let mut config_probe = interval(Duration::from_secs(2));
    config_probe.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        // 间隔变了（用户改设置，或进出交易时段）就重建 ticker。
        // 新建的 interval 首次 tick 会立即触发，正好用来做启动时的首次拉取。
        let wanted = core.effective_interval();
        if wanted != tick_interval {
            tick_interval = wanted;
            ticker = interval(Duration::from_secs(wanted));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        }

        tokio::select! {
            _ = ticker.tick() => {
                core.refresh().await;
                core.push();
                core.refresh_detail().await;
                core.refresh_klines().await;
            }
            _ = config_probe.tick() => {
                core.reload_if_changed().await;
            }
            Some(command) = commands.recv() => {
                core.handle(command).await;
            }
        }
    }
}

struct Core {
    client: MarketClient,
    cfg: Config,
    quotes: HashMap<String, Quote>,
    updated_at: Option<String>,
    error: Option<String>,
    last_mtime: Option<SystemTime>,
    /// 详情窗口正在看的标的，`None` 表示窗口关着。
    detail: Option<String>,
    /// 行情台正在看的周期，`None` 表示行情台关着（不拉 K 线）。
    chart: Option<Period>,
    /// 上一次 K 线抓取的节流状态，见 `refresh_klines`。
    klines: Option<KlineFetch>,
    ui: UiSink,
}

/// K 线抓取的节流状态：上次问的是哪一段、什么时候问的、连着失败了几回。
struct KlineFetch {
    key: (String, Period),
    at: Instant,
    misses: u32,
}

/// 同一段 K 线最短隔多久再问一次。
///
/// 日线一天才多一根，分钟线也是一根一根地长，跟着行情的节奏（`interval_secs` 可以
/// 低到 1 秒）去问纯属白问。更要命的是东财会因为这个频率把 IP 掐掉：之后连 TLS
/// 握手都被直接重置，连带把本来好着的那几台一起拖下水。所以按周期给一个下限，
/// 切标的 / 切周期 / 手动刷新那种用户动作不受它管。
fn kline_cooldown(period: Period) -> Duration {
    match period {
        Period::Min5 => Duration::from_secs(30),
        _ => Duration::from_secs(60),
    }
}

/// 连着拉不到时退避多久：5 秒起步、每次翻倍、封顶 5 分钟。
///
/// 被掐了之后接着猛问只会让封禁续下去，退避是让它有机会消气。
fn kline_backoff(misses: u32) -> Duration {
    Duration::from_secs((5u64 << misses.min(6)).min(300))
}

impl Core {
    fn push(&self) {
        (self.ui)(UiUpdate::Snapshot(Box::new(self.snapshot())));
    }

    /// 注意调用顺序：先 `push()` 再 `toast()`，否则提示会被快照冲掉。
    fn toast(&self, message: impl Into<String>) {
        (self.ui)(UiUpdate::Toast(message.into()));
    }

    fn snapshot(&self) -> Snapshot {
        let rows = self
            .cfg
            .stocks
            .iter()
            .map(|item| match self.quotes.get(&item.secid) {
                Some(quote) => Row {
                    secid: item.secid.clone(),
                    name: if quote.name.is_empty() {
                        item.display_name()
                    } else {
                        quote.name.clone()
                    },
                    price: quote.price_text(),
                    change: quote.change_text(),
                    pct: quote.pct_text(),
                    trend: quote.trend(),
                    pct_value: quote.change_pct.unwrap_or(0.0),
                    group: item.group.clone(),
                },
                None => Row {
                    secid: item.secid.clone(),
                    name: item.display_name(),
                    price: "--".to_string(),
                    change: "--".to_string(),
                    pct: "--".to_string(),
                    trend: Trend::Flat,
                    pct_value: 0.0,
                    group: item.group.clone(),
                },
            })
            .collect();

        Snapshot {
            rows,
            interval_secs: self.cfg.interval_secs,
            updated_at: self.updated_at.clone(),
            error: self.error.clone(),
            bar: self.cfg.bar.clone(),
            board: self.cfg.board.clone(),
            chart: self.cfg.chart.clone(),
            period: Period::of_key(&self.cfg.board_period).unwrap_or_default(),
            groups: self.cfg.groups.clone(),
            source_label: self.client.source_label(),
            show_tray_icon: self.cfg.show_tray_icon,
            slow_when_closed: self.cfg.slow_when_closed,
        }
    }

    /// 非交易时段把间隔拉长到至少 60 秒，避免无意义的请求。
    fn effective_interval(&self) -> u64 {
        let base = self.cfg.interval_secs.clamp(1, 3600);
        if self.cfg.slow_when_closed && !in_a_share_session(Local::now()) {
            base.max(60)
        } else {
            base
        }
    }

    async fn refresh(&mut self) {
        if self.cfg.stocks.is_empty() {
            self.quotes.clear();
            self.error = None;
            return;
        }

        let secids: Vec<String> = self.cfg.stocks.iter().map(|s| s.secid.clone()).collect();
        match self.client.quotes(&secids).await {
            Ok(list) => {
                self.error = None;
                self.updated_at = Some(Local::now().format("%H:%M:%S").to_string());
                for quote in list {
                    // 用接口返回的真实名称回填本地缓存（不立刻落盘，避免频繁写）。
                    if !quote.name.is_empty()
                        && let Some(item) =
                            self.cfg.stocks.iter_mut().find(|s| s.secid == quote.secid)
                        && item.name != quote.name
                    {
                        item.name = quote.name.clone();
                    }
                    self.quotes.insert(quote.secid.clone(), quote);
                }
            }
            Err(err) => {
                warn!("行情拉取失败：{err:#}");
                self.error = Some(brief(&err));
            }
        }
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::Refresh => {
                self.refresh().await;
                self.push();
                self.refresh_detail().await;
                // 手动刷新就是「现在就去拿」，节流让开。
                self.refetch_klines().await;
            }
            Command::Add(input) => self.add(&input).await,
            Command::AddItem(item) => self.add_item(item).await,
            Command::AddFromClipboard => match read_clipboard().await {
                Ok(text) if !text.trim().is_empty() => {
                    let input = text.trim().to_string();
                    self.add(&input).await;
                }
                Ok(_) => self.toast("剪贴板里没有文本"),
                Err(err) => self.toast(format!("读取剪贴板失败：{}", brief(&err))),
            },
            Command::Remove(secid) => {
                let before = self.cfg.stocks.len();
                self.cfg.stocks.retain(|item| item.secid != secid);
                self.quotes.remove(&secid);
                if self.cfg.stocks.len() != before {
                    self.save().await;
                    self.push();
                }
            }
            Command::Move { secid, to } => {
                let changed = self.cfg.move_item(&secid, to);
                self.commit(changed).await;
            }
            Command::Pin(secid) => {
                let changed = self.cfg.pin(&secid);
                self.commit(changed).await;
            }
            Command::SetGroup { secid, group } => {
                let changed = self.cfg.set_group(&secid, &group);
                self.commit(changed).await;
            }
            Command::AddGroup(name) => {
                let changed = self.cfg.add_group(&name);
                self.commit(changed).await;
            }
            Command::RenameGroup { from, to } => {
                let changed = self.cfg.rename_group(&from, &to);
                self.commit(changed).await;
            }
            Command::RemoveGroup(name) => {
                let changed = self.cfg.remove_group(&name);
                self.commit(changed).await;
            }
            Command::MoveGroup { name, to } => {
                let changed = self.cfg.move_group(&name, to);
                self.commit(changed).await;
            }
            Command::Search(query) => self.search(query),
            Command::SetInterval(secs) => {
                self.cfg.interval_secs = secs;
                self.save().await;
                self.push();
                self.toast(format!("刷新间隔已设为 {secs} 秒"));
            }
            Command::SetTrayIcon(show) => {
                self.cfg.show_tray_icon = show;
                self.save().await;
                self.push();
            }
            Command::SetSlowWhenClosed(slow) => {
                self.cfg.slow_when_closed = slow;
                self.save().await;
                self.push();
                self.toast(if slow {
                    "非交易时段降到 60 秒一刷"
                } else {
                    "非交易时段也按原间隔刷"
                });
            }
            Command::SetBar(bar) => {
                self.cfg.bar = bar;
                self.cfg.bar.normalize();
                self.save().await;
                self.push();
                let bar = &self.cfg.bar;
                let width = if bar.max_width == 0 {
                    "自动".to_string()
                } else {
                    format!("{}px", bar.max_width)
                };
                let summary = format!(
                    "行情条：{} 行 × {} 列 · 字号 {} · 宽 {width}",
                    bar.rows, bar.columns, bar.font_size
                );
                self.toast(summary);
            }
            Command::SetChart(chart) => {
                self.cfg.chart = chart;
                self.cfg.chart.normalize();
                self.save().await;
                self.push();
                let chart = &self.cfg.chart;
                let ma = if chart.ma.is_empty() {
                    "不画均线".to_string()
                } else {
                    let list: Vec<String> = chart.ma.iter().map(u32::to_string).collect();
                    format!("均线 {}", list.join(" / "))
                };
                let room = if chart.candles == 0 {
                    "自动".to_string()
                } else {
                    format!("{} 根", chart.candles)
                };
                self.toast(format!("图表：{ma} · 一屏 {room}"));
            }
            // 窗口位置只记不提示，用户拖窗口的时候不该被打断。
            Command::SetBoardWindow(window) => {
                if self.cfg.board != window {
                    self.cfg.board = window;
                    self.cfg.board.normalize();
                    self.save().await;
                }
            }
            Command::SetPeriod(period) => self.set_period(period).await,
            Command::WatchDetail(secid) => {
                self.detail = secid;
                self.refresh_detail().await;
                self.refetch_klines().await;
            }
            Command::EditConfig => self.reveal(config::path().ok()).await,
            Command::OpenConfigDir => self.reveal(config::config_dir().ok()).await,
        }
    }

    /// 搜索不占用主循环：抓行情的 ticker 不该被一次 8 秒超时拖住。
    fn search(&self, query: String) {
        let client = self.client.clone();
        let ui = Arc::clone(&self.ui);
        tokio::spawn(async move {
            match client.search(&query).await {
                Ok(hits) => ui(UiUpdate::SearchResults { query, hits }),
                Err(err) => {
                    warn!("搜索「{query}」失败：{err:#}");
                    ui(UiUpdate::SearchResults {
                        query,
                        hits: Vec::new(),
                    });
                    ui(UiUpdate::Toast(format!("搜索失败：{}", brief(&err))));
                }
            }
        });
    }

    async fn add(&mut self, input: &str) {
        match self.client.resolve(input).await {
            Ok(item) => self.add_item(item).await,
            Err(err) => self.toast(format!("添加失败：{}", brief(&err))),
        }
    }

    async fn add_item(&mut self, item: WatchItem) {
        if self.cfg.stocks.iter().any(|s| s.secid == item.secid) {
            self.toast(format!("「{}」已在自选中", item.display_name()));
            return;
        }
        let name = item.display_name();
        self.cfg.stocks.push(item);
        self.save().await;
        self.refresh().await;
        self.push();
        self.toast(format!("已添加「{name}」"));
    }

    /// 排序和分组这几条命令都一样：真的改了才落盘 + 推快照，没改就当没发生
    /// ——拖动排序一路上会发很多条，原地放下的那些不该反复写文件。
    async fn commit(&mut self, changed: bool) {
        if changed {
            self.save().await;
            self.push();
        }
    }

    /// 详情窗口开着的时候，跟着行情一起刷。
    async fn refresh_detail(&self) {
        let Some(secid) = &self.detail else {
            return;
        };
        match self.client.detail(secid).await {
            Ok(detail) => (self.ui)(UiUpdate::Detail(Box::new(detail))),
            Err(err) => {
                warn!("详情拉取失败：{err:#}");
                self.toast(format!("详情拉取失败：{}", brief(&err)));
            }
        }
    }

    /// 行情台换了周期：记进配置，并立刻拉一次。`None` 是窗口关了。
    ///
    /// 分时不用请求 K 线接口（它在详情里），但也要记下来——下次打开接着看，
    /// 而且 `chart` 是「行情台开着吗」的唯一依据。
    async fn set_period(&mut self, period: Option<Period>) {
        self.chart = period;
        let Some(period) = period else {
            return;
        };
        if self.cfg.board_period != period.key() {
            self.cfg.board_period = period.key().to_string();
            self.save().await;
            self.push();
        }
        self.refetch_klines().await;
    }

    /// 行情台开着、并且看的不是分时时，跟着行情一起刷 K 线——但有节流。
    ///
    /// 拉不到不弹提示：K 线是副图，图上写一句「暂无」就够了，每几秒弹一条反而会把
    /// 行情条上的提示挤掉。所以出了问题只能看日志——`STOCKBAR_LOG=debug cargo run`
    /// 会把这一路每一步都打出来。
    async fn refresh_klines(&mut self) {
        let (Some(secid), Some(period)) = (self.detail.clone(), self.chart) else {
            debug!(
                "不刷 K 线：在看的标的 {:?}，行情台的周期 {:?}",
                self.detail,
                self.chart.map(Period::label)
            );
            return;
        };
        if period == Period::Trend {
            debug!("不刷 K 线：分时走详情里的分时序列，不请求 K 线接口");
            return;
        }
        // 同一段问得太勤没意义，也会把自己送进对端的黑名单。换标的 / 换周期时
        // `key` 就变了，节流自然不拦。
        let key = (secid.clone(), period);
        let now = Instant::now();
        if let Some(last) = &self.klines
            && last.key == key
        {
            let wait = if last.misses == 0 {
                kline_cooldown(period)
            } else {
                kline_backoff(last.misses - 1)
            };
            let waited = now.duration_since(last.at);
            if waited < wait {
                tracing::trace!(
                    "{} {secid} 先歇着：等了 {:.1}s，还差 {:.1}s（连败 {} 次）",
                    period.label(),
                    waited.as_secs_f32(),
                    (wait - waited).as_secs_f32(),
                    last.misses
                );
                return;
            }
        }
        let misses = match self.client.klines(&secid, period).await {
            Ok(klines) => {
                debug!(
                    "{} {secid} 到手 {} 根，推给界面",
                    period.label(),
                    klines.candles.len()
                );
                (self.ui)(UiUpdate::Klines(Box::new(klines)));
                0
            }
            Err(err) => {
                let misses = self
                    .klines
                    .as_ref()
                    .filter(|last| last.key == key)
                    .map_or(0, |last| last.misses)
                    + 1;
                warn!(
                    "{} {secid} 拉取失败（第 {misses} 次，{:.0}s 后再试）：{err:#}",
                    period.label(),
                    kline_backoff(misses - 1).as_secs_f32()
                );
                misses
            }
        };
        self.klines = Some(KlineFetch {
            key,
            at: now,
            misses,
        });
    }

    /// 用户动作（换标的、换周期、手动刷新）要的是「现在就去拿」，把节流清掉。
    async fn refetch_klines(&mut self) {
        self.klines = None;
        self.refresh_klines().await;
    }

    async fn save(&mut self) {
        if let Err(err) = self.cfg.save().await {
            warn!("写入配置失败：{err:#}");
        }
        // 记下自己写入后的 mtime，避免把这次改动当成外部编辑再重载一遍。
        self.last_mtime = config::modified_at().await;
    }

    async fn reload_if_changed(&mut self) {
        let current = config::modified_at().await;
        if current == self.last_mtime {
            return;
        }
        self.last_mtime = current;

        match Config::load().await {
            Ok(next) => {
                if next == self.cfg {
                    return;
                }
                info!("检测到配置文件变更，重新加载");
                self.cfg = next;
                let kept: Vec<String> = self.cfg.stocks.iter().map(|s| s.secid.clone()).collect();
                self.quotes.retain(|secid, _| kept.contains(secid));
                self.refresh().await;
                self.push();
                self.toast("配置已重新加载");
            }
            Err(err) => self.toast(format!("配置文件有误：{}", brief(&err))),
        }
    }

    async fn reveal(&self, target: Option<PathBuf>) {
        match target {
            Some(path) => {
                if let Err(err) = open_path(path).await {
                    self.toast(format!("打开失败：{}", brief(&err)));
                }
            }
            None => self.toast("无法定位配置目录"),
        }
    }
}

/// A 股交易时段（前后各留几分钟余量）。不含节假日判断。
///
/// 起点取 09:15，把开盘集合竞价整段圈进来；终点 15:05 之前包含了 14:57 开始的
/// 收盘集合竞价。竞价段和连续竞价的细分在 `market::session` 里，那边是给界面
/// 标注用的，这里只管「要不要按盘中的频率刷新」，所以粗一点。
fn in_a_share_session(now: chrono::DateTime<Local>) -> bool {
    if matches!(now.weekday(), Weekday::Sat | Weekday::Sun) {
        return false;
    }
    let minute = now.hour() * 60 + now.minute();
    (9 * 60 + 15..=11 * 60 + 35).contains(&minute) || (12 * 60 + 55..=15 * 60 + 5).contains(&minute)
}

async fn read_clipboard() -> Result<String> {
    tokio::task::spawn_blocking(|| -> Result<String> {
        let mut clipboard = arboard::Clipboard::new()?;
        Ok(clipboard.get_text()?)
    })
    .await?
}

async fn open_path(path: PathBuf) -> Result<()> {
    tokio::task::spawn_blocking(move || open::that_detached(path)).await??;
    Ok(())
}

/// 把错误压缩成一行短文本，适合塞进菜单或 tooltip。
fn brief(err: &anyhow::Error) -> String {
    err.to_string()
        .lines()
        .next()
        .unwrap_or("未知错误")
        .chars()
        .take(48)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> chrono::DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("构造本地时间失败")
    }

    #[test]
    fn recognises_trading_session() {
        // 2026-08-28 是周五。
        assert!(in_a_share_session(at(2026, 8, 28, 9, 30)));
        assert!(in_a_share_session(at(2026, 8, 28, 14, 59)));
        // 午休与收盘后。
        assert!(!in_a_share_session(at(2026, 8, 28, 12, 0)));
        assert!(!in_a_share_session(at(2026, 8, 28, 20, 0)));
        // 2026-08-29 / 30 是周末。
        assert!(!in_a_share_session(at(2026, 8, 29, 10, 0)));
        assert!(!in_a_share_session(at(2026, 8, 30, 10, 0)));
    }

    #[test]
    fn snapshot_helpers_tolerate_empty_list() {
        let empty = Snapshot::default();
        assert_eq!(empty.headline_trend(), Trend::Flat);
        assert_eq!(empty.headline_pct(), 0.0);
        assert!(!empty.contains("1.000001"));
    }

    #[test]
    fn row_carries_every_column() {
        let row = Row {
            secid: "1.000001".into(),
            name: "上证指数".into(),
            price: "3959.64".into(),
            change: "+3.07".into(),
            pct: "+0.08%".into(),
            trend: Trend::Up,
            pct_value: 0.08,
            group: "宽基".into(),
        };
        // tooltip 比较紧凑，不含涨跌额和分组。
        assert_eq!(row.tooltip_line(), "上证指数 3959.64 +0.08%");
        assert_eq!(row.trend.glyph(), "▲");
    }

    /// 快照要把分组原样带到界面：标签页的顺序归配置说了算，界面不许自己排。
    /// 节流是这次「日 K 拿不到」的正解：`interval_secs = 1` 时，每秒去问一段几百根
    /// 的日线，东财很快就把 IP 掐了，之后连 TLS 握手都被重置。所以下限得比刷新
    /// 间隔粗得多，失败之后还要越等越久。
    #[test]
    fn kline_throttle_is_coarser_than_the_quote_tick() {
        // 日 / 周 / 月一天才多一根，一分钟一次都算勤快；5 分钟线长得快些，给它一半。
        assert_eq!(kline_cooldown(Period::Day), Duration::from_secs(60));
        assert_eq!(kline_cooldown(Period::Week), Duration::from_secs(60));
        assert_eq!(kline_cooldown(Period::Min60), Duration::from_secs(60));
        assert_eq!(kline_cooldown(Period::Min5), Duration::from_secs(30));
        // 每一档都得远远大于最快的刷新间隔，否则等于没节流。
        for period in Period::ALL {
            assert!(
                kline_cooldown(period) >= Duration::from_secs(30),
                "{period:?}"
            );
        }

        // 退避：5 秒起步、翻倍往上、封顶 5 分钟，而且一路不许回头。
        assert_eq!(kline_backoff(0), Duration::from_secs(5));
        assert_eq!(kline_backoff(1), Duration::from_secs(10));
        assert_eq!(kline_backoff(3), Duration::from_secs(40));
        assert_eq!(kline_backoff(6), Duration::from_secs(300));
        // 连败再多也别把移位算溢出，一律封在上限。
        assert_eq!(kline_backoff(99), Duration::from_secs(300));
        for misses in 0..99 {
            assert!(kline_backoff(misses) <= kline_backoff(misses + 1));
        }
    }

    #[test]
    fn snapshot_carries_groups_in_config_order() {
        let mut cfg = Config::seeded();
        cfg.groups = vec!["宽基".to_string(), "核心".to_string()];
        cfg.set_group("0.399006", "核心");

        let core = Core {
            client: MarketClient::new().expect("HTTP 客户端"),
            cfg,
            quotes: HashMap::new(),
            updated_at: None,
            error: None,
            last_mtime: None,
            detail: None,
            chart: None,
            klines: None,
            ui: Arc::new(|_| {}),
        };
        let snapshot = core.snapshot();

        assert_eq!(snapshot.groups, ["宽基", "核心"]);
        // 图表参数照原样带过去，界面那张设置表要拿它回填输入框。
        assert_eq!(snapshot.chart, core.cfg.chart);
        // 行里的分组跟着自选走，没分组的是空串。
        let grouped: Vec<&str> = snapshot.rows.iter().map(|row| row.group.as_str()).collect();
        assert_eq!(grouped, ["", "", "核心"]);
    }
}
