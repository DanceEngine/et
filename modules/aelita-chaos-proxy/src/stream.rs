//! 对真实上游字节流施加故障。每次只持有当前数据块，消费方停止读取后立即释放上游。

use std::io;
use std::num::{NonZeroU8, NonZeroU64};

use async_stream::stream;
use axum::body::Body;
use futures_util::StreamExt;
use serde_json::json;
use tokio::time::{Duration, sleep};

use crate::config::Fragment;

#[derive(Clone, Copy)]
pub enum Action {
    Truncate,
    Disconnect,
    Stall(NonZeroU64),
    Corrupt(NonZeroU8),
}

#[derive(Clone, Copy)]
pub enum Transform {
    At(u64, Action),
    Fragment(Fragment),
}

impl Transform {
    pub fn changes_length(self) -> bool {
        match self {
            Self::At(_, Action::Truncate) => true,
            Self::At(_, Action::Disconnect | Action::Corrupt(_) | Action::Stall(_))
            | Self::Fragment(_) => false,
        }
    }
}

pub fn transform(id: u64, body: Body, fault: Transform) -> Body {
    let mut input = body.into_data_stream();
    let output = stream! {
        let mut sent = 0_u64;
        let mut applied = false;
        loop {
            let mut chunk = match input.next().await {
                Some(Ok(chunk)) if chunk.is_empty() => continue,
                Some(Ok(chunk)) => chunk,
                None => break,
                Some(Err(error)) => {
                    println!("{}", json!({"event":"upstream_body_error","id":id,"bytes":sent}));
                    yield Err(io::Error::other(error));
                    return;
                }
            };
            if applied {
                sent += chunk.len() as u64;
                yield Ok(chunk);
                continue;
            }
            // 分片重排发送边界，字节顺序和总长度保持不变。
            let (position, action) = match fault {
                Transform::Fragment(Fragment { max_bytes, gap_ms }) => {
                    if sent == 0 {
                        println!("{}", json!({"event":"injected","id":id,"offset":0}));
                    }
                    while !chunk.is_empty() {
                        if sent > 0 && gap_ms > 0 {
                            sleep(Duration::from_millis(gap_ms)).await;
                        }
                        let len = max_bytes.get().min(chunk.len());
                        sent += len as u64;
                        yield Ok(chunk.split_to(len));
                    }
                    continue;
                }
                Transform::At(position, action) => (position, action),
            };
            // 偏移恰好在块尾时先等待下一块，避免把正常 EOF 标记为已注入。
            if position >= sent + chunk.len() as u64 {
                sent += chunk.len() as u64;
                yield Ok(chunk);
                continue;
            }
            if position > sent {
                let prefix = chunk.split_to((position - sent) as usize);
                sent = position;
                yield Ok(prefix);
            }
            println!("{}", json!({"event":"injected","id":id,"offset":sent}));
            applied = true;
            match action {
                Action::Truncate => break,
                Action::Disconnect => {
                    // 让下游先写出已提交的头和前缀，然后以正文传输错误结束。
                    tokio::task::yield_now().await;
                    yield Err(io::Error::new(io::ErrorKind::ConnectionReset, "注入中途断流"));
                    return;
                }
                Action::Stall(ms) => sleep(Duration::from_millis(ms.get())).await,
                Action::Corrupt(xor) => {
                    let mut changed = chunk.split_to(1).to_vec();
                    let Some(byte) = changed.first_mut() else {
                        yield Err(io::Error::other("未找到要修改的字节"));
                        return;
                    };
                    *byte ^= xor.get();
                    sent += 1;
                    yield Ok(changed.into());
                }
            }
            if !chunk.is_empty() {
                sent += chunk.len() as u64;
                yield Ok(chunk);
            }
        }
        println!("{}", json!({"event":"end","id":id,"bytes":sent}));
    };
    Body::from_stream(output)
}
