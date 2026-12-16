//! Win32 基础层：输入注入、剪贴板、焦点查询、消息窗口、全局热键与键盘钩子。
//!
//! 这里只提供原语，逻辑都在 [`crate::engine`]。

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, WaitForInputIdle,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MOD_NOREPEAT, RegisterHotKey, SendInput, UnregisterHotKey, VK_CONTROL,
    VK_ESCAPE, VK_LWIN, VK_MENU, VK_RETURN, VK_RWIN, VK_SHIFT, VK_TAB,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DispatchMessageW, ES_PASSWORD, GWL_STYLE,
    GetClassNameW, GetGUIThreadInfo, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
    GetWindowThreadProcessId, GUITHREADINFO, HOOKPROC, HWND_MESSAGE, KBDLLHOOKSTRUCT, MSG,
    PostMessageW, RegisterClassExW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WM_CLOSE, WM_KEYDOWN, WM_SYSKEYDOWN, WNDCLASSEXW, WH_KEYBOARD_LL,
};

use crate::backend::{Backend, ClipError, SendError};
use crate::hotkey::HotkeySpec;
use crate::text::{Key, Unit};

const CF_UNICODETEXT: u32 = 13;
/// 剪贴板读取上限（UTF-16 码元），防止异常大的句柄吃掉内存。
const MAX_CLIP_UTF16: usize = 32 * 1024 * 1024;
/// 输入事件唯一标记计数器。
static EVENT_SEQ: AtomicU32 = AtomicU32::new(1);

/// 全局热键 ID（本进程只注册一个）。
pub const HOTKEY_ID: i32 = 1;

// ---------------------------------------------------------------------------
// 输入注入
// ---------------------------------------------------------------------------

/// Windows 输入后端。
pub struct WinBackend {
    /// 复用的 INPUT 缓冲，避免逐批分配。
    buf: Vec<INPUT>,
    target_pid: u32,
    proc: HANDLE,
}

impl Default for WinBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WinBackend {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
            target_pid: 0,
            proc: null_mut(),
        }
    }
}

impl Drop for WinBackend {
    fn drop(&mut self) {
        if !self.proc.is_null() {
            unsafe { CloseHandle(self.proc) };
            self.proc = null_mut();
        }
    }
}

#[inline]
fn kb_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    // 每个事件带唯一的 time / dwExtraInfo，避免系统合并相邻的相同键盘事件。
    let seq = EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: seq,
                dwExtraInfo: seq as usize,
            },
        },
    }
}

impl Backend for WinBackend {
    fn send(&mut self, units: &[Unit]) -> Result<(), SendError> {
        if units.is_empty() {
            return Ok(());
        }
        self.buf.clear();
        for u in units {
            match *u {
                Unit::Unicode(c) => {
                    // KEYEVENTF_UNICODE：wVk 必须为 0，wScan 是 UTF-16 码元。
                    self.buf.push(kb_input(0, c, KEYEVENTF_UNICODE));
                    self.buf
                        .push(kb_input(0, c, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
                Unit::Key { key, mods } => {
                    let vk = match key {
                        Key::Enter => VK_RETURN,
                        Key::Tab => VK_TAB,
                    };
                    let shift = mods & crate::text::MOD_SHIFT != 0;
                    let ctrl = mods & crate::text::MOD_CONTROL != 0;
                    let alt = mods & crate::text::MOD_ALT != 0;
                    if shift {
                        self.buf.push(kb_input(VK_SHIFT, 0, 0));
                    }
                    if ctrl {
                        self.buf.push(kb_input(VK_CONTROL, 0, 0));
                    }
                    if alt {
                        self.buf.push(kb_input(VK_MENU, 0, 0));
                    }
                    self.buf.push(kb_input(vk, 0, 0));
                    self.buf.push(kb_input(vk, 0, KEYEVENTF_KEYUP));
                    if alt {
                        self.buf.push(kb_input(VK_MENU, 0, KEYEVENTF_KEYUP));
                    }
                    if ctrl {
                        self.buf.push(kb_input(VK_CONTROL, 0, KEYEVENTF_KEYUP));
                    }
                    if shift {
                        self.buf.push(kb_input(VK_SHIFT, 0, KEYEVENTF_KEYUP));
                    }
                }
            }
        }

        let expected = self.buf.len();
        let sent = unsafe { SendInput(expected as u32, self.buf.as_ptr(), size_of::<INPUT>() as i32) };
        if sent == 0 {
            let err = unsafe { GetLastError() };
            return Err(if err == ERROR_ACCESS_DENIED {
                SendError::Blocked
            } else {
                SendError::Failed(err)
            });
        }
        if sent as usize != expected {
            return Err(SendError::Partial {
                sent: sent as usize,
                expected,
            });
        }
        Ok(())
    }

    fn sync_target(&mut self, timeout: Duration) -> bool {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 {
                return false;
            }
            if pid != self.target_pid {
                if !self.proc.is_null() {
                    CloseHandle(self.proc);
                    self.proc = null_mut();
                }
                self.target_pid = pid;
                // PROCESS_QUERY_INFORMATION | PROCESS_SYNCHRONIZE
                self.proc = OpenProcess(PROCESS_QUERY_INFORMATION | 0x0010_0000, 0, pid);
            }
            if self.proc.is_null() {
                return false;
            }
            // WaitForInputIdle 只覆盖硬件输入队列，看不到 posted 队列，
            // 所以它是辅助手段，真正保证不丢字的是限速。
            let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
            WaitForInputIdle(self.proc, ms) == 0
        }
    }

    fn focus_token(&self) -> usize {
        unsafe { GetForegroundWindow() as usize }
    }

    fn is_password_field(&self) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() {
                return false;
            }
            let mut tid = 0u32;
            GetWindowThreadProcessId(fg, &mut tid);
            let mut gti: GUITHREADINFO = std::mem::zeroed();
            gti.cbSize = size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(tid, &mut gti) == 0 {
                return false;
            }
            let focus = gti.hwndFocus;
            if focus.is_null() {
                return false;
            }
            let style = GetWindowLongPtrW(focus, GWL_STYLE);
            (style as u32 & ES_PASSWORD as u32) != 0
        }
    }

    fn clipboard_text(&mut self) -> Result<String, ClipError> {
        unsafe {
            // OpenClipboard 全局独占，被别的进程占着时重试几次。
            let mut opened = false;
            for i in 0..12 {
                if OpenClipboard(null_mut()) != 0 {
                    opened = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(8 + i * 4));
            }
            if !opened {
                return Err(ClipError::Busy);
            }

            let result = (|| {
                if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                    return Err(ClipError::NoText);
                }
                let h = GetClipboardData(CF_UNICODETEXT);
                if h.is_null() {
                    return Err(ClipError::NoText);
                }
                let p = GlobalLock(h) as *const u16;
                if p.is_null() {
                    return Err(ClipError::Failed("GlobalLock 失败".into()));
                }
                let mut len = 0usize;
                while *p.add(len) != 0 && len < MAX_CLIP_UTF16 {
                    len += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
                GlobalUnlock(h);
                Ok(s)
            })();

            CloseClipboard();
            result
        }
    }
}

// ---------------------------------------------------------------------------
// 消息窗口 / 热键 / 钩子
// ---------------------------------------------------------------------------

pub type WndProcFn = unsafe extern "system" fn(HWND, u32, usize, isize) -> isize;

/// 创建只用于接收消息的隐藏窗口。
pub unsafe fn create_message_window(
    class: &str,
    title: &str,
    proc: WndProcFn,
) -> Result<HWND, String> {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let class_w: Vec<u16> = class.encode_utf16().chain(Some(0)).collect();
        let title_w: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_w.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_w.as_ptr(),
            title_w.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            hinst,
            null(),
        );
        if hwnd.is_null() {
            return Err(format!("创建消息窗口失败，错误码 {}", GetLastError()));
        }
        Ok(hwnd)
    }
}

/// 注册全局热键。`MOD_NOREPEAT` 避免长按反复触发。
///
/// `spec.mods` 用的就是 Windows 的 `MOD_*` 取值（见 [`crate::hotkey`]）。
pub fn register_hotkey(hwnd: HWND, spec: &HotkeySpec) -> Result<(), u32> {
    let ok = unsafe { RegisterHotKey(hwnd, HOTKEY_ID, spec.mods | MOD_NOREPEAT, spec.vk as u32) };
    if ok == 0 {
        return Err(unsafe { GetLastError() });
    }
    Ok(())
}

/// 注销全局热键（未注册时忽略错误）。
pub fn unregister_hotkey(hwnd: HWND) {
    unsafe {
        UnregisterHotKey(hwnd, HOTKEY_ID);
    }
}

/// 安装只读低级键盘钩子（用于打字过程中捕获 Esc）。
pub unsafe fn install_keyboard_hook(proc: HOOKPROC) -> *mut c_void {
    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, proc, GetModuleHandleW(null()), 0) }
}

pub unsafe fn remove_keyboard_hook(hook: *mut c_void) {
    unsafe {
        if !hook.is_null() {
            UnhookWindowsHookEx(hook);
        }
    }
}

/// 把消息转发给下一个钩子（钩子回调必须调用，否则会吞掉全系统的按键）。
pub unsafe fn call_next_hook(code: i32, wparam: usize, lparam: isize) -> isize {
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// 读取低级键盘钩子事件里的虚拟键码。
pub unsafe fn hook_vk(lparam: isize) -> u32 {
    unsafe { (*(lparam as *const KBDLLHOOKSTRUCT)).vkCode }
}

/// 钩子回调里的 wParam 是否表示"按下"。
pub fn is_key_down_message(wparam: usize) -> bool {
    let m = wparam as u32;
    m == WM_KEYDOWN || m == WM_SYSKEYDOWN
}

/// 钩子事件是否由程序自己注入（SendInput）。
///
/// 必须跳过：否则我们打出去的字会被自己的钩子当成热键，既吞字又触发递归。
pub fn hook_is_injected(lparam: isize) -> bool {
    unsafe {
        // KBDLLHOOKSTRUCT.flags 的 LLKHF_INJECTED 位
        (*(lparam as *const KBDLLHOOKSTRUCT)).flags & 0x10 != 0
    }
}

/// 当前按住的修饰键（MOD_* 位掩码），供钩子里比对热键。
pub fn async_modifiers() -> u32 {
    let down = |vk: u16| unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
    let mut mods = 0;
    if down(VK_CONTROL) {
        mods |= crate::hotkey::MOD_CONTROL;
    }
    if down(VK_SHIFT) {
        mods |= crate::hotkey::MOD_SHIFT;
    }
    if down(VK_MENU) {
        mods |= crate::hotkey::MOD_ALT;
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        mods |= crate::hotkey::MOD_WIN;
    }
    mods
}

/// 前台窗口的进程名（小写，含扩展名）。
pub fn foreground_exe_name() -> Option<String> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let name = path.rsplit('\\').next().unwrap_or("").to_ascii_lowercase();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }
}

/// 前台窗口的窗口类名。
pub fn foreground_class_name() -> Option<String> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&buf[..n as usize]))
        }
    }
}

/// 会独占键盘的客户端进程（远程桌面类）。
const KEYBOARD_HIJACKERS: &[&str] = &[
    "mstsc.exe",           // 远程桌面连接
    "msrdc.exe",           // Windows App（新版远程桌面客户端）
    "wfica32.exe",         // Citrix Workspace
    "wfica.exe",
    "vmware-view.exe",     // VMware Horizon
    "vmware-remotemks.exe",
    "bettergi.exe",        // BetterGI（自带键盘钩子，会抢走组合键）
];

/// 对应的窗口类名兜底（进程改名 / 套壳时仍能认出来）。
const KEYBOARD_HIJACKER_CLASSES: &[&str] = &[
    "TscShellContainerClass", // mstsc / Windows App 的主容器
    "RAIL_WINDOW",            // RemoteApp
];

/// 前台窗口是否属于“会把键盘抢走、导致系统热键收不到”的那类客户端。
///
/// 这类窗口拿到焦点后，`RegisterHotKey` 注册的全局热键不会触发（按键被客户端直接
/// 转发到远端），只有低级键盘钩子还能看到。判断只用来决定“要不要让钩子接管”，
/// 认不出来时按普通桌面处理，行为保持不变。
pub fn keyboard_is_hijacked() -> bool {
    if let Some(name) = foreground_exe_name() {
        if KEYBOARD_HIJACKERS.iter().any(|k| name.eq_ignore_ascii_case(k)) {
            return true;
        }
    }
    if let Some(class) = foreground_class_name() {
        if KEYBOARD_HIJACKER_CLASSES
            .iter()
            .any(|k| class.eq_ignore_ascii_case(k))
        {
            return true;
        }
    }
    false
}

/// Esc 的虚拟键码。
pub const VK_ESC: u16 = VK_ESCAPE;

/// 请求消息循环退出。
pub unsafe fn post_close(hwnd: HWND) {
    unsafe {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    }
}

/// 阻塞式消息循环，直到收到 WM_QUIT。
pub unsafe fn message_loop() {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        loop {
            let r = GetMessageW(&mut msg, null_mut(), 0, 0);
            if r <= 0 {
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
