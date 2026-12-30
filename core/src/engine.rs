//! 引擎：守护线程（消息循环 + 全局热键 + Esc 钩子）、设置状态与打字调度。
//!
//! 线程模型：
//! * **守护线程**：拥有隐藏消息窗口与消息循环。热键注册/注销**必须**在这里执行
//!   （`RegisterHotKey` 绑定的是注册它的线程，跨线程注销会失败），
//!   打字期间它不能被阻塞。
//! * **打字线程**：每次触发临时创建，负责读剪贴板与注入输入，
//!   这样 Esc 钩子在打字过程中仍然有效。
//! * 界面线程通过投递命令消息让守护线程代为执行热键变更，并等待结果。

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, PostMessageW, PostQuitMessage, WM_CLOSE, WM_DESTROY, WM_HOTKEY,
};

use crate::backend::Backend;
use crate::hotkey::{self, HotkeySpec};
use crate::pacing::SpeedTier;
use crate::settings::{self, Settings};
use crate::tray;
use crate::text::{TextOptions, build_plan};
use crate::typer::Typer;
use crate::win::{self, WinBackend};

/// 调试日志：仅在设置了环境变量 `PE_DEBUG_LOG` 时写文件，默认零开销。
fn dbg(msg: &str) {
    let Ok(path) = std::env::var("PE_DEBUG_LOG") else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "[{:?}] {msg}", std::thread::current().id());
    }
}

/// 状态码（对外以 C ABI 暴露给界面层）。
pub const STATUS_STOPPED: i32 = 0;
pub const STATUS_RUNNING: i32 = 1;
pub const STATUS_TYPING: i32 = 2;
pub const STATUS_ERROR: i32 = 3;

/// 守护线程与打字线程的栈都压到最小，进程常驻内存更小。
const DAEMON_STACK: usize = 512 * 1024;
const WORKER_STACK: usize = 256 * 1024;

/// 自定义消息：界面线程请求守护线程执行一条命令。
const WM_APP_CMD: u32 = 0x8001;
/// 钩子命中热键后投递给守护线程的触发消息（键盘被客户端抢走时走这条路）。
const WM_APP_TRIGGER: u32 = 0x8003;

/// 托盘动作回调（由界面层注册，在守护线程上被调用）。
pub type TrayCallback = extern "C" fn(i32);

/// 已注册的托盘回调（以整数保存函数指针，避免 Send/Sync 约束）。
static TRAY_CALLBACK: AtomicUsize = AtomicUsize::new(0);

/// 注册托盘动作回调；传 `None` 表示取消。
pub fn set_tray_callback(cb: Option<TrayCallback>) {
    let addr = cb.map(|f| f as usize).unwrap_or(0);
    TRAY_CALLBACK.store(addr, Ordering::SeqCst);
}

fn invoke_tray_callback(action: i32) {
    let addr = TRAY_CALLBACK.load(Ordering::SeqCst);
    if addr == 0 {
        return;
    }
    // SAFETY: 地址来自上面注册的 `extern "C" fn(i32)`
    let cb: TrayCallback = unsafe { std::mem::transmute::<usize, TrayCallback>(addr) };
    cb(action);
}

/// 让守护线程代为执行的命令。
#[derive(Clone, Copy, Debug)]
enum Command {
    /// 让指定热键生效。
    Apply(HotkeySpec),
    /// 临时注销热键（界面录制快捷键时）。
    Suspend,
    /// 恢复热键。
    Resume,
}

/// 界面线程 → 守护线程的命令通道。
struct CmdState {
    pending: Option<Command>,
    result: Option<Result<(), String>>,
}

struct CmdSync {
    state: Mutex<CmdState>,
    done: Condvar,
}

static CMD: OnceLock<CmdSync> = OnceLock::new();

fn cmd_sync() -> &'static CmdSync {
    CMD.get_or_init(|| CmdSync {
        state: Mutex::new(CmdState {
            pending: None,
            result: None,
        }),
        done: Condvar::new(),
    })
}

/// 引擎状态。
pub struct Engine {
    /// 界面当前看到的设置（未保存的修改也在这里）。
    settings: Mutex<Settings>,
    /// 已成功注册的全局热键（只在守护线程读写）。
    applied: Mutex<Option<HotkeySpec>>,
    /// 热键是否被界面临时挂起。
    suspended: AtomicBool,
    status: AtomicI32,
    typing: AtomicBool,
    cancel: AtomicBool,
    last_error: Mutex<String>,
    hwnd: AtomicPtr<c_void>,
    daemon: Mutex<Option<JoinHandle<()>>>,
}

static ENGINE: OnceLock<Engine> = OnceLock::new();

/// 获取全局引擎。
pub fn engine() -> &'static Engine {
    ENGINE.get_or_init(|| Engine {
        settings: Mutex::new(Settings::default()),
        applied: Mutex::new(None),
        suspended: AtomicBool::new(false),
        status: AtomicI32::new(STATUS_STOPPED),
        typing: AtomicBool::new(false),
        cancel: AtomicBool::new(false),
        last_error: Mutex::new(String::new()),
        hwnd: AtomicPtr::new(null_mut()),
        daemon: Mutex::new(None),
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Engine {
    pub fn settings(&self) -> Settings {
        *lock(&self.settings)
    }

    pub fn set_settings(&self, s: Settings) {
        *lock(&self.settings) = s;
    }

    pub fn status(&self) -> i32 {
        self.status.load(Ordering::Relaxed)
    }

    /// 全局热键是否处于挂起状态（界面上的“已暂停”）。
    ///
    /// 界面暂停监听时走的就是已有的 `suspend_hotkey`，所以这里不需要新增状态，
    /// 直接复用 `suspended` 标志，托盘菜单据此显示“暂停监听 / 开始监听”。
    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::SeqCst)
    }

    /// 立即中止正在进行的输入（等价于打字过程中按 Esc）。
    ///
    /// 空闲时置位无副作用：下一次打字开始会把标志清零。
    pub fn cancel_typing(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub fn last_error(&self) -> String {
        lock(&self.last_error).clone()
    }

    /// 记录错误信息（供界面读取）。
    pub fn set_last_error(&self, msg: impl Into<String>) {
        self.set_error(msg);
    }

    fn set_error(&self, msg: impl Into<String>) {
        *lock(&self.last_error) = msg.into();
    }

    fn clear_error(&self) {
        lock(&self.last_error).clear();
    }

    /// 守护线程消息窗口的句柄（托盘气泡、菜单都挂在它上面）。
    pub fn hwnd(&self) -> HWND {
        self.hwnd.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// 生命周期
// ---------------------------------------------------------------------------

/// 启动守护线程并等待其就绪。
pub fn start() -> Result<(), String> {
    let e = engine();
    if !e.hwnd().is_null() {
        return Ok(());
    }

    e.set_settings(settings::load());

    let handle = std::thread::Builder::new()
        .name("pe-daemon".into())
        .stack_size(DAEMON_STACK)
        .spawn(daemon_main)
        .map_err(|err| format!("启动守护线程失败: {err}"))?;
    *lock(&e.daemon) = Some(handle);

    // 等窗口创建完成（最多 3 秒）
    for _ in 0..300 {
        if !e.hwnd().is_null() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err("守护线程启动超时".into())
}

/// 停止守护线程。
pub fn stop() {
    let e = engine();
    let hwnd = e.hwnd();
    if hwnd.is_null() {
        return;
    }
    e.cancel.store(true, Ordering::SeqCst);
    unsafe { win::post_close(hwnd) };
    if let Some(handle) = lock(&e.daemon).take() {
        let _ = handle.join();
    }
    e.hwnd.store(null_mut(), Ordering::SeqCst);
    e.status.store(STATUS_STOPPED, Ordering::SeqCst);
}

fn daemon_main() {
    let e = engine();
    unsafe {
        let hwnd = match win::create_message_window(
            "PasteEverythingMsgWnd",
            "PasteEverything",
            wnd_proc,
        ) {
            Ok(h) => h,
            Err(msg) => {
                e.set_error(msg);
                e.status.store(STATUS_ERROR, Ordering::SeqCst);
                return;
            }
        };
        e.hwnd.store(hwnd as *mut c_void, Ordering::SeqCst);
        dbg(&format!("daemon window created: {hwnd:?}"));

        // 注册启动时的全局热键（就在守护线程上）
        let spec = e.settings().hotkey;
        match win::register_hotkey(hwnd, &spec) {
            Ok(()) => {
                *lock(&e.applied) = Some(spec);
                e.clear_error();
                e.status.store(STATUS_RUNNING, Ordering::SeqCst);
                dbg(&format!("hotkey registered: {}", hotkey::to_storage(&spec)));
            }
            Err(code) => {
                *lock(&e.applied) = None;
                e.set_error(format!(
                    "热键 {} 无法注册（错误码 {code}），可能已被其他程序占用",
                    hotkey::to_display(&spec)
                ));
                e.status.store(STATUS_ERROR, Ordering::SeqCst);
            }
        }

        let hook = win::install_keyboard_hook(Some(ll_hook));

        if tray::add(hwnd, "PasteEverything") {
            dbg("tray icon added");
        } else {
            dbg("tray icon FAILED");
        }

        win::message_loop();

        tray::remove(hwnd);
        win::remove_keyboard_hook(hook);
        win::unregister_hotkey(hwnd);
        *lock(&e.applied) = None;
        e.hwnd.store(null_mut(), Ordering::SeqCst);
        e.status.store(STATUS_STOPPED, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// 命令通道：热键变更一律交给守护线程
// ---------------------------------------------------------------------------

/// 让守护线程执行命令并等待结果。
fn run_on_daemon(cmd: Command) -> Result<(), String> {
    let e = engine();
    let hwnd = e.hwnd();
    if hwnd.is_null() {
        return Err("引擎尚未启动".into());
    }

    let sync = cmd_sync();
    {
        let mut st = lock(&sync.state);
        st.pending = Some(cmd);
        st.result = None;
    }
    unsafe {
        PostMessageW(hwnd, WM_APP_CMD, 0, 0);
    }

    let mut st = lock(&sync.state);
    let deadline = Instant::now() + Duration::from_secs(3);
    while st.result.is_none() {
        let now = Instant::now();
        if now >= deadline {
            return Err("应用设置超时".into());
        }
        st = sync
            .done
            .wait_timeout(st, deadline - now)
            .unwrap_or_else(|p| p.into_inner())
            .0;
    }
    st.result.take().unwrap_or(Ok(()))
}

/// 守护线程侧：执行命令并回填结果。
fn handle_command() {
    let sync = cmd_sync();
    let cmd = {
        let mut st = lock(&sync.state);
        st.pending.take()
    };
    let e = engine();
    let hwnd = e.hwnd();

    let result = match cmd {
        Some(Command::Apply(spec)) => apply_on_daemon(hwnd, spec),
        Some(Command::Suspend) => {
            if !e.suspended.swap(true, Ordering::SeqCst) && lock(&e.applied).is_some() {
                win::unregister_hotkey(hwnd);
            }
            Ok(())
        }
        Some(Command::Resume) => {
            if !e.suspended.swap(false, Ordering::SeqCst) {
                Ok(())
            } else {
                // 优先恢复上次成功注册的热键；没有的话按当前设置重新尝试
                let target = lock(&e.applied).or_else(|| Some(e.settings().hotkey));
                match target {
                    Some(spec) => match win::register_hotkey(hwnd, &spec) {
                        Ok(()) => {
                            *lock(&e.applied) = Some(spec);
                            e.clear_error();
                            e.status.store(STATUS_RUNNING, Ordering::SeqCst);
                            Ok(())
                        }
                        Err(code) => {
                            *lock(&e.applied) = None;
                            let msg = format!(
                                "热键 {} 无法注册（错误码 {code}），可能已被其他程序占用",
                                hotkey::to_display(&spec)
                            );
                            e.set_error(msg.clone());
                            e.status.store(STATUS_ERROR, Ordering::SeqCst);
                            Err(msg)
                        }
                    },
                    None => Ok(()),
                }
            }
        }
        None => Ok(()),
    };

    lock(&sync.state).result = Some(result);
    sync.done.notify_all();
}

/// 守护线程侧：让新热键生效，失败时回滚到原来的热键。
fn apply_on_daemon(hwnd: HWND, new: HotkeySpec) -> Result<(), String> {
    let e = engine();
    if hwnd.is_null() {
        return Err("引擎尚未启动".into());
    }
    if e.suspended.load(Ordering::SeqCst) {
        // 录制快捷键期间不注册；记下待生效的热键，resume 时统一注册
        *lock(&e.applied) = Some(new);
        return Ok(());
    }

    let mut applied = lock(&e.applied);
    if *applied == Some(new) {
        return Ok(());
    }
    if applied.is_some() {
        win::unregister_hotkey(hwnd);
    }
    match win::register_hotkey(hwnd, &new) {
        Ok(()) => {
            *applied = Some(new);
            e.clear_error();
            e.status.store(STATUS_RUNNING, Ordering::SeqCst);
            Ok(())
        }
        Err(code) => {
            // 回滚：尽量把原来的热键注册回来
            let mut restored = false;
            if let Some(old) = *applied {
                restored = win::register_hotkey(hwnd, &old).is_ok();
            }
            if !restored {
                *applied = None;
                e.status.store(STATUS_ERROR, Ordering::SeqCst);
            }
            Err(format!(
                "热键 {} 无法注册（错误码 {code}），可能已被其他程序占用",
                hotkey::to_display(&new)
            ))
        }
    }
}

/// 临时注销全局热键（界面录制快捷键时用，避免组合键被自己吞掉）。
pub fn suspend_hotkey() {
    let _ = run_on_daemon(Command::Suspend);
}

/// 恢复全局热键。
pub fn resume_hotkey() {
    let _ = run_on_daemon(Command::Resume);
}

/// 保存设置到磁盘并让热键立即生效。
pub fn save_settings() -> Result<(), String> {
    let s = engine().settings();
    settings::save(&s)?;
    run_on_daemon(Command::Apply(s.hotkey))
}

/// 修改速度档位（仅内存，保存后持久化）。
pub fn set_speed(tier: SpeedTier) {
    let e = engine();
    let mut s = e.settings();
    s.speed = tier;
    e.set_settings(s);
}

/// 修改热键（仅内存，保存后持久化并生效）。
pub fn set_hotkey(spec: HotkeySpec) -> Result<(), String> {
    if !hotkey::is_valid(&spec) {
        return Err("这个按键不能当全局快捷键：单独的 Ctrl / Shift / Alt / Win 不算一个键，请改成别的按键".into());
    }
    let e = engine();
    let mut s = e.settings();
    s.hotkey = spec;
    e.set_settings(s);
    Ok(())
}

// ---------------------------------------------------------------------------
// 触发与打字
// ---------------------------------------------------------------------------

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    unsafe {
        match msg {
            WM_HOTKEY => {
                dbg(&format!("WM_HOTKEY received, id={wparam}"));
                on_hotkey();
                0
            }
            WM_APP_CMD => {
                handle_command();
                0
            }
            WM_APP_TRIGGER => {
                on_hotkey();
                0
            }
            tray::TRAY_MSG => {
                if let Some(action) = tray::handle_message(hwnd, lparam) {
                    dbg(&format!("tray action {action}"));
                    invoke_tray_callback(action);
                }
                0
            }
            WM_CLOSE | WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// 只读低级键盘钩子：打字过程中捕获 Esc 取消，不吞掉任何按键。
unsafe extern "system" fn ll_hook(code: i32, wparam: usize, lparam: isize) -> isize {
    unsafe {
        if code >= 0 && win::is_key_down_message(wparam) && !win::hook_is_injected(lparam) {
            let e = engine();
            let vk = win::hook_vk(lparam);

            // 打字过程中按 Esc 取消
            if e.typing.load(Ordering::Relaxed) && vk == win::VK_ESC as u32 {
                e.cancel.store(true, Ordering::Relaxed);
            }

            // 键盘被远程桌面 / BetterGI 这类客户端抢走时，系统热键不会触发，
            // 只能靠钩子：命中当前热键就吞掉这次按键，再让守护线程去做打字。
            // 先做便宜的比较，命中后才去查前台进程（OpenProcess 有成本）
            if !e.suspended.load(Ordering::SeqCst) {
                let spec = lock(&e.applied).unwrap_or_else(|| e.settings().hotkey);
                if hotkey::matches(&spec, vk, win::async_modifiers())
                    && win::keyboard_is_hijacked()
                {
                    PostMessageW(e.hwnd(), WM_APP_TRIGGER, 0, 0);
                    return 1;
                }
            }
        }
        win::call_next_hook(code, wparam, lparam)
    }
}

fn on_hotkey() {
    dbg("on_hotkey: trigger");
    trigger_typing();
}

/// 触发一次模拟键盘输入；如果已经在输入，则等价于"再按一次热键"= 取消。
///
/// 全局热键与界面上的「立即输入」按钮都走这里，保证两条入口行为一致。
pub fn trigger_typing() {
    let e = engine();
    if e.typing.load(Ordering::SeqCst) {
        // 正在输入时再触发一次 = 取消
        e.cancel.store(true, Ordering::SeqCst);
        return;
    }
    e.typing.store(true, Ordering::SeqCst);
    e.cancel.store(false, Ordering::SeqCst);
    e.status.store(STATUS_TYPING, Ordering::SeqCst);

    let _ = std::thread::Builder::new()
        .name("pe-typing".into())
        .stack_size(WORKER_STACK)
        .spawn(|| {
            let e = engine();
            match type_now(e) {
                Ok(()) => e.clear_error(),
                Err(msg) => e.set_error(msg),
            }
            e.typing.store(false, Ordering::SeqCst);
            e.cancel.store(false, Ordering::SeqCst);
            e.status.store(
                if e.hwnd().is_null() {
                    STATUS_STOPPED
                } else if e.last_error().is_empty() {
                    STATUS_RUNNING
                } else {
                    STATUS_ERROR
                },
                Ordering::SeqCst,
            );
        });
}

/// 读取剪贴板并打字到当前输入框。
fn type_now(e: &Engine) -> Result<(), String> {
    let mut backend = WinBackend::new();
    dbg("type_now: start");

    // 密码框保护：避免把剪贴板内容打进密码输入框。
    if backend.is_password_field() {
        return Err("当前焦点是密码框，已拒绝输入".into());
    }

    let text = backend.clipboard_text().map_err(|err| err.to_string())?;
    let plan = build_plan(&text, &TextOptions::default());
    if plan.is_empty() {
        return Err("剪贴板文本为空".into());
    }

    // WM_HOTKEY 在按键按下瞬间触发，触发热键的修饰键可能仍未松开。
    // 此时立刻注入 KEYEVENTF_UNICODE(VK_PACKET)，开头的空格/符号会与物理
    // Ctrl/Shift/Alt 组合成系统或输入法快捷键而被吞掉，表现为开头丢字。
    // 等修饰键全部松开并留一点缓冲，再开始打字。
    for _ in 0..50 {
        if e.cancel.load(Ordering::SeqCst) {
            return Err("已取消".into());
        }
        if win::async_modifiers() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(60));

    dbg(&format!(
        "type_now: {} 个单元, 焦点窗口 {:#x}",
        plan.len(),
        backend.focus_token()
    ));
    let pacing = e.settings().speed.pacing();
    let guard = Some(backend.focus_token());
    let mut typer = Typer::new(backend, pacing);
    let result = typer
        .run(&plan, guard, &e.cancel)
        .map(|rep| {
            dbg(&format!(
                "type_now: done, {} 单元 / {} 批, 用时 {:?}",
                rep.units_sent, rep.batches, rep.elapsed
            ));
        })
        .map_err(|abort| {
            dbg(&format!("type_now: aborted: {abort}"));
            abort.to_string()
        });
    result
}
