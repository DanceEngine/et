//! 公开多模态样本和录制的 Chat 历史。逐项核对出站字段和响应语义。

use super::super::{
    Audio, CacheControl, ChatCompletionRequestOptions, File, Image, MediaUrl, PromptContent,
    make_user,
};
use super::{
    AnthropicMessages, ApiProtocol, Arc, Command, ConversationItem, Endpoint, InferenceConfig,
    OSS_RECORDED_CHAT_CASSETTES, OpenAiChatCompletions, OpenAiResponses, ResponsesRequestOptions,
    SerializationRequest, Value, completed_text, endpoint, json, max_tok, post, recorded_chat,
    serialize_request, user,
};

// 图片来自 messages.md 的视觉示例，音频来自 OpenAI Audio in Chat Completions。
const VISION_URL: &str = "https://platform.claude.com/docs/images/vision-example.jpg";
const AUDIO_URL: &str = "https://cdn.openai.com/API/docs/audio/alloy.wav";
const IMAGE_QUESTION: &str = "What is in the above image?";
pub(super) const PDF: &str = include_str!("hello_pdf.data");
pub(super) fn sample_question(name: &str) -> String {
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    recorded_chat(&samples, name)["request"]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

// 从原始文档取得真实媒体，下载进程不接收实测配置。响应不写磁盘。
fn asset(url: &str) -> String {
    let code = r#"
import base64, subprocess, sys
data = subprocess.check_output([
    'curl', '-q', '-fsSL', '--retry', '2', '--max-time', '30',
    '--max-filesize', '2000000', '--proto', '=https', sys.argv[1]
])
kind = sys.argv[1].rsplit('.', 1)[1]
assert data.startswith({'jpg': b'\xff\xd8\xff', 'wav': b'RIFF', 'ogg': b'OggS'}[kind])
assert kind != 'wav' or data[8:12] == b'WAVE'
sys.stdout.buffer.write(base64.b64encode(data))
"#;
    let output = Command::new("python")
        .args(["-I", "-B", "-c", code, url])
        .env_remove("AELITA_LIVE_API_KEY")
        .output()
        .unwrap();
    assert!(output.status.success(), "无法读取官方媒体示例 {url}");
    String::from_utf8(output.stdout).unwrap()
}

pub(super) fn vision_sample() -> String {
    asset(VISION_URL)
}

// 先按目标协议的真实公开入口生成请求。回读同一组字节，分别校验选项和最终结果。
pub(super) fn encode(
    api: &Endpoint,
    items: &[ConversationItem],
    config: &InferenceConfig<'_>,
) -> Vec<u8> {
    serialize_request(
        api.protocol,
        &SerializationRequest::from_items(items, config),
    )
    .unwrap()
}

pub(super) fn send(api: &Endpoint, bytes: &[u8]) -> Value {
    let reply: Value = serde_json::from_str(&post(api, bytes)).unwrap();
    assert!(reply["error"].is_null(), "请求返回错误对象");
    reply
}

pub(super) fn check_image(text: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        lower.contains("sun") && lower.contains("mountain") && lower.contains("bird"),
        "未同时识别示例中的太阳、山和飞鸟"
    );
}

fn image_input(protocol: ApiProtocol, url: bool) {
    let api = endpoint(protocol);
    let data = if url {
        VISION_URL.to_owned()
    } else {
        vision_sample()
    };
    let cache = (protocol != AnthropicMessages).then(CacheControl::ephemeral);
    let image = if url {
        Image::from_url(
            MediaUrl::try_new(Arc::<str>::from(data.as_str())).unwrap(),
            cache,
        )
    } else {
        Image::base64_jpeg(data.as_str(), cache)
    };
    let items = [make_user(vec![
        PromptContent::Image(image),
        PromptContent::text(IMAGE_QUESTION),
    ])];
    let config = InferenceConfig::new(&api.model, max_tok(2048)).with_stream(false);
    let bytes = encode(&api, &items, &config);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let image = &body["messages"][0]["content"][0];
    match protocol {
        AnthropicMessages => {
            let source = &image["source"];
            assert_eq!(image["type"], "image");
            if url {
                assert_eq!(source["url"], VISION_URL);
            } else {
                assert_eq!(source["media_type"], "image/jpeg");
                assert!(source["data"] == data);
            }
        }
        OpenAiChatCompletions | OpenAiResponses => {
            let content = if protocol == OpenAiResponses {
                &body["input"][0]["content"]
            } else {
                &body["messages"][0]["content"]
            };
            assert_eq!(
                content[0]["prompt_cache_breakpoint"],
                json!({"mode":"explicit"})
            );
            assert!(content[1].get("prompt_cache_breakpoint").is_none());
            let field = if protocol == OpenAiResponses {
                &body["input"][0]["content"][0]["image_url"]
            } else {
                &image["image_url"]["url"]
            };
            let value = field.as_str().unwrap();
            if url {
                assert_eq!(value, VISION_URL);
            } else {
                assert!(value.strip_prefix("data:image/jpeg;base64,") == Some(data.as_str()));
            }
        }
    }
    check_image(&completed_text(protocol, &send(&api, &bytes)).unwrap());
}

fn document(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    // 共用配置中的 original 只适用于图片。文件和同轮问题仍须完整到达模型。
    let items = [make_user(vec![
        PromptContent::text("what is in this file?"),
        PromptContent::File(
            File::new()
                .with_file_data(PDF, "hello.pdf")
                .with_detail("original"),
        ),
    ])];
    let bytes = encode(
        &api,
        &items,
        &InferenceConfig::new(&api.model, max_tok(2048)).with_stream(false),
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let part = &body["messages"][0]["content"][1];
    match protocol {
        OpenAiChatCompletions => assert!(part["file"]["file_data"] == PDF),
        OpenAiResponses => {
            let content = &body["input"][0]["content"];
            assert_eq!(content[0]["text"], "what is in this file?");
            assert!(content[1]["file_data"] == PDF);
            assert_eq!(content[1]["filename"], "hello.pdf");
            assert!(content[1].get("detail").is_none());
        }
        AnthropicMessages => {
            assert_eq!(part["source"]["media_type"], "application/pdf");
            assert!(
                part["source"]["data"].as_str() == PDF.strip_prefix("data:application/pdf;base64,")
            );
        }
    }
    let text = completed_text(protocol, &send(&api, &bytes)).unwrap();
    assert!(
        text.to_ascii_lowercase().contains("hello aelita"),
        "未读出 PDF 正文"
    );
}

// Wikimedia Commons 的 Ogg 样本不是 Chat 支持的 WAV/MP3。混合输入仍应保留同轮正文。
fn unsupported_audio_with_text() {
    let api = endpoint(OpenAiChatCompletions);
    let prompt = sample_question("prompt_cache_implicit_system_breakpoint_write");
    let ogg = asset("https://upload.wikimedia.org/wikipedia/commons/c/c8/Example.ogg");
    let audio = PromptContent::Audio(Audio::new(ogg, "ogg"));
    let items = [
        make_user(vec![audio.clone()]),
        make_user(vec![audio, PromptContent::text(prompt.as_str())]),
    ];
    let cfg = InferenceConfig::new(&api.model, max_tok(512)).with_stream(false);
    let bytes = encode(&api, &items, &cfg);
    let control = encode(&api, &[user(&prompt)], &cfg);
    assert!(bytes == control, "不适用的音频改变了 Chat 文本请求");
    let answer = send(&api, &bytes);
    assert_eq!(completed_text(api.protocol, &answer).unwrap().trim(), "OK");
}

fn audio_input() {
    let api = endpoint(OpenAiChatCompletions);
    let wav = asset(AUDIO_URL);
    let items = [make_user(vec![
        PromptContent::text("What is in this recording?"),
        PromptContent::Audio(Audio::new(wav.as_str(), "wav")),
    ])];
    let bytes = encode(
        &api,
        &items,
        &InferenceConfig::new(&api.model, max_tok(1024)).with_stream(false),
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let audio = &body["messages"][0]["content"][1]["input_audio"];
    assert_eq!(audio["format"], "wav");
    assert!(audio["data"] == wav);
    let text = completed_text(api.protocol, &send(&api, &bytes))
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        text.contains("sun") && text.contains("east") && text.contains("west"),
        "未识别日出东方、日落西方的语音内容"
    );
}

fn audio_output() {
    let api = endpoint(OpenAiChatCompletions);
    let prompt = sample_question("prompt_cache_implicit_system_breakpoint_write");
    let mut items = vec![user(&prompt)];
    let options: ChatCompletionRequestOptions = serde_json::from_value(json!({
        "modalities":["text","audio"],"audio":{"voice":"alloy","format":"wav"}
    }))
    .unwrap();
    let cfg = InferenceConfig::new(&api.model, max_tok(1024)).with_stream(false);
    let bytes = encode(&api, &items, &cfg.with_openai_chat_completions(&options));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["modalities"], json!(["text", "audio"]));
    assert_eq!(body["audio"], json!({"voice":"alloy","format":"wav"}));
    let answer = send(&api, &bytes);
    let audio = &answer["choices"][0]["message"]["audio"];
    assert!(
        audio["data"]
            .as_str()
            .is_some_and(|d| d.starts_with("UklGR") && d.len() > 60),
        "未取得 WAV 数据"
    );
    assert_eq!(audio["transcript"].as_str().unwrap().trim(), "OK");
    let id = audio["id"].as_str().unwrap();
    assert!(!id.is_empty());
    let assistant = super::super::AssistantItem::new(
        super::ResponseId::now_v7(),
        super::now(),
        api.model.clone(),
        super::ReasoningEffort::None,
        Vec::new(),
    )
    .with_audio(super::super::AudioReference { id: id.to_owned() });
    items.push(ConversationItem::Assistant(assistant));
    items.push(user(&prompt));
    let bytes = encode(&api, &items, &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["messages"][1]["audio"]["id"], id);
    assert_eq!(
        completed_text(api.protocol, &send(&api, &bytes))
            .unwrap()
            .trim(),
        "OK"
    );
}

// 不声明工具时，显式关闭调用和并行的两个原生字段仍应发出。
fn disabled_tools() {
    let api = endpoint(OpenAiChatCompletions);
    let sample = sample_question("prompt_cache_implicit_system_breakpoint_write");
    let options =
        serde_json::from_value(json!({"tool_choice":"none","parallel_tool_calls":false})).unwrap();
    let config = InferenceConfig::new(&api.model, max_tok(512))
        .with_stream(false)
        .with_openai_chat_completions(&options);
    let bytes = encode(&api, &[user(&sample)], &config);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["tool_choice"], "none");
    assert_eq!(body["parallel_tool_calls"], false);
    assert!(body.get("tools").is_none());
    let reply = send(&api, &bytes);
    let choice = &reply["choices"][0];
    assert_eq!(choice["finish_reason"], "stop");
    assert!(choice["message"]["tool_calls"].is_null());
    assert_eq!(completed_text(api.protocol, &reply).unwrap().trim(), "OK");
}

fn choices() {
    let api = endpoint(OpenAiChatCompletions);
    let items = [user(&sample_question(
        "prompt_cache_implicit_system_breakpoint_write",
    ))];
    let options = ChatCompletionRequestOptions {
        n: Some(2),
        ..Default::default()
    };
    let bytes = encode(
        &api,
        &items,
        &InferenceConfig::new(&api.model, max_tok(512))
            .with_stream(false)
            .with_openai_chat_completions(&options),
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["n"], 2);
    let reply = send(&api, &bytes);
    let choices = reply["choices"].as_array().unwrap();
    assert_eq!(choices.len(), 2);
    for index in 0..2 {
        let choice = choices.iter().find(|v| v["index"] == index).unwrap();
        assert_eq!(choice["finish_reason"], "stop");
        assert_eq!(choice["message"]["content"].as_str().unwrap().trim(), "OK");
    }
}

// 录制的非流式拒绝和分片拒绝均经原生历史回传，不通过诱导模型产生敏感请求来测试。
fn refusal_history(stream: bool) {
    let api = endpoint(OpenAiChatCompletions);
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let refusal = if stream {
        let chunks = recorded_chat(&samples, "refusal_stream")["chunks"]
            .as_array()
            .unwrap();
        chunks
            .iter()
            .filter_map(|ch| ch["choices"][0]["delta"]["refusal"].as_str())
            .collect::<String>()
    } else {
        recorded_chat(&samples, "refusal_unary")["response"]["choices"][0]["message"]["refusal"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(!refusal.is_empty());
    let prompt = sample_question("prompt_cache_implicit_system_breakpoint_write");
    let options: ChatCompletionRequestOptions = serde_json::from_value(json!({"messages":[
        {"role":"assistant","content":null,"refusal":refusal},
        {"role":"user","content":prompt}
    ]}))
    .unwrap();
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_stream(stream)
        .with_openai_chat_completions(&options);
    let bytes = encode(&api, &[], &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["messages"][0]["refusal"], refusal);
    assert!(body["messages"][0]["content"].is_null());
    let raw = post(&api, &bytes);
    let text = if stream {
        super::streamed_text(api.protocol, &raw, false)
    } else {
        completed_text(api.protocol, &serde_json::from_str(&raw).unwrap()).unwrap()
    };
    assert_eq!(text.trim(), "OK");
}

// OpenAI Function calling 指南的 timestamp 示例。Chat 的语法嵌套在 grammar 中，
// Responses 把语法字段直接放在 format 中。两者都必须返回原始字符串。
fn timestamp_tool(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let question = "Use the timestamp tool to save a timestamp for August 7th 2025 at 10AM.";
    let definition = r"^(January|February|March|April|May|June|July|August|September|October|November|December) \d{1,2}(st|nd|rd|th)? \d{4} at (0?[1-9]|1[0-2])(AM|PM)$";
    let description = "Saves a timestamp in date and time format.";
    let cfg = InferenceConfig::new(&api.model, max_tok(1024)).with_stream(false);
    let items = [user(question)];
    let (tool, choice) = match protocol {
        OpenAiChatCompletions => (
            json!({"type":"custom","custom":{"name":"timestamp","description":description,
                "format":{"type":"grammar","grammar":{"syntax":"regex","definition":definition}}}}),
            json!({"type":"custom","custom":{"name":"timestamp"}}),
        ),
        OpenAiResponses => (
            json!({"type":"custom","name":"timestamp","description":description,
                "format":{"type":"grammar","syntax":"regex","definition":definition}}),
            json!({"type":"custom","name":"timestamp"}),
        ),
        AnthropicMessages => panic!("此用例只适用于 Chat 和 Responses"),
    };
    let options = json!({"tools":[tool],"tool_choice":choice});
    let bytes = match protocol {
        OpenAiChatCompletions => {
            let opts = serde_json::from_value(options).unwrap();
            encode(&api, &items, &cfg.with_openai_chat_completions(&opts))
        }
        OpenAiResponses => {
            let opts = serde_json::from_value(options).unwrap();
            encode(&api, &items, &cfg.with_openai_responses(&opts))
        }
        AnthropicMessages => panic!("此用例只适用于 Chat 和 Responses"),
    };
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(request["tools"], json!([tool]));
    assert_eq!(request["tool_choice"], choice);
    let reply = send(&api, &bytes);
    let call = match protocol {
        OpenAiChatCompletions => {
            let choice = &reply["choices"][0];
            assert_eq!(choice["finish_reason"], "tool_calls");
            let call = &choice["message"]["tool_calls"][0];
            assert_eq!(call["type"], "custom");
            assert!(call["id"].as_str().is_some_and(|id| !id.is_empty()));
            &call["custom"]
        }
        OpenAiResponses => {
            assert_eq!(reply["status"], "completed");
            let call = reply["output"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["type"] == "custom_tool_call")
                .expect("未返回自定义工具调用");
            assert!(call["call_id"].as_str().is_some_and(|id| !id.is_empty()));
            call
        }
        AnthropicMessages => panic!("此用例只适用于 Chat 和 Responses"),
    };
    assert_eq!(call["name"], "timestamp");
    let day = call["input"]
        .as_str()
        .unwrap()
        .strip_prefix("August ")
        .and_then(|s| s.strip_suffix(" 2025 at 10AM"))
        .expect("日期或时间不符合示例");
    assert!(["7th", "7", "07th", "07"].contains(&day));
}

// 同一份真实录制在两个接口的结果层级不同。只检查分类和分数，不记录被审核的正文。
fn moderation(protocol: ApiProtocol, sample_name: &str) {
    let api = endpoint(protocol);
    let recordings: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&recordings, sample_name);
    let request = &sample["request"];
    let stream = request["stream"].as_bool().unwrap();
    let items = [user(request["messages"][0]["content"].as_str().unwrap())];
    let cfg = InferenceConfig::new(&api.model, max_tok(1024)).with_stream(stream);
    let chat = ChatCompletionRequestOptions {
        moderation: Some(serde_json::from_value(request["moderation"].clone()).unwrap()),
        stream_options: serde_json::from_value(request["stream_options"].clone()).unwrap(),
        ..Default::default()
    };
    let responses = ResponsesRequestOptions {
        moderation: Some(serde_json::from_value(request["moderation"].clone()).unwrap()),
        ..Default::default()
    };
    let bytes = encode(
        &api,
        &items,
        &cfg.with_openai_chat_completions(&chat)
            .with_openai_responses(&responses),
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["moderation"], request["moderation"]);
    assert_eq!(body["stream_options"], request["stream_options"]);
    let raw = post(&api, &bytes);
    let (actual, expected) = if stream {
        let text = super::streamed_text(protocol, &raw, true);
        assert!(text.to_ascii_lowercase().contains("paris"));
        let events: Vec<Value> = raw
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let receipts: Vec<_> = events
            .iter()
            .filter_map(|e| e.get("moderation"))
            .filter(|v| !v.is_null())
            .collect();
        assert_eq!(receipts.len(), 1, "审核回执缺失或重复");
        (
            receipts[0].clone(),
            &sample["chunks"].as_array().unwrap().last().unwrap()["moderation"],
        )
    } else {
        let mut reply: Value = serde_json::from_str(&raw).unwrap();
        assert!(reply["error"].is_null());
        let expected = &sample["response"]["moderation"];
        if expected["input"]["results"][0]["flagged"] == false {
            assert!(
                completed_text(protocol, &reply)
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("paris")
            );
        }
        (reply["moderation"].take(), expected)
    };
    for side in ["input", "output"] {
        let field = &actual[side];
        assert_eq!(
            field["model"], request["moderation"]["model"],
            "缺少 {side} 审核模型回执"
        );
        let result = match protocol {
            OpenAiChatCompletions => {
                assert_eq!(field["type"], "moderation_results");
                assert_eq!(field["results"].as_array().unwrap().len(), 1);
                &field["results"][0]
            }
            OpenAiResponses => {
                assert_eq!(field["type"], "moderation_result");
                field
            }
            AnthropicMessages => panic!("此用例只适用于 Chat 和 Responses"),
        };
        let flagged = expected[side]["results"][0]["flagged"].as_bool().unwrap();
        assert_eq!(result["flagged"], flagged);
        let categories = result["categories"].as_object().unwrap();
        assert!(!categories.is_empty());
        assert_eq!(categories.values().any(|v| v == true), flagged);
        for category in categories.keys() {
            let score = result["category_scores"][category].as_f64().unwrap();
            assert!((0.0..=1.0).contains(&score));
        }
    }
}

live_cases! {
    chat_explicitly_disabled_tools => disabled_tools(),
    chat_timestamp_grammar => timestamp_tool(OpenAiChatCompletions),
    responses_timestamp_grammar => timestamp_tool(OpenAiResponses),
    chat_moderation_clean => moderation(OpenAiChatCompletions,"moderation_unary_clean"),
    chat_moderation_block => moderation(OpenAiChatCompletions,"moderation_unary_block_policy_flagged"),
    chat_moderation_stream => moderation(OpenAiChatCompletions,"moderation_stream"),
    responses_moderation_clean => moderation(OpenAiResponses,"moderation_unary_clean"),
    responses_moderation_block => moderation(OpenAiResponses,"moderation_unary_block_policy_flagged"),
    chat_image_bytes => image_input(OpenAiChatCompletions,false),
    responses_image_bytes => image_input(OpenAiResponses,false),
    messages_image_bytes => image_input(AnthropicMessages,false),
    chat_image_url => image_input(OpenAiChatCompletions,true),
    responses_image_url => image_input(OpenAiResponses,true),
    messages_image_url => image_input(AnthropicMessages,true),
    chat_pdf => document(OpenAiChatCompletions),
    responses_pdf => document(OpenAiResponses),
    messages_pdf => document(AnthropicMessages),
    chat_unsupported_audio_preserves_text => unsupported_audio_with_text(),
    chat_audio_input => audio_input(),
    chat_audio_output_and_history => audio_output(),
    chat_two_choices => choices(),
    chat_refusal_history => refusal_history(false),
    chat_streamed_refusal_history => refusal_history(true),
}
