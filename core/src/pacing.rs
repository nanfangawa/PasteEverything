//! 打字节奏参数。

use std::time::Duration;

/// 速度档位。
///
/// 编号按用户界面约定：1 = 模拟真人打字，2 = 无感粘贴（默认），3 = 介于两者之间。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeedTier {
    /// 档位 1：模拟真人打字速度。
    Human,
    /// 档位 2：无感粘贴速度（默认）。
    Instant,
    /// 档位 3：介于档位 1 与档位 2 之间。
    Balanced,
}

impl SpeedTier {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            1 => Some(SpeedTier::Human),
            2 => Some(SpeedTier::Instant),
            3 => Some(SpeedTier::Balanced),
            _ => None,
        }
    }

    pub fn as_i32(self) -> i32 {
        match self {
            SpeedTier::Human => 1,
            SpeedTier::Instant => 2,
            SpeedTier::Balanced => 3,
        }
    }

    /// 档位名称（界面上展示用的直观名称，不含编号）。
    pub fn name(self) -> &'static str {
        match self {
            SpeedTier::Human => "拟人打字",
            SpeedTier::Instant => "极速粘贴",
            SpeedTier::Balanced => "均衡输入",
        }
    }

    /// 该档位每秒输入单元上限。
    pub fn rate(self) -> f64 {
        match self {
            // 真人打字：约 10 字符/秒，并叠加抖动与标点停顿
            SpeedTier::Human => 10.0,
            // 无感粘贴：实测不丢字的上限（见 README 的实测数据）
            SpeedTier::Instant => 300.0,
            // 介于两者之间
            SpeedTier::Balanced => 80.0,
        }
    }

    /// 该档位对应的节奏参数。
    pub fn pacing(self) -> Pacing {
        let base = Pacing {
            flow_control: true,
            sync_timeout: Duration::from_millis(60),
            ..Pacing::default()
        };
        match self {
            SpeedTier::Human => Pacing {
                rate: self.rate(),
                jitter: Duration::from_millis(35),
                human: true,
                batch_units: 8,
                chunk_delay: Duration::ZERO,
                ..base
            },
            SpeedTier::Instant => Pacing {
                rate: self.rate(),
                batch_units: 64,
                chunk_delay: Duration::from_millis(1),
                ..base
            },
            SpeedTier::Balanced => Pacing {
                rate: self.rate(),
                batch_units: 16,
                chunk_delay: Duration::ZERO,
                ..base
            },
        }
    }
}

/// 打字节奏。
#[derive(Clone, Debug)]
pub struct Pacing {
    /// 每个字素簇之后的固定延迟。
    pub char_delay: Duration,
    /// 每个批次之后的延迟（额外下限）。
    pub chunk_delay: Duration,
    /// 随机抖动上限。
    pub jitter: Duration,
    /// 每批最多发送的输入单元数。
    pub batch_units: usize,
    /// 人类化模式：标点后额外停顿。
    pub human: bool,
    /// 每秒输入单元上限；0 = 不限速（会丢字）。
    ///
    /// 超过约 500 单元/秒时，目标线程的 posted 消息队列会溢出并静默丢字，
    /// 因此这是保证不丢字的主要手段。
    pub rate: f64,
    /// 流控：每批后等目标把输入消化掉（辅助手段）。
    pub flow_control: bool,
    /// 流控等待上限。
    pub sync_timeout: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            char_delay: Duration::ZERO,
            chunk_delay: Duration::ZERO,
            jitter: Duration::ZERO,
            batch_units: 64,
            human: false,
            rate: 300.0,
            flow_control: true,
            sync_timeout: Duration::from_millis(60),
        }
    }
}
