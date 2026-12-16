using System;
using System.Runtime.InteropServices;
using System.Text;

namespace PasteEverything;

/// <summary>
/// 与 Rust 核心库（paste_core.dll）的桥接。
///
/// 只做最薄的一层：结构体、缓冲区都在核心侧处理，
/// 这里只负责调用与字符串编解码，避免在托管侧产生多余对象。
/// </summary>
internal static class Core
{
    private const string Dll = "paste_core.dll";

    /// <summary>返回码：成功。</summary>
    internal const int Ok = 0;
    /// <summary>返回码：已有实例在运行。</summary>
    internal const int AlreadyRunning = 2;

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_init();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern void pe_shutdown();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_get_speed();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_set_speed(int tier);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_speed_rate(int tier);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    private static extern int pe_speed_name(int tier, byte[] buf, int cap);

    /// <summary>托盘动作回调，参数：1 = 恢复窗口，2 = 真正退出。</summary>
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate void TrayCallback(int action);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern void pe_set_tray_callback(TrayCallback? callback);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_get_hotkey_mods();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_get_hotkey_vk();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    private static extern int pe_get_hotkey_text(byte[] buf, int cap);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_set_hotkey(int mods, int vk);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_save();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_reset_defaults();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_hotkey_suspend();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_hotkey_resume();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_status();

    /// <summary>立即中止正在进行的输入（暂停时先撤销手上的活）。</summary>
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_cancel();

    /// <summary>立即触发一次模拟键盘输入（与按下全局热键等价）；正在输入时调用则取消。</summary>
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    internal static extern int pe_trigger();

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    private static extern int pe_tray_notify(byte[] title, byte[] body);

    /// <summary>
    /// 从托盘图标弹一条系统提示。
    /// 未打包的 exe 用不了 AppNotification（没有 AUMID，系统会静默丢弃），
    /// 所以由核心库走托盘气泡这条路。
    /// </summary>
    internal static void TrayNotify(string title, string body) =>
        pe_tray_notify(Encoding.UTF8.GetBytes(title + "\0"), Encoding.UTF8.GetBytes(body + "\0"));

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    private static extern int pe_set_error(byte[] msg);

    /// <summary>界面层写入一条错误信息（例如「立即输入」找不到可输入的目标窗口）。</summary>
    internal static void SetError(string message) => pe_set_error(Encoding.UTF8.GetBytes(message + "\0"));

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    private static extern int pe_last_error(byte[] buf, int cap);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    private static extern int pe_settings_path(byte[] buf, int cap);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    private static extern int pe_version(byte[] buf, int cap);

    /// <summary>当前快捷键的展示文本，例如 <c>Ctrl+Shift+V</c>。</summary>
    internal static string HotkeyText() => Read(pe_get_hotkey_text, 128);

    /// <summary>速度档位的展示名称，例如 <c>极速粘贴</c>。</summary>
    internal static string SpeedName(int tier) => ReadSpeedName(tier, 64);

    /// <summary>最近一次错误信息。</summary>
    internal static string LastError() => Read(pe_last_error, 512);

    /// <summary>设置文件路径。</summary>
    internal static string SettingsPath() => Read(pe_settings_path, 512);

    /// <summary>核心库版本。</summary>
    internal static string Version() => Read(pe_version, 32);

    private delegate int StringGetter(byte[] buf, int cap);

    /// <summary>
    /// 复用同一个输出缓冲区：这些取值每次刷新状态都会调用（窗口激活、保存后），
    /// 每次 new byte[] 会持续制造短命对象，交给 GC 回收。单线程使用，按线程缓存即可。
    /// </summary>
    [ThreadStatic]
    private static byte[]? _scratch;

    private static byte[] Scratch(int capacity)
    {
        byte[] buf = _scratch ??= new byte[capacity];
        if (buf.Length < capacity)
        {
            buf = _scratch = new byte[capacity];
        }
        return buf;
    }

    private static string Read(StringGetter getter, int capacity)
    {
        byte[] buf = Scratch(capacity);
        int n = getter(buf, capacity);
        return n <= 0 ? string.Empty : Encoding.UTF8.GetString(buf, 0, n);
    }

    /// <summary>速度名称需要额外参数，单独走一条路径，避免每次调用都生成闭包。</summary>
    private static string ReadSpeedName(int tier, int capacity)
    {
        byte[] buf = Scratch(capacity);
        int n = pe_speed_name(tier, buf, capacity);
        return n <= 0 ? string.Empty : Encoding.UTF8.GetString(buf, 0, n);
    }
}
