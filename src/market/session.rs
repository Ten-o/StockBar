//! A 股的交易时段划分，主要是为了把集合竞价和连续竞价区分开。
//!
//! 竞价时段里接口给的数字含义和盘中不一样：09:15–09:25 的「价格」是虚拟开盘
//! 参考价，五档里那一档是未匹配量而不是真实挂单；14:57–15:00 的收盘竞价同理。
//! 界面上照盘中那样画会让人当成实时成交，所以这里把时段判出来，由 UI 标注。
//!
//! 只按钟点算，不含节假日判断——节假日接口自然不更新，标错时段也没有代价。

use chrono::{DateTime, Datelike, Local, Timelike, Weekday};

use super::split_secid;

/// 交易日里的一段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    /// 09:15–09:25 开盘集合竞价。
    OpenAuction,
    /// 09:25–09:30 竞价已结束、还没开盘。
    PreOpen,
    /// 连续竞价（上午 09:30–11:30，下午 13:00–14:57）。
    Continuous,
    /// 午休。
    Break,
    /// 14:57–15:00 收盘集合竞价。
    CloseAuction,
    /// 开盘前、收盘后、周末。
    Closed,
}

impl Session {
    /// 这一刻属于哪一段。
    pub fn at(now: DateTime<Local>) -> Self {
        if matches!(now.weekday(), Weekday::Sat | Weekday::Sun) {
            return Session::Closed;
        }
        Self::of_minute(now.hour() * 60 + now.minute())
    }

    /// 当天第几分钟（`9 * 60 + 15` = 09:15）落在哪一段。
    fn of_minute(minute: u32) -> Self {
        const fn at(hour: u32, min: u32) -> u32 {
            hour * 60 + min
        }
        match minute {
            m if m < at(9, 15) => Session::Closed,
            m if m < at(9, 25) => Session::OpenAuction,
            m if m < at(9, 30) => Session::PreOpen,
            m if m < at(11, 30) => Session::Continuous,
            m if m < at(13, 0) => Session::Break,
            m if m < at(14, 57) => Session::Continuous,
            m if m < at(15, 0) => Session::CloseAuction,
            _ => Session::Closed,
        }
    }

    /// 是不是集合竞价。这两段的报价都要另作解释。
    pub fn is_auction(self) -> bool {
        matches!(self, Session::OpenAuction | Session::CloseAuction)
    }

    /// 给界面用的短标签，平常不需要提示的时段是 `None`。
    pub fn tag(self) -> Option<&'static str> {
        match self {
            Session::OpenAuction => Some("集合竞价"),
            Session::CloseAuction => Some("收盘竞价"),
            Session::PreOpen => Some("待开盘"),
            _ => None,
        }
    }
}

/// 这个标的走不走 A 股的作息。港股、美股、国际指数的时段完全不同，
/// 拿 A 股的钟点去套只会标错，索性不标。
///
/// 东财的市场编号里 0 = 深/北、1 = 沪，90 = 板块（跟着 A 股走）。
pub fn follows_a_share(secid: &str) -> bool {
    matches!(split_secid(secid), Some(("0" | "1" | "90", _)))
}

/// 标的当下所处的时段；非 A 股标的没有判断依据，返回 `None`。
pub fn session_of(secid: &str, now: DateTime<Local>) -> Option<Session> {
    follows_a_share(secid).then(|| Session::at(now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(hour: u32, minute: u32) -> Session {
        Session::of_minute(hour * 60 + minute)
    }

    #[test]
    fn splits_the_trading_day() {
        assert_eq!(at(9, 0), Session::Closed);
        // 边界都算下一段的开头。
        assert_eq!(at(9, 15), Session::OpenAuction);
        assert_eq!(at(9, 24), Session::OpenAuction);
        assert_eq!(at(9, 25), Session::PreOpen);
        assert_eq!(at(9, 30), Session::Continuous);
        assert_eq!(at(11, 29), Session::Continuous);
        assert_eq!(at(11, 30), Session::Break);
        assert_eq!(at(13, 0), Session::Continuous);
        assert_eq!(at(14, 56), Session::Continuous);
        assert_eq!(at(14, 57), Session::CloseAuction);
        assert_eq!(at(14, 59), Session::CloseAuction);
        assert_eq!(at(15, 0), Session::Closed);
    }

    #[test]
    fn only_auctions_are_auctions() {
        assert!(at(9, 20).is_auction());
        assert!(at(14, 58).is_auction());
        assert!(!at(10, 0).is_auction());
        // 09:25–09:30 竞价已经撮完了，报价不再变，不算竞价中。
        assert!(!at(9, 27).is_auction());
        assert_eq!(at(9, 27).tag(), Some("待开盘"));
        assert_eq!(at(10, 0).tag(), None);
    }

    #[test]
    fn weekends_are_closed() {
        // 2026-08-29 是周六。
        let saturday = Local
            .with_ymd_and_hms(2026, 8, 29, 10, 0, 0)
            .single()
            .expect("构造本地时间失败");
        assert_eq!(Session::at(saturday), Session::Closed);
    }

    #[test]
    fn foreign_symbols_have_no_session() {
        assert!(follows_a_share("1.600519"));
        assert!(follows_a_share("0.300750"));
        // 板块跟着 A 股开收盘。
        assert!(follows_a_share("90.BK0459"));
        // 港股、美股、国际指数的作息不一样。
        assert!(!follows_a_share("116.00700"));
        assert!(!follows_a_share("105.AAPL"));
        assert!(!follows_a_share("100.HSI"));
    }
}
