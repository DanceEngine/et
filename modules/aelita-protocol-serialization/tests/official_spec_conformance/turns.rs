//! 两轮并行调用及跨协议历史回放。只对本轮真正收到的调用 ID 附加对应城市的官方样本回执。

use super::super::{
    CacheControl, File, Image, MessagesContentBlock, OutputItem, ResponsesOutputHistory,
    ToolExecOutput,
};
use super::capabilities::{PDF, check_image, encode, send, vision_sample};
use super::endpoint;
use super::{
    AnthropicMessages, ApiProtocol, Arc, AssistantItem, ContentBlock, ConversationItem, Endpoint,
    InferenceConfig, OSS_RECORDED_CHAT_CASSETTES, OpenAiChatCompletions, OpenAiResponses,
    ReasoningEffort, ResponseId, ToolCallId, ToolChoice, ToolDefinition, ToolInput, ToolName,
    ToolResultItem, ToolUse, ToolsConfig, Value, completed_text, max_tok, now, recorded_chat, user,
};

// 两组问题取自 Anthropic Parallel tool use。伦敦回执来自 Extended thinking with tool use 的天气示例。
const QUESTIONS: [&str; 2] = [
    "What is the weather in San Francisco and New York?",
    "Check the weather in Paris and London simultaneously.",
];
const CITIES: [[&str; 2]; 2] = [["San Francisco", "New York"], ["Paris", "London"]];

struct Receipt {
    id: ToolCallId,
    args: Value,
    text: String,
}

pub(super) fn native_turn(
    api: &Endpoint,
    reply: &Value,
    blocks: Vec<ContentBlock>,
) -> ConversationItem {
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        now(),
        api.model.clone(),
        ReasoningEffort::None,
        blocks,
    );
    match api.protocol {
        OpenAiChatCompletions => ConversationItem::Assistant(assistant),
        AnthropicMessages => {
            let native: Vec<MessagesContentBlock> =
                serde_json::from_value(reply["content"].clone()).unwrap();
            ConversationItem::Assistant(assistant.with_messages_content(native))
        }
        OpenAiResponses => {
            let native: Vec<OutputItem> = serde_json::from_value(reply["output"].clone()).unwrap();
            ConversationItem::ResponsesOutput(ResponsesOutputHistory::new(
                Arc::from(native),
                vec![ConversationItem::Assistant(assistant)],
            ))
        }
    }
}

fn calls(protocol: ApiProtocol, reply: &Value) -> Vec<(&str, Value)> {
    let (list, kind) = match protocol {
        OpenAiChatCompletions => {
            let choice = &reply["choices"][0];
            assert_eq!(choice["finish_reason"], "tool_calls");
            (&choice["message"]["tool_calls"], "function")
        }
        OpenAiResponses => {
            assert_eq!(reply["status"], "completed");
            (&reply["output"], "function_call")
        }
        AnthropicMessages => {
            assert_eq!(reply["stop_reason"], "tool_use");
            (&reply["content"], "tool_use")
        }
    };
    list.as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == kind)
        .map(|c| {
            let (id, f) = match protocol {
                OpenAiChatCompletions => (&c["id"], &c["function"]),
                OpenAiResponses => (&c["call_id"], c),
                AnthropicMessages => (&c["id"], c),
            };
            assert_eq!(f["name"], "get_weather");
            let args = if protocol == AnthropicMessages {
                f["input"].clone()
            } else {
                serde_json::from_str(f["arguments"].as_str().unwrap()).unwrap()
            };
            (id.as_str().unwrap(), args)
        })
        .collect()
}

// 按目标协议展开历史，检查发送的每个调用和回执配对，没有串号、重复或遗漏。
fn check_pairs(protocol: ApiProtocol, body: &Value, receipts: &[Receipt]) {
    let mut calls = Vec::new();
    let mut results = Vec::new();
    match protocol {
        OpenAiChatCompletions => {
            for m in body["messages"].as_array().unwrap() {
                if m["role"] == "tool" {
                    let content = &m["content"];
                    let text = if content.is_string() {
                        content
                    } else {
                        &content[0]["text"]
                    };
                    results.push((&m["tool_call_id"], text));
                }
                calls.extend(
                    m["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|t| (&t["id"], &t["function"])),
                );
            }
        }
        OpenAiResponses => {
            for item in body["input"].as_array().unwrap() {
                if item["type"] == "function_call" {
                    calls.push((&item["call_id"], item));
                }
                if item["type"] == "function_call_output" {
                    let output = &item["output"];
                    results.push((
                        &item["call_id"],
                        if output.is_string() {
                            output
                        } else {
                            &output[0]["text"]
                        },
                    ));
                }
            }
        }
        AnthropicMessages => {
            for m in body["messages"].as_array().unwrap() {
                for b in m["content"].as_array().into_iter().flatten() {
                    if b["type"] == "tool_use" {
                        calls.push((&b["id"], b));
                    }
                    if b["type"] == "tool_result" {
                        results.push((&b["tool_use_id"], &b["content"][0]["text"]));
                    }
                }
            }
        }
    }
    assert_eq!(calls.len(), receipts.len());
    assert_eq!(results.len(), receipts.len());
    for (((call_id, call), (result_id, text)), receipt) in calls.iter().zip(results).zip(receipts) {
        assert_eq!(call_id.as_str().unwrap(), receipt.id.as_str());
        assert_eq!(result_id.as_str().unwrap(), receipt.id.as_str());
        assert_eq!(call["name"], "get_weather");
        let args = if protocol == AnthropicMessages {
            call["input"].clone()
        } else {
            serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap()
        };
        assert_eq!(args, receipt.args);
        assert_eq!(*text, receipt.text);
    }
}

fn parallel(source: ApiProtocol, target: ApiProtocol) {
    let first_api = endpoint(source);
    let next_api = endpoint(target);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let func = &recorded_chat(&entries, "allowed_tools_turn0")["request"]["tools"][0]["function"];
    let name = ToolName::try_new(Arc::<str>::from(func["name"].as_str().unwrap())).unwrap();
    let tools = [
        ToolDefinition::new(&name, func["description"].as_str(), &func["parameters"])
            .with_strict(true),
    ];
    let paris = recorded_chat(&entries, "allowed_tools_turn1_assistant_null_content");
    let expected = [
        [
            "San Francisco: 68°F, partly cloudy",
            "New York: 45°F, clear skies",
        ],
        [
            paris["request"]["messages"][2]["content"].as_str().unwrap(),
            r#"{"temperature":62,"condition":"Cloudy"}"#,
        ],
    ];
    let validator = jsonschema::validator_for(&func["parameters"]).unwrap();
    let mut items = Vec::new();
    let mut receipts: Vec<Receipt> = Vec::new();
    for round in 0..2 {
        let api = if round == 0 { &first_api } else { &next_api };
        items.push(user(QUESTIONS[round]));
        // Messages 双轮只设置并行开关，跨协议轮次保留显式 auto。
        let choice = (source != AnthropicMessages || target != source).then_some(&ToolChoice::Auto);
        let cfg = InferenceConfig::new(&api.model, max_tok(2048))
            .with_stream(false)
            .with_store(false)
            .with_tools(ToolsConfig::try_new(Some(&tools), &[], choice, Some(true)).unwrap());
        let bytes = encode(api, &items, &cfg);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if api.protocol == AnthropicMessages {
            assert_eq!(body["tool_choice"]["type"], "auto");
            assert_eq!(body["tool_choice"]["disable_parallel_tool_use"], false);
        } else {
            assert_eq!(body["parallel_tool_calls"], true);
        }
        check_pairs(api.protocol, &body, &receipts);
        let first = send(api, &bytes);
        let calls = calls(api.protocol, &first);
        assert_eq!(calls.len(), 2, "未返回两个并行调用");
        let mut seen = [false; 2];
        let mut blocks = Vec::new();
        for (id, args) in calls {
            assert!(!id.is_empty() && !receipts.iter().any(|r| r.id.as_str() == id));
            assert!(validator.is_valid(&args));
            let city = args["city"].as_str().unwrap();
            let index = CITIES[round]
                .iter()
                .position(|s| city.starts_with(s))
                .expect("调用的城市与问题不符");
            assert!(!seen[index], "重复查询同一城市");
            seen[index] = true;
            let id = ToolCallId::try_new(Arc::<str>::from(id)).unwrap();
            blocks.push(ContentBlock::ToolUse(ToolUse::new(
                id.clone(),
                name.clone(),
                ToolInput::new(args.clone()),
            )));
            receipts.push(Receipt {
                id,
                args,
                text: expected[round][index].to_owned(),
            });
        }
        items.push(native_turn(api, &first, blocks));
        for result in &receipts[round * 2..] {
            items.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
                result.id.clone(),
                result.text.as_str(),
            )));
        }
        let config = InferenceConfig::new(&next_api.model, max_tok(2048))
            .with_stream(false)
            .with_store(false);
        let bytes = encode(&next_api, &items, &config);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        check_pairs(target, &body, &receipts);
        let answer = send(&next_api, &bytes);
        let text = completed_text(target, &answer).expect("接收工具结果后未完成回答");
        // 每座城市单独核验，调换两地温度的回答不能通过。
        let lower = text.to_lowercase();
        let cities = CITIES[round];
        let positions = cities.map(|city| text.find(city).expect("回答缺少城市"));
        let temperatures = [["68", "20"], ["45", "7"], ["22", "72"], ["62", "17"]];
        for index in 0..2 {
            let start = positions[index];
            let other = positions[1 - index];
            let end = if other > start { other } else { text.len() };
            let passage = &text[start..end];
            let expected = temperatures[round * 2 + index];
            assert!(
                passage
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|n| expected.contains(&n)),
                "{} 的气温与回执不符",
                cities[index]
            );
        }
        if round == 1 {
            assert!(
                lower.contains("cloud") && lower.contains("sun"),
                "晴天和多云条件未返回"
            );
        }
        items.push(native_turn(
            &next_api,
            &answer,
            vec![ContentBlock::text(text, None)],
        ));
    }
}

// 文字与附件回执使用同一个首轮过程，各自取本次请求产生的调用 ID。
fn weather_history(api: &Endpoint, request: &Value) -> (Vec<ConversationItem>, ToolCallId, Value) {
    let mut items = vec![user(request["messages"][0]["content"].as_str().unwrap())];
    let bytes = super::weather_request(
        api,
        request,
        &items,
        false,
        super::super::RequestMode::Standard,
    );
    let first = send(api, &bytes);
    let (id, name, args) = super::tool_call(api.protocol, &first);
    assert_eq!(name, "get_weather");
    super::check_weather_city(&args["city"], &Value::from("Paris"));
    let id = ToolCallId::try_new(Arc::<str>::from(id)).unwrap();
    let call = ToolUse::new(
        id.clone(),
        ToolName::try_new(Arc::<str>::from(name)).unwrap(),
        ToolInput::new(args.clone()),
    );
    items.push(native_turn(api, &first, vec![ContentBlock::ToolUse(call)]));
    (items, id, args)
}

// 把本次真实调用的文本回执与媒体一起送回，检查协议规定的媒体位置以及实际识别结果。
fn media(protocol: ApiProtocol, pdf: bool) {
    let api = endpoint(protocol);
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let request = &recorded_chat(&samples, "allowed_tools_turn0")["request"];
    let (mut items, id, args) = weather_history(&api, request);
    let second = recorded_chat(&samples, "allowed_tools_turn1_assistant_null_content");
    let result = second["request"]["messages"][2]["content"]
        .as_str()
        .unwrap();
    let (attachment, question) = if pdf {
        (
            ToolExecOutput::File(
                File::new()
                    .with_file_data(PDF, "hello.pdf")
                    .with_detail("original"),
            ),
            "what is in this file?",
        )
    } else {
        (
            ToolExecOutput::Image(Image::base64_jpeg(vision_sample(), None)),
            "What is in the above image?",
        )
    };
    // 工具文本自身的断点与整条回执末尾的断点应分别落在文本和实际发送的附件上。
    let mark = protocol != AnthropicMessages;
    let mut receipt = ToolResultItem::with_outputs(
        id.clone(),
        vec![
            ToolExecOutput::text(result, mark.then(CacheControl::ephemeral)),
            attachment,
        ],
        false,
    );
    if mark {
        receipt = receipt.with_cache_control(CacheControl::ephemeral());
    }
    items.push(ConversationItem::ToolResult(receipt));
    items.push(user(question));
    let cfg = InferenceConfig::new(&api.model, max_tok(2048))
        .with_stream(false)
        .with_store(false);
    let bytes = encode(&api, &items, &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    check_pairs(
        protocol,
        &body,
        &[Receipt {
            id,
            args,
            text: result.to_owned(),
        }],
    );
    let messages = &body["messages"];
    match protocol {
        OpenAiChatCompletions => {
            assert_eq!(messages[2]["role"], "tool");
            assert_eq!(messages[3]["role"], "user");
            for index in [2, 3] {
                assert_eq!(
                    messages[index]["content"][0]["prompt_cache_breakpoint"]["mode"],
                    "explicit"
                );
            }
            assert!(
                messages[4]["content"][0]
                    .get("prompt_cache_breakpoint")
                    .is_none()
            );
            if pdf {
                assert!(messages[3]["content"][0]["file"]["file_data"] == PDF);
                assert_eq!(messages[3]["content"][0]["file"]["filename"], "hello.pdf");
            }
            assert_eq!(
                messages[3]["content"][0]["type"],
                if pdf { "file" } else { "image_url" }
            );
        }
        OpenAiResponses => {
            let output = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["type"] == "function_call_output")
                .unwrap();
            assert_eq!(output["output"].as_array().unwrap().len(), 2);
            for index in [0, 1] {
                assert_eq!(
                    output["output"][index]["prompt_cache_breakpoint"]["mode"],
                    "explicit"
                );
            }
            if pdf {
                assert!(output["output"][1]["file_data"] == PDF);
                assert_eq!(output["output"][1]["filename"], "hello.pdf");
                assert!(output["output"][1].get("detail").is_none());
            }
            assert_eq!(
                output["output"][1]["type"],
                if pdf { "input_file" } else { "input_image" }
            );
        }
        AnthropicMessages => {
            if pdf {
                let doc = &messages[2]["content"][0]["content"][1];
                assert_eq!(doc["title"], "hello.pdf");
                assert_eq!(doc["source"]["type"], "base64");
                assert_eq!(doc["source"]["media_type"], "application/pdf");
                assert!(
                    doc["source"]["data"].as_str()
                        == PDF.strip_prefix("data:application/pdf;base64,")
                );
            }
            assert_eq!(
                messages[2]["content"][0]["content"][1]["type"],
                if pdf { "document" } else { "image" }
            );
            assert_eq!(messages[2]["content"][1]["text"], question);
        }
    }
    let reply = send(&api, &bytes);
    let text = completed_text(protocol, &reply).unwrap();
    if pdf {
        assert!(
            text.to_ascii_lowercase().contains("hello aelita"),
            "未读取工具回传的 PDF 内容"
        );
    } else {
        check_image(&text);
    }
}

// 两种文本编码分别通过用户附件和真实工具回执发送，回答中的原文只来自对应附件。
fn text_documents() {
    use super::super::{PromptContent, make_user};

    let api = endpoint(AnthropicMessages);
    let cfg = InferenceConfig::new(&api.model, max_tok(1024)).with_stream(false);
    let question = "what is in this file?";
    // 原始流记录与 data URL 都来自文档示例，不能因相同前缀误丢原文。
    let note = "data:text/plain;charset=UTF-8;base64,QSBicmllZiBub3Rl";
    let [note_read, stream_read] =
        [(note, "A brief note"), ("data: [DONE]", "data: [DONE]")].map(|(data, expected)| {
            let file = File::new().with_file_data(data, "note.txt");
            let items = [make_user(vec![
                PromptContent::File(file),
                PromptContent::text(question),
            ])];
            let bytes = encode(&api, &items, &cfg);
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let source = &body["messages"][0]["content"][0]["source"];
            assert_eq!(source["type"], "text");
            assert_eq!(source["data"], expected);
            let text = completed_text(AnthropicMessages, &send(&api, &bytes)).unwrap();
            text.to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase())
        });

    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let request = &recorded_chat(&samples, "allowed_tools_turn0")["request"];
    let (mut items, id, _) = weather_history(&api, request);
    let file = File::new().with_file_data("data:text/plain,Hello%20Aelita", "hello.txt");
    let result = ToolResultItem::with_outputs(id.clone(), vec![ToolExecOutput::File(file)], false);
    items.push(ConversationItem::ToolResult(result));
    items.push(user(question));
    let bytes = encode(&api, &items, &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let content = &body["messages"][2]["content"];
    assert_eq!(content[0]["tool_use_id"], id.as_str());
    assert_eq!(content[0]["content"][0]["source"]["data"], "Hello Aelita");
    assert_eq!(content[1]["text"], question);
    let text = completed_text(AnthropicMessages, &send(&api, &bytes)).unwrap();
    // 分别检查三份独立的回包，避免一次未复述原文就跳过后续真实调用。
    let result_read = text.to_ascii_lowercase().contains("hello aelita");
    assert!(
        note_read && stream_read && result_read,
        "实际读出原文的结果为 编码文档={note_read}、普通文本={stream_read}、工具回执={result_read}"
    );
}

// 先取得实际助手回答，再给它单独加断点。新问题仍须保持独立且不带标记。
fn marked_assistant(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let first = recorded_chat(&samples, "prompt_cache_implicit_system_breakpoint_write");
    let second = recorded_chat(&samples, "moderation_unary_clean");
    let mut items = vec![user(
        first["request"]["messages"][1]["content"].as_str().unwrap(),
    )];
    let config = InferenceConfig::new(&api.model, max_tok(512))
        .with_stream(false)
        .with_store(false);
    let reply = send(&api, &encode(&api, &items, &config));
    let answer = completed_text(protocol, &reply).unwrap();
    assert_eq!(
        answer.trim(),
        first["response"]["choices"][0]["message"]["content"]
    );
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        now(),
        api.model.clone(),
        ReasoningEffort::None,
        vec![ContentBlock::text(
            answer.as_str(),
            Some(CacheControl::ephemeral()),
        )],
    );
    items.push(ConversationItem::Assistant(assistant));
    let question = &second["request"]["messages"][0]["content"];
    items.push(user(question.as_str().unwrap()));
    let bytes = encode(&api, &items, &config);
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    let (messages, kind) = match protocol {
        OpenAiChatCompletions => (&wire["messages"], "text"),
        OpenAiResponses => (&wire["input"], "input_text"),
        AnthropicMessages => panic!("该用例检查 OpenAI 内容断点"),
    };
    assert_eq!(messages.as_array().unwrap().len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"],
        super::json!([{
            "type":kind,"text":answer,"prompt_cache_breakpoint":{"mode":"explicit"}
        }])
    );
    assert_eq!(
        messages[2]["content"],
        super::json!([{"type":kind,"text":question}])
    );
    assert!(
        messages[0]["content"][0]
            .get("prompt_cache_breakpoint")
            .is_none()
    );
    let reply = send(&api, &bytes);
    let expected = second["response"]["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    assert!(
        completed_text(protocol, &reply)
            .unwrap()
            .contains(expected.trim_end_matches('.'))
    );
}

// 纯文字回执需要切换到数组才能写入断点。核对真实调用 ID 后再校验模型复述的城市、气温与天气。
fn marked_text_receipt(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let request = &recorded_chat(&samples, "allowed_tools_turn0")["request"];
    let (mut items, call_id, args) = weather_history(&api, request);
    let next = recorded_chat(&samples, "allowed_tools_turn1_assistant_null_content");
    let result = next["request"]["messages"][2]["content"].as_str().unwrap();
    items.push(ConversationItem::ToolResult(
        ToolResultItem::ok_text(call_id.clone(), result)
            .with_cache_control(CacheControl::ephemeral()),
    ));
    let schema = &request["tools"][2]["function"];
    let format = super::OutputFormat::json_schema(
        super::schema_name(schema["name"].as_str().unwrap()),
        &schema["parameters"],
    );
    let config = InferenceConfig::new(&api.model, max_tok(2048))
        .with_store(false)
        .with_stream(false)
        .with_output_format(&format);
    let bytes = encode(&api, &items, &config);
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    let id = call_id.as_str();
    let (output, kind) = match protocol {
        OpenAiChatCompletions => {
            let entry = &wire["messages"][2];
            assert_eq!(entry["tool_call_id"], id);
            assert_eq!(entry["role"], "tool");
            (&entry["content"], "text")
        }
        OpenAiResponses => {
            let entry = wire["input"].as_array().unwrap().last().unwrap();
            assert_eq!(entry["call_id"], id);
            assert_eq!(entry["type"], "function_call_output");
            (&entry["output"], "input_text")
        }
        AnthropicMessages => panic!("该用例检查 OpenAI 工具回执断点"),
    };
    assert_eq!(
        output,
        &super::json!([{
            "type":kind,"text":result,"prompt_cache_breakpoint":{"mode":"explicit"}
        }])
    );
    let answer = send(&api, &bytes);
    super::check_weather_summary(
        &completed_text(protocol, &answer).unwrap(),
        &schema["parameters"],
        &args,
    );
}

live_cases! {
    chat_marked_assistant => marked_assistant(OpenAiChatCompletions),
    responses_marked_assistant => marked_assistant(OpenAiResponses),
    chat_marked_text_receipt => marked_text_receipt(OpenAiChatCompletions),
    responses_marked_text_receipt => marked_text_receipt(OpenAiResponses),
    chat_parallel => parallel(OpenAiChatCompletions,OpenAiChatCompletions),
    responses_parallel => parallel(OpenAiResponses,OpenAiResponses),
    messages_parallel => parallel(AnthropicMessages,AnthropicMessages),
    chat_to_responses => parallel(OpenAiChatCompletions,OpenAiResponses),
    chat_to_messages => parallel(OpenAiChatCompletions,AnthropicMessages),
    responses_to_chat => parallel(OpenAiResponses,OpenAiChatCompletions),
    responses_to_messages => parallel(OpenAiResponses,AnthropicMessages),
    messages_to_chat => parallel(AnthropicMessages,OpenAiChatCompletions),
    messages_to_responses => parallel(AnthropicMessages,OpenAiResponses),
    chat_tool_image => media(OpenAiChatCompletions,false),
    responses_tool_image => media(OpenAiResponses,false),
    messages_tool_image => media(AnthropicMessages,false),
    chat_tool_pdf => media(OpenAiChatCompletions,true),
    responses_tool_pdf => media(OpenAiResponses,true),
    messages_tool_pdf => media(AnthropicMessages,true),
    messages_text_documents => text_documents(),
}
