//! 自选列表持久化。配置文件被外部编辑后由 `app` 通过 mtime 轮询自动重载。

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_INTERVAL: u64 = 5;

const HEADER: &str = "\
# StockBar 配置文件（保存后几秒内会自动重新加载）
#
# secid 的格式是 <市场编号>.<代码>：
#   1.600519   沪市个股         0.300750   深市个股
#   1.000001   上证指数         0.399001   深证成指
#   100.HSI    恒生指数         100.NDX    纳斯达克
#   116.03750  港股             105.AAPL   美股
#
# secid 也可以写成 sh600519 / 600519.SH / 600519，程序会自动规范化。
# 更省事的办法：点任务栏上的行情条，在行情台里用中文搜索添加。
# name 只是本地显示缓存，联网后会被接口返回的真实名称覆盖。
# group 是所属分组，空着或不写 = 未分组；写了 groups 里没有的组名会被清空。
#
# interval_secs     刷新间隔（秒），有效范围 1~3600
#                   沪深的一级行情本身是 3 秒一笔快照，1~2 秒只是不错过任何一笔
# slow_when_closed  非交易时段自动降到 60 秒
# show_tray_icon    是否额外显示托盘图标（行情条贴不上任务栏时会自动显示）
# board_period      行情台上次看的周期，下次打开接着看
#                   trend 分时 / min5 / min60 / day / week / month
# groups            自选分组的顺序，行情台照这个排标签页。「全部」是虚拟的，不用写
#                   组名前后的空白会去掉，空的丢掉，重名去重（大小写不同算两个组）
#
# [board] 行情台窗口（拖动或缩放后自动记住，删掉这一节就回到默认位置）
#   width / height   窗口大小（96 DPI 下的像素），最小 860 × 520
#   x / y            屏幕坐标，不填就摆在工作区正中间偏上
#   topmost          压在所有窗口上面；默认关，看完就能被别的窗口盖住
#
# [bar] 任务栏行情条（主菜单的「全部设置…」里也能改，改完立刻生效）
#   enabled     总开关
#   embed       true 贴进任务栏内部；false 悬浮在任务栏上方
#   theme       auto / light / dark，窗口的配色。行情条的字色不看它，一律跟
#               真实的任务栏走，免得浅色任务栏上写出浅色字
#   font_size   字号（96 DPI 下的像素，8~28），会按显示器 DPI 缩放
#   rows        上下几行（1~3），任务栏高度不够会自动减
#   columns     左右几列（1~6），每列一只标的，宽度不够会自动减
#   max_width   最大总宽度（96 DPI 下的像素）；0 = 自动，按行列数和内容决定。
#               填了具体数字就是硬上限，装不下的标的会被压成「+N」
#   scroll      true = 装不下时自动轮播翻页，所有标的都能轮到；
#               false = 只显示前几格，剩下的压成「+N」
#   scroll_secs 轮播每页停几秒（1~60）
#   scroll_ms   翻页滑入滑出动画时长（毫秒，0~2000）；0 = 关闭动画直接切换
#   backdrop    圆角半透明底板，关掉就只剩文字
#   show_price / show_change / show_pct   显示价格 / 涨跌额 / 涨跌幅
#   offset_x    水平微调，负数往左挪
#
# [chart] 行情台的图表（设置窗口的「图表」一节里也能改）
#   ma        均线周期，按这个顺序画；留空 = 不画均线
#             单条的有效范围 2~250，重复的去掉、升序排好，最多留 4 条
#   candles   一屏画多少根 K 线；0 = 按窗口宽度自动，其余夹到 20~1000
";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchItem {
    pub secid: String,
    #[serde(default)]
    pub name: String,
    /// 所属分组名，空串 = 未分组。
    #[serde(default)]
    pub group: String,
}

impl WatchItem {
    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            self.secid.clone()
        } else {
            self.name.clone()
        }
    }

    /// secid 去掉市场前缀后的代码，列表里显示用。
    pub fn code(&self) -> &str {
        code_of(&self.secid)
    }
}

/// `1.600519` -> `600519`。没有市场前缀就原样返回。
pub fn code_of(secid: &str) -> &str {
    match secid.split_once('.') {
        Some((_, code)) if !code.is_empty() => code,
        _ => secid,
    }
}

/// 行情台窗口的位置和大小。拖动或缩放之后写回来，下次开在原地。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowConfig {
    pub width: u32,
    pub height: u32,
    /// 屏幕坐标。没记过就是 `None`，第一次打开摆到工作区正中间偏上。
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// 压在所有窗口上面。默认关着，看完就能被别的窗口盖住。
    pub topmost: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            width: 1180,
            height: 700,
            x: None,
            y: None,
            topmost: false,
        }
    }
}

impl WindowConfig {
    /// 行情台要同时排下自选、图表、盘口三栏，缩到这个下限时盘口那一栏会被自动
    /// 收起来，剩下的两栏仍然能用；再窄下去图表就没法看了。
    pub const MIN_WIDTH: u32 = 860;
    pub const MIN_HEIGHT: u32 = 520;

    pub fn normalize(&mut self) {
        self.width = self.width.clamp(Self::MIN_WIDTH, 4000);
        self.height = self.height.clamp(Self::MIN_HEIGHT, 3000);
        self.x = self.x.map(|value| value.clamp(-8000, 8000));
        self.y = self.y.map(|value| value.clamp(-8000, 8000));
    }
}

/// 任务栏行情条的外观。字段都是标量，方便整块塞进 `[bar]` 表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    pub enabled: bool,
    pub embed: bool,
    pub theme: String,
    pub font_size: u32,
    /// 上下几行（受任务栏高度限制，装不下会自动减）。
    pub rows: u32,
    /// 左右几列，每列一只标的（装不下会自动减）。
    pub columns: u32,
    /// 最大总宽度；0 = 自动，宽度只由行列数和内容决定。
    pub max_width: u32,
    /// mac 风格的圆角半透明底板。
    pub backdrop: bool,
    pub show_price: bool,
    pub show_change: bool,
    pub show_pct: bool,
    pub offset_x: i32,
    /// 装不下时自动轮播翻页，让每一只标的都能轮到。
    pub scroll: bool,
    /// 轮播每页停几秒。
    pub scroll_secs: u32,
    /// 翻页滑入滑出动画时长（毫秒），0 = 关闭动画。
    pub scroll_ms: u32,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            embed: true,
            theme: "auto".to_string(),
            font_size: 11,
            rows: 2,
            columns: 2,
            max_width: 0,
            backdrop: false,
            show_price: true,
            show_change: false,
            show_pct: true,
            offset_x: 0,
            scroll: true,
            scroll_secs: 5,
            scroll_ms: 220,
        }
    }
}

impl BarConfig {
    pub fn normalize(&mut self) {
        self.theme = self.theme.trim().to_ascii_lowercase();
        if !matches!(self.theme.as_str(), "auto" | "light" | "dark") {
            self.theme = "auto".to_string();
        }
        self.font_size = self.font_size.clamp(8, 28);
        self.rows = self.rows.clamp(1, 3);
        self.columns = self.columns.clamp(1, 6);
        // 0 是「自动」，别把它夹成下限。
        if self.max_width != 0 {
            self.max_width = self.max_width.clamp(120, 4000);
        }
        self.offset_x = self.offset_x.clamp(-4000, 4000);
        self.scroll_secs = self.scroll_secs.clamp(1, 60);
        self.scroll_ms = self.scroll_ms.min(2000);
    }
}

/// 行情台图表：均线和一屏根数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChartConfig {
    /// 均线周期，按这个顺序画；空 = 不画均线。
    pub ma: Vec<u32>,
    /// 一屏画多少根 K 线；0 = 按窗口宽度自动。
    pub candles: u32,
}

impl Default for ChartConfig {
    fn default() -> Self {
        Self {
            ma: vec![5, 10, 20],
            candles: 0,
        }
    }
}

impl ChartConfig {
    /// 一根 K 线一条均线值：周期 0 是没写满的行，先丢掉再夹范围，否则它会变成
    /// 一条毫无意义的「2 日线」。去重升序之后最多留 4 条——四条线已经够挤了。
    pub fn normalize(&mut self) {
        self.ma.retain(|period| *period != 0);
        for period in &mut self.ma {
            *period = (*period).clamp(2, 250);
        }
        self.ma.sort_unstable();
        self.ma.dedup();
        self.ma.truncate(4);
        // 0 是「按窗口宽度自动」，别把它夹成下限。
        if self.candles != 0 {
            self.candles = self.candles.clamp(20, 1000);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub interval_secs: u64,
    pub slow_when_closed: bool,
    pub show_tray_icon: bool,
    /// 行情台上次看的周期：trend / min5 / min60 / day / week / month。
    pub board_period: String,
    /// 用户自己排的分组顺序，不含「全部」这种虚拟分组。
    #[serde(default)]
    pub groups: Vec<String>,
    /// 行情台的位置和大小。
    pub board: WindowConfig,
    pub bar: BarConfig,
    /// 行情台图表的均线和一屏根数。
    pub chart: ChartConfig,
    pub stocks: Vec<WatchItem>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval_secs: DEFAULT_INTERVAL,
            slow_when_closed: true,
            show_tray_icon: false,
            board_period: "trend".to_string(),
            groups: Vec::new(),
            board: WindowConfig::default(),
            bar: BarConfig::default(),
            chart: ChartConfig::default(),
            stocks: Vec::new(),
        }
    }
}

impl Config {
    /// 首次运行时写入的默认自选。
    pub fn seeded() -> Self {
        let seed = |secid: &str, name: &str| WatchItem {
            secid: secid.to_string(),
            name: name.to_string(),
            group: String::new(),
        };
        Self {
            stocks: vec![
                seed("1.000001", "上证指数"),
                seed("0.399001", "深证成指"),
                seed("0.399006", "创业板指"),
            ],
            ..Self::default()
        }
    }

    pub async fn load() -> Result<Self> {
        let path = path()?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("读取 {} 失败", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).with_context(|| format!("解析 {} 失败", path.display()))?;
        cfg.normalize();
        Ok(cfg)
    }

    pub async fn load_or_init() -> Result<Self> {
        let path = path()?;
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Self::load().await;
        }
        let cfg = Self::seeded();
        cfg.save().await?;
        Ok(cfg)
    }

    pub async fn save(&self) -> Result<()> {
        let path = path()?;
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .with_context(|| format!("创建目录 {} 失败", dir.display()))?;
        }
        let body = toml::to_string_pretty(self).context("序列化配置失败")?;
        tokio::fs::write(&path, format!("{HEADER}\n{body}"))
            .await
            .with_context(|| format!("写入 {} 失败", path.display()))?;
        Ok(())
    }

    /// 规范 secid、去重、夹紧间隔，容忍手写配置里的各种写法。
    fn normalize(&mut self) {
        // 下限 1 秒：交易所的一级快照是 3 秒一笔，比这更密没有新数据可拿，
        // 但盯着分时看的时候 1~2 秒能保证每一笔快照都不漏。
        self.interval_secs = self.interval_secs.clamp(1, 3600);
        self.board_period = self.board_period.trim().to_ascii_lowercase();
        if crate::market::Period::of_key(&self.board_period).is_none() {
            self.board_period = "trend".to_string();
        }
        self.board.normalize();
        self.bar.normalize();
        self.chart.normalize();

        // 分组先规范好，下面才判得出标的挂在一个不存在的组上。
        for name in &mut self.groups {
            *name = name.trim().to_string();
        }
        let mut named = HashSet::new();
        self.groups
            .retain(|name| !name.is_empty() && named.insert(name.clone()));

        for item in &mut self.stocks {
            item.secid = item.secid.trim().to_string();
            if let Some(fixed) = crate::market::normalize_secid(&item.secid) {
                item.secid = fixed;
            }
            item.name = item.name.trim().to_string();
            item.group = item.group.trim().to_string();
            // 手写配置里可能留下一个已经删掉的组名。放着不管的话这只标的会
            // 卡在一个没有标签页的幽灵分组里，界面上再也点不到。
            if !item.group.is_empty() && !named.contains(&item.group) {
                item.group.clear();
            }
        }

        let mut seen = HashSet::new();
        self.stocks
            .retain(|item| !item.secid.is_empty() && seen.insert(item.secid.clone()));
    }
}

// 自选顺序和分组。都是纯的列表操作：改动了返回 true，业务侧据此决定要不要
// 落盘 + 推快照。
impl Config {
    /// 拖动排序：把 `secid` 移到第 `to` 个位置，越界就夹到两头。
    ///
    /// 是「移动」不是「交换」——中间那几只整体让位，相对次序不变；把第 5 只拖到
    /// 第 2 个位置，原来的 2~4 各往下挪一格。
    pub fn move_item(&mut self, secid: &str, to: usize) -> bool {
        let Some(from) = self.stocks.iter().position(|item| item.secid == secid) else {
            return false;
        };
        let to = to.min(self.stocks.len() - 1);
        if from == to {
            return false;
        }
        let item = self.stocks.remove(from);
        self.stocks.insert(to, item);
        true
    }

    /// 置顶：移到最前面。第一只还决定托盘图标的涨跌色和行情条的排头。
    pub fn pin(&mut self, secid: &str) -> bool {
        self.move_item(secid, 0)
    }

    /// 改分组，空串 = 移出分组。
    ///
    /// 组名不在 `groups` 里就顺手登记上：界面上把标的拖到一个新组名就该直接
    /// 成组，不必先建组再拖。
    pub fn set_group(&mut self, secid: &str, group: &str) -> bool {
        let group = group.trim().to_string();
        let Some(index) = self.stocks.iter().position(|item| item.secid == secid) else {
            return false;
        };
        if self.stocks[index].group == group {
            return false;
        }
        self.add_group(&group);
        self.stocks[index].group = group;
        true
    }

    /// 新建分组。空名字和重名（区分大小写）都忽略。
    pub fn add_group(&mut self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || self.groups.iter().any(|group| group == name) {
            return false;
        }
        self.groups.push(name.to_string());
        true
    }

    /// 分组改名，组里的标的跟着改。新名字空着、和别的组重名，或者旧名字根本
    /// 不存在，都当没发生。
    pub fn rename_group(&mut self, from: &str, to: &str) -> bool {
        let to = to.trim();
        let Some(index) = self.groups.iter().position(|group| group == from) else {
            return false;
        };
        if to.is_empty() || self.groups.iter().any(|group| group == to) {
            return false;
        }
        self.groups[index] = to.to_string();
        for item in &mut self.stocks {
            if item.group == from {
                item.group = to.to_string();
            }
        }
        true
    }

    /// 删掉分组。组里的标的回到未分组，不跟着一起删。
    pub fn remove_group(&mut self, name: &str) -> bool {
        let before = self.groups.len();
        self.groups.retain(|group| group != name);
        if self.groups.len() == before {
            return false;
        }
        for item in &mut self.stocks {
            if item.group == name {
                item.group.clear();
            }
        }
        true
    }

    /// 分组排序：把 `name` 挪到第 `to` 个位置，越界就夹到两头。
    ///
    /// 和 `move_item` 一个规矩，是「移动」不是「交换」：中间那几个整体让位，
    /// 相对次序不变。行情台的标签条照 `groups` 的顺序排，所以这就是标签顺序。
    pub fn move_group(&mut self, name: &str, to: usize) -> bool {
        let Some(from) = self.groups.iter().position(|group| group == name) else {
            return false;
        };
        let to = to.min(self.groups.len() - 1);
        if from == to {
            return false;
        }
        let group = self.groups.remove(from);
        self.groups.insert(to, group);
        true
    }
}

pub fn path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

pub fn config_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("STOCKBAR_CONFIG_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }

    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.is_empty()
        {
            return Ok(PathBuf::from(appdata).join("StockBar"));
        }
    }

    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Ok(PathBuf::from(xdg).join("stockbar"));
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return Ok(PathBuf::from(home).join(".config").join("stockbar"));
        }
    }

    bail!("无法确定配置目录，可用 STOCKBAR_CONFIG_DIR 环境变量指定")
}

pub async fn modified_at() -> Option<SystemTime> {
    let path = path().ok()?;
    tokio::fs::metadata(path).await.ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hand_written_config() {
        let mut cfg: Config = toml::from_str(
            r#"
interval_secs = 0
[[stocks]]
secid = " sh600519 "
[[stocks]]
secid = "1.600519"
name = "贵州茅台"
[[stocks]]
secid = ""
"#,
        )
        .unwrap();
        cfg.normalize();

        // 间隔被夹到下限；两种写法归一后去重；空 secid 被丢弃。
        assert_eq!(cfg.interval_secs, 1);
        assert_eq!(cfg.stocks.len(), 1);
        assert_eq!(cfg.stocks[0].secid, "1.600519");
    }

    #[test]
    fn round_trips_through_toml() {
        let cfg = Config::seeded();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn defaults_have_no_stocks() {
        // 空列表在 TOML 里会被整段省略，所以默认值必须是空的，
        // 否则用户清空自选后重载会「诈尸」。
        assert!(Config::default().stocks.is_empty());
        let parsed: Config = toml::from_str("interval_secs = 5").unwrap();
        assert!(parsed.stocks.is_empty());
    }

    #[test]
    fn clamps_bar_appearance() {
        let mut cfg: Config = toml::from_str(
            r#"
[bar]
theme = " DARK "
font_size = 99
max_width = 10
rows = 9
columns = 0
scroll_secs = 0
scroll_ms = 99999
"#,
        )
        .unwrap();
        cfg.normalize();

        assert_eq!(cfg.bar.theme, "dark");
        assert_eq!(cfg.bar.font_size, 28);
        assert_eq!(cfg.bar.max_width, 120);
        assert_eq!(cfg.bar.rows, 3);
        assert_eq!(cfg.bar.columns, 1);
        assert_eq!(cfg.bar.scroll_secs, 1);
        assert_eq!(cfg.bar.scroll_ms, 2000);
        // 没写的字段仍取默认值。
        assert!(cfg.bar.enabled && cfg.bar.embed && cfg.bar.scroll);
    }

    #[test]
    fn unknown_theme_falls_back_to_auto() {
        let mut cfg = Config::default();
        cfg.bar.theme = "彩虹色".to_string();
        cfg.normalize();
        assert_eq!(cfg.bar.theme, "auto");
    }

    #[test]
    fn zero_max_width_means_auto() {
        // 0 是「宽度自动」，不能被夹到 120，否则默认配置一上来就限死两列。
        let mut cfg = Config::default();
        assert_eq!(cfg.bar.max_width, 0);
        cfg.normalize();
        assert_eq!(cfg.bar.max_width, 0);
    }

    #[test]
    fn clamps_board_geometry() {
        let mut cfg: Config = toml::from_str(
            r#"
[board]
width = 100
height = 10000
x = -99999
"#,
        )
        .unwrap();
        cfg.normalize();

        // 下限别让窗口被拉到排不下三栏。
        assert_eq!(cfg.board.width, WindowConfig::MIN_WIDTH);
        assert_eq!(cfg.board.height, 3000);
        assert_eq!(cfg.board.x, Some(-8000));
        // 没记过位置的那一维仍然是「不指定」。
        assert_eq!(cfg.board.y, None);
    }

    /// `#[serde(default)]` 取的是 `Config::default()` 里那一份，写漏了整节
    /// `[board]` 也要开得出三栏。
    #[test]
    fn board_defaults_survive_a_missing_section() {
        let parsed: Config = toml::from_str("interval_secs = 5").unwrap();
        assert_eq!(parsed.board.width, 1180);
        assert_eq!(parsed.board.height, 700);
        assert!(parsed.board.width > WindowConfig::MIN_WIDTH);
        assert_eq!(parsed.board_period, "trend");
        assert!(parsed.groups.is_empty());
    }

    #[test]
    fn unknown_period_falls_back_to_trend() {
        let mut cfg: Config = toml::from_str("board_period = \"季K\"").unwrap();
        cfg.normalize();
        // 认不出来的周期退回分时，而不是让界面拿着空字符串去查表。
        assert_eq!(cfg.board_period, "trend");
    }

    /// 组名去空白、丢空串、去重。大小写不同算两个组——中文用户拿它当标签，
    /// 「A股」和「a股」谁也不会觉得是同一个。
    #[test]
    fn normalize_tidies_the_group_list() {
        let mut cfg: Config = toml::from_str(
            r#"
groups = [" 核心 ", "核心", "", "  ", "core", "Core"]
"#,
        )
        .unwrap();
        cfg.normalize();

        assert_eq!(cfg.groups, ["核心", "core", "Core"]);
    }

    /// 手写配置里留下一个已经删掉的组名时必须清掉：否则这只标的会卡在一个
    /// 没有标签页的幽灵分组里，界面上再也点不到。
    #[test]
    fn normalize_clears_ghost_groups() {
        let mut cfg: Config = toml::from_str(
            r#"
groups = ["核心"]
[[stocks]]
secid = "1.600519"
group = " 核心 "
[[stocks]]
secid = "0.300750"
group = "已经删掉的组"
"#,
        )
        .unwrap();
        cfg.normalize();

        // 去空白之后对得上的留着。
        assert_eq!(cfg.stocks[0].group, "核心");
        assert_eq!(cfg.stocks[1].group, "");
    }

    /// 拖动排序是「移动」不是「交换」：把第 5 只拖到第 2 个位置，中间那几只
    /// 各往下挪一格，谁也不会跳到队尾去。
    #[test]
    fn move_item_shifts_the_others_along() {
        let mut cfg = filled(&["a", "b", "c", "d", "e"]);
        assert!(cfg.move_item("e", 1));
        assert_eq!(secids(&cfg), ["a", "e", "b", "c", "d"]);

        // 往后拖也一样，`to` 说的是落定之后的下标。
        assert!(cfg.move_item("a", 3));
        assert_eq!(secids(&cfg), ["e", "b", "c", "a", "d"]);
    }

    #[test]
    fn move_item_clamps_and_ignores_no_ops() {
        let mut cfg = filled(&["a", "b", "c"]);
        // 越界的下标夹到队尾，不是当成错误丢掉——界面拖到列表下方的空白处
        // 就是这个意思。
        assert!(cfg.move_item("a", 99));
        assert_eq!(secids(&cfg), ["b", "c", "a"]);
        // 原地不动和不存在的标的都不该触发落盘。
        assert!(!cfg.move_item("a", 2));
        assert!(!cfg.move_item("1.600519", 0));
    }

    #[test]
    fn pin_moves_to_the_front() {
        let mut cfg = filled(&["a", "b", "c"]);
        assert!(cfg.pin("c"));
        assert_eq!(secids(&cfg), ["c", "a", "b"]);
        // 已经在最前面了就当没发生。
        assert!(!cfg.pin("c"));
    }

    /// 拖到一个还没建过的组名上就直接成组，省掉「先建组再拖」两步。
    #[test]
    fn set_group_registers_an_unknown_name() {
        let mut cfg = filled(&["a", "b"]);
        assert!(cfg.set_group("a", " 核心 "));
        assert_eq!(cfg.groups, ["核心"]);
        assert_eq!(cfg.stocks[0].group, "核心");
        // 第二只挂进同一个组时不会再登记一遍。
        assert!(cfg.set_group("b", "核心"));
        assert_eq!(cfg.groups, ["核心"]);
        // 空串 = 移出分组，组本身还留着。
        assert!(cfg.set_group("a", ""));
        assert_eq!(cfg.stocks[0].group, "");
        assert_eq!(cfg.groups, ["核心"]);
        assert!(!cfg.set_group("a", ""));
    }

    #[test]
    fn rename_group_takes_its_members_along() {
        let mut cfg = filled(&["a", "b"]);
        cfg.set_group("a", "核心");
        cfg.set_group("b", "观察");

        assert!(cfg.rename_group("核心", "重仓"));
        assert_eq!(cfg.groups, ["重仓", "观察"]);
        assert_eq!(cfg.stocks[0].group, "重仓");
        // 别的组没被牵连。
        assert_eq!(cfg.stocks[1].group, "观察");
        // 重名、空名和不存在的旧名字都不动。
        assert!(!cfg.rename_group("重仓", "观察"));
        assert!(!cfg.rename_group("重仓", "  "));
        assert!(!cfg.rename_group("没有这个组", "重仓"));
    }

    /// 删组只删组：里面的标的回到未分组，不能跟着一起没了。
    #[test]
    fn remove_group_frees_its_members() {
        let mut cfg = filled(&["a", "b"]);
        cfg.set_group("a", "核心");

        assert!(cfg.remove_group("核心"));
        assert!(cfg.groups.is_empty());
        assert_eq!(secids(&cfg), ["a", "b"]);
        assert_eq!(cfg.stocks[0].group, "");
        assert!(!cfg.remove_group("核心"));
    }

    /// 分组排序和自选排序一个规矩：中间那几个整体让位，谁也不会跳到队尾。
    #[test]
    fn move_group_shifts_the_others_along() {
        let mut cfg = Config {
            groups: ["宽基", "核心", "观察", "打新"]
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            ..Config::default()
        };

        assert!(cfg.move_group("打新", 1));
        assert_eq!(cfg.groups, ["宽基", "打新", "核心", "观察"]);
        // 越界的下标夹到队尾；原地不动和不存在的组都不该触发落盘。
        assert!(cfg.move_group("宽基", 99));
        assert_eq!(cfg.groups, ["打新", "核心", "观察", "宽基"]);
        assert!(!cfg.move_group("宽基", 3));
        assert!(!cfg.move_group("没有这个组", 0));
    }

    /// 均线：0 丢掉、越界的夹回来、重复的去掉、升序排好，最多 4 条。
    #[test]
    fn normalize_tidies_the_moving_averages() {
        let mut cfg: Config = toml::from_str(
            r#"
[chart]
ma = [20, 0, 5, 20, 1, 999, 60, 10, 120]
"#,
        )
        .unwrap();
        cfg.normalize();

        // 1 夹到 2、999 夹到 250，去重升序之后砍到 4 条。
        assert_eq!(cfg.chart.ma, [2, 5, 10, 20]);
    }

    #[test]
    fn normalize_dedupes_after_clamping_the_moving_averages() {
        let mut cfg = Config::default();
        // 夹完才重复的两条也要去掉，否则图上会叠着画两遍同一条线。
        cfg.chart.ma = vec![300, 400, 250];
        cfg.normalize();
        assert_eq!(cfg.chart.ma, [250]);
        // 空的就是「不画均线」，不能被默认值顶回来。
        cfg.chart.ma = Vec::new();
        cfg.normalize();
        assert!(cfg.chart.ma.is_empty());
    }

    #[test]
    fn zero_candles_means_auto() {
        // 0 是「按窗口宽度自动」，不能被夹到 20；其余按上下限夹。
        let mut cfg = Config::default();
        assert_eq!(cfg.chart.candles, 0);
        cfg.normalize();
        assert_eq!(cfg.chart.candles, 0);

        cfg.chart.candles = 5;
        cfg.normalize();
        assert_eq!(cfg.chart.candles, 20);

        cfg.chart.candles = 5000;
        cfg.normalize();
        assert_eq!(cfg.chart.candles, 1000);
    }

    /// 写漏了整节 `[chart]` 也要有一套能画的均线。
    #[test]
    fn chart_defaults_survive_a_missing_section() {
        let parsed: Config = toml::from_str("interval_secs = 5").unwrap();
        assert_eq!(parsed.chart.ma, [5, 10, 20]);
        assert_eq!(parsed.chart.candles, 0);
    }

    /// 排好的顺序要能原样写出去再读回来：热重载走的就是这条路，顺序在这里
    /// 抖一下，界面上看着就是「拖完过两秒自己弹回去」。
    #[test]
    fn order_and_groups_survive_a_save_reload_round_trip() {
        let mut cfg = filled(&["a", "b", "c"]);
        cfg.set_group("c", "核心");
        cfg.pin("c");

        let text = toml::to_string_pretty(&cfg).unwrap();
        let mut parsed: Config = toml::from_str(&text).unwrap();
        parsed.normalize();

        assert_eq!(secids(&parsed), ["c", "a", "b"]);
        assert_eq!(parsed.groups, ["核心"]);
        assert_eq!(parsed.stocks[0].group, "核心");
    }

    /// secid 用 `a` / `b` 这种一眼能认的假值：这几支测的是列表顺序，规范化
    /// 不参与。
    fn filled(secids: &[&str]) -> Config {
        Config {
            stocks: secids
                .iter()
                .map(|secid| WatchItem {
                    secid: (*secid).to_string(),
                    name: String::new(),
                    group: String::new(),
                })
                .collect(),
            ..Config::default()
        }
    }

    fn secids(cfg: &Config) -> Vec<&str> {
        cfg.stocks.iter().map(|item| item.secid.as_str()).collect()
    }
}
