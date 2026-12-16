using System;
using System.IO;

namespace PasteEverything;

/// <summary>
/// 关闭窗口时的系统提示：告诉用户程序还在后台、快捷键仍然可用、从哪里找回来。
///
/// 只在第一次隐藏时提示一次（在 %APPDATA%\PasteEverything 下留一个标记文件），之后安静隐藏。
///
/// 为什么是托盘气泡而不是 AppNotification：
/// 未打包的 exe 没有 AUMID 注册，`AppNotificationManager.Show` 不抛异常但系统会把通知
/// 静默丢弃（实测：注册表和开始菜单都没有对应项，屏幕上什么也不出现）。
/// 托盘气泡不需要应用身份，任何环境都能显示；Win11 上同样以系统横幅的形式出现。
/// </summary>
internal static class Notifications
{
    private const string Title = "PasteEverything 仍在后台运行";

    internal static void HintStillRunningOnce(bool paused, string hotkey)
    {
        try
        {
            string marker = MarkerPath();
            if (File.Exists(marker))
            {
                return;
            }

            string body = paused
                ? "当前已暂停，快捷键暂不响应。右键托盘图标可打开主窗口恢复监听。"
                : $"按 {hotkey} 即可把剪贴板内容打进当前输入框。右键托盘图标可打开主窗口或退出。";

            Core.TrayNotify(Title, body);
            File.WriteAllText(marker, DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss"));
            Log("shown");
        }
        catch (Exception ex)
        {
            Log("failed: " + ex.Message);
        }
    }

    private static string MarkerPath()
    {
        string dir = Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData),
            "PasteEverything");
        Directory.CreateDirectory(dir);
        return Path.Combine(dir, "tray-hint-shown");
    }

    private static void Log(string message)
    {
        try
        {
            string? path = Environment.GetEnvironmentVariable("PE_DEBUG_LOG");
            if (!string.IsNullOrEmpty(path))
            {
                File.AppendAllText(path, $"{DateTime.Now:HH:mm:ss} hint: {message}{Environment.NewLine}");
            }
        }
        catch
        {
            // 日志只是辅助排查
        }
    }
}
