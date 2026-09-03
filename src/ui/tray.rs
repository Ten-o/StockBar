//! 托盘图标。默认不显示——行情条已经在任务栏上了，再多一个图标是重复。
//! 只有用户主动打开，或者行情条贴不上任务栏时才作为兜底出现。

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::HICON;

use super::WM_TRAY;

const ICON_ID: u32 = 1;

pub struct Tray {
    owner: HWND,
    visible: bool,
}

impl Tray {
    pub fn new(owner: HWND) -> Self {
        Self {
            owner,
            visible: false,
        }
    }

    /// 显示 / 隐藏，或者在已显示时更新图标和提示文字。
    pub fn apply(&mut self, show: bool, icon: HICON, tip: &str) {
        if !show {
            self.remove();
            return;
        }
        let mut data = self.data(icon, tip);
        let message = if self.visible { NIM_MODIFY } else { NIM_ADD };
        if unsafe { Shell_NotifyIconW(message, &data) } == 0 && !self.visible {
            // 少数情况下（explorer 刚重启）第一次会失败，改一次再试。
            data.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
            if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
                return;
            }
        }
        self.visible = true;
    }

    /// explorer 重启后托盘区被清空，需要重新注册。
    pub fn forget(&mut self) {
        self.visible = false;
    }

    pub fn remove(&mut self) {
        if !self.visible {
            return;
        }
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.owner;
        data.uID = ICON_ID;
        unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        self.visible = false;
    }

    fn data(&self, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.owner;
        data.uID = ICON_ID;
        data.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = icon;

        // szTip 是 [u16; 128]，含结尾 NUL，超出的直接截掉。
        let limit = data.szTip.len() - 1;
        for (slot, unit) in data.szTip.iter_mut().zip(tip.encode_utf16().take(limit)) {
            *slot = unit;
        }
        data
    }
}
