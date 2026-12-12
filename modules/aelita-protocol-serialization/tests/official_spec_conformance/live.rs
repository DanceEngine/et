//! 使用项目的实测地址运行。凭据通过 curl 8.3+ 的环境变量展开传入，测试进程只写请求正文。

// 每个场景独立运行，某个功能不受支持时不阻断其他协议的实测。
macro_rules! live_cases {
    ($($name:ident => $call:expr),+ $(,)?) => {
        $(
            #[test]
            #[ignore = "使用 AELITA_LIVE 配置和公开样本进行协议实测"]
            fn $name() {
                $call
            }
        )+
    };
}

#[path = "advanced.rs"]
mod advanced;
#[path = "capabilities.rs"]
mod capabilities;
#[path = "hosted.rs"]
mod hosted;
#[path = "turns.rs"]
mod turns;
#[path = "websocket.rs"]
mod websocket;

use aelita_protocol::anthropic::types::request::ThreadParam;
use aelita_protocol::openai::completions::request::ChatReasoningEffort;
use aelita_protocol::openai::responses::request::{
    RequestPromptCacheOptions, ResponseIncludable, StreamOptions,
};
use aelita_protocol_serialization::ResponsesRequestOptions;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{Write, stderr};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    ApiProtocol, AssistantItem, ContentBlock, ConversationItem, InferenceConfig, ModelId,
    OSS_RECORDED_CHAT_CASSETTES, OutputFormat, Prompt, PromptId, ReasoningConfig, ReasoningEffort,
    ResponseId, SCHEMA_ANTHROPIC_GA, SCHEMA_OPENAI_CHAT, SCHEMA_OPENAI_RESPONSES,
    SerializationRequest, ServiceTier, Timestamp, ToolCallId, ToolCallerKind, ToolChoice,
    ToolDefinition, ToolInput, ToolName, ToolResultItem, ToolSchemaRef, ToolUse, ToolsConfig,
    UserItem, Validator, Value, budget, compile_schema, env, max_tok, model_id, recorded_chat,
    schema_name, serialize_request, validate_bytes, validate_value,
};
use std::sync::Arc;

use ApiProtocol::{AnthropicMessages, OpenAiChatCompletions, OpenAiResponses};

struct Endpoint {
    protocol: ApiProtocol,
    url: String,
    model: ModelId,
    schema: Validator,
    betas: Vec<String>,
}

fn endpoint(protocol: ApiProtocol) -> Endpoint {
    let base = env::var("AELITA_LIVE_BASE_URL").unwrap();
    let base = base.trim_end_matches('/').trim_end_matches("/v1");
    let (path, schema) = match protocol {
        OpenAiChatCompletions => ("chat/completions", SCHEMA_OPENAI_CHAT),
        OpenAiResponses => ("responses", SCHEMA_OPENAI_RESPONSES),
        AnthropicMessages => ("messages", SCHEMA_ANTHROPIC_GA),
    };
    Endpoint {
        protocol,
        url: format!("{base}/v1/{path}"),
        model: model_id(&env::var("AELITA_LIVE_MODEL").unwrap()),
        schema: compile_schema(schema),
        betas: Vec::new(),
    }
}

// 不重写请求体。检查送入标准输入的同一份字节，响应内容由各用例单独断言。
fn exchange(api: &Endpoint, body: &[u8]) -> (Value, String, String) {
    // 回放请求可能带有加密推理项，校验失败时只报告字段位置。
    let request: Value = serde_json::from_slice(body).unwrap();
    api.schema.validate(&request).unwrap_or_else(|error| {
        panic!(
            "{:?} 请求不符合协议，字段 {}",
            api.protocol, error.instance_path
        );
    });
    assert_eq!(request["model"], api.model.as_str());
    let mut cmd = Command::new("curl");
    cmd.args([
        "-q",
        "--silent",
        "--show-error",
        "--max-time",
        "60",
        "--variable",
        "%AELITA_LIVE_API_KEY",
        "--header",
        "Content-Type: application/json",
    ]);
    match api.protocol {
        AnthropicMessages => cmd.args([
            "--expand-header",
            "x-api-key: {{AELITA_LIVE_API_KEY}}",
            "--header",
            "anthropic-version: 2026-10-21",
        ]),
        OpenAiChatCompletions | OpenAiResponses => cmd.args([
            "--expand-header",
            "Authorization: Bearer {{AELITA_LIVE_API_KEY}}",
        ]),
    };
    if api.protocol == AnthropicMessages && request.get("mcp_servers").is_some() {
        cmd.args(["--header", "anthropic-beta: mcp-client-2025-11-20"]);
    }
    for beta in &api.betas {
        assert_eq!(api.protocol, AnthropicMessages);
        cmd.args(["--header", &format!("anthropic-beta: {beta}")]);
    }
    if request.get("thread").is_some() {
        cmd.args(["--header", "anthropic-beta: message-threads-2026-08-12"]);
    }
    let mut child = cmd
        .args([
            "--data-binary",
            "@-",
            "--write-out",
            "\n%{http_code} %{content_type}",
            "--url",
            &api.url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(body).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "请求传输失败 {:?}", output.status);
    let raw = String::from_utf8(output.stdout).unwrap();
    let (reply, status) = raw.rsplit_once('\n').unwrap();
    (request, status.to_owned(), reply.to_owned())
}

fn post(api: &Endpoint, body: &[u8]) -> String {
    let (request, status, reply) = exchange(api, body);
    let media = if request["stream"] == true {
        "text/event-stream"
    } else {
        "application/json"
    };
    if status.split(';').next().unwrap() != format!("200 {media}") {
        // 仅报告错误分类，响应可能包含推理内容或长输入前缀。
        match serde_json::from_str::<Value>(&reply) {
            Ok(body) => {
                let error = &body["error"];
                let message = error["message"].as_str().unwrap_or_default();
                let fields: Vec<_> = request
                    .as_object()
                    .unwrap()
                    .keys()
                    .filter(|key| message.contains(key.as_str()))
                    .collect();
                panic!(
                    "端点返回 {status}，错误类型 {}，错误码 {}，参数 {}，涉及字段 {fields:?}",
                    error["type"], error["code"], error["param"]
                );
            }
            Err(error) => panic!("端点返回 {status}，无法解析错误响应 {error}"),
        }
    }
    reply
}

fn now() -> Timestamp {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Timestamp::new(elapsed.as_millis().try_into().unwrap())
}

fn user(text: &str) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
        PromptId::now_v7(),
        now(),
        text,
    )))
}

// 仅接受自然结束的助手正文。截断、拒绝、工具调用及错误事件都不能充当最终答案。
fn completed_text(protocol: ApiProtocol, reply: &Value) -> Option<String> {
    if !reply["error"].is_null() {
        return None;
    }
    let mut text = String::new();
    match protocol {
        OpenAiChatCompletions => {
            let [choice] = reply["choices"].as_array()?.as_slice() else {
                return None;
            };
            let msg = &choice["message"];
            if choice["finish_reason"] != "stop"
                || msg["role"] != "assistant"
                || !msg["refusal"].is_null()
                || !msg["function_call"].is_null()
                || msg["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
            {
                return None;
            }
            text.push_str(msg["content"].as_str()?);
        }
        OpenAiResponses => {
            if reply["status"] != "completed" {
                return None;
            }
            for item in reply["output"].as_array()? {
                if item["type"] == "reasoning" {
                    continue;
                }
                if item["type"] != "message" || item["role"] != "assistant" {
                    return None;
                }
                for block in item["content"].as_array()? {
                    if block["type"] != "output_text" {
                        return None;
                    }
                    text.push_str(block["text"].as_str()?);
                }
            }
        }
        AnthropicMessages => {
            if reply["stop_reason"] != "end_turn" || reply["role"] != "assistant" {
                return None;
            }
            for block in reply["content"].as_array()? {
                match block["type"].as_str()? {
                    "thinking" | "redacted_thinking" => continue,
                    "text" => text.push_str(block["text"].as_str()?),
                    _ => return None,
                }
            }
        }
    }
    (!text.trim().is_empty()).then_some(text)
}

// 只拼接用户可见的增量。终态快照不能掩盖分片丢失、重复或中途的错误事件。
fn streamed_text(protocol: ApiProtocol, raw: &str, include_usage: bool) -> String {
    let mut usage_received = false;
    let mut text = String::new();
    let mut stopped = false;
    let mut done = false;
    for data in raw
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
    {
        if data == "[DONE]" {
            // 兼容端可能追加结束标记，只有 Chat 使用它判定完成。
            if protocol == OpenAiChatCompletions {
                assert!(stopped && !done);
                done = true;
            }
            continue;
        }
        assert!(!done, "终态之后仍有数据事件");
        let event: Value = serde_json::from_str(data).unwrap();
        assert!(
            event["error"].is_null() && event["type"] != "error",
            "流式错误事件 {}",
            event["error"]["type"]
        );
        let delta = match protocol {
            OpenAiChatCompletions => {
                let choices = event["choices"].as_array().unwrap();
                if choices.is_empty() {
                    // 内联审核可在用量之后单独发送，审核帧不能充当用量帧。
                    if event["moderation"].is_object() && event["usage"].is_null() {
                        assert!(stopped);
                        continue;
                    }
                    assert!(stopped && !usage_received, "用量帧顺序异常");
                    let usage = &event["usage"];
                    let prompt = usage["prompt_tokens"].as_u64().unwrap();
                    let generated = usage["completion_tokens"].as_u64().unwrap();
                    assert!(prompt > 0 && generated > 0);
                    assert_eq!(usage["total_tokens"], prompt + generated);
                    usage_received = true;
                    continue;
                }
                assert!(!stopped);
                assert_eq!(choices.len(), 1);
                let choice = &choices[0];
                if !choice["finish_reason"].is_null() {
                    assert_eq!(choice["finish_reason"], "stop");
                    stopped = true;
                }
                choice["delta"]["content"].as_str()
            }
            OpenAiResponses => match event["type"].as_str().unwrap() {
                "response.output_text.delta" => Some(event["delta"].as_str().unwrap()),
                "response.completed" => {
                    assert_eq!(
                        completed_text(protocol, &event["response"]).as_deref(),
                        Some(text.as_str())
                    );
                    stopped = true;
                    done = true;
                    None
                }
                "response.failed" | "response.incomplete" => {
                    panic!("流式生成未完成 {}", event["type"])
                }
                _ => None, // 推理、用量和其他生命周期事件不属于文本增量。
            },
            AnthropicMessages => match event["type"].as_str().unwrap() {
                "content_block_delta" if event["delta"]["type"] == "text_delta" => {
                    Some(event["delta"]["text"].as_str().unwrap())
                }
                "message_delta" => {
                    assert_eq!(event["delta"]["stop_reason"], "end_turn");
                    stopped = true;
                    None
                }
                "message_stop" => {
                    assert!(stopped);
                    done = true;
                    None
                }
                _ => None, // 忽略心跳以及思考块等非正文事件。
            },
        };
        let Some(part) = delta else {
            continue;
        };
        assert!(!done, "结束后还有正文增量");
        text.push_str(part);
    }
    assert!(stopped && done, "流式响应没有正常结束");
    assert!(
        !include_usage || usage_received,
        "未返回 choices 为空的用量尾帧"
    );
    text
}

// 样本指定精确回复，普通和流式两条链路分别对照原始答案。
fn check_exact_answer(api: &Endpoint, sample: &Value) {
    let prompt = sample["request"]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let items = [user(prompt["content"].as_str().unwrap())];
    let expected = sample["response"]["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    for stream in [false, true] {
        let cfg = InferenceConfig::new(&api.model, max_tok(512)).with_stream(stream);
        let bytes = serialize_request(
            api.protocol,
            &SerializationRequest::from_items(&items, &cfg),
        )
        .unwrap();
        let raw = post(api, &bytes);
        if stream {
            assert_eq!(streamed_text(api.protocol, &raw, false).trim(), expected);
        } else {
            let reply: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                completed_text(api.protocol, &reply)
                    .as_deref()
                    .map(str::trim),
                Some(expected)
            );
        }
    }
}

fn tool_call(protocol: ApiProtocol, reply: &Value) -> (&str, &str, Value) {
    assert!(reply["error"].is_null());
    let (id, name, arguments) = match protocol {
        OpenAiChatCompletions => {
            let choice = &reply["choices"][0];
            assert_eq!(choice["finish_reason"], "tool_calls");
            let calls = choice["message"]["tool_calls"].as_array().unwrap();
            assert_eq!(calls.len(), 1);
            let f = &calls[0]["function"];
            (
                &calls[0]["id"],
                &f["name"],
                serde_json::from_str(f["arguments"].as_str().unwrap()).unwrap(),
            )
        }
        OpenAiResponses | AnthropicMessages => {
            let (blocks, kind) = if protocol == OpenAiResponses {
                assert_eq!(reply["status"], "completed");
                (&reply["output"], "function_call")
            } else {
                assert_eq!(reply["stop_reason"], "tool_use");
                (&reply["content"], "tool_use")
            };
            let mut calls = blocks
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b["type"] == kind);
            let call = calls.next().unwrap_or_else(|| {
                let kinds: Vec<_> = blocks
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|b| &b["type"])
                    .collect();
                panic!("终态中缺少 {kind}，实际条目类型为 {kinds:?}")
            });
            assert!(calls.next().is_none(), "工具调用重复");
            if protocol == OpenAiResponses {
                (
                    &call["call_id"],
                    &call["name"],
                    serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap(),
                )
            } else {
                (&call["id"], &call["name"], call["input"].clone())
            }
        }
    };
    let id = id.as_str().unwrap();
    assert!(!id.trim().is_empty());
    (id, name.as_str().unwrap(), arguments)
}

// 逐项核对第二轮的协议字段。关联 ID 必须来自本次模型调用，回执内容来自配对的录制样本。
fn check_history(protocol: ApiProtocol, body: &Value, first: &Value, result: &str) {
    let (id, name, args) = tool_call(protocol, first);
    let messages = &body["messages"];
    let (call, reply_id, output) = match protocol {
        OpenAiChatCompletions => {
            assert_eq!(messages[1]["role"], "assistant");
            assert_eq!(messages[2]["role"], "tool");
            let call = &messages[1]["tool_calls"][0];
            assert_eq!(call["id"], id);
            (
                &call["function"],
                &messages[2]["tool_call_id"],
                &messages[2]["content"],
            )
        }
        OpenAiResponses => {
            let input = body["input"].as_array().unwrap();
            let history = first["output"].as_array().unwrap();
            assert_eq!(body["store"], false);
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
            assert_eq!(input.len(), history.len() + 2);
            for (previous, sent) in history.iter().zip(&input[1..]) {
                assert_eq!(sent["type"], previous["type"]);
                assert_eq!(sent["id"], previous["id"]);
                assert!(sent["encrypted_content"] == previous["encrypted_content"]);
                if previous["type"] == "reasoning" {
                    assert!(sent["summary"] == previous["summary"], "推理摘要发生变化");
                    assert_eq!(sent["status"], previous["status"]);
                    if previous["content"]
                        .as_array()
                        .is_some_and(|parts| !parts.is_empty())
                    {
                        assert!(sent["content"] == previous["content"], "推理内容发生变化");
                    }
                }
                if previous["type"] == "function_call" {
                    assert_eq!(sent["arguments"], previous["arguments"]);
                }
                if previous["type"] == "message" {
                    assert_eq!(sent["phase"], previous["phase"]);
                }
            }
            let call = input
                .iter()
                .find(|item| item["type"] == "function_call")
                .unwrap();
            let result = input.last().unwrap();
            assert_eq!(call["call_id"], id);
            assert_eq!(result["type"], "function_call_output");
            (call, &result["call_id"], &result["output"])
        }
        AnthropicMessages => {
            assert_eq!(messages[1]["role"], "assistant");
            assert_eq!(messages[2]["role"], "user");
            let replayed = messages[1]["content"].as_array().unwrap();
            let sent = first["content"].as_array().unwrap();
            let signed = sent.iter().filter(|block| {
                block["type"] != "thinking"
                    || block["signature"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
            });
            assert_eq!(replayed.len(), signed.clone().count());
            for (block, original) in replayed.iter().zip(signed) {
                assert_eq!(block["type"], original["type"]);
                for key in ["thinking", "signature", "data", "text"] {
                    assert!(block[key] == original[key], "回放时修改了 {key}");
                }
            }
            let call = replayed
                .iter()
                .find(|block| block["type"] == "tool_use")
                .unwrap();
            let reply = &messages[2]["content"][0];
            assert_eq!(call["type"], "tool_use");
            assert_eq!(call["id"], id);
            assert_eq!(reply["type"], "tool_result");
            (call, &reply["tool_use_id"], &reply["content"][0]["text"])
        }
    };
    assert_eq!(call["name"], name);
    if protocol == AnthropicMessages {
        assert_eq!(call["input"], args);
    } else {
        let arguments: Value = serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments, args);
    }
    assert_eq!(reply_id, id);
    assert_eq!(output, result);
}

fn weather_request(
    api: &Endpoint,
    req: &Value,
    items: &[ConversationItem],
    stream: bool,
    mode: super::RequestMode<'_>,
) -> Vec<u8> {
    let func = &req["tools"][0]["function"];
    let result_format = &req["tools"][2]["function"];
    let name = ToolName::try_new(Arc::<str>::from(func["name"].as_str().unwrap())).unwrap();
    let tool = ToolDefinition::new(&name, func["description"].as_str(), &func["parameters"])
        .with_strict(func["strict"].as_bool().unwrap());
    let choice = ToolChoice::Function { name: name.clone() };
    let base = InferenceConfig::new(&api.model, max_tok(512))
        .with_stream(stream)
        .with_store(false);
    let encode = |tool: ToolDefinition<'_>, config: InferenceConfig<'_>| {
        let tools = [tool];
        let config = config.with_tools(
            ToolsConfig::try_new(Some(&tools), &[], Some(&choice), Some(false)).unwrap(),
        );
        serialize_request(
            api.protocol,
            &SerializationRequest::from_items(items, &config).with_mode(mode),
        )
        .unwrap()
    };
    // 直接发送含跨协议选项的配置生成的字节，并和完全未设置这些选项时逐字节比对。
    let extra = tool
        .with_async(true)
        .with_allowed_callers(&[ToolCallerKind::Programmatic])
        .with_output_schema(ToolSchemaRef::Value(&result_format["parameters"]));
    let cache = super::CacheControl::ephemeral();
    let body = match api.protocol {
        OpenAiChatCompletions => encode(
            extra.with_defer_loading(true),
            base.with_service_tier(ServiceTier::Ultrafast),
        ),
        AnthropicMessages => encode(
            extra,
            base.with_service_tier(ServiceTier::Ultrafast)
                .with_output_format(&OutputFormat::JsonObject)
                .with_reasoning(ReasoningConfig::from_effort(ReasoningEffort::Minimal, None)),
        ),
        OpenAiResponses => encode(
            tool.with_cache_control(&cache),
            base.with_reasoning(ReasoningConfig::budget(budget(1024), None)),
        ),
    };
    assert_eq!(body, encode(tool, base));
    let wire: Value = serde_json::from_slice(&body).unwrap();
    let (definition, schema_field) = match api.protocol {
        OpenAiChatCompletions => {
            assert_eq!(wire["parallel_tool_calls"], false);
            assert_eq!(
                wire["tool_choice"],
                json!({"type":"function","function":{"name":name.as_str()}})
            );
            (&wire["tools"][0]["function"], "parameters")
        }
        OpenAiResponses => {
            assert_eq!(wire["parallel_tool_calls"], false);
            assert_eq!(
                wire["tool_choice"],
                json!({"type":"function","name":name.as_str()})
            );
            (&wire["tools"][0], "parameters")
        }
        AnthropicMessages => {
            assert!(wire.get("parallel_tool_calls").is_none());
            assert_eq!(
                wire["tool_choice"],
                json!({"type":"tool","name":name.as_str(),"disable_parallel_tool_use":true})
            );
            (&wire["tools"][0], "input_schema")
        }
    };
    assert_eq!(definition["name"], name.as_str());
    assert_eq!(definition["strict"], true);
    assert_eq!(definition[schema_field], func["parameters"]);
    // OpenAI 两个入口共用选择策略，工具定义只从原生选项提供。实际发送这一路的结果。
    let selection = ToolsConfig::try_new(None, &[], Some(&choice), Some(false)).unwrap();
    let config = base.with_tools(selection);
    let split = match api.protocol {
        OpenAiChatCompletions => {
            let options = super::ChatCompletionRequestOptions {
                tools: Some(serde_json::from_value(json!([req["tools"][0]])).unwrap()),
                ..Default::default()
            };
            let cfg = config.with_openai_chat_completions(&options);
            serialize_request(
                api.protocol,
                &SerializationRequest::from_items(items, &cfg).with_mode(mode),
            )
            .unwrap()
        }
        OpenAiResponses => {
            let options = ResponsesRequestOptions {
                tools: Some(serde_json::from_value(json!([{
                    "type": "function", "name": func["name"], "description": func["description"],
                    "parameters": func["parameters"], "strict": func["strict"]
                }])).unwrap()),
                ..Default::default()
            };
            let cfg = config.with_openai_responses(&options);
            serialize_request(
                api.protocol,
                &SerializationRequest::from_items(items, &cfg).with_mode(mode),
            )
            .unwrap()
        }
        AnthropicMessages => body,
    };
    assert_eq!(serde_json::from_slice::<Value>(&split).unwrap(), wire);
    match mode {
        super::RequestMode::Standard => assert_eq!(wire["stream"], stream),
        super::RequestMode::WebSocket(_) => assert!(wire.get("stream").is_none()),
        super::RequestMode::Compact | super::RequestMode::CompactTrigger => {
            panic!("天气工具请求不使用压缩模式")
        }
    }
    if api.protocol == OpenAiResponses {
        assert!(wire.get("reasoning").is_none());
    }
    split
}

fn weather_answer(api: &Endpoint, recordings: &[Value], max_tokens: u32) -> Value {
    let first = recorded_chat(recordings, "allowed_tools_turn0");
    let req = &first["request"];
    let items = vec![user(req["messages"][0]["content"].as_str().unwrap())];
    let body = weather_request(api, req, &items, false, super::RequestMode::Standard);
    let reply: Value = serde_json::from_str(&post(api, &body)).unwrap();
    let (_, _, args) = tool_call(api.protocol, &reply);
    let (_, _, expected) = tool_call(OpenAiChatCompletions, &first["response"]);
    assert_eq!(args, expected);
    let config = InferenceConfig::new(&api.model, max_tok(max_tokens))
        .with_stream(false)
        .with_store(false);
    let bytes = weather_followup(
        api,
        recordings,
        items,
        &reply,
        ReasoningEffort::None,
        config,
    );
    let answer: Value = serde_json::from_str(&post(api, &bytes)).unwrap();
    match completed_text(api.protocol, &answer) {
        Some(text) => {
            check_weather_summary(&text, &req["tools"][2]["function"]["parameters"], &args)
        }
        None => {
            // 预算截断用例在调用方核验未完成原因及实际用量。
        }
    }
    answer
}

// 用本次模型的原生历史、调用 ID 和录制的工具回执构造第二轮请求。
fn weather_followup(
    api: &Endpoint,
    recordings: &[Value],
    mut items: Vec<ConversationItem>,
    reply: &Value,
    effort: ReasoningEffort,
    config: InferenceConfig<'_>,
) -> Vec<u8> {
    let first = recorded_chat(recordings, "allowed_tools_turn0");
    let second = recorded_chat(recordings, "allowed_tools_turn1_assistant_null_content");
    let req = &first["request"];
    let func = &req["tools"][0]["function"];
    let result_format = &req["tools"][2]["function"];
    let (id, called, args) = tool_call(api.protocol, reply);
    let (recorded_id, recorded_name, _) = tool_call(OpenAiChatCompletions, &first["response"]);
    assert_eq!(called, recorded_name);
    assert_eq!(called, func["name"].as_str().unwrap());
    validate_value(
        &jsonschema::validator_for(&func["parameters"]).unwrap(),
        &args,
        "实测天气请求参数",
    );
    let receipt = &second["request"]["messages"][2];
    assert_eq!(receipt["tool_call_id"], recorded_id);
    let result = receipt["content"].as_str().unwrap();

    // 用真实响应重建通用会话，通过同一公开入口把工具结果送回模型。
    let call_id = ToolCallId::try_new(Arc::<str>::from(id)).unwrap();
    let name = ToolName::try_new(Arc::<str>::from(called)).unwrap();
    let call = ToolUse::new(call_id.clone(), name, ToolInput::new(args));
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        now(),
        api.model.clone(),
        effort,
        vec![ContentBlock::ToolUse(call)],
    );
    // 使用真实原生历史走回放入口，保留工具前的思考块和服务端的条目 ID。
    items.push(match api.protocol {
        OpenAiChatCompletions => ConversationItem::Assistant(assistant),
        AnthropicMessages => {
            let blocks: Vec<super::MessagesContentBlock> =
                serde_json::from_value(reply["content"].clone()).unwrap();
            ConversationItem::Assistant(assistant.with_messages_content(blocks))
        }
        OpenAiResponses => {
            let output: Vec<super::OutputItem> =
                serde_json::from_value(reply["output"].clone()).unwrap();
            ConversationItem::ResponsesOutput(super::ResponsesOutputHistory::new(
                Arc::from(output),
                vec![ConversationItem::Assistant(assistant)],
            ))
        }
    });
    items.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        call_id, result,
    )));
    let format = OutputFormat::json_schema(
        schema_name(result_format["name"].as_str().unwrap()),
        &result_format["parameters"],
    );
    let config = config.with_output_format(&format);
    let bytes = serialize_request(
        api.protocol,
        &SerializationRequest::from_items(&items, &config),
    )
    .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    check_history(api.protocol, &body, reply, result);
    let limit = match api.protocol {
        OpenAiChatCompletions => "max_completion_tokens",
        OpenAiResponses => "max_output_tokens",
        AnthropicMessages => "max_tokens",
    };
    assert_eq!(body[limit], config.max_tokens.into_inner());
    let schema = match api.protocol {
        OpenAiChatCompletions => &body["response_format"]["json_schema"]["schema"],
        OpenAiResponses => &body["text"]["format"]["schema"],
        AnthropicMessages => &body["output_config"]["format"]["schema"],
    };
    assert_eq!(schema, &result_format["parameters"]);
    bytes
}

// 实测返回过带国家名的城市。仅在判断地点时认可两种写法，传输与历史中的参数仍须逐字一致。
fn check_weather_city(actual: &Value, expected: &Value) {
    if actual != expected {
        assert!(
            (actual == "Paris, France" && expected == "Paris")
                || (actual == "Paris" && expected == "Paris, France"),
            "城市与录制回执不符"
        );
    }
}

// HTTP 和 WebSocket 的最终回答都必须复述同一份工具结果。
fn check_weather_summary(text: &str, schema: &Value, args: &Value) {
    let summary: Value =
        serde_json::from_str(text).unwrap_or_else(|err| panic!("最终回答不是 JSON {err} {text}"));
    validate_value(
        &jsonschema::validator_for(schema).unwrap(),
        &summary,
        "实测天气摘要",
    );
    check_weather_city(&summary["city"], &args["city"]);
    let weather = summary["summary"].as_str().unwrap().to_ascii_lowercase();
    assert!(
        weather
            .split(|c: char| !c.is_alphabetic())
            .any(|word| word == "sunny"),
        "未复述录制的晴天条件 {text}"
    );
    let mentions_temperature = weather.match_indices("22").any(|(pos, _)| {
        let before = weather[..pos].chars().next_back();
        let after = weather[pos + 2..].trim_start_matches([' ', '°']);
        !before.is_some_and(|c| c.is_ascii_digit() || ['-', '.', '−'].contains(&c))
            && ["c", "celsius", "degrees celsius"].iter().any(|unit| {
                after
                    .strip_prefix(unit)
                    .is_some_and(|rest| !rest.starts_with(char::is_alphabetic))
            })
    });
    assert!(mentions_temperature, "未复述录制的摄氏温度 {text}");
}

// 工具参数必须由网络分片拼回。结束事件只做交叉检查，不能拿最后的快照替代丢失的增量。
fn check_streamed_tool(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let first = recorded_chat(&entries, "allowed_tools_turn0");
    let req = &first["request"];
    let items = [user(req["messages"][0]["content"].as_str().unwrap())];
    let bytes = weather_request(&api, req, &items, true, super::RequestMode::Standard);
    let raw = post(&api, &bytes);
    let (_, name, args) = check_tool_events(protocol, &raw);
    let (_, expected_name, expected_args) = tool_call(OpenAiChatCompletions, &first["response"]);
    assert_eq!(name, expected_name);
    assert_eq!(args, expected_args);
}

// Responses 的终态还要作为下一轮的真实输入。按输出索引核对推理项的开始、结束与终态。
fn check_tool_events(protocol: ApiProtocol, raw: &str) -> (Value, String, Value) {
    let mut terminal = None;
    let mut reasoning = BTreeMap::new();
    let mut id = String::new();
    let mut name = String::new();
    let mut args = String::new();
    let mut index = None;
    let mut closed = false;
    let mut done = false;
    for data in raw
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
    {
        if data == "[DONE]" {
            if protocol == OpenAiChatCompletions {
                assert!(terminal.is_some() && !done);
                done = true;
            }
            continue;
        }
        assert!(!done, "结束后收到新的工具事件");
        let event: Value = serde_json::from_str(data).unwrap();
        assert!(event["error"].is_null() && event["type"] != "error");
        match protocol {
            OpenAiChatCompletions => {
                let choices = event["choices"].as_array().unwrap();
                if choices.is_empty() {
                    assert!(terminal.is_some() && event["usage"].is_object());
                    continue;
                }
                assert!(terminal.is_none() && choices.len() == 1);
                let choice = &choices[0];
                assert_eq!(choice["index"], 0);
                let calls = &choice["delta"]["tool_calls"];
                for part in calls.as_array().into_iter().flatten() {
                    assert_eq!(part["index"], 0);
                    // 后续分片可以只带 arguments，首片负责给出当前调用的 ID。
                    assert!(id.is_empty() || part["id"].is_null());
                    id.extend(part["id"].as_str());
                    name.extend(part["function"]["name"].as_str());
                    args.extend(part["function"]["arguments"].as_str());
                }
                if !choice["finish_reason"].is_null() {
                    assert_eq!(choice["finish_reason"], "tool_calls");
                    terminal = Some(event);
                }
            }
            OpenAiResponses => match event["type"].as_str().unwrap() {
                "response.output_item.added" if event["item"]["type"] == "reasoning" => {
                    let index = event["output_index"].as_u64().unwrap();
                    let id = event["item"]["id"].as_str().unwrap();
                    assert!(!id.is_empty());
                    assert!(reasoning.insert(index, (id.to_owned(), None)).is_none());
                }
                "response.output_item.done" if event["item"]["type"] == "reasoning" => {
                    let index = event["output_index"].as_u64().unwrap();
                    let (id, item) = reasoning.get_mut(&index).expect("推理项缺少开始事件");
                    assert_eq!(event["item"]["id"], id.as_str());
                    assert!(item.replace(event["item"].clone()).is_none());
                }
                "response.output_item.added" if event["item"]["type"] == "function_call" => {
                    assert!(index.is_none());
                    index = Some(event["output_index"].as_u64().unwrap());
                    id.push_str(event["item"]["call_id"].as_str().unwrap());
                    name.push_str(event["item"]["name"].as_str().unwrap());
                }
                "response.function_call_arguments.delta" => {
                    assert!(!closed && index.is_some());
                    assert_eq!(event["output_index"].as_u64(), index);
                    args.push_str(event["delta"].as_str().unwrap());
                }
                "response.function_call_arguments.done" => {
                    assert!(!closed && index.is_some());
                    assert_eq!(event["output_index"].as_u64(), index);
                    assert_eq!(event["arguments"], args);
                    closed = true;
                }
                "response.completed" => {
                    assert!(closed);
                    let (final_id, final_name, final_args) =
                        tool_call(protocol, &event["response"]);
                    assert_eq!((final_id, final_name), (id.as_str(), name.as_str()));
                    assert_eq!(final_args, serde_json::from_str::<Value>(&args).unwrap());
                    let position = usize::try_from(index.unwrap()).unwrap();
                    assert_eq!(event["response"]["output"][position]["arguments"], args);
                    for (index, item) in event["response"]["output"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                    {
                        if item["type"] == "reasoning" {
                            let (_, finished) =
                                reasoning.remove(&(index as u64)).expect("推理项索引不匹配");
                            assert!(finished.as_ref() == Some(item), "推理结束事件与终态不一致");
                        }
                    }
                    assert!(reasoning.is_empty(), "终态丢失推理项");
                    terminal = Some(event);
                    done = true;
                }
                "response.failed" | "response.incomplete" => panic!("工具生成未完成"),
                _ => continue,
            },
            AnthropicMessages => match event["type"].as_str().unwrap() {
                "content_block_start" if event["content_block"]["type"] == "tool_use" => {
                    assert!(index.is_none());
                    index = Some(event["index"].as_u64().unwrap());
                    id.push_str(event["content_block"]["id"].as_str().unwrap());
                    name.push_str(event["content_block"]["name"].as_str().unwrap());
                }
                "content_block_delta" if event["delta"]["type"] == "input_json_delta" => {
                    assert!(!closed && index.is_some());
                    assert_eq!(event["index"].as_u64(), index);
                    args.push_str(event["delta"]["partial_json"].as_str().unwrap());
                }
                "content_block_stop" if index.is_some() && event["index"].as_u64() == index => {
                    assert!(!closed);
                    closed = true;
                }
                "message_delta" => {
                    assert!(closed);
                    assert_eq!(event["delta"]["stop_reason"], "tool_use");
                    terminal = Some(event);
                }
                "message_stop" => {
                    assert!(terminal.is_some());
                    done = true;
                }
                _ => continue,
            },
        }
    }
    assert!(done && !id.trim().is_empty());
    (
        terminal.expect("缺少工具请求终态"),
        name,
        serde_json::from_str(&args).unwrap(),
    )
}

// 三条回放路径使用同一份录制工具定义和首轮问题。
fn first_encrypted_weather(
    api: &Endpoint,
    req: &Value,
    items: &[ConversationItem],
    config: InferenceConfig<'_>,
) -> String {
    // 让模型从录制的完整工具集选择下一步。强制指定单个工具时，即使 max 也可能直接返回调用。
    let recorded = req["tools"].as_array().unwrap();
    let names: Vec<_> = recorded
        .iter()
        .map(|t| {
            ToolName::try_new(Arc::<str>::from(t["function"]["name"].as_str().unwrap())).unwrap()
        })
        .collect();
    let tools: Vec<_> = recorded
        .iter()
        .zip(&names)
        .map(|(tool, name)| {
            let f = &tool["function"];
            ToolDefinition::new(name, f["description"].as_str(), &f["parameters"])
                .with_strict(f["strict"].as_bool().unwrap())
        })
        .collect();
    let first_config = config.with_tools(
        ToolsConfig::try_new(Some(&tools), &[], Some(&ToolChoice::Auto), Some(false)).unwrap(),
    );
    let body = serialize_request(
        OpenAiResponses,
        &SerializationRequest::from_items(items, &first_config),
    )
    .unwrap();
    let wire: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(wire["tool_choice"], "auto");
    assert_eq!(wire["parallel_tool_calls"], false);
    let sent = wire["tools"].as_array().unwrap();
    assert_eq!(sent.len(), recorded.len());
    for (definition, original) in sent.iter().zip(recorded) {
        assert_eq!(definition["type"], "function");
        for key in ["name", "description", "parameters", "strict"] {
            assert_eq!(definition[key], original["function"][key]);
        }
    }
    post_encrypted_weather(api, &body, config.stream)
}

// 加密回放用例必须确实收到可回放的推理项。单独请求 include 并不能证明模型产生了推理。
fn check_encrypted_weather(stream: bool) {
    let api = endpoint(OpenAiResponses);
    let recordings: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let first = recorded_chat(&recordings, "allowed_tools_turn0");
    let req = &first["request"];
    let items = vec![user(req["messages"][0]["content"].as_str().unwrap())];
    let effort = ReasoningEffort::Max;
    let config = InferenceConfig::new(&api.model, max_tok(4096))
        .with_stream(stream)
        .with_store(false)
        .with_reasoning(ReasoningConfig::from_effort(
            effort,
            Some(super::ReasoningSummary::Auto),
        ));
    let raw = first_encrypted_weather(&api, req, &items, config);
    let reply: Value = if stream {
        let (mut terminal, _, _) = check_tool_events(OpenAiResponses, &raw);
        terminal["response"].take()
    } else {
        serde_json::from_str(&raw).unwrap()
    };
    assert_eq!(reply["status"], "completed");
    match reply["reasoning"]["effort"].as_str() {
        Some(echo) => assert_eq!(echo, "max"),
        None => {
            // 端点可不回显档位，下方仍须取得实际推理用量和密文。
        }
    }
    let tokens = reply["usage"]["output_tokens_details"]["reasoning_tokens"]
        .as_u64()
        .unwrap();
    let mut lengths = Vec::new();
    for item in reply["output"].as_array().unwrap() {
        if item["type"] == "reasoning" {
            assert!(item["id"].as_str().is_some_and(|id| !id.trim().is_empty()));
            assert!(item["summary"].is_array());
            let encrypted = item["encrypted_content"].as_str().expect("推理项缺少密文");
            assert!(!encrypted.trim().is_empty(), "推理项密文为空");
            lengths.push(encrypted.len());
        }
    }
    // 实测只输出计数，不记录原始推理或回放密文。
    let mut diagnostics = stderr();
    writeln!(
        diagnostics,
        "首轮 effort=max, stream={stream}, 推理 token={tokens}, 密文字节数={lengths:?}"
    )
    .expect("无法写入实测计数");
    assert!(!lengths.is_empty(), "未产生推理项，无法验证加密回放");
    assert!(tokens > 0, "未报告推理用量");

    let (_, _, args) = tool_call(OpenAiResponses, &reply);
    let (_, _, expected) = tool_call(OpenAiChatCompletions, &first["response"]);
    check_weather_city(&args["city"], &expected["city"]);
    let bytes = weather_followup(&api, &recordings, items, &reply, effort, config);
    let raw = post_encrypted_weather(&api, &bytes, stream);
    let text = if stream {
        streamed_text(OpenAiResponses, &raw, false)
    } else {
        completed_text(OpenAiResponses, &serde_json::from_str(&raw).unwrap())
            .expect("没有完整的最终回答")
    };
    check_weather_summary(&text, &req["tools"][2]["function"]["parameters"], &args);
}

// 逐项完成事件可独立提供真实历史。保留原始终态，另一个用例负责核验其 output 是否完整。
#[test]
#[ignore = "需要实际的 Responses 加密推理事件和工具回放"]
fn responses_encrypted_output_item_history() {
    let api = endpoint(OpenAiResponses);
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let first = recorded_chat(&samples, "allowed_tools_turn0");
    let req = &first["request"];
    let mut items = vec![user(req["messages"][0]["content"].as_str().unwrap())];
    let config = InferenceConfig::new(&api.model, max_tok(4096))
        .with_stream(true)
        .with_store(false)
        .with_reasoning(ReasoningConfig::from_effort(
            ReasoningEffort::Max,
            Some(super::ReasoningSummary::Auto),
        ));
    let raw = first_encrypted_weather(&api, req, &items, config);
    let mut output = BTreeMap::new();
    let mut arguments = String::new();
    let mut arguments_index = None;
    let mut completed = None;
    for data in raw
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
    {
        if data == "[DONE]" {
            continue;
        }
        let mut event: Value = serde_json::from_str(data).unwrap();
        assert!(completed.is_none() && event["error"].is_null());
        match event["type"].as_str().unwrap() {
            "response.function_call_arguments.delta" => {
                assert!(arguments_index.is_none(), "参数结束后又收到了分片");
                arguments.push_str(event["delta"].as_str().unwrap());
            }
            "response.function_call_arguments.done" => {
                assert!(arguments_index.is_none() && !arguments.is_empty());
                assert_eq!(event["arguments"], arguments);
                arguments_index = Some(event["output_index"].as_u64().unwrap());
            }
            "response.output_item.done" => {
                let index = event["output_index"].as_u64().unwrap();
                assert!(output.insert(index, event["item"].take()).is_none());
            }
            "response.completed" => completed = Some(event["response"].take()),
            "response.incomplete" | "response.failed" | "error" => panic!("事件流未正常结束"),
            _ => continue,
        }
    }
    let end = completed.expect("缺少 response.completed");
    assert_eq!(end["status"], "completed");
    let tokens = end["usage"]["output_tokens_details"]["reasoning_tokens"]
        .as_u64()
        .unwrap();
    let mut history = Vec::new();
    for (index, item) in output {
        assert_eq!(index, history.len() as u64);
        assert!(item["id"].as_str().is_some_and(|id| !id.is_empty()));
        history.push(item);
    }
    let snapshot = end["output"].as_array().unwrap();
    assert!(
        snapshot.is_empty() || snapshot == &history,
        "逐项完成事件与非空终态不一致"
    );
    let mut diagnostics = stderr();
    writeln!(
        diagnostics,
        "逐项完成 {} 项，终态 {} 项，推理 token={tokens}",
        history.len(),
        snapshot.len()
    )
    .unwrap();
    assert!(
        tokens > 0
            && history.iter().any(|item| item["type"] == "reasoning"
                && item["encrypted_content"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()))
    );
    let index = arguments_index.expect("缺少工具参数结束事件");
    let call = &history[usize::try_from(index).unwrap()];
    assert_eq!(call["type"], "function_call");
    assert_eq!(
        history
            .iter()
            .filter(|item| item["type"] == "function_call")
            .count(),
        1
    );
    let (recorded_id, name, expected) = tool_call(OpenAiChatCompletions, &first["response"]);
    assert_eq!(call["name"], name);
    assert_eq!(call["arguments"], arguments);
    let args: Value = serde_json::from_str(&arguments).unwrap();
    check_weather_city(&args["city"], &expected["city"]);
    let id = ToolCallId::try_new(Arc::<str>::from(call["call_id"].as_str().unwrap())).unwrap();
    let native: Vec<super::OutputItem> = history
        .iter()
        .map(|v| serde_json::from_value(v.clone()).unwrap())
        .collect();
    items.push(ConversationItem::ResponsesOutput(
        super::ResponsesOutputHistory::new(Arc::from(native), Vec::new()),
    ));
    let sample = recorded_chat(&samples, "allowed_tools_turn1_assistant_null_content");
    assert_eq!(
        sample["request"]["messages"][2]["tool_call_id"],
        recorded_id
    );
    let result = sample["request"]["messages"][2]["content"]
        .as_str()
        .unwrap();
    items.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        id, result,
    )));
    let schema = &req["tools"][2]["function"];
    let format = OutputFormat::json_schema(
        schema_name(schema["name"].as_str().unwrap()),
        &schema["parameters"],
    );
    let follow = config.with_stream(false).with_output_format(&format);
    let bytes = capabilities::encode(&api, &items, &follow);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), history.len() + 2);
    for (sent, original) in input[1..].iter().zip(&history) {
        for key in [
            "id",
            "type",
            "name",
            "phase",
            "encrypted_content",
            "summary",
            "arguments",
            "call_id",
        ] {
            assert!(sent[key] == original[key], "逐项回放改变了 {key}");
        }
    }
    let receipt = input.last().unwrap();
    assert_eq!(receipt["type"], "function_call_output");
    assert_eq!(receipt["call_id"], call["call_id"]);
    assert_eq!(receipt["output"], result);
    let answer: Value = serde_json::from_str(&post_encrypted_weather(&api, &bytes, false)).unwrap();
    check_weather_summary(
        &completed_text(OpenAiResponses, &answer).unwrap(),
        &schema["parameters"],
        &args,
    );
}

// 两轮都核对实际发送的字节，避免首轮和续轮使用不同的推理配置。
fn post_encrypted_weather(api: &Endpoint, bytes: &[u8], stream: bool) -> String {
    let wire: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(wire["reasoning"], json!({"effort":"max","summary":"auto"}));
    assert_eq!(wire["store"], false);
    assert_eq!(wire["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(wire["max_output_tokens"], 4096);
    assert_eq!(wire["stream"], stream);
    post(api, bytes)
}

#[test]
#[ignore = "需要支持 max 并生成加密推理项的 Responses 端点"]
fn responses_encrypted_reasoning_tool_roundtrip() {
    check_encrypted_weather(false);
}

#[test]
#[ignore = "需要支持 max 并流式生成加密推理项的 Responses 端点"]
fn responses_encrypted_reasoning_streamed_tool_roundtrip() {
    check_encrypted_weather(true);
}

#[test]
#[ignore = "需要支持流式工具调用的 Chat 端点"]
fn chat_streamed_tool_arguments() {
    check_streamed_tool(OpenAiChatCompletions);
}

#[test]
#[ignore = "需要支持流式工具调用的 Responses 端点"]
fn responses_streamed_tool_arguments() {
    check_streamed_tool(OpenAiResponses);
}

#[test]
#[ignore = "需要支持流式工具调用的 Messages 端点"]
fn messages_streamed_tool_arguments() {
    check_streamed_tool(AnthropicMessages);
}

fn check_protocol(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let recordings: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    check_exact_answer(
        &api,
        recorded_chat(&recordings, "prompt_cache_implicit_system_breakpoint_write"),
    );
    let answer = weather_answer(&api, &recordings, 512);
    assert!(completed_text(protocol, &answer).is_some(), "缺少最终回答");
}

#[test]
#[ignore = "需要配置 AELITA_LIVE_BASE_URL、AELITA_LIVE_API_KEY、AELITA_LIVE_MODEL"]
fn chat_answers_and_tool_roundtrip() {
    check_protocol(OpenAiChatCompletions);
}

#[test]
#[ignore = "需要配置 AELITA_LIVE_BASE_URL、AELITA_LIVE_API_KEY、AELITA_LIVE_MODEL"]
fn responses_answers_and_tool_roundtrip() {
    check_protocol(OpenAiResponses);
}

#[test]
#[ignore = "需要配置 AELITA_LIVE_BASE_URL、AELITA_LIVE_API_KEY、AELITA_LIVE_MODEL"]
fn messages_answers_and_tool_roundtrip() {
    check_protocol(AnthropicMessages);
}

#[test]
#[ignore = "需要配置 AELITA_LIVE_BASE_URL、AELITA_LIVE_API_KEY、AELITA_LIVE_MODEL"]
fn chat_truncated_http_success_is_not_a_completed_answer() {
    check_one_token_truncation(OpenAiChatCompletions);
}

#[test]
#[ignore = "需要能返回 max_tokens 结束原因的 Messages 端点"]
fn messages_max_tokens_is_not_a_completed_answer() {
    check_one_token_truncation(AnthropicMessages);
}

#[test]
#[ignore = "需要支持 max_output_tokens 的 Responses 端点"]
fn responses_tool_summary_respects_token_budget() {
    // Responses 预算下限为 16。若完整摘要能装入预算，仍须通过上面的结构和内容检查。
    let api = endpoint(OpenAiResponses);
    let recordings: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let reply = weather_answer(&api, &recordings, 16);
    let used = reply["usage"]["output_tokens"].as_u64().unwrap();
    assert!(used <= 16, "max_output_tokens 为 16，实际使用 {used}");
    if reply["status"] == "incomplete" {
        assert_eq!(reply["incomplete_details"]["reason"], "max_output_tokens");
        assert!(completed_text(OpenAiResponses, &reply).is_none());
    } else {
        assert!(completed_text(OpenAiResponses, &reply).is_some());
    }
}

fn check_one_token_truncation(protocol: ApiProtocol) {
    // 只给一个 token，要求真实链路报告截断，完成判断不能放过部分正文。
    let api = endpoint(protocol);
    let recordings: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&recordings, "extra_params_seed_max_tokens_text_format");
    let items = [user(
        sample["request"]["messages"][0]["content"]
            .as_str()
            .unwrap(),
    )];
    let cfg = InferenceConfig::new(&api.model, max_tok(1)).with_stream(false);
    let bytes = serialize_request(
        api.protocol,
        &SerializationRequest::from_items(&items, &cfg),
    )
    .unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    let (limit, used) = match protocol {
        OpenAiChatCompletions => ("max_completion_tokens", "completion_tokens"),
        AnthropicMessages => ("max_tokens", "output_tokens"),
        OpenAiResponses => panic!("Responses 最小输出预算为 16，无法用单 token 验证"),
    };
    assert_eq!(wire[limit], 1);
    let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    assert_eq!(reply["usage"][used], 1, "端点没有执行 {limit} 限制");
    if protocol == AnthropicMessages {
        assert_eq!(reply["stop_reason"], "max_tokens");
    } else {
        assert_eq!(reply["choices"][0]["finish_reason"], "length");
    }
    assert!(completed_text(api.protocol, &reply).is_none());
}

// 工具集合与允许列表不同。复用录制的完整白名单，核对实际选择及参数。
#[test]
#[ignore = "需要支持 allowed_tools 的 Chat 端点"]
fn chat_recorded_allowed_tools() {
    let api = endpoint(OpenAiChatCompletions);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&entries, "allowed_tools_turn0");
    let mut req: super::CreateChatCompletionRequest =
        serde_json::from_value(sample["request"].clone()).unwrap();
    req.model = api.model.as_str().to_owned();
    let bytes = super::serialize_openai_chat_completions_request(&req).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    for key in ["messages", "tools", "tool_choice"] {
        assert_eq!(body[key], sample["request"][key]);
    }
    let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    let (_, selected, arguments) = tool_call(api.protocol, &reply);
    let (_, recorded, expected) = tool_call(api.protocol, &sample["response"]);
    assert_eq!((selected, arguments), (recorded, expected));
    let allowed = body["tool_choice"]["allowed_tools"]["tools"]
        .as_array()
        .unwrap();
    assert!(
        allowed
            .iter()
            .any(|tool| tool["function"]["name"] == selected)
    );
}

// 检查 token 概率确实对应最终正文。两个 OpenAI 接口的请求开关与结果位置不同。
fn check_logprobs(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let items = [user(
        sample["request"]["messages"][1]["content"]
            .as_str()
            .unwrap(),
    )];
    let chat = super::ChatCompletionRequestOptions {
        logprobs: Some(true),
        top_logprobs: Some(2),
        ..Default::default()
    };
    let responses = ResponsesRequestOptions {
        include: Some(vec![ResponseIncludable::MessageOutputTextLogprobs]),
        top_logprobs: Some(2),
        ..Default::default()
    };
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_stream(false)
        .with_reasoning(ReasoningConfig::Disabled)
        .with_openai_chat_completions(&chat)
        .with_openai_responses(&responses);
    let bytes =
        serialize_request(protocol, &SerializationRequest::from_items(&items, &cfg)).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    // 先检查实际出站字段，服务端拒绝请求时也能区分是请求体还是返回值不符。
    assert_eq!(body["top_logprobs"], 2);
    match protocol {
        OpenAiChatCompletions => {
            assert_eq!(body["reasoning_effort"], "none");
            assert_eq!(body["logprobs"], true);
            assert!(body.get("include").is_none());
        }
        OpenAiResponses => {
            assert_eq!(body["reasoning"]["effort"], "none");
            assert!(body.get("logprobs").is_none());
            assert_eq!(body["include"], json!(["message.output_text.logprobs"]));
        }
        AnthropicMessages => panic!("Messages 不提供 token 概率"),
    }
    let response: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    let text = completed_text(protocol, &response).unwrap();
    assert_eq!(
        text.trim(),
        sample["response"]["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
    );
    let tokens = match protocol {
        OpenAiChatCompletions => &response["choices"][0]["logprobs"]["content"],
        OpenAiResponses => {
            let message = response["output"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["type"] == "message")
                .unwrap();
            &message["content"][0]["logprobs"]
        }
        AnthropicMessages => panic!("Messages 不提供 token 概率"),
    };
    let mut decoded = String::new();
    for slot in tokens.as_array().expect("响应缺少逐 token 概率") {
        assert!(slot["logprob"].as_f64().unwrap() <= 0.0);
        let candidates = slot["top_logprobs"].as_array().unwrap();
        assert!((1..=2).contains(&candidates.len()));
        for candidate in candidates {
            assert!(
                candidate["token"].is_string() && candidate["logprob"].as_f64().unwrap() <= 0.0
            );
        }
        decoded.push_str(slot["token"].as_str().unwrap());
    }
    assert_eq!(decoded, text);
}

#[test]
#[ignore = "需要提供 token 概率的 Chat 端点"]
fn chat_logprobs_match_text() {
    check_logprobs(OpenAiChatCompletions);
}

#[test]
#[ignore = "需要提供 token 概率的 Responses 端点"]
fn responses_logprobs_match_text() {
    check_logprobs(OpenAiResponses);
}

// 使用录制的完整长前缀。断言三种指令位置、推理配置和流式选项，并核对实际回答。
fn instructions_and_stream(protocol: ApiProtocol, marked: bool) {
    let api = endpoint(protocol);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let prefix = sample["request"]["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    let (system, items) = cache_input(&entries, marked);
    let chat_options = super::ChatCompletionRequestOptions {
        stream_options: Some(
            serde_json::from_value(
                recorded_chat(&entries, "moderation_stream")["request"]["stream_options"].clone(),
            )
            .unwrap(),
        ),
        ..Default::default()
    };
    let responses_options = ResponsesRequestOptions {
        stream_options: Some(StreamOptions {
            include_obfuscation: Some(false),
        }),
        ..Default::default()
    };
    let cfg = InferenceConfig::new(&api.model, max_tok(1024))
        .with_system(&system)
        .with_stream(true)
        .with_store(false)
        .with_reasoning(ReasoningConfig::from_effort(
            ReasoningEffort::Low,
            Some(super::ReasoningSummary::Auto),
        ))
        .with_text_verbosity(super::TextVerbosity::Low)
        .with_openai_chat_completions(&chat_options)
        .with_openai_responses(&responses_options);
    let bytes =
        serialize_request(protocol, &SerializationRequest::from_items(&items, &cfg)).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    match protocol {
        OpenAiChatCompletions => {
            assert_eq!(wire["messages"][0]["role"], "developer");
            assert_eq!(wire["messages"][0]["content"][0]["text"], prefix);
            assert_eq!(
                wire["messages"][0]["content"][0]["prompt_cache_breakpoint"],
                json!({"mode":"explicit"})
            );
            assert_eq!(wire["messages"][1]["role"], "user");
            assert_eq!(wire["stream_options"], json!({"include_usage":true}));
            assert_eq!(wire["reasoning_effort"], "low");
            assert_eq!(wire["verbosity"], "low");
            assert_eq!(wire["store"], false);
            assert!(wire.get("n").is_none());
        }
        OpenAiResponses => {
            if marked {
                assert!(wire.get("instructions").is_none());
                assert_eq!(wire["input"].as_array().unwrap().len(), 2);
                assert_eq!(wire["input"][0]["role"], "developer");
                assert_eq!(wire["input"][0]["content"][0]["type"], "input_text");
                assert!(wire["input"][0]["content"][0]["text"] == prefix);
                assert_eq!(
                    wire["input"][0]["content"][0]["prompt_cache_breakpoint"],
                    json!({"mode":"explicit"})
                );
                assert_eq!(wire["input"][1]["role"], "user");
            } else {
                assert!(wire["instructions"] == prefix);
                assert_eq!(wire["input"].as_array().unwrap().len(), 1);
                assert_eq!(wire["input"][0]["role"], "user");
            }
            assert_eq!(wire["stream_options"], json!({"include_obfuscation":false}));
            assert_eq!(wire["reasoning"], json!({"effort":"low","summary":"auto"}));
            assert_eq!(wire["text"]["verbosity"], "low");
            assert_eq!(wire["store"], false);
            assert_eq!(wire["include"], json!(["reasoning.encrypted_content"]));
        }
        AnthropicMessages => {
            assert_eq!(wire["system"][0]["text"], prefix);
            assert_eq!(
                wire["system"][0]["cache_control"],
                json!({"type":"ephemeral"})
            );
            assert_eq!(wire["messages"][0]["role"], "user");
            assert_eq!(
                wire["thinking"],
                json!({"type":"adaptive","display":"summarized"})
            );
            assert_eq!(wire["output_config"], json!({"effort":"low"}));
            assert!(wire.get("stream_options").is_none());
            assert!(wire.get("store").is_none());
        }
    }
    let reply = post(&api, &bytes);
    let actual = streamed_text(protocol, &reply, protocol == OpenAiChatCompletions);
    assert_eq!(
        actual.trim(),
        sample["response"]["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
    );
}

#[test]
#[ignore = "需要支持 include_usage 的 Chat 实测端点"]
fn chat_developer_and_usage_tail() {
    instructions_and_stream(OpenAiChatCompletions, true);
}

#[test]
#[ignore = "需要 Responses 实测端点"]
fn responses_stateless_instructions_and_sse() {
    instructions_and_stream(OpenAiResponses, false);
}

#[test]
#[ignore = "需要支持显式断点的 Responses SSE 端点"]
fn responses_cached_developer_and_sse() {
    instructions_and_stream(OpenAiResponses, true);
}

// 用录制中两个答案不同的问题区分模型是否真的收到并遵循系统指令。
#[test]
#[ignore = "需要 Responses 实测端点"]
fn responses_plain_and_cached_system_priority() {
    let api = endpoint(OpenAiResponses);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let question = recorded_chat(&entries, "moderation_unary_clean");
    let command = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let instructions = command["request"]["messages"][1]["content"]
        .as_str()
        .unwrap();
    let items = [user(
        question["request"]["messages"][0]["content"]
            .as_str()
            .unwrap(),
    )];
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_stream(false)
        .with_store(false);
    let control = capabilities::send(&api, &capabilities::encode(&api, &items, &cfg));
    let capital = question["response"]["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .trim_end_matches('.');
    assert!(
        completed_text(api.protocol, &control)
            .unwrap()
            .contains(capital)
    );
    for marked in [false, true] {
        let source = super::PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap();
        let mut segment = super::SystemPromptSegment::new(source, instructions);
        if marked {
            segment = segment.with_cache_control(super::CacheControl::ephemeral());
        }
        let system = super::SystemPrompt::new(vec![segment]);
        let bytes = capabilities::encode(&api, &items, &cfg.with_system(&system));
        let wire: Value = serde_json::from_slice(&bytes).unwrap();
        let input = wire["input"].as_array().unwrap();
        assert_eq!(input.len(), if marked { 2 } else { 1 });
        assert_eq!(
            input.last().unwrap()["content"][0]["text"],
            question["request"]["messages"][0]["content"]
        );
        if marked {
            assert!(wire.get("instructions").is_none());
            assert_eq!(input[0]["role"], "developer");
            assert_eq!(
                input[0]["content"],
                json!([{"type":"input_text","text":instructions,"prompt_cache_breakpoint":{"mode":"explicit"}}])
            );
        } else {
            assert_eq!(wire["instructions"], instructions);
        }
        let reply = capabilities::send(&api, &bytes);
        assert_eq!(
            completed_text(api.protocol, &reply).unwrap().trim(),
            command["response"]["choices"][0]["message"]["content"]
        );
    }
}

#[test]
#[ignore = "需要 Messages 实测端点"]
fn messages_cached_system_and_adaptive_thinking() {
    instructions_and_stream(AnthropicMessages, true);
}

// 从同一录制回答中选取末字符作为停止标记，对照未截断时的原文。
fn stop_before_last_character(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let items = [user(
        sample["request"]["messages"][1]["content"]
            .as_str()
            .unwrap(),
    )];
    let full = sample["response"]["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    let (prefix, stop) = full.split_at(full.char_indices().next_back().unwrap().0);
    let stops = [stop];
    // 停止符只应考察可见正文，避免兼容网关先在隐式推理中命中。
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_reasoning(ReasoningConfig::Disabled)
        .with_stream(false)
        .with_stop_sequences(super::StopSequences::try_from_strs(&stops).unwrap());
    let bytes =
        serialize_request(protocol, &SerializationRequest::from_items(&items, &cfg)).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    assert!(reply["error"].is_null());
    if protocol == AnthropicMessages {
        assert_eq!(wire["stop_sequences"], json!(stops));
        assert_eq!(reply["stop_reason"], "stop_sequence");
        assert_eq!(reply["stop_sequence"], stop);
        let text: String = reply["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|part| part["type"] == "text")
            .map(|part| part["text"].as_str().unwrap())
            .collect();
        assert_eq!(text.trim(), prefix);
    } else {
        assert_eq!(wire["stop"], json!(stops));
        assert_eq!(
            completed_text(protocol, &reply).as_deref().map(str::trim),
            Some(prefix)
        );
    }
}

#[test]
#[ignore = "需要支持 stop 的 Chat 实测端点"]
fn chat_stop_excludes_matched_text() {
    stop_before_last_character(OpenAiChatCompletions);
}

#[test]
#[ignore = "需要支持 stop_sequence 的 Messages 实测端点"]
fn messages_reports_matched_stop_sequence() {
    stop_before_last_character(AnthropicMessages);
}

#[test]
#[ignore = "需要支持旧版 functions 的 Chat 实测端点"]
fn chat_legacy_function_call() {
    let api = endpoint(OpenAiChatCompletions);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&entries, "deprecated_functions_and_function_call");
    let mut request: super::CreateChatCompletionRequest =
        serde_json::from_value(sample["request"].clone()).unwrap();
    request.model = api.model.as_str().to_owned();
    // auto 允许直接回答，只有指定函数才能要求调用。
    let function = &sample["request"]["functions"][0]["name"];
    request.function_call = Some(serde_json::from_value(json!({"name":function})).unwrap());
    request.max_completion_tokens = Some(1536);
    request.reasoning_effort = Some(ChatReasoningEffort::None);
    let bytes = super::serialize_openai_chat_completions_request(&request).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["function_call"], json!({"name":function}));
    for key in ["functions", "messages"] {
        assert_eq!(wire[key], sample["request"][key]);
    }
    assert!(wire.get("tools").is_none());
    let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    let choice = &reply["choices"][0];
    assert_eq!(choice["finish_reason"], "function_call", "旧版函数未被调用");
    let call = &choice["message"]["function_call"];
    assert_eq!(call["name"], wire["functions"][0]["name"]);
    let args: Value = serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap();
    validate_value(
        &jsonschema::validator_for(&wire["functions"][0]["parameters"]).unwrap(),
        &args,
        "旧版函数参数",
    );
    assert_eq!(
        args["location"].as_str().unwrap().split(',').next(),
        Some("Boston")
    );
}

// 网关可能为所有请求注入同一个已缓存前缀。先用没有长前缀的录制问题测出读入基线。
fn short_cache_read(api: &Endpoint, entries: &[Value]) -> u64 {
    let sample = recorded_chat(entries, "prompt_cache_implicit_system_breakpoint_write");
    let items = [user(
        sample["request"]["messages"][1]["content"]
            .as_str()
            .unwrap(),
    )];
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_stream(false)
        .with_store(false);
    let bytes = serialize_request(
        api.protocol,
        &SerializationRequest::from_items(&items, &cfg),
    )
    .unwrap();
    let reply: Value = serde_json::from_str(&post(api, &bytes)).unwrap();
    assert_eq!(
        completed_text(api.protocol, &reply).unwrap().trim(),
        sample["response"]["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
    );
    let usage = &reply["usage"];
    let cached = match api.protocol {
        AnthropicMessages => &usage["cache_read_input_tokens"],
        OpenAiResponses => &usage["input_tokens_details"]["cached_tokens"],
        OpenAiChatCompletions => &usage["prompt_tokens_details"]["cached_tokens"],
    };
    // 短输入未命中时可省略该统计项，长输入仍要求明确的缓存读量。
    cached.as_u64().unwrap_or(0)
}

// 重放同一缓存录制的写入和读取两轮，只有超过短请求基线的命中才能通过。
#[test]
#[ignore = "需要支持显式 Prompt Cache 并返回缓存用量的 Chat 端点"]
fn chat_explicit_cache_read() {
    let api = endpoint(OpenAiChatCompletions);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let baseline = short_cache_read(&api, &entries);
    for name in ["prompt_cache_explicit_write", "prompt_cache_explicit_hit"] {
        let sample = recorded_chat(&entries, name);
        let mut req: super::CreateChatCompletionRequest =
            serde_json::from_value(sample["request"].clone()).unwrap();
        req.model = api.model.as_str().to_owned();
        let bytes = super::serialize_openai_chat_completions_request(&req).unwrap();
        let wire: Value = serde_json::from_slice(&bytes).unwrap();
        for field in ["messages", "prompt_cache_key", "prompt_cache_options"] {
            assert_eq!(wire[field], sample["request"][field]);
        }
        let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
        let actual = completed_text(api.protocol, &reply).unwrap();
        assert_eq!(
            actual.trim(),
            sample["response"]["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
        );
        if name == "prompt_cache_explicit_hit" {
            let usage = &reply["usage"];
            let cached = usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap();
            assert!(
                cached > baseline && cached <= usage["prompt_tokens"].as_u64().unwrap(),
                "短输入读入 {baseline}，长前缀读入 {cached}"
            );
        }
    }
}

// 用同一份录制走公共消息入口，逐块核对断点和正文，禁止传递其他协议的 TTL。
fn projected_cache_request(protocol: ApiProtocol, model: &ModelId, recorded: &Value) -> Vec<u8> {
    let parts = recorded["messages"][0]["content"].as_array().unwrap();
    let items = [super::make_user(
        parts
            .iter()
            .map(|part| {
                let cache = part
                    .get("prompt_cache_breakpoint")
                    .map(|_| super::CacheControl::ephemeral());
                super::PromptContent::text_with_cache(part["text"].as_str().unwrap(), cache)
            })
            .collect(),
    )];
    let options = &recorded["prompt_cache_options"];
    let chat = super::ChatCompletionRequestOptions {
        prompt_cache_options: Some(serde_json::from_value(options.clone()).unwrap()),
        ..Default::default()
    };
    let responses = ResponsesRequestOptions {
        prompt_cache_options: Some(serde_json::from_value(options.clone()).unwrap()),
        ..Default::default()
    };
    let cfg = InferenceConfig::new(model, max_tok(512))
        .with_stream(false)
        .with_prompt_cache_key(recorded["prompt_cache_key"].as_str().unwrap())
        .with_openai_chat_completions(&chat)
        .with_openai_responses(&responses);
    let bytes =
        serialize_request(protocol, &SerializationRequest::from_items(&items, &cfg)).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["prompt_cache_options"], *options);
    assert_eq!(body["prompt_cache_key"], recorded["prompt_cache_key"]);
    let (messages, kind) = match protocol {
        OpenAiChatCompletions => (&body["messages"], "text"),
        OpenAiResponses => (&body["input"], "input_text"),
        AnthropicMessages => panic!("该录制使用 OpenAI 显式缓存"),
    };
    assert_eq!(messages[0]["role"], "user");
    let actual = messages[0]["content"].as_array().unwrap();
    assert_eq!(actual.len(), parts.len());
    for (sent, original) in actual.iter().zip(parts) {
        assert_eq!(sent["type"], kind);
        assert!(sent["text"] == original["text"]);
        assert_eq!(
            sent.get("prompt_cache_breakpoint"),
            original.get("prompt_cache_breakpoint"),
            "{protocol:?} 通用消息断点"
        );
        assert!(sent.get("cache_control").is_none());
    }
    bytes
}

#[test]
fn projected_explicit_cache_matches_recording() {
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = &recorded_chat(&entries, "prompt_cache_explicit_write")["request"];
    let model = model_id(sample["model"].as_str().unwrap());
    for (protocol, schema) in [
        (OpenAiChatCompletions, SCHEMA_OPENAI_CHAT),
        (OpenAiResponses, SCHEMA_OPENAI_RESPONSES),
    ] {
        let bytes = projected_cache_request(protocol, &model, sample);
        validate_bytes(&compile_schema(schema), &bytes, "projected_cache");
    }
}

fn projected_cache_read(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let baseline = short_cache_read(&api, &entries);
    for name in ["prompt_cache_explicit_write", "prompt_cache_explicit_hit"] {
        let entry = recorded_chat(&entries, name);
        let bytes = projected_cache_request(protocol, &api.model, &entry["request"]);
        let reply = capabilities::send(&api, &bytes);
        assert_eq!(
            completed_text(protocol, &reply).unwrap().trim(),
            entry["response"]["choices"][0]["message"]["content"]
        );
        if name == "prompt_cache_explicit_hit" {
            let usage = &reply["usage"];
            let (details, total) = if protocol == OpenAiResponses {
                ("input_tokens_details", "input_tokens")
            } else {
                ("prompt_tokens_details", "prompt_tokens")
            };
            let read = usage[details]["cached_tokens"].as_u64().unwrap();
            let mut diagnostics = stderr();
            writeln!(
                diagnostics,
                "{protocol:?} 显式缓存短输入 {baseline}，长前缀重读 {read}"
            )
            .unwrap();
            assert!(read > baseline && read <= usage[total].as_u64().unwrap());
        }
    }
}

live_cases! {
    chat_projected_cache_read => projected_cache_read(OpenAiChatCompletions),
    responses_projected_cache_read => projected_cache_read(OpenAiResponses),
}

// 长前缀与末尾的精确回复指令均来自同一份录制。
fn cache_input(entries: &[Value], marked: bool) -> (super::SystemPrompt, [ConversationItem; 1]) {
    let sample = recorded_chat(entries, "prompt_cache_implicit_system_breakpoint_write");
    let messages = &sample["request"]["messages"];
    let prefix = messages[0]["content"][0]["text"].as_str().unwrap();
    let source = super::PromptSegmentSource::try_new(Arc::<str>::from(
        messages[0]["role"].as_str().unwrap(),
    ))
    .unwrap();
    let mut segment = super::SystemPromptSegment::new(source, prefix);
    if marked {
        segment = segment.with_cache_control(super::CacheControl::ephemeral());
    }
    (
        super::SystemPrompt::new(vec![segment]),
        [user(messages[1]["content"].as_str().unwrap())],
    )
}

// 独立检查正常生成时的缓存读取，避免预热接口失败后漏掉普通请求的命中能力。
fn check_prefix_reuse(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let (system, items) = cache_input(&entries, true);
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_system(&system)
        .with_stream(false)
        .with_store(false);
    let bytes =
        serialize_request(protocol, &SerializationRequest::from_items(&items, &cfg)).unwrap();
    let sample = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let expected = sample["response"]["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    let baseline = short_cache_read(&api, &entries);
    for round in 1..=2 {
        let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
        assert_eq!(completed_text(protocol, &reply).unwrap().trim(), expected);
        if round == 2 {
            let usage = &reply["usage"];
            let cached = match protocol {
                AnthropicMessages => &usage["cache_read_input_tokens"],
                OpenAiResponses => &usage["input_tokens_details"]["cached_tokens"],
                OpenAiChatCompletions => panic!("Chat 使用独立的显式断点录制"),
            };
            assert!(
                cached.as_u64().is_some_and(|n| n > baseline),
                "短输入读入 {baseline}，长前缀读入 {cached}"
            );
            if protocol == OpenAiResponses {
                assert!(cached.as_u64().unwrap() <= usage["input_tokens"].as_u64().unwrap());
            }
        }
    }
}

#[test]
#[ignore = "需要支持前缀缓存的 Messages 端点"]
fn messages_repeated_system_cache_read() {
    check_prefix_reuse(AnthropicMessages);
}

#[test]
#[ignore = "需要支持前缀缓存的 Responses 端点"]
fn responses_repeated_instructions_cache_read() {
    check_prefix_reuse(OpenAiResponses);
}

#[test]
#[ignore = "需要支持 max_tokens 为零的 Messages 预热端点"]
fn messages_prewarm_returns_no_output() {
    let api = endpoint(AnthropicMessages);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let (system, items) = cache_input(&entries, true);
    let config = InferenceConfig::new(&api.model, max_tok(512))
        .with_system(&system)
        .with_stream(false);
    let bytes = serialize_request(
        api.protocol,
        &SerializationRequest::from_items(&items, &config),
    )
    .unwrap();
    // 统一预算类型要求正数，零预算走本库原生入口。
    let mut request: super::CreateMessageRequest = serde_json::from_slice(&bytes).unwrap();
    request.max_tokens = 0;
    let prewarm = super::serialize_anthropic_messages_request(&request).unwrap();
    let wire: Value = serde_json::from_slice(&prewarm).unwrap();
    assert_eq!(wire["max_tokens"], 0);
    assert_eq!(wire["system"][0]["cache_control"]["type"], "ephemeral");
    let reply: Value = serde_json::from_str(&post(&api, &prewarm)).unwrap();
    assert!(reply["error"].is_null());
    assert_eq!(reply["usage"]["output_tokens"], 0);
    assert_eq!(reply["stop_reason"], "max_tokens");
    assert_eq!(reply["content"], json!([]));
    let second: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    assert!(second["usage"]["cache_read_input_tokens"].as_u64().unwrap() > 0);
    let expected = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    assert_eq!(
        completed_text(api.protocol, &second).unwrap().trim(),
        expected["response"]["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
    );
}

#[test]
#[ignore = "需要支持 prompt_cache_options.prewarm 的 Responses 端点"]
fn responses_prewarm_returns_no_output() {
    let api = endpoint(OpenAiResponses);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let (system, items) = cache_input(&entries, true);
    let options = ResponsesRequestOptions {
        prompt_cache_options: Some(RequestPromptCacheOptions {
            prewarm: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let config = InferenceConfig::new(&api.model, max_tok(512))
        .with_store(false)
        .with_system(&system)
        .with_stream(false)
        .with_openai_responses(&options);
    let bytes = serialize_request(
        api.protocol,
        &SerializationRequest::from_items(&items, &config),
    )
    .unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["prompt_cache_options"]["prewarm"], true);
    assert!(wire.get("generate").is_none());
    let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    assert!(reply["error"].is_null());
    assert_eq!(reply["status"], "completed");
    assert_eq!(reply["usage"]["output_tokens"], 0);
    assert_eq!(reply["output"], json!([]));
}

// 官方压缩指南中的行程问题只在第一轮给出城市，续轮必须从压缩历史取回它。
#[test]
#[ignore = "需要支持显式压缩触发项的 Responses 端点"]
fn responses_compaction_trigger_then_reply() {
    check_compaction_trigger(false);
}

#[test]
#[ignore = "需要支持显式压缩触发项和流式回放的 Responses 端点"]
fn responses_compaction_trigger_then_stream() {
    check_compaction_trigger(true);
}

fn check_compaction_trigger(stream: bool) {
    let api = endpoint(OpenAiResponses);
    let cfg = InferenceConfig::new(&api.model, max_tok(4096))
        .with_stream(stream)
        .with_store(false);
    let items = [user("Plan a trip to Kyoto.")];
    let request = SerializationRequest::from_items(&items, &cfg)
        .with_mode(super::RequestMode::CompactTrigger);
    let bytes = serialize_request(api.protocol, &request).unwrap();
    let first: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(first["input"].as_array().unwrap().len(), 2);
    assert_eq!(first["input"][0]["role"], "user");
    assert_eq!(first["input"][1], json!({"type":"compaction_trigger"}));
    assert_eq!(first["stream"], stream);
    let raw = post(&api, &bytes);
    let reply: Value = if stream {
        let mut summary = None;
        let mut end = None;
        for data in raw
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
        {
            if data == "[DONE]" {
                continue;
            }
            let mut event: Value = serde_json::from_str(data).unwrap();
            assert!(end.is_none());
            match event["type"].as_str().unwrap() {
                "response.output_item.done" if event["item"]["type"] == "compaction" => {
                    assert!(summary.replace(event["item"].take()).is_none());
                }
                "response.completed" => end = Some(event["response"].take()),
                "response.failed" | "response.incomplete" | "error" => panic!("压缩未完成"),
                _ => continue,
            }
        }
        let reply = end.expect("缺少压缩终态");
        let item = summary.expect("缺少压缩项结束事件");
        assert!(
            reply["output"].as_array().unwrap().contains(&item),
            "终态压缩项与事件不同"
        );
        reply
    } else {
        serde_json::from_str(&raw).unwrap()
    };
    assert_eq!(reply["status"], "completed");
    let output = reply["output"].as_array().unwrap();
    assert!(output.iter().all(|v| v["type"] != "configuration_update"));
    let position = output
        .iter()
        .position(|v| v["type"] == "compaction")
        .expect("显式触发后没有返回 compaction");
    let summary = &output[position];
    assert!(
        summary["encrypted_content"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    let native: Vec<super::OutputItem> = serde_json::from_value(reply["output"].clone()).unwrap();
    let next = [
        ConversationItem::ResponsesOutput(super::ResponsesOutputHistory::new(
            Arc::from(native),
            Vec::new(),
        )),
        user("Which city is my trip to?"),
    ];
    let bytes = capabilities::encode(&api, &next, &cfg);
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    let input = wire["input"].as_array().unwrap();
    assert_eq!(input.len(), output.len() + 1);
    assert_eq!(input[position]["type"], "compaction");
    assert_eq!(input[position]["id"], summary["id"]);
    assert!(input[position]["encrypted_content"] == summary["encrypted_content"]);
    assert!(input.iter().all(|v| v["type"] != "compaction_trigger"));
    assert_eq!(wire["stream"], stream);
    let raw = post(&api, &bytes);
    let text = if stream {
        streamed_text(api.protocol, &raw, false)
    } else {
        completed_text(api.protocol, &serde_json::from_str(&raw).unwrap()).unwrap()
    };
    assert!(text.to_ascii_lowercase().contains("kyoto") || text.contains("京都"));
}

// Messages 用同一个行程问题验证签名块替换原消息。两次请求都要携带按需压缩 beta 头。
#[test]
#[ignore = "需要支持 compact-2026-09-04 的 Messages 端点"]
fn messages_on_demand_compaction_then_reply() {
    let mut api = endpoint(AnthropicMessages);
    api.schema = compile_schema(super::SCHEMA_ANTHROPIC_BETA);
    api.betas.push("compact-2026-09-04".to_owned());
    let opts = super::AnthropicRequestOptions {
        betas: Some(api.betas.clone()),
        ..Default::default()
    };
    let base = api.url.strip_suffix("/v1/messages").unwrap();
    let url = super::EndpointUrl::try_new(Arc::<str>::from(base)).unwrap();
    // 复用已录制的工具和输出格式，验证摘要请求保留工具定义，省略普通生成的约束。
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let definitions = &recorded_chat(&samples, "allowed_tools_turn0")["request"]["tools"];
    let weather = &definitions[0]["function"];
    let result_format = &definitions[2]["function"];
    let name = ToolName::try_new(Arc::<str>::from(weather["name"].as_str().unwrap())).unwrap();
    let tools = [ToolDefinition::new(
        &name,
        weather["description"].as_str(),
        &weather["parameters"],
    )];
    let format = OutputFormat::json_schema(
        schema_name(result_format["name"].as_str().unwrap()),
        &result_format["parameters"],
    );
    let cfg = InferenceConfig::new(&api.model, max_tok(4096))
        .with_anthropic(&opts)
        .with_tools(ToolsConfig::try_new(Some(&tools), &[], None, None).unwrap())
        .with_endpoint_url(&url)
        .with_stream(false);
    let choice = ToolChoice::Function { name: name.clone() };
    let summary_cfg = cfg
        .with_tools(ToolsConfig::try_new(Some(&tools), &[], Some(&choice), None).unwrap())
        .with_stop_sequences(super::StopSequences::try_from_strs(&["Kyoto"]).unwrap())
        .with_output_format(&format);
    let items = [user("Plan a trip to Kyoto.")];
    let request = SerializationRequest::from_items(&items, &summary_cfg)
        .with_mode(super::RequestMode::Compact);
    let bytes = serialize_request(api.protocol, &request).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["compaction"], json!({"type":"summarize"}));
    assert_eq!(wire["tools"][0]["name"], weather["name"]);
    assert_eq!(wire["tools"][0]["input_schema"], weather["parameters"]);
    assert_eq!(wire["max_tokens"], 4096);
    for key in ["betas", "output_config", "stop_sequences", "tool_choice"] {
        assert!(wire.get(key).is_none(), "摘要请求多发了 {key}");
    }
    let summary_tools = &wire["tools"];
    let reply = capabilities::send(&api, &bytes);
    assert_eq!(reply["stop_reason"], "compaction");
    assert_eq!(reply["content"].as_array().unwrap().len(), 1);
    let block = &reply["content"][0];
    assert_eq!(block["type"], "compaction");
    for key in ["signature", "content"] {
        assert!(
            block[key].as_str().is_some_and(|s| !s.is_empty()),
            "压缩块缺少 {key}"
        );
    }
    let super::MessagesContentBlock::Compaction(summary) =
        serde_json::from_value(block.clone()).unwrap()
    else {
        panic!("无法读取返回的压缩块")
    };
    let origin = super::CompactionOrigin::new(api.protocol, url.clone(), api.model.clone());
    let native = super::NativeCompaction::anthropic(origin, summary);
    let next = [
        ConversationItem::Compaction(super::CompactionItem::native(native, None, None)),
        user("Which city is my trip to?"),
    ];
    let bytes = capabilities::encode(&api, &next, &cfg);
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(wire.get("compaction").is_none() && wire.get("betas").is_none());
    assert_eq!(&wire["tools"], summary_tools);
    assert_eq!(wire["messages"].as_array().unwrap().len(), 2);
    assert_eq!(wire["messages"][0]["role"], "assistant");
    assert!(
        wire["messages"][0]["content"][0] == *block,
        "回放时压缩块发生变化"
    );
    assert_eq!(wire["messages"][1]["role"], "user");
    let answer = capabilities::send(&api, &bytes);
    let text = completed_text(api.protocol, &answer).unwrap();
    assert!(text.to_ascii_lowercase().contains("kyoto") || text.contains("京都"));
}

#[test]
#[ignore = "需要支持 /responses/compact 和普通回放的实测端点"]
fn responses_compact_then_reply() {
    check_compaction_replay(false);
}

#[test]
#[ignore = "需要支持 /responses/compact 和流式回放的实测端点"]
fn responses_compact_then_stream() {
    check_compaction_replay(true);
}

fn check_compaction_replay(stream: bool) {
    let mut api = endpoint(OpenAiResponses);
    api.url.push_str("/compact");
    api.schema = compile_schema(super::SCHEMA_OPENAI_RESPONSES_COMPACT);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    // 压缩与回放轮都要显式重传本轮 instructions，压缩返回的历史只出现一次。
    let (system, items) = cache_input(&entries, false);
    let config = InferenceConfig::new(&api.model, max_tok(512))
        .with_system(&system)
        .with_stream(true)
        .with_service_tier(ServiceTier::Ultrafast);
    let request =
        SerializationRequest::from_items(&items, &config).with_mode(super::RequestMode::Compact);
    let bytes = serialize_request(api.protocol, &request).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    for omitted in ["service_tier", "stream", "max_output_tokens", "tools"] {
        assert!(wire.get(omitted).is_none());
    }
    let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
    assert!(reply["error"].is_null());
    assert_eq!(reply["object"], "response.compaction");
    let output = reply["output"].as_array().unwrap();
    assert!(output.iter().any(|item| {
        item["type"] == "compaction"
            && item["encrypted_content"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
    }));

    // /compact 返回的是下一轮 input 的完整前缀，原样回传其中的密文，并送入录制的下一条消息。
    let mut input = output.clone();
    input.push(wire["input"][0].clone());
    let options = ResponsesRequestOptions {
        input: Some(serde_json::from_value(Value::Array(input)).unwrap()),
        ..Default::default()
    };
    let config = InferenceConfig::new(&api.model, max_tok(512))
        .with_store(false)
        .with_stream(stream)
        .with_system(&system)
        .with_openai_responses(&options);
    let bytes = serialize_request(
        OpenAiResponses,
        &SerializationRequest::from_items(&[], &config),
    )
    .unwrap();
    let sent: Value = serde_json::from_slice(&bytes).unwrap();
    let continued = sent["input"].as_array().unwrap();
    assert!(wire["instructions"].is_string());
    assert!(sent["instructions"] == wire["instructions"]);
    assert_eq!(continued.len(), output.len() + 1);
    assert!(
        continued.starts_with(output),
        "压缩后的历史内容或顺序发生变化"
    );
    assert_eq!(continued.last(), Some(&wire["input"][0]));
    assert_eq!(sent["stream"], stream);
    let api = endpoint(OpenAiResponses);
    let raw = post(&api, &bytes);
    let answer = if stream {
        streamed_text(OpenAiResponses, &raw, false)
    } else {
        completed_text(OpenAiResponses, &serde_json::from_str(&raw).unwrap()).unwrap()
    };
    let sample = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    assert_eq!(
        answer.trim(),
        sample["response"]["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
    );
}

#[test]
#[ignore = "需要支持 message-threads beta 的 Messages 端点"]
fn messages_thread_retains_system_across_requests() {
    let mut api = endpoint(AnthropicMessages);
    api.schema = compile_schema(super::SCHEMA_ANTHROPIC_BETA);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let instruction = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let first = recorded_chat(&entries, "moderation_unary_clean");
    let second = recorded_chat(&entries, "text_verbosity");
    let directive = instruction["request"]["messages"][1]["content"]
        .as_str()
        .unwrap();
    let system = super::SystemPrompt::new(vec![super::SystemPromptSegment::new(
        super::PromptSegmentSource::try_new(Arc::<str>::from(
            instruction["request"]["messages"][0]["role"]
                .as_str()
                .unwrap(),
        ))
        .unwrap(),
        directive,
    )]);
    // 两轮分别记录结果，避免首轮正文多出文字就漏测服务端的续传行为。
    let mut thread = ThreadParam::Create;
    let expected = instruction["response"]["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    let mut answered = [false; 2];
    let mut continuation = Vec::new();
    for (sample, matched) in [first, second].into_iter().zip(&mut answered) {
        let items = [user(
            sample["request"]["messages"][0]["content"]
                .as_str()
                .unwrap(),
        )];
        let options = super::AnthropicRequestOptions {
            thread: Some(thread.clone()),
            ..Default::default()
        };
        let cfg = InferenceConfig::new(&api.model, max_tok(512))
            .with_system(&system)
            .with_stream(false)
            .with_anthropic(&options);
        let bytes = serialize_request(
            api.protocol,
            &SerializationRequest::from_items(&items, &cfg),
        )
        .unwrap();
        let wire: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wire["messages"].as_array().unwrap().len(), 1);
        let reply: Value = serde_json::from_str(&post(&api, &bytes)).unwrap();
        match &thread {
            ThreadParam::Create => {
                assert_eq!(wire["thread"], json!({"type":"create"}));
                assert_eq!(wire["system"][0]["text"], directive);
            }
            ThreadParam::Continue {
                previous_message_id,
            } => {
                assert_eq!(
                    wire["thread"],
                    json!({
                        "type":"continue", "previous_message_id":previous_message_id
                    })
                );
                assert!(wire.get("system").is_none() && wire.get("tools").is_none());
                assert_ne!(reply["id"], previous_message_id.as_str());
                continuation = bytes;
            }
        }
        *matched = completed_text(api.protocol, &reply)
            .as_deref()
            .map(str::trim)
            == Some(expected);
        let message_id = reply["id"].as_str().unwrap();
        assert!(!message_id.trim().is_empty());
        thread = ThreadParam::Continue {
            previous_message_id: message_id.to_owned(),
        };
    }
    // 同一个响应 ID 只允许续传一次。复送相同字节，区分模型答错与端点未执行线程规则。
    let (_, status, repeated) = exchange(&api, &continuation);
    let repeated: Value = serde_json::from_str(&repeated).unwrap();
    let code = &repeated["error"]["details"]["error_code"];
    assert!(
        status.split(';').next() == Some("400 application/json")
            && repeated["error"]["type"] == "invalid_request_error"
            && code == "thread_already_continued",
        "重复续传应返回 400 thread_already_continued，实际为 {status} {code}，两轮指令命中 {answered:?}"
    );
    assert_eq!(answered, [true, true], "创建和续传都必须遵循同一条系统指令");
}
