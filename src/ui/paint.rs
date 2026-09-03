//! 在预乘 alpha 的 32 位画布上做抗锯齿绘制。
//!
//! 形状用有向距离场算覆盖率，比 GDI 的 `RoundRect` 平滑得多；文字走「白字黑底
//! 的灰度遮罩 + 按覆盖率合成」，因为 GDI 画字根本不写 alpha 通道。

use windows_sys::Win32::Graphics::Gdi::{
    GdiFlush, HFONT, HGDIOBJ, OPAQUE, SelectObject, SetBkColor, SetBkMode, SetTextColor, TextOutW,
};

use super::w32::Canvas;

/// 浮点矩形，方便算覆盖率。
#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub fn new(left: i32, top: i32, width: i32, height: i32) -> Self {
        Self {
            left: left as f32,
            top: top as f32,
            right: (left + width) as f32,
            bottom: (top + height) as f32,
        }
    }

    pub fn inset(self, dx: f32, dy: f32) -> Self {
        Self {
            left: self.left + dx,
            top: self.top + dy,
            right: self.right - dx,
            bottom: self.bottom - dy,
        }
    }

    pub fn width(&self) -> f32 {
        self.right - self.left
    }

    pub fn height(&self) -> f32 {
        self.bottom - self.top
    }

    /// 命中测试。`grow` 给小目标（比如关闭红点）放宽一点手感。
    pub fn contains(&self, x: i32, y: i32, grow: f32) -> bool {
        let (x, y) = (x as f32, y as f32);
        x >= self.left - grow
            && x < self.right + grow
            && y >= self.top - grow
            && y < self.bottom + grow
    }
}

/// 预乘 alpha 的 source-over。`alpha` 是 0~255 的直通不透明度。
pub fn over(dst: u32, rgb: u32, alpha: u32) -> u32 {
    if alpha == 0 {
        return dst;
    }
    let keep = 255 - alpha;
    let channel = |src: u32, shift: u32| {
        let src = (src & 0xFF) * alpha / 255;
        (src + (dst >> shift & 0xFF) * keep / 255).min(255)
    };
    channel(255, 24) << 24
        | channel(rgb >> 16, 16) << 16
        | channel(rgb >> 8, 8) << 8
        | channel(rgb, 0)
}

fn clamp01(value: f32) -> f32 {
    value.clamp(0.0, 1.0)
}

/// 遍历 `area` 覆盖到的像素，按 `coverage` 给出的覆盖率混色。
fn shade(
    canvas: &mut Canvas,
    area: Rect,
    rgb: u32,
    alpha: u32,
    coverage: impl Fn(f32, f32) -> f32,
) {
    let width = canvas.width;
    let height = canvas.height;
    let x0 = (area.left.floor() as i32).max(0);
    let y0 = (area.top.floor() as i32).max(0);
    let x1 = (area.right.ceil() as i32).min(width);
    let y1 = (area.bottom.ceil() as i32).min(height);
    if x0 >= x1 || y0 >= y1 || alpha == 0 {
        return;
    }
    let pixels = canvas.pixels();
    for y in y0..y1 {
        let row = (y * width) as usize;
        for x in x0..x1 {
            let hit = coverage(x as f32 + 0.5, y as f32 + 0.5);
            if hit <= 0.0 {
                continue;
            }
            let blended = (alpha as f32 * clamp01(hit)) as u32;
            let index = row + x as usize;
            pixels[index] = over(pixels[index], rgb, blended);
        }
    }
}

/// 圆角矩形的有向距离：里面为负，外面为正。
fn distance(x: f32, y: f32, rect: Rect, radius: f32) -> f32 {
    let half_w = rect.width() * 0.5;
    let half_h = rect.height() * 0.5;
    let radius = radius.min(half_w).min(half_h).max(0.0);
    let dx = (x - (rect.left + half_w)).abs() - (half_w - radius);
    let dy = (y - (rect.top + half_h)).abs() - (half_h - radius);
    let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    outside + dx.max(dy).min(0.0) - radius
}

pub fn fill_round_rect(canvas: &mut Canvas, rect: Rect, radius: f32, rgb: u32, alpha: u32) {
    shade(canvas, rect.inset(-1.0, -1.0), rgb, alpha, |x, y| {
        clamp01(0.5 - distance(x, y, rect, radius))
    });
}

pub fn stroke_round_rect(
    canvas: &mut Canvas,
    rect: Rect,
    radius: f32,
    width: f32,
    rgb: u32,
    alpha: u32,
) {
    let reach = width * 0.5 + 1.0;
    shade(canvas, rect.inset(-reach, -reach), rgb, alpha, |x, y| {
        clamp01(width * 0.5 + 0.5 - distance(x, y, rect, radius).abs())
    });
}

pub fn fill_rect(canvas: &mut Canvas, rect: Rect, rgb: u32, alpha: u32) {
    shade(canvas, rect, rgb, alpha, |x, y| {
        let inside_x = clamp01(rect.right.min(x + 0.5) - rect.left.max(x - 0.5));
        let inside_y = clamp01(rect.bottom.min(y + 0.5) - rect.top.max(y - 0.5));
        inside_x * inside_y
    });
}

/// 竖直渐变（分时图的面积用）。`alpha` 从上到下线性变化。
pub fn vertical_gradient(canvas: &mut Canvas, rect: Rect, rgb: u32, top: u32, bottom: u32) {
    let height = rect.height().max(1.0);
    let y0 = (rect.top.floor() as i32).max(0);
    let y1 = (rect.bottom.ceil() as i32).min(canvas.height);
    for y in y0..y1 {
        let ratio = ((y as f32 + 0.5 - rect.top) / height).clamp(0.0, 1.0);
        let alpha = top as f32 + (bottom as f32 - top as f32) * ratio;
        let band = Rect {
            left: rect.left,
            top: y as f32,
            right: rect.right,
            bottom: (y + 1) as f32,
        };
        fill_rect(canvas, band, rgb, alpha as u32);
    }
}

/// 点到线段的距离。
fn segment_distance(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let length = dx * dx + dy * dy;
    let t = if length <= f32::EPSILON {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / length).clamp(0.0, 1.0)
    };
    let (cx, cy) = (ax + dx * t, ay + dy * t);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// 抗锯齿折线。先把覆盖率累到一张临时缓冲里取最大值，避免线段接头处叠色变深。
pub fn polyline(canvas: &mut Canvas, points: &[(f32, f32)], width: f32, rgb: u32, alpha: u32) {
    if points.len() < 2 {
        return;
    }
    let reach = width * 0.5 + 1.0;
    let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for (x, y) in points {
        left = left.min(*x);
        right = right.max(*x);
        top = top.min(*y);
        bottom = bottom.max(*y);
    }
    let x0 = ((left - reach).floor() as i32).max(0);
    let y0 = ((top - reach).floor() as i32).max(0);
    let x1 = ((right + reach).ceil() as i32).min(canvas.width);
    let y1 = ((bottom + reach).ceil() as i32).min(canvas.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let span = (x1 - x0) as usize;
    let mut coverage = vec![0u8; span * (y1 - y0) as usize];
    for pair in points.windows(2) {
        let (ax, ay) = pair[0];
        let (bx, by) = pair[1];
        let sx = ((ax.min(bx) - reach).floor() as i32).clamp(x0, x1);
        let ex = ((ax.max(bx) + reach).ceil() as i32).clamp(x0, x1);
        let sy = ((ay.min(by) - reach).floor() as i32).clamp(y0, y1);
        let ey = ((ay.max(by) + reach).ceil() as i32).clamp(y0, y1);
        for y in sy..ey {
            for x in sx..ex {
                let distance = segment_distance(x as f32 + 0.5, y as f32 + 0.5, ax, ay, bx, by);
                let hit = clamp01(width * 0.5 + 0.5 - distance);
                if hit <= 0.0 {
                    continue;
                }
                let slot = &mut coverage[(y - y0) as usize * span + (x - x0) as usize];
                *slot = (*slot).max((hit * 255.0) as u8);
            }
        }
    }

    let canvas_width = canvas.width;
    let pixels = canvas.pixels();
    for y in y0..y1 {
        for x in x0..x1 {
            let hit = coverage[(y - y0) as usize * span + (x - x0) as usize] as u32;
            if hit == 0 {
                continue;
            }
            let index = (y * canvas_width + x) as usize;
            pixels[index] = over(pixels[index], rgb, alpha * hit / 255);
        }
    }
}

/// 折线和基线之间的渐变面积。
pub fn area_under(
    canvas: &mut Canvas,
    points: &[(f32, f32)],
    baseline: f32,
    rgb: u32,
    top_alpha: u32,
    bottom_alpha: u32,
) {
    if points.len() < 2 {
        return;
    }
    for pair in points.windows(2) {
        let (ax, ay) = pair[0];
        let (bx, by) = pair[1];
        let (start, end) = (ax.min(bx), ax.max(bx));
        let x0 = (start.floor() as i32).max(0);
        let x1 = (end.ceil() as i32).min(canvas.width);
        for x in x0..x1 {
            let center = x as f32 + 0.5;
            let ratio = if (bx - ax).abs() <= f32::EPSILON {
                0.0
            } else {
                ((center - ax) / (bx - ax)).clamp(0.0, 1.0)
            };
            let y = ay + (by - ay) * ratio;
            if y >= baseline {
                continue;
            }
            let column = Rect {
                left: x as f32,
                top: y,
                right: (x + 1) as f32,
                bottom: baseline,
            };
            vertical_gradient(canvas, column, rgb, top_alpha, bottom_alpha);
        }
    }
}

/// 关闭用的小红点，取代系统标题栏那个 ×。`hot` 时中间浮出一个小叉。
pub fn close_dot(canvas: &mut Canvas, rect: Rect, rgb: u32, hot: bool, unit: f32) {
    let radius = rect.width().min(rect.height()) * 0.5;
    fill_round_rect(canvas, rect, radius, rgb, if hot { 255 } else { 224 });
    if !hot {
        return;
    }
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;
    let arm = radius * 0.42;
    for stroke in [
        [(cx - arm, cy - arm), (cx + arm, cy + arm)],
        [(cx - arm, cy + arm), (cx + arm, cy - arm)],
    ] {
        polyline(canvas, &stroke, 1.2 * unit, 0x53100B, 235);
    }
}

/// 搜索框里的放大镜。`expanded` 时贴在输入框左侧，收起时它自己就是按钮，
/// 所以画在正中间。
pub fn magnifier(canvas: &mut Canvas, field: Rect, unit: f32, color: u32, expanded: bool) {
    let radius = 4.6 * unit;
    let cx = if expanded {
        field.left + 15.0 * unit
    } else {
        (field.left + field.right) / 2.0 - unit
    };
    let cy = (field.top + field.bottom) / 2.0 - unit;
    let ring = Rect {
        left: cx - radius,
        top: cy - radius,
        right: cx + radius,
        bottom: cy + radius,
    };
    stroke_round_rect(canvas, ring, radius, 1.3 * unit, color, 235);
    let (near, far) = (radius * 0.72, radius * 1.9);
    polyline(
        canvas,
        &[(cx + near, cy + near), (cx + far, cy + far)],
        1.4 * unit,
        color,
        235,
    );
}

/// 「全部设置」的入口：三条推子。
///
/// 不画齿轮——齿牙靠距离场拼出来，二十来像素见方的地方一堆毛边；三条线加三颗旋
/// 钮同样一眼认得出是设置，还和放大镜是一路笔法。
pub fn sliders(canvas: &mut Canvas, rect: Rect, unit: f32, color: u32) {
    let thick = (1.3 * unit).max(1.0);
    let knob = 2.3 * unit;
    let (left, right) = (rect.left + unit, rect.right - unit);
    // 三条线上下均分，旋钮各停在不同的位置，看着才像调过的推子。
    for (row, at) in [0.24f32, 0.5, 0.76].into_iter().zip([0.66f32, 0.34, 0.58]) {
        let y = rect.top + rect.height() * row;
        fill_round_rect(
            canvas,
            Rect {
                left,
                top: y - thick * 0.5,
                right,
                bottom: y + thick * 0.5,
            },
            thick * 0.5,
            color,
            210,
        );
        let cx = left + (right - left) * at;
        fill_round_rect(
            canvas,
            Rect {
                left: cx - knob,
                top: y - knob,
                right: cx + knob,
                bottom: y + knob,
            },
            knob,
            color,
            240,
        );
    }
}

/// 虚线（横向），分时图的昨收基准线用。
pub fn dashed_line(canvas: &mut Canvas, y: f32, from: f32, to: f32, rgb: u32, alpha: u32) {
    let (dash, gap) = (4.0, 4.0);
    let mut x = from;
    while x < to {
        let end = (x + dash).min(to);
        fill_rect(
            canvas,
            Rect {
                left: x,
                top: y - 0.5,
                right: end,
                bottom: y + 0.5,
            },
            rgb,
            alpha,
        );
        x = end + gap;
    }
}

/// 画文字：先在遮罩里画白字，再按灰度当覆盖率把颜色合成到画布上。
///
/// 遮罩和画布必须一样大。每次换字体都要连行高一起告诉它——`TextOut` 的不透明
/// 文字盒高度就是那个字体的行高，读回来的范围必须对得上。
pub struct Text<'a> {
    canvas: &'a mut Canvas,
    mask: &'a mut Canvas,
    line: i32,
}

impl<'a> Text<'a> {
    pub fn new(canvas: &'a mut Canvas, mask: &'a mut Canvas) -> Option<Self> {
        if canvas.width != mask.width || canvas.height != mask.height {
            return None;
        }
        Some(Self {
            canvas,
            mask,
            line: 0,
        })
    }

    /// 换字体。ClearType 的三个通道取平均当灰度覆盖率，比 GDI 的灰度抗锯齿
    /// 清楚不少——小字号下 YaHei 的灰度模式经常直接退化成点阵。
    pub fn font(&mut self, font: HFONT, line: i32) {
        self.line = line;
        unsafe {
            SelectObject(self.mask.dc, font as HGDIOBJ);
            SetBkMode(self.mask.dc, OPAQUE as i32);
            SetBkColor(self.mask.dc, 0x0000_0000);
            SetTextColor(self.mask.dc, 0x00FF_FFFF);
        }
    }

    pub fn draw(&mut self, x: i32, y: i32, text: &[u16], width: i32, rgb: u32, alpha: u32) {
        if text.is_empty() || width <= 0 || alpha == 0 {
            return;
        }
        unsafe {
            // OPAQUE 模式下 TextOut 会先用背景色填掉整个文字盒，正好当清屏用。
            TextOutW(self.mask.dc, x, y, text.as_ptr(), text.len() as i32);
            // DIB 的像素要等 GDI 把队列刷完才能读。
            GdiFlush();
        }

        let canvas_width = self.canvas.width;
        let canvas_height = self.canvas.height;
        let source = self.mask.pixels();
        let target = self.canvas.pixels();
        for row in 0..self.line {
            let py = y + row;
            if py < 0 || py >= canvas_height {
                continue;
            }
            for column in 0..width {
                let px = x + column;
                if px < 0 || px >= canvas_width {
                    continue;
                }
                let index = (py * canvas_width + px) as usize;
                let sample = source[index];
                let gray = ((sample >> 16 & 0xFF) + (sample >> 8 & 0xFF) + (sample & 0xFF) + 1) / 3;
                if gray == 0 {
                    continue;
                }
                target[index] = over(target[index], rgb, alpha * gray.min(255) / 255);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn over_is_source_over() {
        // 全不透明直接盖掉底色。
        assert_eq!(over(0x0100_0000, 0xC80000, 255), 0xFFC8_0000);
        // 透明度为 0 时底色不动。
        assert_eq!(over(0x8012_3456, 0xFFFFFF, 0), 0x8012_3456);
        // 半透明白盖在半透明黑上：alpha 变大，通道不溢出。
        assert_eq!(over(0x8000_0000, 0xFFFFFF, 128), 0xBF80_8080);
    }

    #[test]
    fn round_rect_distance_has_right_sign() {
        let rect = Rect::new(0, 0, 20, 10);
        // 正中间在里面。
        assert!(distance(10.0, 5.0, rect, 4.0) < 0.0);
        // 角外面在外面。
        assert!(distance(0.2, 0.2, rect, 4.0) > 0.0);
        // 边界附近接近 0。
        assert!(distance(10.0, 0.0, rect, 4.0).abs() < 0.6);
    }
}
