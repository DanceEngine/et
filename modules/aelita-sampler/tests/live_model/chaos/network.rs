//! 从真实 HTTP 客户端观察持续劣化、重传、重试耗尽和恢复，保留每个请求的唯一终态约束。

use aelita_sampler::MaxConcurrency;
use futures::future::join_all;
use tokio::time::sleep;

use super::*;

/// 故障顺序只取决于代理接收请求的次序，恢复阶段仍复用同一个 Actor 和同一个代理。
async fn scheduled(phases: Value) -> Proxy {
    Proxy::launch(json!({
        "listen":"127.0.0.1:0", "method":"POST", "seed":SEED,
        "schedule":phases, "rules":[]
    }))
    .await
}

#[tokio::test]
#[ignore = "需要真实三协议网关和独立代理"]
async fn repeated_timeout_exhaustion_then_recovery() {
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let proxy = scheduled(json!([
        {"requests":1,"fault":null},
        {"requests":3,"fault":{"type":"blackhole","ms":30000}},
        {"requests":1,"fault":null}
    ]))
    .await;
    let protocol = ApiProtocol::AnthropicMessages;
    let mode = ResponseMode::SseStream;
    actor(&mail, &proxy, protocol, mode, LIMIT, 1, CancelAt::Never)
        .await
        .success();
    let start = Instant::now();
    let failed = actor(
        &mail,
        &proxy,
        protocol,
        mode,
        Duration::from_millis(600),
        3,
        CancelAt::Never,
    )
    .await;
    let elapsed = start.elapsed();
    assert!(failed.opened.is_none());
    let mut budget_ms = 3 * 600;
    for (index, retry) in failed.retries.iter().enumerate() {
        assert_eq!(retry.attempt.into_inner() as usize, index + 1);
        assert_eq!(retry.max_attempts.into_inner(), 3);
        assert_eq!(retry.reason, RetryReason::IdleTimeout);
        let base_ms = 2_000_u64 << index;
        assert!((base_ms * 4 / 5..=base_ms * 6 / 5).contains(&retry.delay_ms.into_inner()));
        budget_ms += retry.delay_ms.into_inner();
    }
    let TransportError::IdleTimeout {
        timeout_ms,
        frames_delivered: 0,
    } = failed.failure_after(2)
    else {
        panic!("连续三次超时后应按预算停止")
    };
    assert_eq!(timeout_ms.into_inner(), 600);
    assert!(elapsed >= Duration::from_millis(budget_ms));
    println!(
        "consecutive_timeouts=3 attempts=3 elapsed_ms={} backoff_and_timeout_ms={budget_ms}",
        elapsed.as_millis()
    );
    actor(&mail, &proxy, protocol, mode, LIMIT, 1, CancelAt::Never)
        .await
        .success();
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    let decisions = proxy.finish(5).await;
    assert_eq!(
        decisions,
        [
            None,
            Some("blackhole".into()),
            Some("blackhole".into()),
            Some("blackhole".into()),
            None
        ]
    );
}

#[tokio::test]
#[ignore = "需要真实模型网关和独立代理"]
async fn two_real_header_timeouts_then_503_and_recovery() {
    let proxy = scheduled(json!([
        {"requests":2,"fault":{"type":"delay_headers","ms":20000}},
        {"requests":1,"fault":{"type":"status","code":503,"retry_after_secs":1}}
    ]))
    .await;
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let recovered = actor(
        &mail,
        &proxy,
        ApiProtocol::OpenAiResponses,
        ResponseMode::UnaryBytes,
        Duration::from_secs(7),
        4,
        CancelAt::Never,
    )
    .await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    let decisions = proxy.finish(4).await;
    assert_eq!(
        decisions,
        [
            Some("delay_headers".into()),
            Some("delay_headers".into()),
            Some("status".into()),
            None
        ]
    );
    recovered.success();
    let [first, second, third] = recovered.retries.as_slice() else {
        panic!("未完成三次重试")
    };
    assert_eq!(first.reason, RetryReason::IdleTimeout);
    assert_eq!(second.reason, RetryReason::IdleTimeout);
    let RetryReason::ServerError { status } = third.reason else {
        panic!("第三次应为服务错误")
    };
    assert_eq!(status.into_inner(), 503);
    assert_eq!(third.attempt.into_inner(), 3);
}

#[tokio::test]
#[ignore = "需要真实模型网关和独立代理"]
async fn cancel_during_backoff_and_consecutive_rate_limits() {
    let proxy = scheduled(json!([
        {"requests":1,"fault":{"type":"status","code":429,"retry_after_secs":45}},
        {"requests":2,"fault":{"type":"status","code":429,"retry_after_secs":1}}
    ]))
    .await;
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let mode = ResponseMode::SseStream;
    let cancelled = timeout(
        Duration::from_secs(20),
        actor(&mail, &proxy, protocol, mode, LIMIT, 4, CancelAt::Backoff),
    )
    .await
    .expect("取消没有中断 45 秒的退避");
    let [retry] = cancelled.retries.as_slice() else {
        panic!("未进入限流退避")
    };
    assert_eq!(retry.delay_ms.into_inner(), 45_000);
    let TransportError::Cancelled = cancelled.failure_after(1) else {
        panic!("退避期间取消终态错误")
    };

    let start = Instant::now();
    let limited = actor(&mail, &proxy, protocol, mode, LIMIT, 4, CancelAt::Never).await;
    assert!(start.elapsed() >= Duration::from_secs(1));
    let TransportError::HttpStatus {
        status,
        retry_after_secs,
        ..
    } = limited.failure_after(1)
    else {
        panic!("连续限流时丢失最终状态")
    };
    assert_eq!(status.into_inner(), 429);
    assert_eq!(retry_after_secs, Some(1));
    actor(&mail, &proxy, protocol, mode, LIMIT, 1, CancelAt::Never)
        .await
        .success();
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    proxy.finish(4).await;
}

#[tokio::test]
#[ignore = "需要真实三协议网关和独立代理"]
async fn concurrent_requests_survive_partial_outage() {
    let proxy = scheduled(json!([
        {"requests":1, "fault":{"type":"blackhole","ms":30000}},
        {"requests":1, "fault":{"type":"stall","after_bytes":1,"ms":30000}},
        {"requests":1, "fault":{"type":"disconnect","after_bytes":16}},
        {"requests":1, "fault":{"type":"status","code":401}},
        {"requests":2, "fault":null}
    ]))
    .await;
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig {
        max_concurrency: MaxConcurrency::try_new(2).unwrap(),
        ..SamplerActorConfig::default()
    });
    // 六个调用同时提交。先占满两个执行槽，排队请求必须能在超时后得到服务。
    let jobs = PROTOCOLS.into_iter().cycle().take(6).map(|protocol| {
        actor(
            &mail,
            &proxy,
            protocol,
            ResponseMode::SseStream,
            Duration::from_secs(8),
            1,
            CancelAt::Never,
        )
    });
    let (results, ()) = tokio::join!(join_all(jobs), wait_for_load(&mail, 2, 4));
    let (mut success, mut stalled, mut lost, mut denied) = (0, 0, 0, 0);
    for result in results {
        if result.error.is_none() {
            result.success();
            success += 1;
            continue;
        }
        match result.failure() {
            TransportError::IdleTimeout { .. } => stalled += 1,
            TransportError::StreamBroken { .. } => lost += 1,
            TransportError::HttpStatus { status, .. } => {
                assert_eq!(status.into_inner(), 401);
                denied += 1;
            }
            error => panic!("并发故障出现意外错误 {error}"),
        }
    }
    assert_eq!((success, stalled, lost, denied), (2, 2, 1, 1));
    wait_for_load(&mail, 0, 0).await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    proxy.finish(6).await;
}

/// 用公开查询接口分别确认故障时的排队数量和恢复后的执行槽释放。
async fn wait_for_load(mail: &SamplerMailAddr, active: usize, queued: usize) {
    timeout(Duration::from_secs(2), async {
        loop {
            let state = mail.status().await.unwrap();
            if state.active == active && state.queued == queued {
                println!("active={active} queued={queued}");
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Actor 未到达预期的执行和排队数量");
}

#[tokio::test]
#[ignore = "需要真实三协议网关和独立代理"]
async fn jitter_bandwidth_and_burst_retransmission() {
    for protocol in PROTOCOLS {
        let proxy = Proxy::once(json!({
            "type":"network", "direction":"both", "segment_bytes":64,
            "delay_ms":9, "jitter_ms":8, "bytes_per_second":3072,
            "loss":{"chance_bps":3000,"repeat_bps":3500,"retry_ms":12,"max_retries":8}
        }))
        .await;
        let response = direct(&proxy, protocol, ResponseMode::UnaryBytes).await;
        let (_, events) = proxy.report(1).await;
        response.success();
        let mut lost = 0;
        for direction in ["upload", "download"] {
            let stats = events
                .iter()
                .find(|e| e["event"] == "link" && e["direction"] == direction)
                .expect("未收到分方向统计");
            println!("{stats}");
            assert_eq!(stats["retries"], stats["losses"]);
            lost += stats["losses"].as_u64().unwrap();
            let bytes = stats["bytes"].as_u64().unwrap();
            assert!(bytes > 0);
            assert!(stats["elapsed_ms"].as_u64().unwrap() * 3072 >= bytes * 1000);
            if direction == "download" {
                assert!(
                    stats["min_delay_ms"].as_u64().unwrap()
                        < stats["max_delay_ms"].as_u64().unwrap()
                );
            }
        }
        assert!(lost > 0, "本轮未触发重传");
    }
}

#[tokio::test]
#[ignore = "需要真实模型网关和独立代理"]
async fn sustained_loss_after_headers_never_replays() {
    let proxy = Proxy::once(json!({
        "type":"network","direction":"download","segment_bytes":128,
        "delay_ms":10,"jitter_ms":9,
        "loss":{"chance_bps":10000,"repeat_bps":10000,"retry_ms":100,"max_retries":3}
    }))
    .await;
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let result = actor(
        &mail,
        &proxy,
        ApiProtocol::OpenAiResponses,
        ResponseMode::SseStream,
        LIMIT,
        4,
        CancelAt::Never,
    )
    .await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    let (_, events) = proxy.report(1).await;
    let failure = events
        .iter()
        .find(|e| e["event"] == "loss_exhausted")
        .expect("未耗尽链路重传");
    assert_eq!(failure["retries"], 3);
    assert!(result.opened.is_some());
    let TransportError::StreamBroken { .. } = result.failure() else {
        panic!("连续丢失必须以传输错误结束");
    };
}

fn kernel_config() -> Value {
    let mut config: Value = serde_json::from_str(include_str!(
        "../../../../aelita-chaos-proxy/examples/netem.json"
    ))
    .unwrap();
    config["listen"] = json!("127.0.0.1:0");
    config
}

#[tokio::test]
#[ignore = "需要 Linux 或 WSL 的 tc netem、Python 3 和真实三协议模型网关"]
async fn kernel_packet_loss_and_retransmission() {
    // 复用通用代理附带的真实网络配置。起始全丢窗口确保短响应也经历内核丢包和重传。
    for protocol in PROTOCOLS {
        let proxy = Proxy::launch(kernel_config()).await;
        let response = direct(&proxy, protocol, ResponseMode::SseStream).await;
        response.success();
        timeout(Duration::from_secs(20), proxy.netem_finished.notified())
            .await
            .expect("TCP 链路未收口");
        let (_, events) = proxy.report(1).await;
        let end = events
            .iter()
            .find(|e| e["event"] == "netem_end")
            .expect("链路未正常关闭");
        assert!(end["upload_bytes"].as_u64().unwrap() > 0);
        assert!(end["download_bytes"].as_u64().unwrap() > 0);
        for direction in ["upload", "download"] {
            let stats = events
                .iter()
                .rev()
                .find(|e| {
                    e["event"] == "netem"
                        && e["connection"] == end["connection"]
                        && e["direction"] == direction
                })
                .expect("缺少内核统计，未经过真实丢包链路");
            println!("{protocol:?} {stats}");
            assert!(stats["drops"].as_u64().unwrap() > 0);
            assert!(stats["retransmits"].as_u64().unwrap() > 0);
            assert!(stats["packets"].as_u64().unwrap() > 0);
        }
    }
}

fn total_loss(direction: &str) -> Value {
    let mut config = kernel_config();
    let netem = &mut config["netem"];
    netem["direction"] = json!(direction);
    netem["loss_bps"] = json!(10000);
    netem["correlation_bps"] = json!(0);
    netem["duplicate_bps"] = json!(0);
    netem["reorder_bps"] = json!(0);
    netem["tcp_timeout_ms"] = json!(1200);
    config
}

#[tokio::test]
#[ignore = "需要 Linux 或 WSL 的 tc netem、Python 3 和真实模型网关"]
async fn kernel_total_loss_closes_without_more_input() {
    for direction in ["upload", "download"] {
        let proxy = Proxy::launch(total_loss(direction)).await;
        let response = timeout(
            Duration::from_secs(15),
            direct(
                &proxy,
                ApiProtocol::OpenAiChatCompletions,
                ResponseMode::UnaryBytes,
            ),
        )
        .await
        .expect("持续全丢包后连接仍未终止");
        timeout(Duration::from_secs(5), proxy.netem_finished.notified())
            .await
            .expect("内核超时后代理仍在等待输入");
        // 上行全丢时连 HTTP 请求行都收不到，下行全丢时源站已经返回 200。
        let (_, events) = proxy.report(usize::from(direction == "download")).await;
        let stats = events
            .iter()
            .rev()
            .find(|e| e["event"] == "netem" && e["direction"] == direction)
            .expect("缺少全丢包的内核统计");
        println!("total_loss {stats}");
        assert!(stats["drops"].as_u64().unwrap() > 0 && stats["retransmits"].as_u64().unwrap() > 0);
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "netem_timeout" && e["direction"] == direction)
        );
        assert!(events.iter().any(|e| e["event"] == "netem_error"));
        let TransportError::Connect { .. } = response.failure() else {
            panic!("响应头尚未送达，必须返回连接错误");
        };
    }
}

#[tokio::test]
#[ignore = "需要 Linux 或 WSL 的 tc netem、Python 3 和真实模型网关"]
async fn kernel_three_failed_connections_then_actor_recovers() {
    // 同一请求的前三次连接在 HTTP 解析前全丢。第四次才应抵达源站并生成唯一回答。
    let mut config = total_loss("upload");
    config["netem"]["first_connections"] = json!(3);
    let proxy = Proxy::launch(config).await;
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let result = actor(
        &mail,
        &proxy,
        ApiProtocol::OpenAiResponses,
        ResponseMode::SseStream,
        Duration::from_secs(15),
        4,
        CancelAt::Never,
    )
    .await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    let (_, events) = proxy.report(1).await;
    result.success();
    assert_eq!(result.retries.len(), 3);
    for (index, retry) in result.retries.iter().enumerate() {
        let connection = index + 1;
        assert_eq!(retry.attempt.into_inner() as usize, connection);
        assert_eq!(retry.reason, RetryReason::PreBodyStreamError);
        assert!(events.iter().any(|e| e["event"] == "netem_timeout"
            && e["connection"] == connection
            && e["direction"] == "upload"));
        let stats = events
            .iter()
            .rev()
            .find(|e| {
                e["event"] == "netem" && e["connection"] == connection && e["direction"] == "upload"
            })
            .expect("缺少故障连接的内核统计");
        assert!(stats["drops"].as_u64().unwrap() > 0);
        assert!(stats["retransmits"].as_u64().unwrap() > 0);
        println!("retry={connection} {stats}");
    }
    let restored: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "netem_bypass")
        .collect();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0]["connection"], 4);
}
