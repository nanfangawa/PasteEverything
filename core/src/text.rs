#![allow(dead_code)]
//! 文本规范化与键入计划生成。
//!
//! 这一层是纯函数，不接触任何系统 API：输入 `&str`，输出可执行的
//! [`Plan`]。所有平台后端只负责把 [`Unit`] 翻译成系统输入事件。

use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

/// 修饰键位标记（平台无关）。
pub const MOD_SHIFT: u8 = 1;
pub const MOD_CONTROL: u8 = 2;
pub const MOD_ALT: u8 = 4;

/// 需要走"虚拟键"通道的语义键（平台无关，后端各自映射）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Tab,
}

/// 一个最小输入单元。
///
/// `Unicode` 是单个 UTF-16 码元，走"直接注入字符"通道（Windows 上即
/// `KEYEVENTF_UNICODE`），完全不受当前键盘布局和输入法影响；
/// `Key` 是需要真实按键语义的特殊键（换行、Tab）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Unicode(u16),
    Key { key: Key, mods: u8 },
}

/// 换行处理策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewlineMode {
    /// 发送回车键（多数单行输入框会提交，聊天框会直接发消息）。
    Enter,
    /// 发送 Shift+Enter（多数聊天/评论框里是"换行不提交"）。
    ShiftEnter,
    /// 发送 Ctrl+Enter（部分工具用这个提交，慎用）。
    CtrlEnter,
    /// 发送 U+2028 行分隔符（不产生任何按键，只注入字符）。
    LineSep,
    /// 丢弃换行，所有行拼成一行。
    Skip,
}

/// Tab 处理策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabMode {
    /// 发送 Tab 键（很多网页输入框里会跳走焦点）。
    Tab,
    /// 展开成 N 个空格。
    Spaces(u8),
    /// 丢弃。
    Skip,
}

/// Unicode 规范化形式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Norm {
    None,
    Nfc,
    Nfkc,
}

/// 文本处理选项。
#[derive(Clone, Debug)]
pub struct TextOptions {
    pub newline: NewlineMode,
    pub tab: TabMode,
    pub norm: Norm,
    /// 保留 C0/C1 控制字符与 DEL（默认丢弃，防止 ESC 序列等注入）。
    pub keep_control: bool,
    /// 去掉结尾换行（避免在聊天框里最后一下回车直接把内容发出去）。
    pub strip_trailing_newline: bool,
    /// 去掉首尾空白。
    pub trim: bool,
    /// 按字素簇计数的上限，超出部分截断。
    pub max_graphemes: usize,
}

impl Default for TextOptions {
    fn default() -> Self {
        Self {
            newline: NewlineMode::Enter,
            tab: TabMode::Tab,
            norm: Norm::None,
            keep_control: false,
            strip_trailing_newline: true,
            trim: false,
            max_graphemes: 100_000,
        }
    }
}

/// 文本处理的统计信息，用于日志和 `--dry-run`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// 字素簇数量（近似"字符数"）。
    pub graphemes: usize,
    /// 产生的输入单元数（UTF-16 码元 + 特殊键）。
    pub units: usize,
    /// 换行数量。
    pub newlines: usize,
    /// Tab 数量。
    pub tabs: usize,
    /// 被丢弃的控制字符数量。
    pub dropped: usize,
    /// 是否因为超过 `max_graphemes` 而被截断。
    pub truncated: bool,
    /// 源文本字节数。
    pub source_bytes: usize,
}

/// 可执行的键入计划。
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub units: Vec<Unit>,
    /// 每个字素簇在 `units` 中的起始下标；末尾多一项等于 `units.len()`。
    /// 用于分批时保证不把一个字素簇（尤其是代理对）切成两半。
    pub bounds: Vec<u32>,
    pub stats: Stats,
}

impl Plan {
    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// 簇数量。
    pub fn clusters(&self) -> usize {
        self.bounds.len().saturating_sub(1)
    }

    /// 按簇边界把计划切成若干批，每批不超过 `max_units` 个单元。
    ///
    /// 返回 `(起始下标, 结束下标)` 区间列表；单个簇本身超过 `max_units`
    /// （极长的组合序列）时该簇独占一批，因此代理对与组合序列永远不会被拆开。
    pub fn batch_ranges(&self, max_units: usize) -> Vec<(usize, usize)> {
        let max = max_units.max(1);
        let mut out = Vec::new();
        let mut start = 0usize;
        let mut cur = 0usize;
        let n = self.clusters();
        for i in 0..n {
            let cs = self.bounds[i] as usize;
            let ce = self.bounds[i + 1] as usize;
            let len = ce - cs;
            if cur > 0 && cur + len > max {
                out.push((start, cs));
                start = cs;
                cur = 0;
            }
            cur += len;
        }
        if start < self.units.len() {
            out.push((start, self.units.len()));
        }
        out
    }

    /// `batch_ranges` 的切片版本（测试与预览使用）。
    #[allow(dead_code)]
    pub fn batches(&self, max_units: usize) -> Vec<&[Unit]> {
        self.batch_ranges(max_units)
            .into_iter()
            .map(|(s, e)| &self.units[s..e])
            .collect()
    }

    /// 某个区间内包含的字素簇数量（不分配内存）。
    ///
    /// 簇数量 = 落在 `[start, end)` 内的簇起点个数。
    pub fn clusters_count_in(&self, start: usize, end: usize) -> usize {
        let a = self.bounds.partition_point(|b| (*b as usize) < start);
        let b = self.bounds.partition_point(|b| (*b as usize) < end);
        b.saturating_sub(a)
    }

    /// 某个区间内的字素簇（同样按簇边界切分）。
    pub fn clusters_in(&self, start: usize, end: usize) -> Vec<&[Unit]> {
        let mut out = Vec::new();
        let mut i = self.bounds.partition_point(|b| (*b as usize) < start);
        while i + 1 < self.bounds.len() {
            let cs = (self.bounds[i] as usize).max(start);
            if (self.bounds[i] as usize) >= end {
                break;
            }
            let ce = (self.bounds[i + 1] as usize).min(end);
            if ce > cs {
                out.push(&self.units[cs..ce]);
            }
            i += 1;
        }
        out
    }
}

/// 判断是否是需要丢弃的控制字符（保留 `\t` 与 `\n`）。
fn is_droppable_control(c: char) -> bool {
    match c {
        '\t' | '\n' => false,
        '\u{0000}'..='\u{001F}' => true,
        '\u{007F}' => true,
        '\u{0080}'..='\u{009F}' => true,
        _ => false,
    }
}

/// 把任意输入文本规范化成"可以安全键入"的文本。
pub fn sanitize(input: &str, opt: &TextOptions) -> (String, Stats) {
    let mut stats = Stats {
        source_bytes: input.len(),
        ..Stats::default()
    };

    // 1) 去 BOM（Windows 记事本等来源常见）。
    let mut s = input.strip_prefix('\u{FEFF}').unwrap_or(input);

    // 2) 换行统一成 \n，同时处理 U+2029 段分隔符。
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\u{2029}' => out.push('\n'),
            _ => out.push(c),
        }
    }

    // 3) 控制字符过滤。
    if !opt.keep_control {
        let before = out.len();
        out.retain(|c| !is_droppable_control(c));
        stats.dropped = before - out.len();
    }

    // 4) Unicode 规范化（可选）。
    let mut out = match opt.norm {
        Norm::None => out,
        Norm::Nfc => out.nfc().collect::<String>(),
        Norm::Nfkc => out.nfkc().collect::<String>(),
    };

    // 5) 首尾处理。
    if opt.trim {
        out = out.trim().to_string();
    }
    if opt.strip_trailing_newline {
        let trimmed = out.trim_end_matches('\n');
        if trimmed.len() != out.len() {
            out.truncate(trimmed.len());
        }
    }

    // 6) 长度上限（按字素簇截断，不会切在代理对或组合序列中间）。
    if opt.max_graphemes != usize::MAX {
        let mut count = 0usize;
        let mut cut = None;
        for (byte_idx, _) in out.grapheme_indices(true) {
            if count == opt.max_graphemes {
                cut = Some(byte_idx);
                break;
            }
            count += 1;
        }
        if let Some(idx) = cut {
            out.truncate(idx);
            stats.truncated = true;
        }
    }

    s = &out;
    (s.to_string(), stats)
}

/// 生成键入计划。
pub fn build_plan(input: &str, opt: &TextOptions) -> Plan {
    let (text, mut stats) = sanitize(input, opt);
    let mut units: Vec<Unit> = Vec::with_capacity(text.len() + 8);
    let mut bounds: Vec<u32> = Vec::with_capacity(text.len() / 2 + 2);
    let mut utf16_buf = [0u16; 2];

    for g in text.graphemes(true) {
        bounds.push(units.len() as u32);

        if g == "\n" {
            stats.newlines += 1;
            match opt.newline {
                NewlineMode::Skip => {}
                NewlineMode::LineSep => {
                    for u in '\u{2028}'.encode_utf16(&mut utf16_buf) {
                        units.push(Unit::Unicode(*u));
                    }
                }
                NewlineMode::Enter => units.push(Unit::Key {
                    key: Key::Enter,
                    mods: 0,
                }),
                NewlineMode::ShiftEnter => units.push(Unit::Key {
                    key: Key::Enter,
                    mods: MOD_SHIFT,
                }),
                NewlineMode::CtrlEnter => units.push(Unit::Key {
                    key: Key::Enter,
                    mods: MOD_CONTROL,
                }),
            }
            continue;
        }

        if g == "\t" {
            stats.tabs += 1;
            match opt.tab {
                TabMode::Skip => {}
                TabMode::Tab => units.push(Unit::Key {
                    key: Key::Tab,
                    mods: 0,
                }),
                TabMode::Spaces(n) => {
                    for _ in 0..n.max(1) {
                        units.push(Unit::Unicode(b' ' as u16));
                    }
                }
            }
            continue;
        }

        // 普通字素簇：逐码元注入。同一簇的码元在数组里连续，
        // 配合 batches() 的簇边界切分，保证代理对/组合序列不被拆开。
        for ch in g.chars() {
            for u in ch.encode_utf16(&mut utf16_buf) {
                units.push(Unit::Unicode(*u));
            }
        }
    }
    bounds.push(units.len() as u32);

    stats.graphemes = bounds.len() - 1;
    stats.units = units.len();
    Plan {
        units,
        bounds,
        stats,
    }
}

/// 人类化节奏参数：一个字素簇之后额外停顿（微秒）。
///
/// 标点/换行后停顿更久，模拟真实打字时的断句。
pub fn human_pause_after_units(cluster: &[Unit]) -> u32 {
    match cluster.last() {
        Some(Unit::Unicode(c)) => match char::from_u32(*c as u32) {
            Some('。') | Some('，') | Some('、') | Some('；') | Some('：') => 90_000,
            Some('.') | Some(',') | Some(';') | Some(':') | Some('!') | Some('?') => 60_000,
            Some(' ') => 15_000,
            _ => 0,
        },
        Some(Unit::Key {
            key: Key::Enter, ..
        }) => 120_000,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> TextOptions {
        TextOptions::default()
    }

    #[test]
    fn crlf_is_normalized_to_lf() {
        let (s, st) = sanitize("a\r\nb\rc\nd", &opts());
        assert_eq!(s, "a\nb\nc\nd");
        assert_eq!(st.dropped, 0);
    }

    #[test]
    fn bom_and_nul_are_removed() {
        let (s, st) = sanitize("\u{FEFF}ab\u{0000}c", &opts());
        assert_eq!(s, "abc");
        assert_eq!(st.dropped, 1);
    }

    #[test]
    fn control_chars_dropped_but_tab_newline_kept() {
        // ESC 与 DEL 被丢弃，但 [31m 这样的普通字符要保留
        let (s, st) = sanitize("a\u{1b}[31mb\tc\nd\u{7f}", &opts());
        assert_eq!(s, "a[31mb\tc\nd");
        assert_eq!(st.dropped, 2);
    }

    #[test]
    fn keep_control_preserves_them() {
        let mut o = opts();
        o.keep_control = true;
        let (s, _) = sanitize("a\u{1b}b", &o);
        assert_eq!(s, "a\u{1b}b");
    }

    #[test]
    fn trailing_newline_stripped_by_default() {
        let (s, _) = sanitize("line1\nline2\n\n", &opts());
        assert_eq!(s, "line1\nline2");
    }

    #[test]
    fn trailing_newline_can_be_kept() {
        let mut o = opts();
        o.strip_trailing_newline = false;
        let (s, _) = sanitize("a\n", &o);
        assert_eq!(s, "a\n");
    }

    #[test]
    fn emoji_surrogate_pair_stays_in_one_cluster() {
        let p = build_plan("a😀b", &opts());
        // 😀 = 2 个 UTF-16 码元
        assert_eq!(p.units.len(), 4);
        assert_eq!(p.clusters(), 3);
        assert_eq!(p.bounds, vec![0, 1, 3, 4]);
    }

    #[test]
    fn zwj_family_is_one_cluster() {
        let family = "👨‍👩‍👧";
        let p = build_plan(family, &opts());
        assert_eq!(p.clusters(), 1);
        // ZWJ 序列：3 个 emoji(各 2 码元) + 2 个 ZWJ
        assert_eq!(p.units.len(), 8);
    }

    #[test]
    fn combining_marks_stay_together() {
        // e + U+0301 组合成 é
        let p = build_plan("e\u{0301}x", &opts());
        assert_eq!(p.clusters(), 2);
        assert_eq!(p.bounds, vec![0, 2, 3]);
    }

    #[test]
    fn newline_modes() {
        let mut o = opts();
        o.strip_trailing_newline = false;
        let p = build_plan("a\nb", &o);
        assert!(matches!(
            p.units[1],
            Unit::Key {
                key: Key::Enter,
                mods: 0
            }
        ));

        o.newline = NewlineMode::ShiftEnter;
        let p = build_plan("a\nb", &o);
        assert!(matches!(
            p.units[1],
            Unit::Key {
                key: Key::Enter,
                mods: MOD_SHIFT
            }
        ));

        o.newline = NewlineMode::LineSep;
        let p = build_plan("a\nb", &o);
        assert_eq!(p.units[1], Unit::Unicode(0x2028));

        o.newline = NewlineMode::Skip;
        let p = build_plan("a\nb", &o);
        assert_eq!(p.units.len(), 2);
        assert_eq!(p.stats.newlines, 1);
    }

    #[test]
    fn tab_modes() {
        let mut o = opts();
        let p = build_plan("a\tb", &o);
        assert!(matches!(
            p.units[1],
            Unit::Key {
                key: Key::Tab,
                mods: 0
            }
        ));

        o.tab = TabMode::Spaces(4);
        let p = build_plan("a\tb", &o);
        assert_eq!(p.units.len(), 6);
        assert!(p.units[1..5].iter().all(|u| *u == Unit::Unicode(32)));

        o.tab = TabMode::Skip;
        let p = build_plan("a\tb", &o);
        assert_eq!(p.units.len(), 2);
    }

    #[test]
    fn truncation_never_splits_a_cluster() {
        let mut o = opts();
        o.max_graphemes = 2;
        let (s, st) = sanitize("a😀bcd", &o);
        assert_eq!(s, "a😀");
        assert!(st.truncated);
    }

    #[test]
    fn batches_respect_cluster_boundaries() {
        // 每个簇 2 个码元（emoji），每批最多 3 个单元 → 一批一个簇
        let p = build_plan("😀😀😀", &opts());
        let b = p.batches(3);
        assert_eq!(b.len(), 3);
        assert!(b.iter().all(|x| x.len() == 2));
    }

    #[test]
    fn batches_pack_ascii_tightly() {
        let p = build_plan("abcdefghij", &opts());
        let b = p.batches(4);
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].len(), 4);
        assert_eq!(b[2].len(), 2);
    }

    #[test]
    fn oversized_cluster_gets_its_own_batch() {
        let p = build_plan("👨‍👩‍👧x", &opts());
        let b = p.batches(2);
        assert_eq!(b[0].len(), 8);
        assert_eq!(b[1].len(), 1);
    }

    #[test]
    fn empty_input_yields_empty_plan() {
        let p = build_plan("", &opts());
        assert!(p.is_empty());
        assert_eq!(p.clusters(), 0);
        assert!(p.batches(4).is_empty());
    }

    #[test]
    fn nfkc_normalization_option() {
        let mut o = opts();
        o.norm = Norm::Nfkc;
        let (s, _) = sanitize("ＡＢ", &o);
        assert_eq!(s, "AB");
    }

    #[test]
    fn cjk_and_rtl_pass_through_unchanged() {
        let src = "中文 العربية";
        let p = build_plan(src, &opts());
        let mut back = String::new();
        for u in &p.units {
            if let Unit::Unicode(c) = u {
                back.push(char::from_u32(*c as u32).unwrap());
            }
        }
        assert_eq!(back, src);
    }

    #[test]
    fn stats_are_reported() {
        // a b \n c d \t e —— 换行和 Tab 各占一个簇
        let p = build_plan("ab\ncd\te", &opts());
        assert_eq!(p.stats.newlines, 1);
        assert_eq!(p.stats.tabs, 1);
        assert_eq!(p.stats.graphemes, 7);
        assert_eq!(p.stats.units, 7);
    }
}
