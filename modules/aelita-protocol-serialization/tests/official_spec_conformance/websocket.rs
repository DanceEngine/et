//! 复用现有实测输入和模型配置。Python websockets 只负责传输，Rust 校验实际送出的帧和收到的事件。

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use super::super::{
    CacheControl, PromptSegmentSource, RequestMode, SCHEMA_OPENAI_RESPONSES_WS, SystemPrompt,
    SystemPromptSegment, WebSocketFrame,
};
use super::{
    ConversationItem, Endpoint, InferenceConfig, OSS_RECORDED_CHAT_CASSETTES,
    OpenAiChatCompletions, OpenAiResponses, OutputFormat, ResponsesRequestOptions,
    SerializationRequest, ToolCallId, ToolResultItem, Value, check_weather_summary, compile_schema,
    completed_text, endpoint, json, max_tok, recorded_chat, schema_name, serialize_request,
    tool_call, user, validate_bytes, weather_request,
};

// 一行输入对应一个原样发送的 JSON 文本帧。同一进程保持连接，逐轮传回这一轮的全部事件。
const TRANSPORT: &str = r#"
import json, os, sys, time
from websockets.sync.client import connect
headers = {"Authorization": "Bearer " + os.environ["AELITA_LIVE_API_KEY"],
           "OpenAI-Beta": "responses_websockets=2026-02-06"}
with connect(sys.argv[1], additional_headers=headers, proxy=None, open_timeout=10, close_timeout=3) as ws:
    for line in sys.stdin.buffer:
        ws.send(line.rstrip(b"\r\n").decode("utf-8"))
        events = []
        deadline = time.monotonic() + 60
        while True:
            event = json.loads(ws.recv(timeout=deadline - time.monotonic()))
            events.append(event)
            if event["type"] in ("response.completed", "response.failed", "response.incomplete", "response.cancelled", "error"):
                break
        print(json.dumps(events), flush=True)
"#;

fn connect() -> (Endpoint, Child) {
    let mut api = endpoint(OpenAiResponses);
    api.schema = compile_schema(SCHEMA_OPENAI_RESPONSES_WS);
    let url = api.url.replacen("http", "ws", 1);
    let socket = Command::new("python")
        .args(["-B", "-X", "utf8", "-c", TRANSPORT, &url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    (api, socket)
}

fn frame<'a>(
    delta: &'a [ConversationItem],
    previous: Option<&'a str>,
    generate: bool,
) -> RequestMode<'a> {
    RequestMode::WebSocket(WebSocketFrame {
        delta_items: delta,
        previous_response_id: previous,
        metadata: None,
        generate: Some(generate),
        stream_id: None,
    })
}

// 校验连接上每轮的创建、增量和完成事件，首尾响应 ID 必须相同。
fn turn(api: &Endpoint, socket: &mut Child, bytes: &[u8]) -> Value {
    let body = validate_bytes(&api.schema, bytes, "response.create");
    assert_eq!(body["type"], "response.create");
    assert_eq!(body["model"], api.model.as_str());
    assert_eq!(body["store"], false);
    for field in [
        "stream",
        "stream_options",
        "background",
        "background_options",
    ] {
        assert!(body.get(field).is_none());
    }
    let pipe = socket.stdin.as_mut().unwrap();
    pipe.write_all(bytes).unwrap();
    pipe.write_all(b"\n").unwrap();
    pipe.flush().unwrap();
    let mut line = String::new();
    BufReader::new(socket.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let mut events: Vec<Value> = serde_json::from_str(&line).expect("未收到 WebSocket 事件");
    let mut end = events.pop().unwrap();
    assert_eq!(
        end["type"], "response.completed",
        "错误码 {} {}，参数 {}",
        end["error"]["code"], end["response"]["error"]["code"], end["error"]["param"]
    );
    let response = &end["response"];
    assert_eq!(response["status"], "completed");
    assert!(response["error"].is_null());
    assert!(response["id"].as_str().is_some_and(|id| !id.is_empty()));
    let created = events
        .iter()
        .find(|e| e["type"] == "response.created")
        .expect("缺少 response.created 事件");
    assert_eq!(created["response"]["id"], response["id"]);
    assert_ne!(body["previous_response_id"], response["id"]);
    let mut text = String::new();
    let mut arguments = String::new();
    for event in events {
        match event["type"].as_str().unwrap() {
            "response.output_text.delta" => text.push_str(event["delta"].as_str().unwrap()),
            "response.function_call_arguments.delta" => {
                arguments.push_str(event["delta"].as_str().unwrap())
            }
            "response.function_call_arguments.done" => assert_eq!(event["arguments"], arguments),
            _ => {} // 其余生命周期事件不携带正文或参数分片。
        }
    }
    if body["generate"] == false {
        assert!(
            text.is_empty() && arguments.is_empty(),
            "预热返回了生成内容"
        );
        assert!(response["output"].as_array().unwrap().is_empty());
    } else if body["tool_choice"]["type"] == "function" {
        let (_, _, args) = tool_call(OpenAiResponses, response);
        assert_eq!(serde_json::from_str::<Value>(&arguments).unwrap(), args);
    } else {
        assert_eq!(
            completed_text(OpenAiResponses, response).as_deref(),
            Some(text.as_str())
        );
    }
    end["response"].take()
}

// 预热和普通生成独立执行，避免预热能力缺失时漏掉正常文本生成。
fn check_answer(prewarm: bool) {
    let (api, mut socket) = connect();
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    // 本组只验证生成和预热。单轮指令即使在预热后的续帧也必须重传。
    let prefix = &sample["request"]["messages"][0]["content"][0]["text"];
    let (system, items) = super::cache_input(&entries, false);
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_system(&system)
        .with_store(false);
    let request = SerializationRequest::from_items(&items, &cfg);
    let warm = prewarm.then(|| {
        let bytes = serialize_request(OpenAiResponses, &request.with_mode(frame(&[], None, false)))
            .unwrap();
        let wire: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wire["generate"], false);
        assert!(&wire["instructions"] == prefix);
        assert_eq!(wire["input"], json!([]));
        turn(&api, &mut socket, &bytes)
    });
    let previous = warm.as_ref().map(|reply| reply["id"].as_str().unwrap());
    let bytes = serialize_request(
        OpenAiResponses,
        &request.with_mode(frame(&items, previous, true)),
    )
    .unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["previous_response_id"].as_str(), previous);
    assert_eq!(wire["input"].as_array().unwrap().len(), 1);
    assert!(&wire["instructions"] == prefix);
    let reply = turn(&api, &mut socket, &bytes);
    assert!(socket.wait().unwrap().success());
    assert_eq!(
        completed_text(OpenAiResponses, &reply).unwrap().trim(),
        sample["response"]["choices"][0]["message"]["content"]
    );
}

// 共用系统前缀和历史里有标记的指令各写一次。续轮仅保留当轮指令与新增历史。
#[test]
fn mixed_system_segments_respect_websocket_delta() {
    use super::super::SystemItem;
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let recorded = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let prompt = &recorded["request"]["messages"];
    let once = prompt[1]["content"].as_str().unwrap();
    let persistent = prompt[0]["content"][0]["text"].as_str().unwrap();
    let source = PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap();
    let system = SystemPrompt::new(vec![SystemPromptSegment::new(source, once)]);
    let model = super::model_id(recorded["request"]["model"].as_str().unwrap());
    let config = InferenceConfig::new(&model, max_tok(512)).with_system(&system);
    let question = &recorded_chat(&entries, "text_verbosity")["request"]["messages"][0]["content"];
    let items = [
        ConversationItem::System(
            SystemItem::primary(persistent).with_cache_control(CacheControl::ephemeral()),
        ),
        user(question.as_str().unwrap()),
    ];
    let request = SerializationRequest::from_items(&items, &config);
    let schema = compile_schema(SCHEMA_OPENAI_RESPONSES_WS);
    // 来自 Responses 官方创建请求示例的响应 ID，只验证本地增量组装。
    let previous = "resp_67ccd3a9da748190baa7f1570fe91ac604becb25c45c1d41";
    for (delta, id) in [(&items[..], None), (&items[1..], Some(previous))] {
        let bytes =
            serialize_request(OpenAiResponses, &request.with_mode(frame(delta, id, true))).unwrap();
        let wire = validate_bytes(&schema, &bytes, "混合系统指令增量");
        assert_eq!(wire["instructions"], once);
        assert_eq!(wire["previous_response_id"].as_str(), id);
        let input = wire["input"].as_array().unwrap();
        assert_eq!(input.len(), delta.len());
        assert_eq!(&input.last().unwrap()["content"][0]["text"], question);
        if id.is_none() {
            assert_eq!(input[0]["role"], "developer");
            assert_eq!(
                input[0]["content"],
                json!([{
                    "type":"input_text","text":persistent,"prompt_cache_breakpoint":{"mode":"explicit"}
                }])
            );
        }
    }
}

// 用相同的两轮提问对照当轮指令与可继承的 developer，断点能力单独核验。
fn instruction_scope(developer: bool, marked: bool) {
    let (api, mut socket) = connect();
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let command = recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write");
    let answer = &command["response"]["choices"][0]["message"]["content"];
    let text = command["request"]["messages"][1]["content"]
        .as_str()
        .unwrap();
    let first = &recorded_chat(&entries, "text_verbosity")["request"]["messages"][0]["content"];
    let capital = recorded_chat(&entries, "moderation_unary_clean");
    let source = PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap();
    let mut segment = SystemPromptSegment::new(source, text);
    if marked {
        segment = segment.with_cache_control(CacheControl::ephemeral());
    }
    let system = SystemPrompt::new(vec![segment]);
    let native = ResponsesRequestOptions {
        input: Some(
            serde_json::from_value(json!([
                {"type":"message","role":"developer","content":[{"type":"input_text","text":text}]},
                {"type":"message","role":"user","content":first}
            ]))
            .unwrap(),
        ),
        ..Default::default()
    };
    let config = InferenceConfig::new(&api.model, max_tok(512)).with_store(false);
    let initial = if developer && !marked {
        config.with_openai_responses(&native)
    } else {
        config.with_system(&system)
    };
    let items = [user(first.as_str().unwrap())];
    let request =
        SerializationRequest::from_items(&items, &initial).with_mode(frame(&items, None, true));
    let bytes = serialize_request(OpenAiResponses, &request).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    if developer {
        assert!(wire.get("instructions").is_none());
        assert_eq!(wire["input"][0]["role"], "developer");
        let part = &wire["input"][0]["content"][0];
        assert_eq!(part["text"], text);
        assert_eq!(
            part.get("prompt_cache_breakpoint").cloned(),
            marked.then(|| json!({"mode":"explicit"}))
        );
    } else {
        assert_eq!(wire["instructions"], text);
        assert_eq!(wire["input"].as_array().unwrap().len(), 1);
    }
    let reply = turn(&api, &mut socket, &bytes);
    assert_eq!(
        completed_text(OpenAiResponses, &reply).unwrap().trim(),
        answer
    );
    let id = reply["id"].as_str().unwrap();
    let delta = [user(
        capital["request"]["messages"][0]["content"]
            .as_str()
            .unwrap(),
    )];
    let request =
        SerializationRequest::from_items(&delta, &config).with_mode(frame(&delta, Some(id), true));
    let bytes = serialize_request(OpenAiResponses, &request).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["previous_response_id"], id);
    assert_eq!(wire["input"].as_array().unwrap().len(), 1);
    assert_eq!(wire["input"][0]["role"], "user");
    assert!(wire.get("instructions").is_none());
    let reply = turn(&api, &mut socket, &bytes);
    assert!(socket.wait().unwrap().success());
    let actual = completed_text(OpenAiResponses, &reply).unwrap();
    if developer {
        assert_eq!(actual.trim(), answer);
    } else {
        let expected = capital["response"]["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .trim_end_matches('.');
        assert!(
            actual.contains(expected),
            "上一轮 instructions 影响了新问题"
        );
    }
}

live_cases! {
    responses_websocket_one_turn_instructions => instruction_scope(false,false),
    responses_websocket_persistent_developer => instruction_scope(true,false),
    responses_websocket_developer_breakpoint => instruction_scope(true,true),
}

#[test]
#[ignore = "需要 Responses WebSocket 端点和安装 websockets 的 Python"]
fn responses_websocket_exact_answer() {
    check_answer(false);
}

#[test]
#[ignore = "需要支持 generate=false 的 Responses WebSocket 端点和安装 websockets 的 Python"]
fn responses_websocket_prewarm_then_generate() {
    check_answer(true);
}

#[test]
#[ignore = "需要支持增量续传的 Responses WebSocket 端点和安装 websockets 的 Python"]
fn responses_websocket_tool_continuation() {
    let (api, mut socket) = connect();
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let first = recorded_chat(&entries, "allowed_tools_turn0");
    let req = &first["request"];
    let mut items = vec![user(req["messages"][0]["content"].as_str().unwrap())];
    let bytes = weather_request(&api, req, &items, true, frame(&items, None, true));
    let reply = turn(&api, &mut socket, &bytes);
    let (id, name, args) = tool_call(OpenAiResponses, &reply);
    let (_, expected_name, expected_args) = tool_call(OpenAiChatCompletions, &first["response"]);
    assert_eq!(name, expected_name);
    assert_eq!(args, expected_args);

    // 只回送本轮工具结果。服务端需要凭上轮 response ID 找到产生此 call_id 的调用。
    let second = recorded_chat(&entries, "allowed_tools_turn1_assistant_null_content");
    let result = second["request"]["messages"][2]["content"]
        .as_str()
        .unwrap();
    let call = ToolCallId::try_new(Arc::<str>::from(id)).unwrap();
    items.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        call, result,
    )));
    let spec = &req["tools"][2]["function"];
    let format = OutputFormat::json_schema(
        schema_name(spec["name"].as_str().unwrap()),
        &spec["parameters"],
    );
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_store(false)
        .with_output_format(&format);
    let prev = reply["id"].as_str().unwrap();
    let request = SerializationRequest::from_items(&items, &cfg).with_mode(frame(
        &items[1..],
        Some(prev),
        true,
    ));
    let bytes = serialize_request(OpenAiResponses, &request).unwrap();
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["previous_response_id"], prev);
    assert_eq!(wire["input"].as_array().unwrap().len(), 1);
    assert_eq!(wire["input"][0]["type"], "function_call_output");
    assert_eq!(wire["input"][0]["call_id"], id);
    assert_eq!(wire["input"][0]["output"], result);
    let answer = turn(&api, &mut socket, &bytes);
    assert!(socket.wait().unwrap().success());
    check_weather_summary(
        &completed_text(OpenAiResponses, &answer).unwrap(),
        &spec["parameters"],
        &args,
    );
}
