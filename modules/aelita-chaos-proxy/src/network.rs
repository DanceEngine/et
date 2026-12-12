//! 跨平台的链路时序模拟。丢失的分段等待重传，交付给应用的字节保持有序、完整。

use std::io;
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use async_stream::stream;
use axum::body::Body;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::time::{Instant, sleep};

use crate::config::{BASIS_POINTS, ConfigError, Direction};

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    pub direction: Direction,
    segment_bytes: NonZeroUsize,
    delay_ms: u32,
    jitter_ms: u32,
    bytes_per_second: Option<NonZeroU32>,
    loss: Option<Loss>,
}

/// 首次丢失和紧接着的再次丢失分别抽签，可构成连续重传。
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Loss {
    chance_bps: u16,
    repeat_bps: u16,
    retry_ms: NonZeroU32,
    max_retries: u8,
}

impl Network {
    pub fn validate(self) -> Result<(), ConfigError> {
        if self.jitter_ms > self.delay_ms {
            return Err(ConfigError::Network("jitter_ms 不能超过 delay_ms"));
        }
        if self.delay_ms == 0 && self.bytes_per_second.is_none() && self.loss.is_none() {
            return Err(ConfigError::Network("network 至少指定延迟、带宽或丢失策略"));
        }
        match self.loss {
            Some(loss)
                if !(1..=BASIS_POINTS).contains(&loss.chance_bps)
                    || loss.repeat_bps > BASIS_POINTS
                    || loss.max_retries > 16 =>
            {
                Err(ConfigError::Network(
                    "丢失概率须在万分比范围内，max_retries 不能超过 16",
                ))
            }
            Some(_) | None => Ok(()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Link {
    pub network: Network,
    pub seed: u64,
}

/// 统计按方向独立结算，客户端中途取消时也能看见已经发生的重传。
struct Stats {
    id: u64,
    direction: Direction,
    started: Instant,
    segments: u64,
    losses: u64,
    retries: u64,
    bytes: u64,
    min_delay: u64,
    max_delay: u64,
}

impl Drop for Stats {
    fn drop(&mut self) {
        if self.segments > 0 {
            println!(
                "{}",
                json!({"event":"link","id":self.id,"direction":self.direction,
                "segments":self.segments,"bytes":self.bytes,"losses":self.losses,
                "retries":self.retries,"min_delay_ms":self.min_delay,"max_delay_ms":self.max_delay,
                "elapsed_ms":self.started.elapsed().as_millis()})
            );
        }
    }
}

/// 延迟、抖动、吞吐限制和重传均作用于同一段。每个方向单独派生可复现的随机序列。
pub fn shape(body: Body, id: u64, link: Link, direction: Direction) -> Body {
    let net = link.network;
    if !net.direction.includes(direction) {
        return body;
    }
    let seed = match direction {
        Direction::Upload => !link.seed,
        Direction::Download => link.seed,
        Direction::Both => return body,
    };
    let mut input = body.into_data_stream();
    let output = stream! {
        let mut rng = fastrand::Rng::with_seed(seed);
        let mut stats = Stats {
            id, direction, started: Instant::now(), segments: 0, losses: 0,
            retries: 0, bytes: 0, min_delay: u64::MAX, max_delay: 0,
        };
        let low = u64::from(net.delay_ms - net.jitter_ms);
        let high = u64::from(net.delay_ms) + u64::from(net.jitter_ms);
        while let Some(item) = input.next().await {
            let mut chunk = match item {
                Ok(chunk) => chunk,
                Err(error) => {
                    yield Err(io::Error::other(error));
                    return;
                }
            };
            while !chunk.is_empty() {
                if stats.segments == 0 {
                    println!("{}", json!({"event":"injected","id":id,"direction":direction,"seed":seed}));
                    stats.started = Instant::now();
                }
                let size = chunk.len().min(net.segment_bytes.get());
                let delay = rng.u64(low..=high);
                stats.segments += 1;
                stats.min_delay = stats.min_delay.min(delay);
                stats.max_delay = stats.max_delay.max(delay);
                let serialization = match net.bytes_per_second {
                    Some(rate) => Duration::from_secs_f64(size as f64 / f64::from(rate.get())),
                    None => Duration::ZERO,
                };
                let mut wait = Duration::from_millis(delay) + serialization;
                // 重传期间暂停交付后继分段，避免把网络丢包变成错误的应用层删字节。
                match net.loss {
                    Some(loss) => {
                        let mut probability = loss.chance_bps;
                        let mut retry = 0;
                        while rng.u16(..BASIS_POINTS) < probability {
                            stats.losses += 1;
                            if retry == loss.max_retries {
                                sleep(wait).await;
                                println!("{}", json!({"event":"loss_exhausted","id":id,"direction":direction,
                                    "offset":stats.bytes,"retries":retry}));
                                yield Err(io::Error::new(io::ErrorKind::TimedOut, "分段重传耗尽"));
                                return;
                            }
                            let rto = u64::from(loss.retry_ms.get()) << retry;
                            sleep(wait + Duration::from_millis(rto)).await;
                            stats.retries += 1;
                            retry += 1;
                            probability = loss.repeat_bps;
                            wait = serialization;
                        }
                    }
                    None => {
                        // 仅模拟时延和带宽。
                    }
                }
                if !wait.is_zero() {
                    sleep(wait).await;
                }
                stats.bytes += size as u64;
                yield Ok(chunk.split_to(size));
            }
        }
    };
    Body::from_stream(output)
}
