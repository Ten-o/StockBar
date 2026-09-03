//! 按涨跌生成托盘图标的像素：不依赖字体，只画一个抗锯齿的三角形 / 横杠。
//!
//! 尺寸取 32×32，让 Windows 自己缩放到 16×16 时更平滑；颜色遵循 A 股习惯
//! （红涨绿跌），并按涨跌幅大小在「淡」与「浓」之间插值。
//! 这里只产出 RGBA 字节，交给 `ui` 层转成 `HICON`。

use crate::market::Trend;

pub const SIZE: u32 = 32;
/// 每个像素的超采样密度，3 => 9 个采样点。
const SUB: u32 = 3;

const UP: [(f32, f32); 3] = [(16.0, 2.5), (29.5, 24.5), (2.5, 24.5)];
const DOWN: [(f32, f32); 3] = [(16.0, 29.5), (2.5, 7.5), (29.5, 7.5)];

/// 返回 `SIZE * SIZE` 个直通（非预乘）RGBA 像素。
pub fn rgba(trend: Trend, pct: f64) -> Vec<u8> {
    let (r, g, b) = color(trend, pct);
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let coverage = coverage(trend, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let offset = ((y * SIZE + x) * 4) as usize;
            rgba[offset] = r;
            rgba[offset + 1] = g;
            rgba[offset + 2] = b;
            rgba[offset + 3] = (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    rgba
}

fn coverage(trend: Trend, px: u32, py: u32) -> f32 {
    let mut hits = 0u32;
    for sy in 0..SUB {
        for sx in 0..SUB {
            let x = px as f32 + (sx as f32 + 0.5) / SUB as f32;
            let y = py as f32 + (sy as f32 + 0.5) / SUB as f32;
            let inside = match trend {
                Trend::Up => in_triangle(&UP, x, y),
                Trend::Down => in_triangle(&DOWN, x, y),
                Trend::Flat => (4.0..=28.0).contains(&x) && (13.5..=18.5).contains(&y),
            };
            if inside {
                hits += 1;
            }
        }
    }
    hits as f32 / (SUB * SUB) as f32
}

fn in_triangle(tri: &[(f32, f32); 3], x: f32, y: f32) -> bool {
    let cross = |a: (f32, f32), b: (f32, f32)| (b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0);
    let d0 = cross(tri[0], tri[1]);
    let d1 = cross(tri[1], tri[2]);
    let d2 = cross(tri[2], tri[0]);
    (d0 >= 0.0 && d1 >= 0.0 && d2 >= 0.0) || (d0 <= 0.0 && d1 <= 0.0 && d2 <= 0.0)
}

fn color(trend: Trend, pct: f64) -> (u8, u8, u8) {
    // 3% 以上视为「满强度」。
    let k = ((pct.abs() / 3.0) as f32).clamp(0.0, 1.0);
    match trend {
        Trend::Up => lerp((0xE0, 0x6C, 0x64), (0xFF, 0x2D, 0x2D), k),
        Trend::Down => lerp((0x5C, 0xB8, 0x5C), (0x00, 0xC0, 0x53), k),
        Trend::Flat => (0x9E, 0x9E, 0x9E),
    }
}

fn lerp(from: (u8, u8, u8), to: (u8, u8, u8), k: f32) -> (u8, u8, u8) {
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * k).round() as u8;
    (mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_all_trends() {
        for trend in [Trend::Up, Trend::Down, Trend::Flat] {
            let pixels = rgba(trend, 1.5);
            assert_eq!(pixels.len(), (SIZE * SIZE * 4) as usize);
            // 至少有一部分像素是不透明的，否则图标是空的。
            assert!(
                pixels.chunks(4).any(|px| px[3] > 200),
                "{trend:?} 图标几乎全透明"
            );
        }
    }

    #[test]
    fn apex_and_corners_behave() {
        // 上涨三角形：顶部中心在内，左上角在外。
        assert!(coverage(Trend::Up, 16, 6) > 0.9);
        assert_eq!(coverage(Trend::Up, 0, 0), 0.0);
        // 下跌三角形上下颠倒。
        assert!(coverage(Trend::Down, 16, 24) > 0.9);
        assert_eq!(coverage(Trend::Down, 0, 31), 0.0);
        // 平盘是中间一条横杠。
        assert!(coverage(Trend::Flat, 16, 15) > 0.9);
        assert_eq!(coverage(Trend::Flat, 16, 2), 0.0);
    }

    #[test]
    fn color_intensity_scales_with_magnitude() {
        let mild = color(Trend::Up, 0.1);
        let strong = color(Trend::Up, 9.9);
        assert!(
            strong.0 >= mild.0 && strong.1 < mild.1,
            "涨幅越大红色应越浓"
        );
        // 平盘恒为灰，不受幅度影响。
        assert_eq!(color(Trend::Flat, 0.0), color(Trend::Flat, 5.0));
    }
}
