//! 自绘列表项和无边框窗口的公共部分。
//!
//! 都是「窗口不用系统外框、控件底色自己画」带出来的活儿：列表项走 `WM_DRAWITEM`
//! 在离屏画布上画完再贴上去，四条边靠 `WS_THICKFRAME` 加 `grip_at` 自己判。

use std::ffi::c_void;

use tracing::warn;
use windows_sys::Win32::Foundation::{HWND, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::paint::{self, Rect};
use super::theme::Theme;
use super::w32::{self, Canvas, scale, wide};

/// 拉边框的判定宽度（96 DPI 下的像素）。
const GRIP: i32 = 6;

/// 一行的配色，随选中 / 焦点状态变。
pub struct Ink {
    /// 选中态的底色，没选中就不画。
    fill: Option<u32>,
    pub text: u32,
    pub subtle: u32,
    /// 底色是强调色吗（涨跌色要让位给反色文字）。
    pub inverted: bool,
}

impl Ink {
    /// 列表没焦点时用弱选中色，和 mac 的表格一致。
    pub fn of(palette: &Theme, state: u32) -> Self {
        let selected = state & ODS_SELECTED != 0;
        let focused = state & ODS_FOCUS != 0;
        match (selected, focused) {
            (true, true) => Self {
                fill: Some(palette.accent),
                text: palette.on_accent,
                subtle: palette.on_accent,
                inverted: true,
            },
            (true, false) => Self {
                fill: Some(palette.hover),
                text: palette.text,
                subtle: palette.subtle,
                inverted: false,
            },
            _ => Self {
                fill: None,
                text: palette.text,
                subtle: palette.subtle,
                inverted: false,
            },
        }
    }

    pub fn plate(&self, canvas: &mut Canvas, width: i32, height: i32, radius: f32) {
        let Some(fill) = self.fill else {
            return;
        };
        let shape = Rect::new(0, 0, width, height).inset(1.0, 1.0);
        paint::fill_round_rect(canvas, shape, radius, fill, 255);
    }
}

pub fn item_size(draw: &DRAWITEMSTRUCT) -> (i32, i32) {
    (
        (draw.rcItem.right - draw.rcItem.left).max(1),
        (draw.rcItem.bottom - draw.rcItem.top).max(1),
    )
}

pub fn blit(draw: &DRAWITEMSTRUCT, canvas: &Canvas, width: i32, height: i32) {
    unsafe {
        BitBlt(
            draw.hDC,
            draw.rcItem.left,
            draw.rcItem.top,
            width,
            height,
            canvas.dc,
            0,
            0,
            SRCCOPY,
        )
    };
}

/// 列表样式：自绘固定行高、不要滚动条（滚轮由各窗口的子类过程自己处理）。
pub fn list_style() -> u32 {
    (LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_NOINTEGRALHEIGHT) as u32
}

pub fn control(
    parent: HWND,
    class: &str,
    caption: &str,
    style: u32,
    id: usize,
    font: HFONT,
) -> HWND {
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(caption).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            0,
            0,
            parent,
            id as *mut c_void,
            w32::instance(),
            std::ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        warn!("创建控件 {class} 失败");
    } else if !font.is_null() {
        unsafe { SendMessageW(hwnd, WM_SETFONT, font as WPARAM, 1) };
    }
    hwnd
}

pub fn place(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// 置顶开着放 `HWND_TOPMOST` 层，关着就退回普通层。
pub fn zorder(topmost: bool) -> HWND {
    if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    }
}

/// 无边框窗口的四条边和四个角。`WS_THICKFRAME` 负责真正的缩放循环，
/// 这里只告诉它鼠标压在哪条边上。
pub fn grip_at(hwnd: HWND, x: i32, y: i32, dpi: u32) -> LRESULT {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe { GetWindowRect(hwnd, &mut rect) };
    let grip = scale(GRIP, dpi);
    let left = x < rect.left + grip;
    let right = x >= rect.right - grip;
    let top = y < rect.top + grip;
    let bottom = y >= rect.bottom - grip;
    match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT as LRESULT,
        (_, true, true, _) => HTTOPRIGHT as LRESULT,
        (true, _, _, true) => HTBOTTOMLEFT as LRESULT,
        (_, true, _, true) => HTBOTTOMRIGHT as LRESULT,
        (true, ..) => HTLEFT as LRESULT,
        (_, true, ..) => HTRIGHT as LRESULT,
        (_, _, true, _) => HTTOP as LRESULT,
        (.., true) => HTBOTTOM as LRESULT,
        _ => HTCLIENT as LRESULT,
    }
}
