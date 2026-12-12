//! 从公开目录构造真实请求，按模型选择直接调用本地函数，回传后核对最终可见答案。

use std::collections::HashMap;
use std::env;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use aelita_sampler::{
    ApiProtocol, AssistantItem, ClientConfig, DecodeContext, LlmTarget, ProviderConfig,
    RequestConfig, StopReason, StreamOptions, ToolUse, create_client, query_unary,
};
use aelita_tools::{ToolContract, ToolRegistry};
use aelita_types::id::ModelId;
use aelita_types::protocol::ReasoningEffort;
use serde::Deserialize;
use serde_json::{Value, json};

use super::libraries::{files, local_tools, path, rust};
use super::{mcp_tools, playwright};

#[path = "discovery.rs"]
mod discovery;

struct LiveConfig {
    base: String,
    key: String,
    model: ModelId,
}

impl LiveConfig {
    fn load() -> Self {
        let file = path("../../.env");
        let settings = if file.try_exists().unwrap() {
            dotenvy::from_path_iter(file)
                .unwrap()
                .collect::<Result<HashMap<_, _>, _>>()
                .unwrap()
        } else {
            HashMap::new()
        };
        let suffix = match env::var("AELITA_TOOLS_LIVE_PROFILE") {
            Ok(value) => value,
            Err(env::VarError::NotPresent) => String::new(),
            Err(error) => panic!("{error}"),
        };
        let setting = |name: &str| {
            let variable = format!("AELITA_LIVE_{name}{suffix}");
            let value = match env::var(&variable) {
                Ok(value) => value,
                Err(env::VarError::NotPresent) => settings
                    .get(&variable)
                    .unwrap_or_else(|| panic!("缺少 {variable}"))
                    .clone(),
                Err(error) => panic!("{error}"),
            };
            assert!(!value.trim().is_empty(), "{variable} 为空");
            value
        };
        let url = setting("BASE_URL");
        let root = url.trim_end_matches('/').trim_end_matches("/v1");
        Self {
            base: format!("{root}/v1"),
            key: setting("API_KEY"),
            model: ModelId::try_new(Arc::from(setting("MODEL"))).unwrap(),
        }
    }
}

fn chat_tools(registry: &ToolRegistry) -> Vec<Value> {
    registry
        .direct()
        .map(|tool| json!({"type": "function", "function": tool.spec()}))
        .collect()
}

fn start_dialogue(question: &str) -> Vec<Value> {
    vec![
        json!({
            "role": "system",
            "content": "根据工具返回的数据回答。最终消息会被程序直接解析为非负整数，必须只包含 ASCII 数字，符合 ^[0-9]+$。禁用 Markdown、单位和解释。"
        }),
        json!({"role": "user", "content": question}),
    ]
}

async fn send(
    request: &RequestConfig<'_>,
    registry: &ToolRegistry,
    history: &[Value],
    stop: StopReason,
) -> AssistantItem {
    let target = LlmTarget::for_protocol(
        ApiProtocol::OpenAiChatCompletions,
        RequestConfig {
            client: request.client,
            provider: request.provider,
            decode: request.decode.clone(),
            stream_options: request.stream_options,
        },
    );
    let body = json!({
        "model": request.decode.model_id, "messages": history, "tools": chat_tools(registry), "stream": false
    });
    let bytes = serde_json::to_vec(&body).unwrap();
    println!(
        "请求 {} 字节，历史 {} 条，本轮新增消息 {}",
        bytes.len(),
        history.len(),
        history.last().unwrap()
    );
    if history.len() == 2 {
        println!("常驻定义 {}", body["tools"]);
    }
    let response = query_unary(target, &body)
        .await
        .unwrap_or_else(|error| panic!("采样失败，{error}"));
    let mut message = response.message;
    assert_eq!(message.messages.len(), 1);
    let item = message.messages.pop().unwrap();
    println!(
        "模型 {}，终止原因 {:?}，用量 {:?}，可见回答 {:?}",
        item.model_id,
        message.stop_reason,
        message.usage,
        item.text_content()
    );
    for call in item.tool_uses() {
        println!(
            "模型调用 {} {} {}",
            call.id,
            call.name,
            call.input.as_value()
        );
    }
    assert!(message.complete);
    assert_eq!(message.stop_reason, Some(stop));
    assert!(item.refusals().next().is_none());
    item
}

fn only_call<'a>(item: &'a AssistantItem, name: &str) -> &'a ToolUse {
    let mut calls = item.tool_uses();
    let call = calls.next().expect("模型必须返回一次工具调用");
    assert!(calls.next().is_none(), "收到多余的工具调用");
    assert_eq!(call.name.as_str(), name);
    call
}

/// 只回放模型已产生的可见内容和原始调用，工具结果严格配对当前调用 ID。
fn append_result(history: &mut Vec<Value>, item: &AssistantItem, call: &ToolUse, result: String) {
    let raw = call
        .raw_arguments
        .as_deref()
        .expect("缺少模型的原始调用参数");
    history.push(json!({
        "role": "assistant", "content": item.text_content(),
        "tool_calls": [{"id": call.id, "type": "function",
                        "function": {"name": call.name, "arguments": raw}}]
    }));
    history.push(json!({"role": "tool", "tool_call_id": call.id, "content": result}));
}

async fn check_final(
    request: &RequestConfig<'_>,
    registry: &ToolRegistry,
    history: &mut Vec<Value>,
    expected: usize,
) {
    let item = send(request, registry, history, StopReason::EndTurn).await;
    assert!(!item.has_tool_uses());
    let text = item.text_content();
    assert_eq!(text.trim(), expected.to_string());
    history.push(json!({"role": "assistant", "content": text}));
}

/// 模型在两个都能读取 src/lib.rs 的函数中按用户需要选择。原始参数文本只参与历史回放。
async fn verify_answer(
    request: &RequestConfig<'_>,
    before: &ToolRegistry,
    after: &ToolRegistry,
    question: &str,
    expected_tool: &str,
) {
    let mut history = start_dialogue(question);
    assert_eq!(before.direct().count(), 2);
    let first = send(request, before, &history, StopReason::ToolUse).await;
    let call = only_call(&first, expected_tool);
    let selected = before.get(call.name.as_str()).unwrap();
    assert_eq!(selected.spec().name, call.name);
    let source = path("src/lib.rs");
    let (result, expected) = match call.name.as_str() {
        "file_bytes" => {
            let input =
                <files::FileBytes as ToolContract>::Input::deserialize(call.input.as_value())
                    .unwrap();
            assert_eq!(input.path, files::CrateFile::Library);
            let bytes = files::read(input).unwrap();
            (
                bytes,
                usize::try_from(source.metadata().unwrap().len()).unwrap(),
            )
        }
        "rust_lines" => {
            let input =
                <rust::SourceLines as ToolContract>::Input::deserialize(call.input.as_value())
                    .unwrap();
            assert_eq!(input.path, rust::SourceFile::Library);
            let lines = rust::count(input).unwrap();
            (lines, fs::read_to_string(source).unwrap().lines().count())
        }
        other => panic!("模型请求了未提供的工具 {other}"),
    };
    println!("本地函数返回 {result}，独立核对值 {expected}");
    assert_eq!(result, expected);

    append_result(&mut history, &first, call, result.to_string());
    assert_eq!(
        serde_json::to_vec(&chat_tools(before)).unwrap(),
        serde_json::to_vec(&chat_tools(after)).unwrap()
    );
    check_final(request, after, &mut history, expected).await;
}

#[tokio::test]
#[ignore = "使用工作区 AELITA_LIVE 配置，真实调用本地工具并验证动态发现和撤回"]
async fn sampler_calls_both_libraries_and_reports_exact_results() {
    let config = LiveConfig::load();
    let client = create_client(&ClientConfig {
        http1_only: true,
        timeout: Duration::from_secs(120),
        ..ClientConfig::default()
    })
    .unwrap();
    let provider = ProviderConfig::bearer(&config.base, &config.key);
    let request = RequestConfig {
        client: &client,
        provider: &provider,
        decode: DecodeContext {
            model_id: config.model,
            reasoning_effort: ReasoningEffort::None,
        },
        stream_options: StreamOptions::disabled(),
    };
    let local = local_tools();
    let connected = local.replace_source(&playwright(), mcp_tools()).unwrap();
    let removed = connected.replace_source(&playwright(), []).unwrap();
    verify_answer(
        &request,
        &local,
        &connected,
        "请调用一次合适的工具，查出当前 crate 的 src/lib.rs 文件有多少字节。",
        "file_bytes",
    )
    .await;
    verify_answer(
        &request,
        &connected,
        &removed,
        "请调用一次合适的工具，查出当前 crate 的 src/lib.rs 源码共有多少行，空行也算。",
        "rust_lines",
    )
    .await;
    discovery::verify(&request).await;
}
