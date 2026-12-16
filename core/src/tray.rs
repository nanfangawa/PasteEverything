//! 系统托盘：图标 + 右键菜单。
//!
//! 托盘图标挂在守护线程的消息窗口上，因此不需要额外的线程或窗口；
//! 菜单命令通过回调交给界面层处理（打开窗口 / 暂停·继续 / 真正退出）。
//!
//! 图标优先用 exe 目录下的 `Assets\app.ico`，取不到才退回系统通用图标，
//! 这样托盘、任务栏、exe 文件是同一张 Logo。

use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NONE, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, GetSystemMetrics, IDI_APPLICATION,
    IMAGE_ICON, LR_LOADFROMFILE, LoadIconW, LoadImageW, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    WM_LBUTTONUP, WM_RBUTTONUP,
};

use crate::engine;

/// 托盘图标发给窗口的自定义消息。
pub const TRAY_MSG: u32 = 0x8002;
const TRAY_ID: u32 = 1;

/// 动作：打开主窗口。
pub const ACTION_RESTORE: i32 = 1;
/// 动作：真正退出。
pub const ACTION_QUIT: i32 = 2;
/// 动作：暂停 / 继续监听（具体方向由界面层按自身状态决定）。
pub const ACTION_TOGGLE: i32 = 3;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// 加载托盘图标：优先 exe 旁边的 Assets\app.ico，失败退回系统图标。
unsafe fn load_icon() -> isize {
    unsafe {
        let path = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("Assets").join("app.ico")));

        if let Some(path) = path {
            if path.exists() {
                let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
                let cx = GetSystemMetrics(SM_CXSMICON);
                let cy = GetSystemMetrics(SM_CYSMICON);
                let handle = LoadImageW(
                    null_mut(),
                    file.as_ptr(),
                    IMAGE_ICON,
                    cx,
                    cy,
                    LR_LOADFROMFILE,
                );
                if !handle.is_null() {
                    return handle as isize;
                }
            }
        }

        LoadIconW(null_mut(), IDI_APPLICATION) as isize
    }
}

/// 添加托盘图标。
pub unsafe fn add(hwnd: HWND, tip: &str) -> bool {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = TRAY_MSG;
        nid.hIcon = load_icon() as _;

        let tip_w = wide(tip);
        let n = tip_w.len().min(nid.szTip.len());
        nid.szTip[..n].copy_from_slice(&tip_w[..n]);

        Shell_NotifyIconW(NIM_ADD, &nid) != 0
    }
}

/// 移除托盘图标。
pub unsafe fn remove(hwnd: HWND) {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ID;
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// 从托盘图标弹一条气泡提示。
///
/// 未打包的 exe 没有 AUMID 注册，`AppNotification` 的 toast 会被系统静默丢弃（实测无任何
/// 注册项、也不显示），所以走托盘气泡这条路：不需要应用身份，任何环境都能弹。
/// Windows 11 上它同样以系统横幅的形式出现。
pub unsafe fn notify(hwnd: HWND, title: &str, body: &str) {
    unsafe {
        if hwnd.is_null() {
            return;
        }
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ID;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_NONE;

        let title_w = wide(title);
        let n = title_w.len().min(nid.szInfoTitle.len());
        nid.szInfoTitle[..n].copy_from_slice(&title_w[..n]);

        let body_w = wide(body);
        let n = body_w.len().min(nid.szInfo.len());
        nid.szInfo[..n].copy_from_slice(&body_w[..n]);

        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// 菜单顶部那行灰色状态文字：让用户在托盘里就能确认当前状态。
fn status_text(paused: bool) -> String {
    if paused {
        return "已暂停 · 快捷键不响应".to_string();
    }
    let e = engine::engine();
    let state = match e.status() {
        1 => "监听中",
        2 => "正在输入",
        0 => "未就绪",
        _ => "出错",
    };
    format!("{state} · {}", e.settings().speed.name())
}

/// 处理托盘回调消息，返回要执行的动作。
///
/// 左键单击 = 打开主窗口；右键单击 = 弹出菜单。
pub unsafe fn handle_message(hwnd: HWND, lparam: isize) -> Option<i32> {
    unsafe {
        match lparam as u32 {
            WM_LBUTTONUP => Some(ACTION_RESTORE),
            WM_RBUTTONUP => {
                let hmenu = CreatePopupMenu();
                if hmenu.is_null() {
                    return None;
                }

                // 文案与状态先算完再弹菜单：TrackPopupMenu 会阻塞，
                // 这期间不能让界面线程还等着引擎的设置锁。
                let paused = engine::engine().is_suspended();
                let status = wide(&status_text(paused));
                let toggle = wide(if paused { "开始监听" } else { "暂停监听" });
                let open = wide("打开主窗口");
                let quit = wide("退出 PasteEverything");

                AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, status.as_ptr());
                AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
                AppendMenuW(hmenu, MF_STRING, ACTION_TOGGLE as usize, toggle.as_ptr());
                AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
                AppendMenuW(hmenu, MF_STRING, ACTION_RESTORE as usize, open.as_ptr());
                AppendMenuW(hmenu, MF_STRING, ACTION_QUIT as usize, quit.as_ptr());

                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                // 必须先把窗口提到前台，否则菜单在别处点一下不会消失
                SetForegroundWindow(hwnd);
                let cmd = TrackPopupMenu(
                    hmenu,
                    TPM_RIGHTBUTTON | TPM_RETURNCMD,
                    pt.x,
                    pt.y,
                    0,
                    hwnd,
                    null(),
                );
                DestroyMenu(hmenu);

                match cmd {
                    1 => Some(ACTION_RESTORE),
                    2 => Some(ACTION_QUIT),
                    3 => Some(ACTION_TOGGLE),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}
