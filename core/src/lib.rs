//! PasteEverything 核心库（C ABI）。
//!
//! 界面层只通过这里导出的函数与核心交互，字符串一律为 UTF-8。
//!
//! 约定：
//! * 返回 `0` 表示成功，非 0 表示失败；失败原因用 [`pe_last_error`] 读取。
//! * 字符串输出函数返回写入的字节数，缓冲区不足时返回 `-1`。

mod backend;
mod engine;
mod hotkey;
mod pacing;
mod settings;
mod text;
mod tray;
mod typer;
mod win;

use std::ffi::{CStr, c_char, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::CreateMutexW;

use pacing::SpeedTier;

/// 成功。
pub const PE_OK: i32 = 0;
/// 通用失败，详见 `pe_last_error`。
pub const PE_ERROR: i32 = 1;
/// 已经有另一个实例在运行。
pub const PE_ALREADY_RUNNING: i32 = 2;

/// 单实例互斥量句柄（进程存活期间保持打开）。
static MUTEX: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

fn acquire_single_instance() -> bool {
    unsafe {
        let name: Vec<u16> = "Local\\PasteEverything.SingleInstance"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let h = CreateMutexW(null(), 1, name.as_ptr());
        if h.is_null() {
            // 拿不到互斥量就不拦启动，最坏情况是热键注册冲突
            return true;
        }
        let already = GetLastError() == ERROR_ALREADY_EXISTS;
        MUTEX.store(h as *mut c_void, Ordering::SeqCst);
        !already
    }
}

/// 把字符串写进调用方缓冲区（带结尾 NUL），返回字节数。
unsafe fn write_str(buf: *mut u8, cap: i32, s: &str) -> i32 {
    if buf.is_null() || cap <= 0 {
        return -1;
    }
    let bytes = s.as_bytes();
    if bytes.len() + 1 > cap as usize {
        return -1;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
        *buf.add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

fn fail(msg: impl Into<String>) -> i32 {
    engine::engine().set_last_error(msg);
    PE_ERROR
}

/// 初始化：单实例检查、载入设置、启动守护线程（注册全局热键）。
#[no_mangle]
pub extern "C" fn pe_init() -> i32 {
    if !acquire_single_instance() {
        return PE_ALREADY_RUNNING;
    }
    match engine::start() {
        Ok(()) => PE_OK,
        Err(e) => fail(e),
    }
}

/// 停止守护线程并释放资源。
#[no_mangle]
pub extern "C" fn pe_shutdown() {
    engine::stop();
}

/// 当前速度档位：1 = 模拟真人打字，2 = 无感粘贴（默认），3 = 介于两者之间。
#[no_mangle]
pub extern "C" fn pe_get_speed() -> i32 {
    engine::engine().settings().speed.as_i32()
}

/// 设置速度档位（1..=3），仅影响内存，保存后持久化。
#[no_mangle]
pub extern "C" fn pe_set_speed(tier: i32) -> i32 {
    match SpeedTier::from_i32(tier) {
        Some(t) => {
            engine::set_speed(t);
            PE_OK
        }
        None => fail("速度档位只能是 1、2 或 3"),
    }
}

/// 某档位的展示名称，如 `极速粘贴`（供界面展示，保证与核心一致）。
#[no_mangle]
pub extern "C" fn pe_speed_name(tier: i32, buf: *mut u8, cap: i32) -> i32 {
    let name = SpeedTier::from_i32(tier).map(|t| t.name()).unwrap_or("");
    unsafe { write_str(buf, cap, name) }
}

/// 注册托盘动作回调：1 = 恢复窗口，2 = 真正退出。传空指针表示取消。
///
/// 回调在守护线程上被调用，界面层需要自行切回 UI 线程。
#[no_mangle]
pub extern "C" fn pe_set_tray_callback(cb: Option<engine::TrayCallback>) {
    engine::set_tray_callback(cb);
}

/// 某档位每秒输入单元数（供界面展示，保证与核心一致）。
#[no_mangle]
pub extern "C" fn pe_speed_rate(tier: i32) -> i32 {
    SpeedTier::from_i32(tier).map(|t| t.rate() as i32).unwrap_or(0)
}

/// 当前快捷键的修饰键位（Windows `MOD_*` 取值）。
#[no_mangle]
pub extern "C" fn pe_get_hotkey_mods() -> i32 {
    engine::engine().settings().hotkey.mods as i32
}

/// 当前快捷键的虚拟键码。
#[no_mangle]
pub extern "C" fn pe_get_hotkey_vk() -> i32 {
    engine::engine().settings().hotkey.vk as i32
}

/// 当前快捷键的展示文本，如 `Ctrl+Shift+V`。
#[no_mangle]
pub extern "C" fn pe_get_hotkey_text(buf: *mut u8, cap: i32) -> i32 {
    let text = hotkey::to_display(&engine::engine().settings().hotkey);
    unsafe { write_str(buf, cap, &text) }
}

/// 设置快捷键（仅内存，保存后持久化并生效）。
///
/// `mods` 使用 Windows `MOD_*` 位：Alt=1、Ctrl=2、Shift=4、Win=8。
#[no_mangle]
pub extern "C" fn pe_set_hotkey(mods: i32, vk: i32) -> i32 {
    if !(0..=15).contains(&mods) || !(0..=255).contains(&vk) {
        return fail("快捷键参数超出范围");
    }
    let spec = hotkey::HotkeySpec {
        mods: mods as u32,
        vk: vk as u16,
    };
    match engine::set_hotkey(spec) {
        Ok(()) => PE_OK,
        Err(e) => fail(e),
    }
}

/// 保存设置到磁盘并让快捷键立即生效。
#[no_mangle]
pub extern "C" fn pe_save() -> i32 {
    match engine::save_settings() {
        Ok(()) => PE_OK,
        Err(e) => fail(e),
    }
}

/// 恢复默认设置（仅内存，需要再调用 `pe_save`）。
#[no_mangle]
pub extern "C" fn pe_reset_defaults() -> i32 {
    engine::engine().set_settings(settings::Settings::default());
    PE_OK
}

/// 临时挂起全局热键（界面录制快捷键时使用）。
#[no_mangle]
pub extern "C" fn pe_hotkey_suspend() -> i32 {
    engine::suspend_hotkey();
    PE_OK
}

/// 恢复全局热键。
#[no_mangle]
pub extern "C" fn pe_hotkey_resume() -> i32 {
    engine::resume_hotkey();
    PE_OK
}

/// 运行状态：0 = 未启动，1 = 监听中，2 = 正在输入，3 = 出错。
#[no_mangle]
pub extern "C" fn pe_status() -> i32 {
    engine::engine().status()
}

/// 立即中止正在进行的输入（界面点“暂停”时先撤销手上的活）。
#[no_mangle]
pub extern "C" fn pe_cancel() -> i32 {
    engine::engine().cancel_typing();
    PE_OK
}

/// 立即触发一次模拟键盘输入（与按下全局热键等价）；正在输入时调用则取消。
#[no_mangle]
pub extern "C" fn pe_trigger() -> i32 {
    engine::trigger_typing();
    PE_OK
}

/// 由界面层写入一条错误信息（例如「立即输入」找不到可输入的目标窗口）。
#[no_mangle]
pub extern "C" fn pe_set_error(msg: *const c_char) -> i32 {
    if msg.is_null() {
        return PE_ERROR;
    }
    let msg = unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned();
    engine::engine().set_last_error(msg);
    PE_OK
}

/// 从托盘图标弹一条气泡提示。
///
/// 关闭到托盘时用：未打包的 exe 没有 AUMID 注册，`AppNotification` 的 toast 会被系统
/// 静默丢弃（实测既没有注册项也不显示），托盘气泡不需要应用身份，任何环境都能弹。
#[no_mangle]
pub extern "C" fn pe_tray_notify(title: *const c_char, body: *const c_char) -> i32 {
    if title.is_null() || body.is_null() {
        return PE_ERROR;
    }
    let title = unsafe { CStr::from_ptr(title) }.to_string_lossy();
    let body = unsafe { CStr::from_ptr(body) }.to_string_lossy();
    unsafe { tray::notify(engine::engine().hwnd(), &title, &body) };
    PE_OK
}

/// 最近一次错误信息（UTF-8）。
#[no_mangle]
pub extern "C" fn pe_last_error(buf: *mut u8, cap: i32) -> i32 {
    let text = engine::engine().last_error();
    unsafe { write_str(buf, cap, &text) }
}

/// 设置文件路径（UTF-8）。
#[no_mangle]
pub extern "C" fn pe_settings_path(buf: *mut u8, cap: i32) -> i32 {
    let text = settings::settings_path().to_string_lossy().into_owned();
    unsafe { write_str(buf, cap, &text) }
}

/// 核心版本号。
#[no_mangle]
pub extern "C" fn pe_version(buf: *mut u8, cap: i32) -> i32 {
    unsafe { write_str(buf, cap, env!("CARGO_PKG_VERSION")) }
}
