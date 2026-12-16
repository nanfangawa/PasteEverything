//! 打字引擎：按计划分批发送输入，负责节奏、取消、焦点校验与失败分类。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::pacing::Pacing;
use crate::backend::{Backend, SendError};
use crate::text::{Plan, Unit};

/// 中止原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abort {
    /// 用户按 Esc 或再次按触发键。
    Cancelled,
    /// 前台窗口变了，继续打字会把内容打到别处。
    FocusLost,
    /// 系统拒绝了输入。
    Send(SendError),
}

impl std::fmt::Display for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Abort::Cancelled => write!(f, "已取消"),
            Abort::FocusLost => write!(f, "窗口焦点发生变化，已中止"),
            Abort::Send(e) => write!(f, "{e}"),
        }
    }
}

/// 一次打字的结果。
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Report {
    pub units_sent: usize,
    pub clusters_sent: usize,
    pub batches: usize,
    pub elapsed: Duration,
}

/// 极简 xorshift64* 伪随机数（避免为抖动引入额外依赖）。
struct Rng(u64);

impl Rng {
    fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E3779B97F4A7C15);
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// `[0, max_micros]` 均匀分布。
    fn below(&mut self, max_micros: u64) -> u64 {
        if max_micros == 0 {
            return 0;
        }
        self.next_u64() % (max_micros + 1)
    }
}

/// 打字引擎。
pub struct Typer<B: Backend> {
    backend: B,
    pacing: Pacing,
    rng: Rng,
    /// 复用的发送缓冲，避免逐簇分配。
    buf: Vec<Unit>,
}

impl<B: Backend> Typer<B> {
    pub fn new(backend: B, pacing: Pacing) -> Self {
        let cap = pacing.batch_units;
        Self {
            backend,
            pacing,
            rng: Rng::new(),
            buf: Vec::with_capacity(cap),
        }
    }

    /// 是否需要逐簇发送（有节奏要求时）。
    fn paced(&self) -> bool {
        self.pacing.human
            || !self.pacing.char_delay.is_zero()
            || !self.pacing.jitter.is_zero()
    }

    fn jitter_delay(&mut self) -> Duration {
        let j = self.rng.below(self.pacing.jitter.as_micros() as u64);
        self.pacing.char_delay + Duration::from_micros(j)
    }

    /// 一批发完之后需要等多久。
    ///
    /// 限速（`rate`）是保证不丢字的主要手段：注入太快时目标线程的 posted
    /// 消息队列会溢出，事件被系统静默丢弃。`chunk_delay` 是不限速时的兜底，
    /// 或者作为额外下限。
    fn batch_delay(&self, batch_len: usize) -> Duration {
        if self.pacing.rate > 0.0 {
            let per_batch = Duration::from_secs_f64(batch_len as f64 / self.pacing.rate);
            self.pacing.chunk_delay.max(per_batch)
        } else {
            self.pacing.chunk_delay
        }
    }

    /// 执行计划。
    ///
    /// `guard` 为打字开始时的前台窗口标识；`cancel` 为外部取消标志。
    pub fn run(
        &mut self,
        plan: &Plan,
        guard: Option<usize>,
        cancel: &AtomicBool,
    ) -> Result<Report, Abort> {
        let started = Instant::now();
        if plan.is_empty() {
            return Ok(Report {
                units_sent: 0,
                clusters_sent: 0,
                batches: 0,
                elapsed: started.elapsed(),
            });
        }

        let paced = self.paced();
        let mut units_sent = 0usize;
        let mut clusters_sent = 0usize;
        let mut batches = 0usize;
        let mut since_check = 0usize;

        for (start, end) in plan.batch_ranges(self.pacing.batch_units) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Abort::Cancelled);
            }
            if let Some(g) = guard {
                if self.backend.focus_token() != g {
                    return Err(Abort::FocusLost);
                }
            }

            let batch = &plan.units[start..end];
            if !paced {
                // 全速：整批一次送进系统输入队列。
                self.backend.send(batch).map_err(Abort::Send)?;
                units_sent += batch.len();
                clusters_sent += plan.clusters_count_in(start, end);
                batches += 1;
            } else {
                // 有节奏要求：逐簇发送并停顿。
                for cluster in plan.clusters_in(start, end) {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Abort::Cancelled);
                    }
                    if let Some(g) = guard {
                        if since_check >= 32 {
                            if self.backend.focus_token() != g {
                                return Err(Abort::FocusLost);
                            }
                            since_check = 0;
                        }
                    }
                    self.buf.clear();
                    self.buf.extend_from_slice(cluster);
                    self.backend.send(&self.buf).map_err(Abort::Send)?;
                    units_sent += self.buf.len();
                    clusters_sent += 1;
                    since_check += 1;
                    batches += 1;

                    let mut d = self.jitter_delay();
                    if d.is_zero() && self.pacing.rate > 0.0 {
                        d = Duration::from_secs_f64(1.0 / self.pacing.rate);
                    }
                    if self.pacing.human {
                        d += Duration::from_micros(u64::from(
                            crate::text::human_pause_after_units(cluster),
                        ));
                    }
                    if !d.is_zero() {
                        std::thread::sleep(d);
                    }
                    // 逐簇模式本身很慢，每 8 个簇确认一次即可。
                    if self.pacing.flow_control && clusters_sent % 8 == 0 {
                        self.backend.sync_target(self.pacing.sync_timeout);
                    }
                }
            }

            if self.pacing.flow_control {
                // 等目标把这一批消化掉再发下一批（辅助手段，见 batch_delay）。
                self.backend.sync_target(self.pacing.sync_timeout);
            }
            let delay = self.batch_delay(batch.len());
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }

        Ok(Report {
            units_sent,
            clusters_sent,
            batches,
            elapsed: started.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::ClipError;
    use crate::text::{TextOptions, build_plan};
    use std::sync::Mutex;

    /// 记录发送内容的假后端。
    struct MockBackend {
        sent: Arc<Mutex<Vec<Unit>>>,
        token: usize,
        focus_calls: std::cell::Cell<usize>,
    }

    use std::sync::Arc;

    impl Backend for MockBackend {
        fn send(&mut self, units: &[Unit]) -> Result<(), SendError> {
            self.sent.lock().unwrap().extend_from_slice(units);
            Ok(())
        }
        fn focus_token(&self) -> usize {
            self.focus_calls.set(self.focus_calls.get() + 1);
            self.token
        }
        fn is_password_field(&self) -> bool {
            false
        }
        fn clipboard_text(&mut self) -> Result<String, ClipError> {
            Ok(String::new())
        }
    }

    fn mock() -> (MockBackend, Arc<Mutex<Vec<Unit>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        (
            MockBackend {
                sent: sent.clone(),
                token: 7,
                focus_calls: std::cell::Cell::new(0),
            },
            sent,
        )
    }

    #[test]
    fn full_speed_sends_everything() {
        let (b, sent) = mock();
        let mut t = Typer::new(b, Pacing::default());
        let plan = build_plan("hello world", &TextOptions::default());
        let cancel = AtomicBool::new(false);
        let rep = t.run(&plan, Some(7), &cancel).unwrap();
        assert_eq!(rep.units_sent, plan.len());
        assert_eq!(sent.lock().unwrap().len(), plan.len());
    }

    #[test]
    fn paced_mode_preserves_order() {
        let (b, sent) = mock();
        let pacing = Pacing {
            char_delay: Duration::from_micros(1),
            chunk_delay: Duration::ZERO,
            jitter: Duration::ZERO,
            batch_units: 4,
            human: false,
            rate: 0.0,
            flow_control: false,
            sync_timeout: Duration::from_millis(10),
        };
        let mut t = Typer::new(b, pacing);
        let plan = build_plan("ab😀cd", &TextOptions::default());
        let cancel = AtomicBool::new(false);
        let rep = t.run(&plan, Some(7), &cancel).unwrap();
        assert_eq!(rep.units_sent, plan.len());
        assert_eq!(*sent.lock().unwrap(), plan.units);
    }

    #[test]
    fn cancel_flag_aborts() {
        let (b, _) = mock();
        let mut t = Typer::new(b, Pacing::default());
        let plan = build_plan("hello", &TextOptions::default());
        let cancel = AtomicBool::new(true);
        assert!(matches!(
            t.run(&plan, Some(7), &cancel),
            Err(Abort::Cancelled)
        ));
    }

    #[test]
    fn focus_change_aborts() {
        let (b, _) = mock();
        let mut t = Typer::new(b, Pacing::default());
        let plan = build_plan("hello", &TextOptions::default());
        let cancel = AtomicBool::new(false);
        // guard 与后端当前 token 不一致
        assert!(matches!(
            t.run(&plan, Some(99), &cancel),
            Err(Abort::FocusLost)
        ));
    }

    #[test]
    fn empty_plan_is_ok() {
        let (b, _) = mock();
        let mut t = Typer::new(b, Pacing::default());
        let plan = build_plan("", &TextOptions::default());
        let cancel = AtomicBool::new(false);
        let rep = t.run(&plan, Some(7), &cancel).unwrap();
        assert_eq!(rep.units_sent, 0);
    }

    #[test]
    fn cluster_split_matches_plan() {
        let plan = build_plan("a😀b\nc", &TextOptions::default());
        for (s, e) in plan.batch_ranges(3) {
            let mut total = 0;
            for c in plan.clusters_in(s, e) {
                total += c.len();
            }
            assert_eq!(total, e - s);
        }
        // 整份计划的簇总数与分批统计一致
        let sum: usize = plan
            .batch_ranges(3)
            .iter()
            .map(|(s, e)| plan.clusters_count_in(*s, *e))
            .sum();
        assert_eq!(sum, plan.clusters());
    }
}
