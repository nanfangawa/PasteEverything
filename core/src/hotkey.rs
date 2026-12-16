//! 全局热键的解析、校验与文本表示。
//!
//! 界面层只负责把用户按下的组合键以 `(修饰键位, 虚拟键码)` 传给核心，
//! 名称映射与持久化格式都由这里统一处理，避免两套逻辑不一致。

use windows_sys::Win32::UI::Input::KeyboardAndMouse as kb;

/// 修饰键位与 Windows `MOD_*` 取值一致，界面层可直接透传。
pub const MOD_ALT: u32 = 1;
pub const MOD_CONTROL: u32 = 2;
pub const MOD_SHIFT: u32 = 4;
pub const MOD_WIN: u32 = 8;

/// 一个热键组合。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotkeySpec {
    pub mods: u32,
    pub vk: u16,
}

/// 有名字的按键表：(显示名, 虚拟键码)。
const NAMED_KEYS: &[(&str, u16)] = &[
    ("Enter", kb::VK_RETURN),
    ("Tab", kb::VK_TAB),
    ("Space", kb::VK_SPACE),
    ("Back", kb::VK_BACK),
    ("Esc", kb::VK_ESCAPE),
    ("Insert", kb::VK_INSERT),
    ("Delete", kb::VK_DELETE),
    ("Home", kb::VK_HOME),
    ("End", kb::VK_END),
    ("PageUp", kb::VK_PRIOR),
    ("PageDown", kb::VK_NEXT),
    ("Up", kb::VK_UP),
    ("Down", kb::VK_DOWN),
    ("Left", kb::VK_LEFT),
    ("Right", kb::VK_RIGHT),
    ("Pause", kb::VK_PAUSE),
    ("Snapshot", kb::VK_SNAPSHOT),
    ("NumLock", kb::VK_NUMLOCK),
    ("Scroll", kb::VK_SCROLL),
    ("Multiply", kb::VK_MULTIPLY),
    ("Add", kb::VK_ADD),
    ("Subtract", kb::VK_SUBTRACT),
    ("Divide", kb::VK_DIVIDE),
    ("Decimal", kb::VK_DECIMAL),
    ("NumPad0", kb::VK_NUMPAD0),
    ("NumPad1", kb::VK_NUMPAD1),
    ("NumPad2", kb::VK_NUMPAD2),
    ("NumPad3", kb::VK_NUMPAD3),
    ("NumPad4", kb::VK_NUMPAD4),
    ("NumPad5", kb::VK_NUMPAD5),
    ("NumPad6", kb::VK_NUMPAD6),
    ("NumPad7", kb::VK_NUMPAD7),
    ("NumPad8", kb::VK_NUMPAD8),
    ("NumPad9", kb::VK_NUMPAD9),
];

/// 纯修饰键本身不能作为主键。
fn is_modifier_key(vk: u16) -> bool {
    matches!(
        vk,
        kb::VK_SHIFT
            | kb::VK_CONTROL
            | kb::VK_MENU
            | kb::VK_LSHIFT
            | kb::VK_RSHIFT
            | kb::VK_LCONTROL
            | kb::VK_RCONTROL
            | kb::VK_LMENU
            | kb::VK_RMENU
            | kb::VK_LWIN
            | kb::VK_RWIN
    )
}

/// 虚拟键码 → 显示名。
pub fn vk_name(vk: u16) -> Option<String> {
    if (b'A' as u16..=b'Z' as u16).contains(&vk) || (b'0' as u16..=b'9' as u16).contains(&vk) {
        return Some((vk as u8 as char).to_string());
    }
    if vk >= kb::VK_F1 && vk <= kb::VK_F24 {
        return Some(format!("F{}", vk - kb::VK_F1 + 1));
    }
    NAMED_KEYS
        .iter()
        .find(|(_, v)| *v == vk)
        .map(|(n, _)| (*n).to_string())
}

/// 按键名 → 虚拟键码（大小写不敏感）。
pub fn vk_from_name(name: &str) -> Option<u16> {
    let n = name.trim();
    if n.is_empty() {
        return None;
    }
    if let Some((_, vk)) = NAMED_KEYS
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(n))
    {
        return Some(*vk);
    }
    let upper = n.to_ascii_uppercase();
    if upper.len() == 1 {
        let c = upper.as_bytes()[0];
        if c.is_ascii_alphanumeric() {
            return Some(c as u16);
        }
        return None;
    }
    if let Some(num) = upper.strip_prefix('F') {
        if let Ok(n) = num.parse::<u16>() {
            if (1..=24).contains(&n) {
                return Some(kb::VK_F1 + (n - 1));
            }
        }
    }
    None
}

/// 组合键是否可用于注册。
///
/// 只要主键是“能被命名的、非修饰键”的按键就放行，单键也允许：
/// 字母键单独占用会吞掉正常输入，但这属于用户自己的选择（界面会提示后果），
/// 这里不再拦截。真正注册不上的组合（被其它程序占用）由 RegisterHotKey 报错回滚。
pub fn is_valid(spec: &HotkeySpec) -> bool {
    spec.vk != 0 && !is_modifier_key(spec.vk) && vk_name(spec.vk).is_some()
}

/// 钩子里判断“这次按键是不是当前热键”。
///
/// `mods` 是此刻实际按住的修饰键（`win::async_modifiers()`），
/// 只比较四个修饰位，忽略 `MOD_NOREPEAT` 之类的附加标志。
pub fn matches(spec: &HotkeySpec, vk: u32, mods: u32) -> bool {
    const MOD_MASK: u32 = MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN;
    spec.vk as u32 == vk && (spec.mods & MOD_MASK) == (mods & MOD_MASK)
}

/// 解析 `ctrl+shift+v` 形式的文本（持久化格式）。
pub fn parse(text: &str) -> Option<HotkeySpec> {
    let mut mods = 0u32;
    let mut key: Option<u16> = None;
    for part in text.split('+') {
        let p = part.trim();
        if p.is_empty() {
            return None;
        }
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "shift" => mods |= MOD_SHIFT,
            "alt" | "menu" => mods |= MOD_ALT,
            "win" | "super" | "meta" => mods |= MOD_WIN,
            _ => {
                if key.is_some() {
                    return None;
                }
                key = vk_from_name(p);
                key?;
            }
        }
    }
    let spec = HotkeySpec {
        mods,
        vk: key?,
    };
    if is_valid(&spec) { Some(spec) } else { None }
}

/// 持久化用的规范文本，如 `ctrl+shift+v`。
pub fn to_storage(spec: &HotkeySpec) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if spec.mods & MOD_CONTROL != 0 {
        parts.push("ctrl".into());
    }
    if spec.mods & MOD_SHIFT != 0 {
        parts.push("shift".into());
    }
    if spec.mods & MOD_ALT != 0 {
        parts.push("alt".into());
    }
    if spec.mods & MOD_WIN != 0 {
        parts.push("win".into());
    }
    parts.push(vk_name(spec.vk).unwrap_or_else(|| format!("VK{}", spec.vk)).to_ascii_lowercase());
    parts.join("+")
}

/// 界面展示用的文本，如 `Ctrl+Shift+V`。
pub fn to_display(spec: &HotkeySpec) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if spec.mods & MOD_CONTROL != 0 {
        parts.push("Ctrl".into());
    }
    if spec.mods & MOD_SHIFT != 0 {
        parts.push("Shift".into());
    }
    if spec.mods & MOD_ALT != 0 {
        parts.push("Alt".into());
    }
    if spec.mods & MOD_WIN != 0 {
        parts.push("Win".into());
    }
    parts.push(vk_name(spec.vk).unwrap_or_else(|| format!("VK{}", spec.vk)));
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_storage() {
        let spec = parse("ctrl+shift+v").unwrap();
        assert_eq!(spec.mods, MOD_CONTROL | MOD_SHIFT);
        assert_eq!(spec.vk, b'V' as u16);
        assert_eq!(to_storage(&spec), "ctrl+shift+v");
        assert_eq!(to_display(&spec), "Ctrl+Shift+V");
    }

    #[test]
    fn accepts_named_and_function_keys() {
        assert_eq!(parse("f8").unwrap().vk, kb::VK_F8);
        assert_eq!(parse("ctrl+insert").unwrap().vk, kb::VK_INSERT);
        assert_eq!(parse("alt+numpad0").unwrap().vk, kb::VK_NUMPAD0);
    }

    #[test]
    fn rejects_modifier_only_and_unknown() {
        assert!(parse("ctrl").is_none());
        assert!(parse("shift+shift").is_none());
        assert!(parse("ctrl+nope").is_none());
        assert!(parse("").is_none());
        // 主键是修饰键本身
        let spec = HotkeySpec {
            mods: MOD_CONTROL,
            vk: kb::VK_SHIFT,
        };
        assert!(!is_valid(&spec));
    }

    #[test]
    fn bare_keys_are_restricted() {
        // 功能键可以不带修饰键
        assert!(parse("f8").is_some());
        assert!(parse("insert").is_some());
        // 普通字符键现在也允许单独使用（界面会提示“会全局占用该键”）
        assert!(parse("v").is_some());
        assert!(parse("1").is_some());
        // 修饰键本身仍然不算一个按键
        assert!(parse("ctrl").is_none());
        assert!(parse("shift+alt").is_none());
    }

    #[test]
    fn matches_compares_key_and_four_mod_bits() {
        let spec = parse("ctrl+shift+v").unwrap();
        assert!(matches(&spec, 0x56, MOD_CONTROL | MOD_SHIFT));
        // 少一个修饰键、或多了修饰键都不算命中
        assert!(!matches(&spec, 0x56, MOD_CONTROL));
        assert!(!matches(&spec, 0x56, MOD_CONTROL | MOD_SHIFT | MOD_ALT));
        // 主键不同
        assert!(!matches(&spec, 0x42, MOD_CONTROL | MOD_SHIFT));
        // MOD_NOREPEAT 这类附加位不参与比较
        assert!(matches(&spec, 0x56, MOD_CONTROL | MOD_SHIFT | 0x4000));
    }

    #[test]
    fn matches_supports_single_key_hotkey() {
        let spec = parse("k").unwrap();
        assert!(matches(&spec, 0x4B, 0));
        assert!(!matches(&spec, 0x4B, MOD_CONTROL));
    }

    #[test]
    fn display_is_stable_regardless_of_input_order() {
        let a = parse("shift+ctrl+v").unwrap();
        let b = parse("ctrl+shift+v").unwrap();
        assert_eq!(a, b);
        assert_eq!(to_display(&a), "Ctrl+Shift+V");
    }

    #[test]
    fn win_modifier_supported() {
        let spec = parse("win+v").unwrap();
        assert_eq!(spec.mods, MOD_WIN);
        assert_eq!(to_display(&spec), "Win+V");
    }
}
