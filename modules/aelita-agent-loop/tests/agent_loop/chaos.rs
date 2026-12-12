//! 用仓内混沌代理记录每次真实 HTTP 请求及实际生效的故障。

use std::env;
use std::net::SocketAddr;
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use super::*;

pub(super) struct Proxy {
    process: Child,
    log: JoinHandle<Vec<Value>>,
    pub address: String,
    pub injected: Arc<Notify>,
}

/// 每个用例独占一个回环端口。只在计划指定的请求上注入故障，后续请求直通。
pub(super) async fn start(faults: &[Value], random: bool) -> Proxy {
    let executable = env::var_os("AELITA_CHAOS_PROXY_BIN").map_or_else(
        || {
            env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(format!("aelita-chaos-proxy{}", env::consts::EXE_SUFFIX))
        },
        Into::into,
    );
    let schedule: Vec<_> = faults
        .iter()
        .map(|fault| json!({"requests":1, "fault":fault}))
        .collect();
    let mut config = json!({
        "listen":"127.0.0.1:0", "method":"POST", "seed":20261212,
        "schedule": schedule, "rules": [],
    });
    if random {
        config["first_n"] = json!(6);
        config["rules"] = json!([
            {"chance_bps":3000,"fault":{"type":"reject","code":503,"retry_after_secs":0}},
            {"chance_bps":3000,"fault":{"type":"disconnect","after_bytes":512}},
        ]);
    }
    let mut process = Command::new(executable)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("需要已构建的 aelita-chaos-proxy");
    let mut input = process.stdin.take().unwrap();
    input
        .write_all(&serde_json::to_vec(&config).unwrap())
        .await
        .unwrap();
    drop(input);
    let mut lines = BufReader::new(process.stdout.take().unwrap()).lines();
    let ready = timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ready: Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(ready["event"], "listening");
    assert_eq!(ready["seed"], 20261212);
    let address: SocketAddr = ready["address"].as_str().unwrap().parse().unwrap();
    assert!(address.ip().is_loopback());
    let injected = Arc::new(Notify::new());
    let signal = Arc::clone(&injected);
    let log = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            let event: Value = serde_json::from_str(&line).unwrap();
            if event["event"] == "injected" {
                signal.notify_one();
            }
            events.push(event);
        }
        events
    });
    Proxy {
        process,
        log,
        address: format!("http://{address}"),
        injected,
    }
}

/// 检查每条转发的上游状态和每次注入。没有打到预期字节偏移的用例不能通过。
pub(super) async fn finish(mut proxy: Proxy, expected: &[Option<&str>]) {
    proxy.process.kill().await.unwrap();
    let log = proxy.log.await.unwrap();
    let requests: Vec<_> = log
        .iter()
        .filter(|event| event["event"] == "request")
        .collect();
    assert_eq!(requests.len(), expected.len(), "{log:?}");
    for (request, fault) in requests.iter().zip(expected) {
        assert_eq!(request["fault"].as_str(), *fault, "{log:?}");
        let events = log.iter().filter(|event| event["id"] == request["id"]);
        let injected = events
            .clone()
            .filter(|event| event["event"] == "injected")
            .count();
        assert_eq!(injected, usize::from(fault.is_some()), "{log:?}");
        let upstream: Vec<_> = events
            .filter(|event| event["event"] == "upstream")
            .map(|event| event["status"].as_u64().unwrap())
            .collect();
        if *fault == Some("reject") {
            assert!(upstream.is_empty(), "{log:?}");
        } else {
            assert_eq!(upstream, [200], "{log:?}");
        }
    }
}
