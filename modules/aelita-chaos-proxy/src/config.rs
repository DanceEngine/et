//! 入口负责解析与校验配置。每个合格请求只抽签一次，未分配的概率对应原样转发。

use std::net::SocketAddr;
use std::num::{NonZeroU8, NonZeroU64, NonZeroUsize};
use std::time::Duration;

use axum::http::{Method, StatusCode, Uri};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::netem::Netem;
use crate::network::Network;

pub const BASIS_POINTS: u16 = 10_000;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("无效的 HTTP 方法")]
    Method(#[from] axum::http::method::InvalidMethod),
    #[error("path_prefix 必须以 / 开头")]
    Path,
    #[error("每条规则的 chance_bps 必须为正数，总和不能超过 10000")]
    Probability,
    #[error("无效的网络参数 {0}")]
    Network(&'static str),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub seed: Option<u64>,
    pub timeout_ms: Option<NonZeroU64>,
    pub method: Option<String>,
    pub path_prefix: Option<String>,
    pub first_n: Option<u64>,
    pub schedule: Option<Vec<Phase>>,
    pub netem: Option<Netem>,
    pub rules: Vec<Rule>,
}

/// 顺序执行持续若干次的故障或健康阶段，结束后再按概率抽签。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Phase {
    requests: NonZeroU64,
    // 直通阶段显式写 null，漏填故障配置时在启动时报告错误。
    #[serde(deserialize_with = "Option::deserialize")]
    fault: Option<Fault>,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Upload,
    Download,
    Both,
}

impl Direction {
    pub fn includes(self, leg: Direction) -> bool {
        self == Direction::Both || self == leg
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    chance_bps: u16,
    fault: Fault,
}

/// reject 和 blackhole 在转发前生效。字节偏移按正文或隧道数据计算。
#[derive(Clone, Copy, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fault {
    Reject(HttpError),
    Blackhole(Delay),
    Status(HttpError),
    DelayHeaders(Delay),
    Stall(Stall),
    Truncate(Cut),
    Disconnect(Cut),
    Corrupt(Corruption),
    Fragment(Fragment),
    Network(Network),
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpError {
    #[serde(deserialize_with = "error_status")]
    pub code: StatusCode,
    pub retry_after_secs: Option<u64>,
}

fn error_status<'de, D: serde::Deserializer<'de>>(input: D) -> Result<StatusCode, D::Error> {
    let code = u16::deserialize(input)?;
    if !(400..=599).contains(&code) {
        return Err(serde::de::Error::custom(
            "注入的错误码必须在 400 到 599 之间",
        ));
    }
    StatusCode::from_u16(code).map_err(serde::de::Error::custom)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delay {
    pub ms: NonZeroU64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stall {
    pub after_bytes: u64,
    pub ms: NonZeroU64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cut {
    pub after_bytes: u64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Corruption {
    pub offset: u64,
    pub xor: NonZeroU8,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fragment {
    pub max_bytes: NonZeroUsize,
    pub gap_ms: u64,
}

impl Fault {
    pub fn name(self) -> &'static str {
        match self {
            Self::Reject(_) => "reject",
            Self::Blackhole(_) => "blackhole",
            Self::Status(_) => "status",
            Self::DelayHeaders(_) => "delay_headers",
            Self::Stall(_) => "stall",
            Self::Truncate(_) => "truncate",
            Self::Disconnect(_) => "disconnect",
            Self::Corrupt(_) => "corrupt",
            Self::Fragment(_) => "fragment",
            Self::Network(_) => "network",
        }
    }

    fn validate(self) -> Result<(), ConfigError> {
        match self {
            Self::Network(network) => network.validate(),
            Self::Reject(_)
            | Self::Blackhole(_)
            | Self::Status(_)
            | Self::DelayHeaders(_)
            | Self::Stall(_)
            | Self::Truncate(_)
            | Self::Disconnect(_)
            | Self::Corrupt(_)
            | Self::Fragment(_) => Ok(()),
        }
    }
}

pub struct Settings {
    pub listen: SocketAddr,
    pub timeout: Option<Duration>,
    pub netem: Option<Netem>,
    pub policy: Policy,
}

pub struct Policy {
    pub seed: u64,
    method: Option<Method>,
    path_prefix: Option<String>,
    first_n: Option<u64>,
    schedule: Vec<Phase>,
    rules: Vec<Rule>,
}

impl TryFrom<Config> for Settings {
    type Error = ConfigError;

    fn try_from(config: Config) -> Result<Self, Self::Error> {
        let method = config.method.as_deref().map(str::parse).transpose()?;
        if config
            .path_prefix
            .as_ref()
            .is_some_and(|p| !p.starts_with('/'))
        {
            return Err(ConfigError::Path);
        }
        let mut remaining = BASIS_POINTS;
        for rule in &config.rules {
            rule.fault.validate()?;
            if rule.chance_bps == 0 || rule.chance_bps > remaining {
                return Err(ConfigError::Probability);
            }
            remaining -= rule.chance_bps;
        }
        let schedule = match config.schedule {
            Some(phases) => {
                for fault in phases.iter().filter_map(|phase| phase.fault) {
                    fault.validate()?;
                }
                phases
            }
            None => Vec::new(),
        };
        config.netem.as_ref().map(Netem::validate).transpose()?;
        Ok(Self {
            listen: config.listen,
            timeout: config.timeout_ms.map(|ms| Duration::from_millis(ms.get())),
            netem: config.netem,
            policy: Policy {
                seed: config.seed.unwrap_or_else(|| fastrand::u64(..)),
                method,
                path_prefix: config.path_prefix,
                first_n: config.first_n,
                schedule,
                rules: config.rules,
            },
        })
    }
}

impl Policy {
    pub fn applies(&self, method: &Method, uri: &Uri) -> bool {
        self.method.as_ref().is_none_or(|m| m == method)
            && self
                .path_prefix
                .as_deref()
                .is_none_or(|p| uri.path().starts_with(p))
    }

    /// 序号只统计通过过滤的请求。每个序号独立派生随机数，响应完成顺序不影响后续抽签。
    pub fn choose(&self, ordinal: u64) -> Option<Fault> {
        if self.first_n.is_some_and(|n| ordinal > n) {
            return None;
        }
        let mut remaining = ordinal;
        for phase in &self.schedule {
            if remaining <= phase.requests.get() {
                return phase.fault;
            }
            remaining -= phase.requests.get();
        }
        let mut rng = fastrand::Rng::with_seed(self.seed.wrapping_add(ordinal));
        let mut draw = rng.u16(..BASIS_POINTS);
        for rule in &self.rules {
            if draw < rule.chance_bps {
                return Some(rule.fault);
            }
            draw -= rule.chance_bps;
        }
        None
    }
}
