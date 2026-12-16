using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.UI;
using Microsoft.UI.Input;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Windows.Graphics;
using Windows.System;
using Windows.UI;
using Windows.UI.Core;

namespace PasteEverything;

/// <summary>
/// 主窗口：一个主视图（状态 + 启停 + 两个入口卡）和两个二级页（快捷键 / 输入模式）。
///
/// 界面层不做任何业务判断——速度名称与数值、快捷键名称、校验规则全部来自 Rust 核心，
/// 这里只负责把用户的操作转发过去并把结果显示出来。
/// 「暂停」= 注销全局热键（核心已有的能力），状态由本层记录，不新增核心语义。
/// 所有设置改完立刻 `pe_save()`：写盘并让热键立即重新注册，界面不再有「保存」按钮。
/// </summary>
public sealed partial class MainWindow : Window
{
    // Windows MOD_* 取值，由核心库解释
    private const int ModAlt = 1;
    private const int ModControl = 2;
    private const int ModShift = 4;
    private const int ModWin = 8;

    // 托盘动作码（与核心库约定一致）
    private const int TrayRestore = 1;
    private const int TrayQuit = 2;
    private const int TrayToggle = 3;

    // 窗口逻辑尺寸（96 DPI 下的有效像素），实际按系统缩放换算
    private const int InitialWidthDip = 420;
    private const int InitialHeightDip = 420;
    private const int MinWidthDip = 360;
    private const int MinHeightDip = 320;

    /// <summary>内容区最大宽度：窗口再宽也只留白，不把卡片拉变形。</summary>
    private const double MaxContentWidth = 520;

    private bool _capturing;
    private bool _loading;
    private bool _reallyQuit;
    private bool _paused;
    private bool _located;

    /// <summary>标题栏置顶开关当前是否打开。</summary>
    private bool _pinned;

    /// <summary>「立即输入」进行中（窗口临时最小化、等待核心输入结束），防止重复触发。</summary>
    private bool _pasteNowBusy;

    /// <summary>用代码切换 SelectorBar 时置位，避免 SelectionChanged 再跑一遍导航。</summary>
    private bool _syncingSelector;

    /// <summary>入口卡当前是否处于窄窗口的堆叠布局。</summary>
    private bool _cardsStacked;

    /// <summary>上次写入的状态种类，用于跳过重复的可视化更新。</summary>
    private int _lastDot = -1;

    /// <summary>托盘回调必须保持引用，否则会被 GC 回收导致原生侧调用崩溃。</summary>
    private Core.TrayCallback? _trayCallback;

    /// <summary>子类化窗口过程必须保持引用。</summary>
    private SubclassProc? _subclassProc;

    public MainWindow()
    {
        InitializeComponent();

        ApplyWindowChrome();

        VersionRun.Text = FormatVersion(Core.Version());

        int rc = Core.pe_init();
        if (rc == Core.AlreadyRunning)
        {
            SetText(StatusText, "已在运行");
            SetText(HotkeyValue, string.Empty);
            SetText(SpeedValue, string.Empty);
            SetStatusDot(0);
            ToggleButton.IsEnabled = false;
            PasteNowButton.IsEnabled = false;
            return;
        }

        // 档位名称来自核心库，界面不自带名称文案；速率单列展示，避免说明文字里堆数字
        Speed1Name.Text = Core.SpeedName(1);
        Speed1Desc.Text = "带抖动与标点停顿，接近真人打字";
        Speed1Rate.Text = RateText(1);
        Speed2Name.Text = Core.SpeedName(2);
        Speed2Desc.Text = "最快，体感与直接粘贴一致";
        Speed2Rate.Text = RateText(2);
        Speed3Name.Text = Core.SpeedName(3);
        Speed3Desc.Text = "介于两者之间";
        Speed3Rate.Text = RateText(3);

        // 整行内容由两个 TextBlock 组成，单独给出朗读名称，屏幕阅读器不会念成一串
        SetOptionAutomation(Speed1, Speed1Name, Speed1Desc);
        SetOptionAutomation(Speed2, Speed2Name, Speed2Desc);
        SetOptionAutomation(Speed3, Speed3Name, Speed3Desc);

        LoadFromCore();
        InstallForegroundTracking();

        // 只读输入框在“已经有焦点”时不会再次触发 GotFocus，
        // 挂原始指针事件才能保证每次点击都能重新开始录制。
        HotkeyBox.AddHandler(
            UIElement.PointerPressedEvent,
            new PointerEventHandler(OnHotkeyPointerPressed),
            handledEventsToo: true);

        RootGrid.Loaded += OnRootLoaded;
        Activated += OnActivated;

        _trayCallback = OnTrayAction;
        Core.pe_set_tray_callback(_trayCallback);

        Closed += OnClosed;
    }

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr hwnd);

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    private static extern bool SetForegroundWindow(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern bool IsWindow(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern bool IsIconic(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);

    [DllImport("user32.dll")]
    private static extern IntPtr GetWindow(IntPtr hWnd, uint cmd);

    [DllImport("user32.dll")]
    private static extern bool AttachThreadInput(uint attach, uint attachTo, bool fAttach);

    [DllImport("user32.dll")]
    private static extern void SwitchToThisWindow(IntPtr hWnd, bool altTab);

    [DllImport("kernel32.dll")]
    private static extern uint GetCurrentThreadId();

    private const uint GwHwndNext = 2;

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassNameW(IntPtr hWnd, StringBuilder className, int maxCount);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowTextLengthW(IntPtr hWnd);

    private delegate void WinEventProc(
        IntPtr hook, uint eventType, IntPtr hwnd, int idObject, int idChild, uint eventThread, uint eventTime);

    [DllImport("user32.dll")]
    private static extern IntPtr SetWinEventHook(
        uint eventMin, uint eventMax, IntPtr module, WinEventProc proc,
        uint processId, uint threadId, uint flags);

    [DllImport("user32.dll")]
    private static extern bool UnhookWinEvent(IntPtr hook);

    private const uint EventSystemForeground = 0x0003;
    private const uint WineventOutOfContext = 0x0000;
    private const uint WineventSkipOwnProcess = 0x0002;
    private const int SwRestore = 9;

    /// <summary>调试日志：仅设置环境变量 PE_DEBUG_LOG 时写文件，默认零开销。</summary>
    private static void Dbg(string msg)
    {
        try
        {
            string? path = Environment.GetEnvironmentVariable("PE_DEBUG_LOG");
            if (string.IsNullOrEmpty(path))
            {
                return;
            }
            File.AppendAllText(path, $"[ui] {msg}\n");
        }
        catch
        {
            // 日志失败不影响功能
        }
    }

    // ----- 上一个窗口追踪 -----

    /// <summary>前台窗口变化钩子（只收其它进程的顶层窗口变化）。</summary>
    private IntPtr _foregroundHook;

    /// <summary>钩子委托必须保持引用，否则被 GC 回收后原生侧回调会崩。</summary>
    private WinEventProc? _foregroundProc;

    /// <summary>除本程序外，最近一次处于前台的窗口（即用户来点本程序之前所在的窗口）。</summary>
    private IntPtr _lastExternalForeground;

    /// <summary>
    /// 安装前台窗口追踪。「立即输入」需要把文字打到用户之前所在的窗口，
    /// 而最小化本窗口时系统按 Z 序挑下一个窗口，不一定是用户刚离开的那个，
    /// 所以必须自己记住它并在输入前显式把前台交还给它。
    /// </summary>
    private void InstallForegroundTracking()
    {
        try
        {
            _foregroundProc = OnForegroundChanged;
            _foregroundHook = SetWinEventHook(
                EventSystemForeground,
                EventSystemForeground,
                IntPtr.Zero,
                _foregroundProc,
                0,
                0,
                WineventOutOfContext | WineventSkipOwnProcess);
            Dbg($"hook installed: {_foregroundHook}");
            RememberForeground(GetForegroundWindow());
        }
        catch
        {
            // 追踪失败时「立即输入」退回“最小化后由系统选窗口”，功能仍可用
        }
    }

    private void OnForegroundChanged(
        IntPtr hook, uint eventType, IntPtr hwnd, int idObject, int idChild, uint eventThread, uint eventTime)
    {
        // idObject == OBJID_WINDOW(0) 才是窗口本身的变化
        if (idObject == 0)
        {
            RememberForeground(hwnd);
        }
    }

    private void RememberForeground(IntPtr hwnd)
    {
        if (hwnd == IntPtr.Zero || IsOwnProcessWindow(hwnd) || !IsUsableTypingTarget(hwnd) || IsIconic(hwnd))
        {
            return;
        }
        _lastExternalForeground = hwnd;
    }

    private static bool IsOwnProcessWindow(IntPtr hwnd)
    {
        GetWindowThreadProcessId(hwnd, out uint pid);
        return pid == (uint)Environment.ProcessId;
    }

    /// <summary>
    /// 能否作为「上一个窗口」：排除任务栏、桌面、开始菜单等不可能接收文字的壳层窗口，
    /// 只保留带标题的普通顶层窗口。
    /// </summary>
    private static bool IsUsableTypingTarget(IntPtr hwnd)
    {
        if (!IsWindow(hwnd) || !IsWindowVisible(hwnd))
        {
            return false;
        }
        var cls = new StringBuilder(64);
        GetClassNameW(hwnd, cls, cls.Capacity);
        switch (cls.ToString())
        {
            case "Shell_TrayWnd":
            case "Shell_SecondaryTrayWnd":
            case "Progman":
            case "WorkerW":
            case "ForegroundStaging":
            case "MultitaskingViewFrame":
            case "ApplicationManager_DesktopShellWindow":
            case "Windows.UI.Core.CoreWindow":
            case "Xaml_WindowedPopupClass":
                return false;
        }
        return GetWindowTextLengthW(hwnd) > 0;
    }

    // ----- 窗口外观 -----

    /// <summary>
    /// 自绘标题栏：内容画到窗口顶部，标题条与内容共用同一底色；
    /// 同时把外圈那条带主题色的 1px 边改成中性色，并限制最小尺寸。
    /// </summary>
    private void ApplyWindowChrome()
    {
        try
        {
            string icon = Path.Combine(AppContext.BaseDirectory, "Assets", "app.ico");
            if (File.Exists(icon))
            {
                AppWindow.SetIcon(icon);
            }
            if (AppWindow.Presenter is OverlappedPresenter presenter)
            {
                presenter.IsMaximizable = false;
            }

            ExtendsContentIntoTitleBar = true;
            SetTitleBar(TitleBarRegion);

            ApplyCaptionButtonColors();
            ApplyBorderColor();
            RootGrid.ActualThemeChanged += (_, _) =>
            {
                ApplyCaptionButtonColors();
                ApplyBorderColor();
            };

            IntPtr hwnd = Win32Interop.GetWindowFromWindowId(AppWindow.Id);
            if (hwnd != IntPtr.Zero)
            {
                _subclassProc ??= OnSubclassMessage;
                SetWindowSubclass(hwnd, _subclassProc, 1001, IntPtr.Zero);
            }
        }
        catch
        {
            // 图标与标题栏只是外观，失败不影响功能
        }
    }

    /// <summary>标题栏按钮在自绘标题条上要透明底、跟随主题的前景色。</summary>
    private void ApplyCaptionButtonColors()
    {
        try
        {
            bool dark = RootGrid.ActualTheme == ElementTheme.Dark;
            var bar = AppWindow.TitleBar;
            bar.ButtonBackgroundColor = Colors.Transparent;
            bar.ButtonInactiveBackgroundColor = Colors.Transparent;
            bar.ButtonForegroundColor = dark ? Colors.White : Color.FromArgb(255, 26, 26, 26);
            bar.ButtonInactiveForegroundColor = dark
                ? Color.FromArgb(110, 255, 255, 255)
                : Color.FromArgb(110, 26, 26, 26);
            bar.ButtonHoverBackgroundColor = dark
                ? Color.FromArgb(28, 255, 255, 255)
                : Color.FromArgb(16, 0, 0, 0);
            bar.ButtonHoverForegroundColor = bar.ButtonForegroundColor;
            bar.ButtonPressedBackgroundColor = dark
                ? Color.FromArgb(40, 255, 255, 255)
                : Color.FromArgb(24, 0, 0, 0);
            bar.ButtonPressedForegroundColor = bar.ButtonForegroundColor;
        }
        catch
        {
            // 按钮配色失败时保持系统默认
        }
    }

    [DllImport("dwmapi.dll")]
    private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attribute, ref int value, int size);

    /// <summary>把窗口外圈边框刷成中性灰，避免系统带主题色的那道蓝边。</summary>
    private void ApplyBorderColor()
    {
        try
        {
            IntPtr hwnd = Win32Interop.GetWindowFromWindowId(AppWindow.Id);
            if (hwnd == IntPtr.Zero)
            {
                return;
            }
            bool dark = RootGrid.ActualTheme == ElementTheme.Dark;
            int colorRef = dark ? 0x00303030 : 0x00E9E9E9; // 0x00BBGGRR
            const int DwmwaBorderColor = 34;
            DwmSetWindowAttribute(hwnd, DwmwaBorderColor, ref colorRef, sizeof(int));
        }
        catch
        {
            // Win10 不支持这个属性，忽略
        }
    }

    // ----- 最小尺寸（WinUI 没有 MinWidth/MinHeight，只能拦 WM_GETMINMAXINFO） -----

    private const uint WM_GETMINMAXINFO = 0x0024;

    private delegate IntPtr SubclassProc(
        IntPtr hWnd, uint uMsg, IntPtr wParam, IntPtr lParam, uint uIdSubclass, IntPtr dwRefData);

    [DllImport("comctl32.dll", SetLastError = true)]
    private static extern bool SetWindowSubclass(IntPtr hWnd, SubclassProc pfnSubclass, uint uIdSubclass, IntPtr dwRefData);

    [DllImport("comctl32.dll")]
    private static extern IntPtr DefSubclassProc(IntPtr hWnd, uint uMsg, IntPtr wParam, IntPtr lParam);

    [StructLayout(LayoutKind.Sequential)]
    private struct NativePoint
    {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MinMaxInfo
    {
        public NativePoint Reserved;
        public NativePoint MaxSize;
        public NativePoint MaxPosition;
        public NativePoint MinTrackSize;
        public NativePoint MaxTrackSize;
    }

    private IntPtr OnSubclassMessage(
        IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam, uint id, IntPtr data)
    {
        if (msg == WM_GETMINMAXINFO)
        {
            try
            {
                double scale = RootGrid.XamlRoot?.RasterizationScale ?? CurrentScale();
                var info = Marshal.PtrToStructure<MinMaxInfo>(lParam);
                info.MinTrackSize.X = (int)Math.Round(MinWidthDip * scale);
                info.MinTrackSize.Y = (int)Math.Round(MinHeightDip * scale);
                Marshal.StructureToPtr(info, lParam, false);
            }
            catch
            {
                // 拿不到缩放就交给系统默认
            }
        }
        return DefSubclassProc(hwnd, msg, wParam, lParam);
    }

    private double CurrentScale()
    {
        try
        {
            IntPtr hwnd = Win32Interop.GetWindowFromWindowId(AppWindow.Id);
            if (hwnd != IntPtr.Zero)
            {
                uint dpi = GetDpiForWindow(hwnd);
                if (dpi >= 96)
                {
                    return dpi / 96.0;
                }
            }
        }
        catch
        {
            // 取不到就按 100% 处理
        }
        return 1.0;
    }

    // ----- 窗口置顶（标题栏小图标） -----

    /// <summary>
    /// 让置顶图标紧贴系统最小化按钮左侧：右侧留白 = 标题栏 RightInset（物理像素）
    /// 换算成 DIP，再留 2px 间隙。系统按钮区域宽度随 DPI 变化，所以尺寸变化时都要重算。
    /// </summary>
    private void UpdatePinButtonPlacement()
    {
        try
        {
            double scale = RootGrid.XamlRoot?.RasterizationScale ?? CurrentScale();
            if (scale <= 0)
            {
                scale = 1.0;
            }
            // RightInset 是物理像素，XAML 的 Margin 是 DIP
            double insetDip = AppWindow.TitleBar.RightInset / scale;
            if (insetDip <= 0)
            {
                // 拿不到 inset 时按 Windows 默认标题栏按钮宽度回退：两个按钮各 46 DIP
                insetDip = 92;
            }
            var margin = new Thickness(0, 0, Math.Round(insetDip) + 2, 0);
            if (PinButton.Margin != margin)
            {
                PinButton.Margin = margin;
            }
        }
        catch
        {
            // 定位失败时保留 XAML 里的默认留白，图标仍在左侧可用
        }
    }

    private void OnPinClick(object sender, RoutedEventArgs e)
    {
        SetPinned(PinButton.IsChecked == true);
    }

    /// <summary>切换窗口置顶。核心不重要，只改窗口的 topmost 状态。</summary>
    private void SetPinned(bool pinned)
    {
        bool applied = false;
        try
        {
            if (AppWindow.Presenter is OverlappedPresenter presenter)
            {
                presenter.IsAlwaysOnTop = pinned;
                applied = true;
            }
        }
        catch
        {
            // 置顶设置失败时退回未置顶，避免按钮状态和实际不一致
        }

        _pinned = applied && pinned;
        if (PinButton.IsChecked != _pinned)
        {
            PinButton.IsChecked = _pinned;
        }
        string tip = _pinned ? "取消置顶" : "窗口置顶";
        ToolTipService.SetToolTip(PinButton, tip);
        AutomationProperties.SetName(PinButton, tip);
    }

    /// <summary>首次显示时按 DPI 换算初始尺寸并居中；之后完全交给用户拖拽。</summary>
    private void OnRootLoaded(object sender, RoutedEventArgs e)
    {
        if (_located)
        {
            return;
        }
        _located = true;
        UpdatePinButtonPlacement();

        try
        {
            double scale = RootGrid.XamlRoot?.RasterizationScale ?? CurrentScale();
            var work = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Nearest).WorkArea;

            var outer = AppWindow.Size;
            var client = AppWindow.ClientSize;
            int frameWidth = Math.Max(0, outer.Width - client.Width);
            int frameHeight = Math.Max(0, outer.Height - client.Height);

            int width = Math.Min((int)Math.Round(InitialWidthDip * scale) + frameWidth, work.Width - 40);
            int height = Math.Min((int)Math.Round(InitialHeightDip * scale) + frameHeight, work.Height - 40);

            AppWindow.Resize(new SizeInt32(width, height));
            AppWindow.Move(new PointInt32(
                work.X + ((work.Width - width) / 2),
                work.Y + ((work.Height - height) / 2)));
        }
        catch
        {
            // 尺寸只是外观，失败不影响功能
        }
    }

    /// <summary>
    /// 内容区宽度 = min(窗口宽, 520)，两侧星号列平分剩余空间，于是内容始终居中；
    /// 窗口再宽也不会把卡片拉成超宽行。
    ///
    /// 必须量窗口（RootGrid）而不是量内容宿主：给中间列设宽会改变宿主的宽度，
    /// 宿主 SizeChanged 再读到自己变大，就会一路涨到 520 卡住，内容溢出窗口。
    /// </summary>
    private void OnRootSizeChanged(object sender, SizeChangedEventArgs e)
    {
        UpdatePinButtonPlacement();

        double width = Math.Min(e.NewSize.Width, MaxContentWidth);
        if (Math.Abs(ContentColumn.Width.Value - width) > 0.5)
        {
            ContentColumn.Width = new GridLength(width);
        }

        // 窄窗口把两张入口卡改成上下堆叠（AdaptiveTrigger 在这里没生效，直接算更稳）
        bool narrow = e.NewSize.Width < 400;
        if (narrow != _cardsStacked)
        {
            _cardsStacked = narrow;
            Grid.SetColumn(SpeedCard, narrow ? 0 : 1);
            Grid.SetRow(SpeedCard, narrow ? 1 : 0);
            Grid.SetColumnSpan(SpeedCard, narrow ? 2 : 1);
            Grid.SetColumnSpan(HotkeyCard, narrow ? 2 : 1);
        }
    }

    private static string FormatVersion(string version)
    {        if (string.IsNullOrEmpty(version))
        {
            return string.Empty;
        }
        return version[0] is 'v' or 'V' ? version : "v" + version;
    }

    private static string RateText(int tier) => $"{Core.pe_speed_rate(tier)} 字符/秒";

    private static void SetOptionAutomation(RadioButton option, TextBlock name, TextBlock desc)
    {
        AutomationProperties.SetName(option, name.Text);
        AutomationProperties.SetHelpText(option, desc.Text);
    }

    /// <summary>相同文本不重复赋值，避免无意义的布局失效与重绘。</summary>
    private static void SetText(TextBlock block, string value)
    {
        if (!string.Equals(block.Text, value, StringComparison.Ordinal))
        {
            block.Text = value;
        }
    }

    // ----- 状态与启停 -----

    private void OnActivated(object? sender, Microsoft.UI.Xaml.WindowActivatedEventArgs args) => RefreshStatus();

    private void RefreshStatus()
    {
        int state = Core.pe_status();

        string status;
        if (_paused)
        {
            status = "已暂停";
            SetStatusDot(0);
        }
        else
        {
            switch (state)
            {
                case 1:
                    status = "监听中";
                    SetStatusDot(1);
                    break;
                case 2:
                    status = "正在输入";
                    SetStatusDot(2);
                    break;
                case 0:
                    status = "未就绪";
                    SetStatusDot(0);
                    break;
                default:
                    status = "出错";
                    SetStatusDot(3);
                    break;
            }
        }

        SetText(StatusText, status);
        SetButtonText(_paused ? "开始监听" : "暂停监听");

        string hotkey = Core.HotkeyText();
        string speed = Core.SpeedName(Core.pe_get_speed());
        SetText(HotkeyValue, hotkey);
        SetText(SpeedValue, speed);
        ToolTipService.SetToolTip(HotkeyValue, hotkey);
        ToolTipService.SetToolTip(SpeedValue, speed);

        string error = Core.LastError();
        bool hasError = !string.IsNullOrEmpty(error);
        if (hasError)
        {
            SetText(ErrorText, error);
        }
        ErrorText.Visibility = hasError ? Visibility.Visible : Visibility.Collapsed;
    }

    private void SetButtonText(string text)
    {
        if (!Equals(ToggleButton.Content, text))
        {
            ToggleButton.Content = text;
        }
    }

    /// <summary>
    /// 状态灯用四个预置圆点，靠可见性切换而不是运行时构造画刷：
    /// 1 监听中=绿、2 正在输入=强调色、0 暂停/未就绪=灰、其余=红。
    /// </summary>
    private void SetStatusDot(int kind)
    {
        if (kind == _lastDot)
        {
            return;
        }
        _lastDot = kind;

        StatusDotOk.Visibility = kind == 1 ? Visibility.Visible : Visibility.Collapsed;
        StatusDotBusy.Visibility = kind == 2 ? Visibility.Visible : Visibility.Collapsed;
        StatusDotIdle.Visibility = kind == 0 ? Visibility.Visible : Visibility.Collapsed;
        StatusDotError.Visibility = kind == 3 ? Visibility.Visible : Visibility.Collapsed;
    }

    private void OnToggleClick(object sender, RoutedEventArgs e)
    {
        if (_paused)
        {
            ResumeListening();
        }
        else
        {
            PauseListening();
        }
    }

    /// <summary>
    /// 「立即输入」：把剪贴板内容用模拟键盘输入到上一个窗口（与按下快捷键等价）。
    ///
    /// 本窗口不最小化、不隐藏：只是把前台交给用户之前所在的窗口（键盘事件只会送给
    /// 前台窗口，不交还的话文字会打进本界面自己），输入结束后本窗口重新激活回前台。
    /// 置顶状态下窗口全程留在最上层。
    ///
    /// 输入耗时会随内容长度变化（档位 2 约 300 字符/秒），所以等待期间按钮置灰，
    /// 用轻量轮询等核心状态从「正在输入」变回就绪，不引入常驻定时器。
    /// </summary>
    private async void OnPasteNowClick(object sender, RoutedEventArgs e)
    {
        if (_pasteNowBusy)
        {
            return;
        }
        if (_capturing)
        {
            EndCapture();
        }

        _pasteNowBusy = true;
        PasteNowButton.IsEnabled = false;
        try
        {
            IntPtr self = Win32Interop.GetWindowFromWindowId(AppWindow.Id);
            IntPtr target = _lastExternalForeground;
            if (target == IntPtr.Zero || target == self || !IsUsableTypingTarget(target))
            {
                // 没追踪到（例如刚启动还没切过别的窗口）：退而取 Z 序排在本窗口下面的第一个可用窗口
                target = FindWindowBelowOurs(self);
            }
            if (target == IntPtr.Zero)
            {
                Core.SetError("没有可输入的上一个窗口：先切到要输入的窗口，再回来点「立即输入」");
                RefreshStatus();
                return;
            }

            // 把前台交给上一个窗口（本窗口保持原样，不最小化）。
            // 此时我们刚收到用户的点击（最后输入事件来自本进程），SetForegroundWindow 是被允许的。
            bool handed = false;
            try
            {
                if (IsIconic(target))
                {
                    ShowWindow(target, SwRestore);
                }
                SetForegroundWindow(target);
                for (int i = 0; i < 15 && GetForegroundWindow() != target; i++)
                {
                    await Task.Delay(20);
                }
                handed = GetForegroundWindow() == target;
            }
            catch
            {
                handed = false;
            }
            Dbg($"paste-now: target={target} handed={handed} current={GetForegroundWindow()}");
            if (!handed)
            {
                Core.SetError("无法切换到上一个窗口，已取消输入");
                RefreshStatus();
                return;
            }

            Core.pe_trigger();

            // 等输入结束：核心在触发后立刻进入「正在输入」(2)，线程收尾后改回就绪 / 出错
            var waited = System.Diagnostics.Stopwatch.StartNew();
            while (Core.pe_status() == 2 && waited.Elapsed < TimeSpan.FromMinutes(10))
            {
                await Task.Delay(60);
            }

            if (_reallyQuit)
            {
                return;
            }
            // 窗口没动过，只需把前台拿回来（大小、位置、置顶状态都不变）
            BringToFront(self);
            RefreshStatus();
        }
        catch
        {
            // 任何环节出意外都要保证窗口仍可操作
            if (!_reallyQuit)
            {
                try
                {
                    BringToFront(Win32Interop.GetWindowFromWindowId(AppWindow.Id));
                    RefreshStatus();
                }
                catch
                {
                    // 忽略
                }
            }
        }
        finally
        {
            _pasteNowBusy = false;
            if (!_reallyQuit)
            {
                PasteNowButton.IsEnabled = true;
            }
        }
    }

    /// <summary>
    /// 把本窗口切回前台。输入期间前台是目标窗口，本进程已不是前台进程，
    /// 直接 Activate() 可能被系统前台锁拦下，所以失败时再用“临时附加输入队列 +
    /// SetForegroundWindow / SwitchToThisWindow”兜底，确保窗口回到用户眼前。
    /// </summary>
    private void BringToFront(IntPtr self)
    {
        Activate();
        if (GetForegroundWindow() == self)
        {
            return;
        }
        try
        {
            IntPtr fg = GetForegroundWindow();
            uint fgThread = fg == IntPtr.Zero ? 0 : GetWindowThreadProcessId(fg, out _);
            uint myThread = GetCurrentThreadId();
            if (fgThread != 0 && fgThread != myThread && AttachThreadInput(myThread, fgThread, true))
            {
                SetForegroundWindow(self);
                AttachThreadInput(myThread, fgThread, false);
            }
            if (GetForegroundWindow() != self)
            {
                SwitchToThisWindow(self, true);
            }
        }
        catch
        {
            // 切不回来也不影响已完成的输入
        }
        Dbg($"paste-now: bring-to-front self={self} now={GetForegroundWindow()}");
    }

    /// <summary>找 Z 序排在本窗口下面的第一个可输入窗口（通常就是用户刚才所在的窗口）。</summary>
    private IntPtr FindWindowBelowOurs(IntPtr self)
    {
        IntPtr h = GetWindow(self, GwHwndNext);
        for (int i = 0; i < 256 && h != IntPtr.Zero; i++)
        {
            if (!IsOwnProcessWindow(h) && IsUsableTypingTarget(h) && !IsIconic(h))
            {
                return h;
            }
            h = GetWindow(h, GwHwndNext);
        }
        return IntPtr.Zero;
    }

    /// <summary>暂停：正在打字就先撤销手上的活（等价于按 Esc），再注销热键。</summary>
    private void PauseListening()
    {
        if (Core.pe_status() == 2)
        {
            Core.pe_cancel();
        }
        Core.pe_hotkey_suspend();
        _paused = true;
        RefreshStatus();
    }

    private void ResumeListening()
    {
        _paused = false;
        Core.pe_hotkey_resume();
        RefreshStatus();
    }

    // ----- 视图切换 -----

    private enum Section
    {
        Hotkey,
        Speed,
    }

    private void OnHotkeyCardClick(object sender, RoutedEventArgs e) => OpenSection(Section.Hotkey);

    private void OnSpeedCardClick(object sender, RoutedEventArgs e) => OpenSection(Section.Speed);

    private void OnBackClick(object sender, RoutedEventArgs e) => ShowMain();

    private void OpenSection(Section section)
    {
        MainPanel.Visibility = Visibility.Collapsed;
        SectionPanel.Visibility = Visibility.Visible;

        // 只负责切页：不抢焦点、不自动进入录制，进来先看到当前值
        SelectSection(section);
    }

    /// <summary>二级页之间用顶部 SelectorBar 切换，不重建控件，只切可见性。</summary>
    private void OnSectionChanged(SelectorBar sender, SelectorBarSelectionChangedEventArgs args)
    {
        if (_syncingSelector)
        {
            return;
        }
        bool hotkey = ReferenceEquals(sender.SelectedItem, TabHotkey);
        SelectSection(hotkey ? Section.Hotkey : Section.Speed);
    }

    private void SelectSection(Section section)
    {
        if (_capturing)
        {
            // 切页时若还在录制，先结束录制（会把热键注册恢复），避免“半录制”状态被带到别的页
            EndCapture();
        }

        _syncingSelector = true;
        SectionSelector.SelectedItem = section == Section.Hotkey ? TabHotkey : TabSpeed;
        _syncingSelector = false;

        bool hotkey = section == Section.Hotkey;
        HotkeyPage.Visibility = hotkey ? Visibility.Visible : Visibility.Collapsed;
        SpeedPage.Visibility = hotkey ? Visibility.Collapsed : Visibility.Visible;
        PageScroll.ChangeView(null, 0, null, true);

        if (hotkey)
        {
            HotkeyBox.Text = Core.HotkeyText();
            ShowHotkeyHintIdle();
        }
    }

    private void ShowMain()
    {
        if (_capturing)
        {
            EndCapture();
        }

        SectionPanel.Visibility = Visibility.Collapsed;
        MainPanel.Visibility = Visibility.Visible;
        RefreshStatus();
    }

    // ----- 二级页：快捷键 -----

    /// <summary>把核心库里的当前设置读进界面。</summary>
    private void LoadFromCore()
    {
        _loading = true;
        int speed = Core.pe_get_speed();
        Speed1.IsChecked = speed == 1;
        Speed2.IsChecked = speed == 2;
        Speed3.IsChecked = speed == 3;
        HotkeyBox.Text = Core.HotkeyText();
        _loading = false;

        RefreshStatus();
    }

    /// <summary>改完立即写盘并让热键重新注册，界面静默不弹提示。</summary>
    private void SaveNow()
    {
        Core.pe_save();
        RefreshStatus();
    }

    private void OnSpeedChecked(object sender, RoutedEventArgs e)
    {
        if (_loading || sender is not RadioButton { Tag: string tag } || !int.TryParse(tag, out int tier))
        {
            return;
        }
        Core.pe_set_speed(tier);
        SaveNow();
    }

    private void OnHotkeyPointerPressed(object sender, PointerRoutedEventArgs e)
    {
        if (!_capturing)
        {
            StartCapture();
            e.Handled = true;
        }
    }

    private void StartCapture()
    {
        if (_capturing)
        {
            return;
        }
        _capturing = true;
        // 录制期间注销全局热键，否则按下的组合键会被自己吞掉
        Core.pe_hotkey_suspend();
        HotkeyBox.Text = "请按下组合键…";
        HotkeyHint.Text = "按下要用的组合键，也可以只按一个键；单独按 Esc 取消";
    }

    /// <summary>结束录制（不提示），录完、切页、离开页面都走这里。</summary>
    private void EndCapture()
    {
        _capturing = false;
        if (!_paused)
        {
            Core.pe_hotkey_resume();
        }
    }

    private void OnHotkeyLostFocus(object sender, RoutedEventArgs e)
    {
        if (!_capturing)
        {
            return;
        }
        EndCapture();
        HotkeyBox.Text = Core.HotkeyText();
        ShowHotkeyHintIdle();
    }

    /// <summary>平时（没在录制）的提示：单键快捷键要额外说明代价。</summary>
    private void ShowHotkeyHintIdle()
    {
        HotkeyHint.Text = Core.pe_get_hotkey_mods() == 0
            ? "当前是单键快捷键：所有程序里都会占用这个键。点输入框可修改"
            : "点输入框即可修改，例如 Ctrl+Shift+V；改完立即生效";
    }

    private static bool IsDown(VirtualKey key) =>
        InputKeyboardSource.GetKeyStateForCurrentThread(key).HasFlag(CoreVirtualKeyStates.Down);

    private static bool IsModifierKey(VirtualKey key) => key is
        VirtualKey.Shift or VirtualKey.Control or VirtualKey.Menu or
        VirtualKey.LeftShift or VirtualKey.RightShift or
        VirtualKey.LeftControl or VirtualKey.RightControl or
        VirtualKey.LeftMenu or VirtualKey.RightMenu or
        VirtualKey.LeftWindows or VirtualKey.RightWindows;

    private static int CurrentModifiers()
    {
        int mods = 0;
        if (IsDown(VirtualKey.Control)) mods |= ModControl;
        if (IsDown(VirtualKey.Shift)) mods |= ModShift;
        if (IsDown(VirtualKey.Menu)) mods |= ModAlt;
        if (IsDown(VirtualKey.LeftWindows) || IsDown(VirtualKey.RightWindows)) mods |= ModWin;
        return mods;
    }

    private void OnHotkeyKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (!_capturing)
        {
            // 键盘路径：Tab 到输入框后按 Enter / 空格也能开始录制
            if (e.Key is VirtualKey.Enter or VirtualKey.Space)
            {
                e.Handled = true;
                StartCapture();
            }
            return;
        }

        VirtualKey key = e.Key;
        int mods = CurrentModifiers();

        // 只按了修饰键：继续等主键
        if (IsModifierKey(key))
        {
            e.Handled = true;
            return;
        }

        // 不带修饰键的 Tab / Esc 不当作快捷键：Tab 留给焦点切换，Esc 用来退出录制
        if (mods == 0 && key == VirtualKey.Tab)
        {
            return;
        }
        if (mods == 0 && key == VirtualKey.Escape)
        {
            e.Handled = true;
            EndCapture();
            HotkeyBox.Text = Core.HotkeyText();
            HotkeyHint.Text = "已取消录制";
            ToggleButton.Focus(FocusState.Programmatic);
            return;
        }

        e.Handled = true;

        // 记录旧值：新热键被其它程序占用时要能退回去
        int previousMods = Core.pe_get_hotkey_mods();
        int previousVk = Core.pe_get_hotkey_vk();

        int rc = Core.pe_set_hotkey(mods, (int)key);
        if (rc != Core.Ok)
        {
            // 校验没过（比如只按了修饰键）：留在录制态，让用户直接重按
            HotkeyHint.Text = Core.LastError();
            return;
        }

        // 先结束录制（resume 会立刻按新热键注册），再写盘
        EndCapture();
        int saved = Core.pe_save();
        if (saved != Core.Ok)
        {
            string reason = Core.LastError();
            Core.pe_set_hotkey(previousMods, previousVk);
            Core.pe_save();
            LoadFromCore();
            ShowHotkeyHintIdle();
            HotkeyHint.Text = $"{reason}，已保留 {Core.HotkeyText()}";
            return;
        }

        HotkeyBox.Text = Core.HotkeyText();
        HotkeyHint.Text = mods == 0
            ? "已生效。单键会全局占用这个键，其它程序里也按不出来"
            : "已生效";
        RefreshStatus();
    }

    private void OnResetClick(object sender, RoutedEventArgs e)
    {
        if (_capturing)
        {
            // 先结束录制并恢复热键注册，再重置
            ResetButton.Focus(FocusState.Programmatic);
        }

        // 核心的“恢复默认”是整体复位（速度也会回到默认），
        // 这里只想要快捷键复位，所以先把当前档位记下来再写回去。
        int speed = Core.pe_get_speed();
        Core.pe_reset_defaults();
        Core.pe_set_speed(speed);
        Core.pe_save();

        LoadFromCore();
        HotkeyHint.Text = "已恢复默认并生效";
    }

    // ----- 托盘与关闭行为 -----

    /// <summary>托盘动作回调：运行在核心库的守护线程上，需要切回 UI 线程。</summary>
    private void OnTrayAction(int action)
    {
        DispatcherQueue.TryEnqueue(() =>
        {
            switch (action)
            {
                case TrayRestore:
                    RestoreWindow();
                    break;
                case TrayToggle:
                    if (_paused)
                    {
                        ResumeListening();
                    }
                    else
                    {
                        PauseListening();
                    }
                    break;
                case TrayQuit:
                    QuitApp();
                    break;
            }
        });
    }

    /// <summary>恢复并激活窗口。</summary>
    private void RestoreWindow()
    {
        AppWindow.Show();
        if (AppWindow.Presenter is OverlappedPresenter presenter)
        {
            presenter.Restore();
        }
        Activate();
        RefreshStatus();
    }

    /// <summary>真正退出：放行关闭事件，由 <see cref="OnClosed"/> 收尾。</summary>
    private void QuitApp()
    {
        _reallyQuit = true;
        Close();
    }

    private void OnClosed(object sender, WindowEventArgs args)
    {
        if (!_reallyQuit)
        {
            // 点关闭按钮不退出：取消关闭，隐藏窗口，继续在后台运行
            args.Handled = true;
            if (_capturing)
            {
                EndCapture();
            }
            AppWindow.Hide();

            // 第一次隐藏时用系统通知交代一下“还在后台、怎么找回来”，之后不再打扰
            Notifications.HintStillRunningOnce(_paused, Core.HotkeyText());
            return;
        }

        Core.pe_set_tray_callback(null);
        _trayCallback = null;
        if (_foregroundHook != IntPtr.Zero)
        {
            UnhookWinEvent(_foregroundHook);
            _foregroundHook = IntPtr.Zero;
        }
        _foregroundProc = null;
        Core.pe_shutdown();
    }
}
