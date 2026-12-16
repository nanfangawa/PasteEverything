//! 平台抽象：把"输入单元"翻译成系统输入事件，并提供剪贴板与焦点查询。

use crate::text::Unit;

/// 发送输入失败的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// 被系统权限模型拦截（Windows UIPI：目标窗口权限更高）。
    Blocked,
    /// 系统返回了错误码。
    Failed(u32),
    /// 只发出了部分事件。
    Partial { sent: usize, expected: usize },
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Blocked => write!(
                f,
                "输入被系统拦截（目标窗口以更高权限运行），请以管理员身份启动本程序"
            ),
            SendError::Failed(code) => write!(f, "系统输入调用失败，错误码 {code}"),
            SendError::Partial { sent, expected } => {
                write!(f, "只发送了 {sent}/{expected} 个输入事件")
            }
        }
    }
}

/// 读取剪贴板失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipError {
    /// 剪贴板里没有纯文本格式（图片、文件列表等）。
    NoText,
    /// 剪贴板被其他进程长时间占用。
    Busy,
    /// 其他系统错误。
    Failed(String),
}

impl std::fmt::Display for ClipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClipError::NoText => write!(f, "剪贴板里没有文本内容"),
            ClipError::Busy => write!(f, "剪贴板被其他程序占用"),
            ClipError::Failed(s) => write!(f, "读取剪贴板失败: {s}"),
        }
    }
}

/// 平台后端接口。
pub trait Backend {
    /// 发送一批输入单元。
    fn send(&mut self, units: &[Unit]) -> Result<(), SendError>;

    /// 等待目标应用消化完已注入的输入，返回是否确认处理完毕。
    fn sync_target(&mut self, _timeout: std::time::Duration) -> bool {
        false
    }

    /// 当前前台窗口的标识（同一窗口返回同一值）。
    fn focus_token(&self) -> usize;

    /// 当前焦点控件是否是密码框。
    fn is_password_field(&self) -> bool;

    /// 读取剪贴板里的纯文本。
    fn clipboard_text(&mut self) -> Result<String, ClipError>;
}
