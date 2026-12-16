//! 设置模型与持久化。
//!
//! 持久化文件：`%APPDATA%\PasteEverything\settings.json`
//!
//! ```json
//! { "speed": 2, "hotkey": "ctrl+shift+v" }
//! ```
//!
//! 这里手写了一个极小的 JSON 读写器：结构固定、只有两个字段，
//! 引入 serde 只会增加体积与启动开销。

use std::fs;
use std::path::PathBuf;

use crate::hotkey::{self, HotkeySpec, MOD_CONTROL, MOD_SHIFT};
use crate::pacing::SpeedTier;

/// 用户设置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub speed: SpeedTier,
    pub hotkey: HotkeySpec,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            speed: SpeedTier::Instant,
            hotkey: HotkeySpec {
                mods: MOD_CONTROL | MOD_SHIFT,
                vk: b'V' as u16,
            },
        }
    }
}

/// 设置文件路径。
pub fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("PasteEverything").join("settings.json")
}

/// 从 JSON 文本里取出某个数字字段。
fn json_number(text: &str, key: &str) -> Option<i64> {
    let needle = format!("\"{key}\"");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let colon = rest.find(':')?;
    let tail = rest[colon + 1..].trim_start();
    let end = tail
        .find(|c: char| !(c.is_ascii_digit() || c == '-' || c == '+'))
        .unwrap_or(tail.len());
    tail[..end].parse().ok()
}

/// 从 JSON 文本里取出某个字符串字段（不支持转义，字段值本身也不含特殊字符）。
fn json_string(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let colon = rest.find(':')?;
    let tail = rest[colon + 1..].trim_start();
    let body = tail.strip_prefix('"')?;
    let end = body.find('"')?;
    Some(body[..end].to_string())
}

/// 解析设置文本；任何一处不合法都回退到默认值。
pub fn parse_settings(text: &str) -> Settings {
    let mut s = Settings::default();
    if let Some(v) = json_number(text, "speed") {
        if let Some(tier) = i32::try_from(v).ok().and_then(SpeedTier::from_i32) {
            s.speed = tier;
        }
    }
    if let Some(hk) = json_string(text, "hotkey") {
        if let Some(spec) = hotkey::parse(&hk) {
            s.hotkey = spec;
        }
    }
    s
}

/// 序列化为 JSON 文本。
pub fn to_json(s: &Settings) -> String {
    format!(
        "{{\n  \"speed\": {},\n  \"hotkey\": \"{}\"\n}}\n",
        s.speed.as_i32(),
        hotkey::to_storage(&s.hotkey)
    )
}

/// 读取设置；文件不存在或损坏时返回默认值。
pub fn load() -> Settings {
    let path = settings_path();
    match fs::read_to_string(&path) {
        Ok(text) => parse_settings(&text),
        Err(_) => Settings::default(),
    }
}

/// 保存设置（先写临时文件再替换，避免写到一半被读到残缺内容）。
pub fn save(s: &Settings) -> Result<(), String> {
    let path = settings_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("无法创建设置目录: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, to_json(s)).map_err(|e| format!("写入设置失败: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("替换设置文件失败: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_requirements() {
        let d = Settings::default();
        assert_eq!(d.speed, SpeedTier::Instant, "默认档位应为无感粘贴");
        assert_eq!(hotkey::to_storage(&d.hotkey), "ctrl+shift+v");
    }

    #[test]
    fn parse_round_trip() {
        let s = Settings {
            speed: SpeedTier::Human,
            hotkey: hotkey::parse("ctrl+alt+f8").unwrap(),
        };
        let text = to_json(&s);
        assert_eq!(parse_settings(&text), s);
    }

    #[test]
    fn tolerates_whitespace_and_extra_fields() {
        let text = r#"{  "hotkey" : "alt+v" , "speed" : 3 , "unknown": 1 }"#;
        let s = parse_settings(text);
        assert_eq!(s.speed, SpeedTier::Balanced);
        assert_eq!(hotkey::to_storage(&s.hotkey), "alt+v");
    }

    #[test]
    fn invalid_values_fall_back() {
        let s = parse_settings(r#"{"speed": 9, "hotkey": "ctrl"}"#);
        assert_eq!(s, Settings::default());
        let s = parse_settings("not json at all");
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn speed_tier_rates_are_ordered() {
        // 档位 1 慢、档位 2 快、档位 3 居中
        let human = SpeedTier::Human.rate();
        let instant = SpeedTier::Instant.rate();
        let balanced = SpeedTier::Balanced.rate();
        assert!(human < balanced && balanced < instant);
    }
}
