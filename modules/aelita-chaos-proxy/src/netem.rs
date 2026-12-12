//! 在客户端与 HTTP 解析器之间插入隔离的 Linux TCP 链路。仅显式启用时启动辅助进程。

use std::io;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::process::Stdio;
use std::sync::Arc;

use axum::serve::Listener;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::TcpListener;
use tokio::process::Command;

use crate::config::{BASIS_POINTS, ConfigError, Direction};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Netem {
    direction: Direction,
    first_connections: Option<NonZeroU64>,
    wsl_distribution: Option<String>,
    delay_ms: u32,
    jitter_ms: u32,
    loss_bps: u16,
    correlation_bps: u16,
    duplicate_bps: u16,
    reorder_bps: u16,
    rate_kbit: Option<NonZeroU32>,
    blackout_ms: u32,
    tcp_timeout_ms: u32,
}

impl Netem {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if [
            self.loss_bps,
            self.correlation_bps,
            self.duplicate_bps,
            self.reorder_bps,
        ]
        .into_iter()
        .any(|p| p > BASIS_POINTS)
        {
            return Err(ConfigError::Network("netem 概率不能超过 10000"));
        }
        if self.jitter_ms > self.delay_ms || (self.reorder_bps > 0 && self.delay_ms == 0) {
            return Err(ConfigError::Network(
                "netem 抖动不能超过延迟，乱序需要正延迟",
            ));
        }
        if self.tcp_timeout_ms == 0 || self.tcp_timeout_ms > i32::MAX as u32 {
            return Err(ConfigError::Network(
                "tcp_timeout_ms 必须是正的 32 位有符号整数",
            ));
        }
        if cfg!(windows)
            && self
                .wsl_distribution
                .as_ref()
                .is_none_or(|name| name.trim().is_empty())
        {
            return Err(ConfigError::Network("Windows 需要指定 wsl_distribution"));
        }
        Ok(())
    }

    fn command(&self) -> Command {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("wsl.exe");
            cmd.arg("--distribution")
                .args(self.wsl_distribution.as_deref())
                .args(["--exec", "unshare"]);
            cmd
        }
        #[cfg(not(windows))]
        {
            Command::new("unshare")
        }
    }
}

pub struct ImpairedListener {
    pub listener: TcpListener,
    pub profile: Arc<Netem>,
    pub connections: u64,
}

impl Listener for ImpairedListener {
    type Io = DuplexStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (mut socket, peer) = Listener::accept(&mut self.listener).await;
        self.connections += 1;
        let id = self.connections;
        let profile = Arc::clone(&self.profile);
        // 两个方向分别背压，故障只影响本连接。HTTP 报头和 CONNECT 隧道都经过该链路。
        let (http, mut wire) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            // 全丢包时没有可计数的 HTTP 请求，故障和恢复按 TCP 接入顺序划分。
            let result = if profile
                .first_connections
                .is_some_and(|limit| id > limit.get())
            {
                println!(
                    "{}",
                    serde_json::json!({"event":"netem_bypass","connection":id})
                );
                tokio::io::copy_bidirectional(&mut socket, &mut wire).await
            } else {
                let (from_http, to_http) = tokio::io::split(wire);
                let (from_peer, to_peer) = socket.into_split();
                tokio::try_join!(
                    transfer(from_peer, to_http, &profile, id, Direction::Upload),
                    transfer(from_http, to_peer, &profile, id, Direction::Download),
                )
            };
            match result {
                Ok((up, down)) => println!(
                    "{}",
                    serde_json::json!({
                        "event":"netem_end","connection":id,"upload_bytes":up,"download_bytes":down
                    })
                ),
                Err(error) => {
                    println!(
                        "{}",
                        serde_json::json!({"event":"netem_error","connection":id})
                    );
                    eprintln!("隔离链路 {id} 终止 {error}");
                }
            }
        });
        (http, peer)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// 每个受损方向使用独立的 TCP 连接和队列，原始数据仅经匿名管道进出，不写日志或文件。
async fn transfer(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    profile: &Netem,
    id: u64,
    direction: Direction,
) -> io::Result<u64> {
    if !profile.direction.includes(direction) {
        let count = tokio::io::copy(&mut input, &mut output).await?;
        output.shutdown().await?;
        return Ok(count);
    }
    let mut helper = profile
        .command()
        .args([
            "--user",
            "--map-root-user",
            "--net",
            "python3",
            "-u",
            "-c",
            include_str!("netem.py"),
        ])
        .arg(serde_json::to_string(profile)?)
        .arg(id.to_string())
        .arg(match direction {
            Direction::Upload => "upload",
            Direction::Download => "download",
            Direction::Both => return Err(io::Error::other("需要单向链路")),
        })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut send = helper
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("未打开链路输入"))?;
    let mut recv = helper
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("未打开链路输出"))?;
    let status = helper
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("未打开链路统计"))?;
    let feed = async {
        let bytes = tokio::io::copy(&mut input, &mut send).await?;
        drop(send);
        Ok::<_, io::Error>(bytes)
    };
    let metrics = async {
        let mut lines = BufReader::new(status).lines();
        while let Some(line) = lines.next_line().await? {
            match serde_json::from_str::<serde_json::Value>(&line) {
                Ok(event) => println!("{event}"),
                Err(error) => eprintln!("netem {id} 辅助进程诊断 {line} ({error})"),
            }
        }
        Ok::<_, io::Error>(())
    };
    let drain = async {
        let count = tokio::io::copy(&mut recv, &mut output).await?;
        output.shutdown().await?;
        Ok::<_, io::Error>(count)
    };
    // 读完最后一份内核统计后立即传播进程错误，解除仍在等待客户端或上游数据的转发任务。
    let supervise = async {
        let ((), exit) = tokio::try_join!(metrics, helper.wait())?;
        if !exit.success() {
            return Err(io::Error::other(format!("netem 辅助进程退出 {exit}")));
        }
        Ok(())
    };
    let (sent, received, ()) = tokio::try_join!(feed, drain, supervise)?;
    if sent != received {
        return Err(io::Error::other(format!(
            "netem 输入 {sent} 字节，输出 {received} 字节"
        )));
    }
    Ok(received)
}
