//! 配色。跟着系统的浅色 / 深色走，取值参考 macOS 的系统色。
//!
//! 颜色统一是 `0xRRGGBB`；需要 GDI 的 `COLORREF` 时用 `w32::colorref` 转。

/// 一整套界面颜色。
#[derive(Clone, Copy)]
pub struct Theme {
    pub dark: bool,

    // ---- 窗口（自选面板、行情详情）----
    /// 窗口底色。
    pub window: u32,
    /// 卡片 / 列表底色。
    pub card: u32,
    /// 分隔线、描边。
    pub border: u32,
    /// 输入框底色。
    pub field: u32,
    /// 主文字。
    pub text: u32,
    /// 次要文字（代码、说明）。
    pub subtle: u32,
    /// 占位文字。
    pub faint: u32,
    /// 选中态底色。
    pub accent: u32,
    /// 选中态文字。
    pub on_accent: u32,
    /// 鼠标经过 / 弱选中底色。
    pub hover: u32,
    /// 关闭用的小红点（mac 交通灯那颗红）。
    pub close: u32,

    // ---- 行情颜色（A 股习惯：红涨绿跌）----
    pub up: u32,
    pub down: u32,
    pub flat: u32,
}

/// 任务栏行情条单独一套：它贴在别人的背景上，深浅要按任务栏来判断。
#[derive(Clone, Copy)]
pub struct BarTheme {
    pub text: u32,
    pub subtle: u32,
    pub up: u32,
    pub down: u32,
    pub flat: u32,
    /// 圆角底板（mac 控制中心那种药丸）。
    pub plate: u32,
    pub plate_alpha: u32,
    pub plate_border: u32,
    pub plate_border_alpha: u32,
}

impl Theme {
    pub fn of(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                window: 0x1C1C1E,
                card: 0x2C2C2E,
                border: 0x3A3A3C,
                field: 0x363638,
                text: 0xF5F5F7,
                subtle: 0x98989D,
                faint: 0x6E6E73,
                accent: 0x0A84FF,
                on_accent: 0xFFFFFF,
                hover: 0x3A3A3C,
                close: 0xFF5F57,
                up: 0xFF4F45,
                down: 0x30D158,
                flat: 0x98989D,
            }
        } else {
            Self {
                dark,
                window: 0xF4F4F6,
                card: 0xFFFFFF,
                border: 0xDCDCE0,
                field: 0xFFFFFF,
                text: 0x1D1D1F,
                subtle: 0x6E6E73,
                faint: 0xA1A1A6,
                accent: 0x007AFF,
                on_accent: 0xFFFFFF,
                hover: 0xECECEF,
                close: 0xFF5F57,
                up: 0xE0322A,
                down: 0x0FA152,
                flat: 0x8E8E93,
            }
        }
    }

    pub fn trend(&self, trend: crate::market::Trend) -> u32 {
        use crate::market::Trend;
        match trend {
            Trend::Up => self.up,
            Trend::Down => self.down,
            Trend::Flat => self.flat,
        }
    }
}

impl BarTheme {
    pub fn of(dark: bool) -> Self {
        if dark {
            Self {
                text: 0xF2F2F4,
                subtle: 0xB9B9BF,
                up: 0xFF5A50,
                down: 0x32D158,
                flat: 0xC4C4C9,
                plate: 0xFFFFFF,
                plate_alpha: 20,
                plate_border: 0xFFFFFF,
                plate_border_alpha: 26,
            }
        } else {
            Self {
                text: 0x1B1B1D,
                subtle: 0x55555A,
                up: 0xD32118,
                down: 0x0B8F46,
                flat: 0x6E6E73,
                plate: 0xFFFFFF,
                plate_alpha: 170,
                plate_border: 0x000000,
                plate_border_alpha: 26,
            }
        }
    }

    pub fn trend(&self, trend: crate::market::Trend) -> u32 {
        use crate::market::Trend;
        match trend {
            Trend::Up => self.up,
            Trend::Down => self.down,
            Trend::Flat => self.flat,
        }
    }
}

/// `auto` / `light` / `dark` -> 窗口用不用深色配色。
pub fn is_dark(preference: &str) -> bool {
    match preference {
        "light" => false,
        "dark" => true,
        _ => taskbar_is_dark(),
    }
}

/// 任务栏本身是深色吗。
///
/// 行情条贴在任务栏上，字色只能跟真实的任务栏走，不能跟 `theme`：用户为了窗口
/// 好看把配色调成深色时，浅色任务栏上再写浅色字就什么都看不见了。
/// `SystemUsesLightTheme` 管的正是任务栏和开始菜单这一层。
pub fn taskbar_is_dark() -> bool {
    // 读不到系统设置时按 Windows 默认的浅色算。
    !super::w32::system_uses_light_theme().unwrap_or(true)
}
