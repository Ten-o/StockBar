//! Win32 薄封装：字符串、DPI、字体、离屏画布、弹出菜单、图标。
//!
//! 只包住反复用到的那几个调用，不追求通用性；所有函数都必须在界面线程调用。

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HINSTANCE, HWND, LPARAM, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::PCWSTR;

/// 所有 DIP 尺寸都以 96 DPI 为基准。
pub const BASE_DPI: u32 = 96;

/// 带结尾 NUL 的 UTF-16，供接受 `PCWSTR` 的接口使用。
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 不带结尾 NUL 的 UTF-16，供按长度传字符串的 GDI 接口使用。
pub fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

pub fn instance() -> HINSTANCE {
    unsafe { GetModuleHandleW(null()) as HINSTANCE }
}

/// 抢下单实例锁。已经有实例在跑就返回 `false`。
///
/// 不做这个拦截的话，两条行情条会算出同一个位置、在任务栏里互相盖住。
/// 互斥体句柄故意不关，进程退出时由系统回收。
pub fn claim_single_instance() -> bool {
    unsafe {
        let name = wide(r"Local\StockBar-SingleInstance");
        let handle = CreateMutexW(null(), 1, name.as_ptr());
        // 建不出来就别拦着用户。
        handle.is_null() || GetLastError() != ERROR_ALREADY_EXISTS
    }
}

pub fn dpi_for(hwnd: HWND) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { BASE_DPI } else { dpi }
}

/// DIP -> 物理像素。
pub fn scale(value: i32, dpi: u32) -> i32 {
    (value as i64 * dpi as i64 / BASE_DPI as i64) as i32
}

/// GDI 的 `COLORREF` 是 BGR 排列，别和位图里的 0xAARRGGBB 混起来。
pub fn colorref(rgb: u32) -> u32 {
    let (r, g, b) = (rgb >> 16 & 0xFF, rgb >> 8 & 0xFF, rgb & 0xFF);
    r | g << 8 | b << 16
}

/// 选一个确定能画出中文的界面字体。
///
/// 直接写死 `Microsoft YaHei UI` 有风险：字体缺失时 GDI 的字体映射器可能挑一个
/// 不含汉字的西文字体，界面就成了一片方框。所以先枚举确认存在再用。
pub fn ui_face() -> &'static [u16] {
    static FACE: OnceLock<Vec<u16>> = OnceLock::new();
    FACE.get_or_init(|| {
        for candidate in [
            "Microsoft YaHei UI",
            "Microsoft YaHei",
            "SimHei",
            "SimSun",
            "Segoe UI",
        ] {
            let face = wide(candidate);
            if font_exists(&face) {
                return face;
            }
        }
        wide("Segoe UI")
    })
}

fn font_exists(face: &[u16]) -> bool {
    unsafe {
        let dc = GetDC(null_mut());
        let mut logfont: LOGFONTW = std::mem::zeroed();
        logfont.lfCharSet = DEFAULT_CHARSET;
        // lfFaceName 是 [u16; 32]，含结尾 NUL。
        let len = face.len().min(logfont.lfFaceName.len());
        logfont.lfFaceName[..len].copy_from_slice(&face[..len]);
        let mut found = 0i32;
        EnumFontFamiliesExW(
            dc,
            &logfont,
            Some(collect_first_face),
            &mut found as *mut i32 as isize,
            0,
        );
        ReleaseDC(null_mut(), dc);
        found != 0
    }
}

unsafe extern "system" fn collect_first_face(
    _font: *const LOGFONTW,
    _metrics: *const TEXTMETRICW,
    _kind: u32,
    param: isize,
) -> i32 {
    unsafe { *(param as *mut i32) = 1 };
    0 // 命中一个就够，返回 0 结束枚举
}

/// `px` 是字面高度（em），传给 `CreateFontW` 要取负号。
pub fn create_font(px: i32, weight: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -px.max(1),
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            // 用 ClearType 光栅化，再由调用方把三个通道平均成灰度覆盖率。
            // GDI 的 ANTIALIASED_QUALITY 在小字号下会退化成点阵，字形发虚。
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            ui_face().as_ptr(),
        )
    }
}

/// 32 位自上而下的 DIB 离屏画布，像素排列是 `0xAARRGGBB`。
pub struct Canvas {
    pub dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u32,
    pub width: i32,
    pub height: i32,
}

impl Canvas {
    pub fn new(width: i32, height: i32) -> Option<Self> {
        let width = width.max(1);
        let height = height.max(1);
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height; // 负高度 = 自上而下
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let previous = SelectObject(dc, bitmap as HGDIOBJ);
            Some(Self {
                dc,
                bitmap,
                previous,
                bits: bits.cast(),
                width,
                height,
            })
        }
    }

    pub fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.width * self.height) as usize) }
    }

    pub fn fill(&mut self, value: u32) {
        self.pixels().fill(value);
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap as HGDIOBJ);
            DeleteDC(self.dc);
        }
    }
}

/// 文本宽度（像素）。`dc` 里必须已经选好字体。
pub fn text_width(dc: HDC, text: &[u16]) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let mut size = SIZE { cx: 0, cy: 0 };
    unsafe { GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size) };
    size.cx
}

/// 行高（像素）。`dc` 里必须已经选好字体。
pub fn line_height(dc: HDC) -> i32 {
    unsafe {
        let mut metrics: TEXTMETRICW = std::mem::zeroed();
        if GetTextMetricsW(dc, &mut metrics) == 0 {
            return 16;
        }
        metrics.tmHeight
    }
}

/// 读系统亮色/暗色设置。读不到返回 `None`，调用方自己决定默认值。
pub fn system_uses_light_theme() -> Option<bool> {
    unsafe {
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let name = wide("SystemUsesLightTheme");
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        );
        if status == ERROR_SUCCESS {
            Some(value != 0)
        } else {
            None
        }
    }
}

/// 圆角窗口 + 跟随主题的标题栏 + 和窗口同色的边框。老系统上不支持就静默失败。
///
/// `border` 是 `0xRRGGBB`。必须设：`WM_NCCALCSIZE` 把非客户区吃干净之后，四条边
/// 里只有顶边那 1px 落在窗口矩形**里面**（另外三条画在窗口外的阴影区），DWM 用
/// 默认色画它，浅色 / 深色底下都是一条突兀的灰线。染成窗口底色它就并进画面了。
pub fn polish_window(hwnd: HWND, dark: bool, border: u32) {
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;
    unsafe {
        let mode: u32 = dark.into();
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&mode as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let corner = DWMWCP_ROUND;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        // Windows 11 22000 才有这个属性，老系统上这一句无害地失败。
        let edge = colorref(border);
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&edge as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// 控件里的文字。
pub fn window_text(hwnd: HWND) -> String {
    unsafe {
        let length = GetWindowTextLengthW(hwnd);
        if length <= 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let copied = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
        String::from_utf16_lossy(&buffer[..copied.max(0) as usize])
    }
}

/// 鼠标消息 `lParam` 里的客户区坐标。多显示器下可能是负数，要按有符号取。
pub fn point_of(lparam: LPARAM) -> (i32, i32) {
    (
        (lparam & 0xFFFF) as u16 as i16 as i32,
        ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32,
    )
}

/// 无边框窗口的拖动：把客户区里的这一下当成拖标题栏，交给系统的拖动循环，
/// 吸附和多显示器切换都能白拿。
pub fn start_drag(hwnd: HWND) {
    unsafe {
        // 不先松开捕获，系统的拖动循环收不到鼠标消息，窗口会「粘」在原地。
        ReleaseCapture();
        SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
    }
}

/// 订阅一次 `WM_MOUSELEAVE`，用来清掉悬停高亮。每次进入都要重新订阅。
pub fn track_mouse_leave(hwnd: HWND) {
    unsafe {
        let mut track = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        TrackMouseEvent(&mut track);
    }
}

/// 窗口所在显示器的工作区（不含任务栏）。
pub fn work_area(hwnd: HWND) -> RECT {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if monitor.is_null() || GetMonitorInfoW(monitor, &mut info) == 0 {
            return RECT {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 720,
            };
        }
        info.rcWork
    }
}

/// 弹出菜单。菜单项 id 就是 `items` 的下标 +1，省掉一张 id -> 动作的表。
pub struct Menu<T> {
    root: HMENU,
    items: Vec<T>,
}

impl<T> Menu<T> {
    pub fn new() -> Option<Self> {
        let root = unsafe { CreatePopupMenu() };
        if root.is_null() {
            return None;
        }
        Some(Self {
            root,
            items: Vec::new(),
        })
    }

    pub fn root(&self) -> HMENU {
        self.root
    }

    pub fn submenu(&self, parent: HMENU, label: &str) -> HMENU {
        unsafe {
            let sub = CreatePopupMenu();
            if !sub.is_null() {
                AppendMenuW(
                    parent,
                    MF_STRING | MF_POPUP,
                    sub as usize,
                    wide(label).as_ptr(),
                );
            }
            sub
        }
    }

    pub fn item(&mut self, parent: HMENU, label: &str, action: T) {
        self.item_with(parent, label, action, true, false);
    }

    pub fn item_with(
        &mut self,
        parent: HMENU,
        label: &str,
        action: T,
        enabled: bool,
        checked: bool,
    ) {
        self.items.push(action);
        let mut flags = MF_STRING;
        if !enabled {
            flags |= MF_GRAYED;
        }
        if checked {
            flags |= MF_CHECKED;
        }
        unsafe { AppendMenuW(parent, flags, self.items.len(), wide(label).as_ptr()) };
    }

    /// 不可点的说明文字。
    pub fn caption(&self, parent: HMENU, text: &str) {
        unsafe { AppendMenuW(parent, MF_STRING | MF_GRAYED, 0, wide(text).as_ptr()) };
    }

    pub fn separator(&self, parent: HMENU) {
        unsafe { AppendMenuW(parent, MF_SEPARATOR, 0, PCWSTR::default()) };
    }

    /// 用 `TPM_RETURNCMD` 拿返回值，菜单就不会往窗口过程里回灌 `WM_COMMAND`，
    /// 省掉一整类重入问题。
    pub fn track(mut self, owner: HWND, x: i32, y: i32) -> Option<T> {
        unsafe {
            // 托盘/贴条菜单的老规矩：先抢前台，结束后补一条空消息，
            // 否则点到别处菜单不会消失。
            SetForegroundWindow(owner);
            let chosen = TrackPopupMenu(
                self.root,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                x,
                y,
                0,
                owner,
                null(),
            );
            PostMessageW(owner, WM_NULL, 0, 0);
            if chosen <= 0 {
                return None;
            }
            let index = chosen as usize - 1;
            if index >= self.items.len() {
                return None;
            }
            Some(self.items.swap_remove(index))
        }
    }
}

impl<T> Drop for Menu<T> {
    fn drop(&mut self) {
        unsafe { DestroyMenu(self.root) };
    }
}

/// 用直通 alpha 的 RGBA 像素造一个 `HICON`。失败返回空句柄。
///
/// 故意不复用 `Canvas`：位图还选在 DC 里的时候交给 `CreateIconIndirect` 不稳。
pub fn icon_from_rgba(rgba: &[u8], size: u32) -> HICON {
    let side = size as i32;
    if rgba.len() < (size * size * 4) as usize {
        return null_mut();
    }
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = side;
        info.bmiHeader.biHeight = -side;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut c_void = null_mut();
        let color = CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return null_mut();
        }
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (size * size) as usize);
        let (chunks, _) = rgba.as_chunks::<4>();
        for (pixel, chunk) in pixels.iter_mut().zip(chunks) {
            let (r, g, b, a) = (
                chunk[0] as u32,
                chunk[1] as u32,
                chunk[2] as u32,
                chunk[3] as u32,
            );
            *pixel = a << 24 | r << 16 | g << 8 | b;
        }

        // 32 位图标的掩码位图不参与显示，给个全 0 的即可。
        let mask = CreateBitmap(side, side, 1, 1, null());
        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&icon_info);
        DeleteObject(mask as HGDIOBJ);
        DeleteObject(color as HGDIOBJ);
        icon
    }
}
