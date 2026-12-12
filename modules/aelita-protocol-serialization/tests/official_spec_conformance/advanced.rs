//! 原生思考和托管工具需要专属响应证据。普通的客户端函数、文本回答及空签名都不能替代。

use super::super::{
    AnthropicRequestOptions, AnthropicTool, CacheControl, HostedTool, MessagesContentBlock,
    PromptSegmentSource, SystemPrompt, SystemPromptSegment,
};
use super::capabilities::{encode, sample_question, send};
use super::{
    AnthropicMessages, ApiProtocol, Arc, ConversationItem, InferenceConfig,
    OSS_RECORDED_CHAT_CASSETTES, OpenAiResponses, ReasoningConfig, ReasoningEffort, ToolCallerKind,
    ToolDefinition, ToolName, ToolsConfig, Value, Write, budget, check_weather_summary,
    completed_text, endpoint, json, max_tok, recorded_chat, short_cache_read, stderr, tool_call,
    user, weather_followup,
};
use aelita_protocol::anthropic::types::request::{ThinkingConfig, ThinkingDisplay};
use aelita_types::{context::MessagesPauseHistory, id::ContainerId};

// 用与加密推理测试相同的整组录制工具，避免强制指定函数导致模型直接跳过思考。
fn reasoning(manual_budget: Option<u32>, interleaved: bool) {
    let mut api = endpoint(AnthropicMessages);
    if interleaved {
        api.betas.push("interleaved-thinking-2025-05-14".to_owned());
    }
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let req = &recorded_chat(&entries, "allowed_tools_turn0")["request"];
    let items = vec![user(req["messages"][0]["content"].as_str().unwrap())];
    let fs = req["tools"].as_array().unwrap();
    // 交错模式两轮都保留天气工具。摘要格式通过 output_config 指定，避免把摘要函数再次当作待执行工具。
    let fs = if interleaved { &fs[..1] } else { fs.as_slice() };
    let names: Vec<_> = fs
        .iter()
        .map(|t| {
            ToolName::try_new(Arc::<str>::from(t["function"]["name"].as_str().unwrap())).unwrap()
        })
        .collect();
    let defs: Vec<_> = fs
        .iter()
        .zip(&names)
        .map(|(entry, name)| {
            let f = &entry["function"];
            ToolDefinition::new(name, f["description"].as_str(), &f["parameters"])
                .with_strict(f["strict"].as_bool().unwrap())
        })
        .collect();
    let (effort, reasoning) = match manual_budget {
        Some(tokens) => (
            ReasoningEffort::None,
            ReasoningConfig::budget(budget(tokens), None),
        ),
        None => (
            ReasoningEffort::Max,
            ReasoningConfig::from_effort(ReasoningEffort::Max, None),
        ),
    };
    // 共用入口负责预算或档位，原生入口单独设置显示方式，下一轮沿用同一组参数。
    let options = AnthropicRequestOptions {
        betas: interleaved.then(|| api.betas.clone()),
        thinking: Some(match manual_budget {
            Some(tokens) => ThinkingConfig::Enabled {
                budget_tokens: tokens,
                block_binding: None,
                display: Some(ThinkingDisplay::Summarized),
            },
            None => ThinkingConfig::Adaptive {
                block_binding: None,
                display: Some(ThinkingDisplay::Summarized),
            },
        }),
        ..Default::default()
    };
    let limit = if interleaved { 2048 } else { 4096 };
    let cfg = InferenceConfig::new(&api.model, max_tok(limit))
        .with_stream(false)
        .with_anthropic(&options)
        .with_reasoning(reasoning);
    let tools = ToolsConfig::from_custom(&defs);
    let bytes = encode(&api, &items, &cfg.with_tools(tools));
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["max_tokens"], limit);
    assert!(wire.get("betas").is_none());
    match manual_budget {
        Some(tokens) => assert_eq!(
            wire["thinking"],
            json!({"type":"enabled","budget_tokens":tokens,"display":"summarized"})
        ),
        None => {
            assert_eq!(
                wire["thinking"],
                json!({"type":"adaptive","display":"summarized"})
            );
            assert_eq!(wire["output_config"]["effort"], "max");
        }
    }
    let reply = send(&api, &bytes);
    let blocks = reply["content"].as_array().unwrap();
    let mut signatures = Vec::new();
    for b in blocks.iter().filter(|b| b["type"] == "thinking") {
        signatures.push(b["signature"].as_str().map_or(0, str::len));
    }
    let (_, name, args) = tool_call(AnthropicMessages, &reply);
    assert_eq!(name, "get_weather");
    assert!(args["city"].as_str().unwrap().starts_with("Paris"));
    // 即使此次端点没有签名，也完整验证过滤空签名后的第二轮实际结果。
    let follow = if interleaved {
        cfg.with_tools(tools)
    } else {
        cfg
    };
    let bytes = weather_followup(&api, &entries, items, &reply, effort, follow);
    let answer = send(&api, &bytes);
    let text = completed_text(AnthropicMessages, &answer).unwrap_or_else(|| {
        panic!(
            "工具结果后未生成自然结束的正文，停止原因为 {}",
            answer["stop_reason"]
        )
    });
    check_weather_summary(&text, &req["tools"][2]["function"]["parameters"], &args);
    if interleaved {
        assert!(
            answer["content"].as_array().unwrap().iter().any(|block| {
                block["type"] == "thinking"
                    && block["signature"].as_str().is_some_and(|s| !s.is_empty())
            }),
            "工具结果之后没有带签名的思考块"
        );
    }
    assert!(
        !signatures.is_empty() && !signatures.contains(&0),
        "工具往返正确，思考块的签名字节数为 {signatures:?}"
    );
}

fn redacted() {
    // Claude Cookbook 的 Extended thinking 示例专用触发串，无需构造或猜测加密字段。
    let trigger = "ANTHROPIC_MAGIC_STRING_TRIGGER_REDACTED_THINKING_46C9A13E193C177646C7398A98432ECCCE4C1253D5E2D82641AC0E52CC2876CB";
    let api = endpoint(AnthropicMessages);
    let cfg = InferenceConfig::new(&api.model, max_tok(16000)).with_stream(false);
    let opts: AnthropicRequestOptions =
        serde_json::from_value(json!({"thinking":{"type":"adaptive","display":"summarized"}}))
            .unwrap();
    let mut items = vec![user(trigger)];
    let bytes = encode(&api, &items, &cfg.with_anthropic(&opts));
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["thinking"]["display"], "summarized");
    let reply = send(&api, &bytes);
    let blocks = reply["content"].as_array().unwrap();
    let opaque: Vec<_> = blocks
        .iter()
        .filter(|b| b["type"] == "redacted_thinking")
        .map(|b| &b["data"])
        .collect();
    assert!(
        !opaque.is_empty()
            && opaque
                .iter()
                .all(|v| v.as_str().is_some_and(|s| !s.is_empty())),
        "官方触发串未返回 redacted_thinking"
    );
    items.push(super::turns::native_turn(&api, &reply, Vec::new()));
    items.push(user(&sample_question(
        "prompt_cache_implicit_system_breakpoint_write",
    )));
    let bytes = encode(&api, &items, &cfg.with_anthropic(&opts));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let sent = body["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "redacted_thinking")
        .map(|b| &b["data"]);
    assert!(sent.eq(opaque), "加密内容未原样回传");
    let reply = send(&api, &bytes);
    assert_eq!(
        completed_text(AnthropicMessages, &reply).unwrap().trim(),
        "OK"
    );
}

fn orchestrated(protocol: ApiProtocol, program: bool) {
    let api = endpoint(protocol);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let req = &recorded_chat(&entries, "allowed_tools_turn0")["request"];
    let f = &req["tools"][0]["function"];
    let items = vec![user(req["messages"][0]["content"].as_str().unwrap())];
    let function = ToolName::try_new(Arc::<str>::from(f["name"].as_str().unwrap())).unwrap();
    let tool = ToolDefinition::new(&function, f["description"].as_str(), &f["parameters"])
        .with_strict(true);
    let hosted = match (protocol, program) {
        (AnthropicMessages, true) => {
            json!({"type":"code_execution_20260120","name":"code_execution"})
        }
        (AnthropicMessages, false) => {
            json!({"type":"tool_search_tool_regex_20251119","name":"tool_search_tool_regex"})
        }
        (OpenAiResponses, true) => json!({"type":"programmatic_tool_calling"}),
        (OpenAiResponses, false) => json!({"type":"tool_search"}),
        _ => panic!("Chat 不提供上述工具"),
    };
    let anthropic;
    let responses;
    let native = if protocol == AnthropicMessages {
        anthropic = serde_json::from_value(hosted.clone()).unwrap();
        HostedTool::Anthropic(&anthropic)
    } else {
        responses = serde_json::from_value(hosted.clone()).unwrap();
        HostedTool::OpenAiResponses(&responses)
    };
    let caller = if protocol == AnthropicMessages {
        "code_execution_20260120"
    } else {
        "programmatic"
    };
    let callers: [ToolCallerKind; 1] = [serde_json::from_value(json!(caller)).unwrap()];
    let custom = [if program {
        tool.with_allowed_callers(&callers)
    } else {
        tool.with_defer_loading(true)
    }];
    let tools = [native];
    let cfg = InferenceConfig::new(&api.model, max_tok(4096))
        .with_stream(false)
        .with_store(false)
        .with_tools(ToolsConfig::try_new(Some(&custom), &tools, None, None).unwrap());
    let bytes = encode(&api, &items, &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let sent = body["tools"].as_array().unwrap();
    assert!(sent.contains(&hosted));
    let func = sent.iter().find(|t| t["name"] == "get_weather").unwrap();
    if program {
        assert_eq!(func["allowed_callers"], json!([caller]));
    } else {
        assert_eq!(func["defer_loading"], true);
    }
    let reply = send(&api, &bytes);
    let blocks = if protocol == AnthropicMessages {
        &reply["content"]
    } else {
        &reply["output"]
    }
    .as_array()
    .unwrap();
    let types: Vec<_> = blocks.iter().filter_map(|b| b["type"].as_str()).collect();
    match (protocol, program) {
        (AnthropicMessages, true) => {
            let call = blocks
                .iter()
                .find(|b| b["type"] == "tool_use" && b["caller"]["type"] == caller);
            assert!(
                call.is_some_and(|c| blocks
                    .iter()
                    .any(|b| b["type"] == "server_tool_use" && b["id"] == c["caller"]["tool_id"])),
                "没有服务端代码工具调用链，收到 {types:?}"
            );
        }
        (AnthropicMessages, false) => {
            assert!(
                blocks.iter().any(|b| b["type"] == "tool_search_tool_result"
                    && b["content"]["tool_references"]
                        .as_array()
                        .is_some_and(|refs| refs.iter().any(|r| r["tool_name"] == "get_weather"))),
                "未检索到延迟工具，收到 {types:?}"
            );
        }
        (OpenAiResponses, true) => assert!(
            blocks.iter().any(|b| b["type"] == "program"
                && b["fingerprint"].as_str().is_some_and(|s| !s.is_empty())),
            "未返回程序指纹，收到 {types:?}"
        ),
        (OpenAiResponses, false) => assert!(
            types.contains(&"tool_search_call")
                && blocks.iter().any(|b| b["type"] == "tool_search_output"
                    && b["tools"]
                        .as_array()
                        .is_some_and(|ts| ts.iter().any(|t| t["name"] == "get_weather"))),
            "缺少搜索或搜索结果，收到 {types:?}"
        ),
        _ => panic!("只验证支持该工具的协议"),
    }
    let (_, name, args) = tool_call(protocol, &reply);
    assert_eq!(name, "get_weather");
    assert!(args["city"].as_str().unwrap().starts_with("Paris"));
    let bytes = weather_followup(&api, &entries, items, &reply, ReasoningEffort::None, cfg);
    let answer = send(&api, &bytes);
    check_weather_summary(
        &completed_text(protocol, &answer).unwrap(),
        &req["tools"][2]["function"]["parameters"],
        &args,
    );
}

// 官方 citations 示例按原文字符偏移回查引用，第二轮保留引用对象。
fn document_citations() {
    let api = endpoint(AnthropicMessages);
    let source = "The grass is green. The sky is blue.";
    let question = "What color is the grass and sky?";
    let initial = json!({"role":"user","content":[{"type":"document","source":{"type":"text","media_type":"text/plain","data":source},
        "citations":{"enabled":true}},{"type":"text","text":question}]});
    let opts: AnthropicRequestOptions =
        serde_json::from_value(json!({"messages":[initial]})).unwrap();
    let cfg = InferenceConfig::new(&api.model, max_tok(1024)).with_stream(false);
    let bytes = encode(&api, &[], &cfg.with_anthropic(&opts));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["messages"][0], initial);
    let reply = send(&api, &bytes);
    let text = completed_text(AnthropicMessages, &reply)
        .unwrap()
        .to_lowercase();
    assert!(
        text.contains("green") && text.contains("blue"),
        "原文颜色未识别正确"
    );
    let mut quoted = String::new();
    for cite in reply["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["citations"].as_array())
        .flatten()
    {
        assert_eq!(cite["type"], "char_location");
        assert_eq!(cite["document_index"], 0);
        let start = usize::try_from(cite["start_char_index"].as_u64().unwrap()).unwrap();
        let end = usize::try_from(cite["end_char_index"].as_u64().unwrap()).unwrap();
        let quote = &source[start..end];
        assert_eq!(cite["cited_text"], quote);
        quoted.push_str(quote);
    }
    assert!(
        quoted.contains("green") && quoted.contains("blue"),
        "两个颜色的回答缺少对应文档引用"
    );
    let opts:AnthropicRequestOptions=serde_json::from_value(json!({"messages":[initial,{"role":"assistant","content":reply["content"]},
        {"role":"user","content":sample_question("prompt_cache_implicit_system_breakpoint_write")}]})).unwrap();
    let bytes = encode(&api, &[], &cfg.with_anthropic(&opts));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body["messages"][1]["content"] == reply["content"]);
    assert_eq!(
        completed_text(api.protocol, &send(&api, &bytes))
            .unwrap()
            .trim(),
        "OK"
    );
}

fn code_execution() {
    let api = endpoint(AnthropicMessages);
    let tool: AnthropicTool =
        serde_json::from_value(json!({"type":"code_execution_20260120","name":"code_execution"}))
            .unwrap();
    let hosted = [HostedTool::Anthropic(&tool)];
    let opts: AnthropicRequestOptions =
        serde_json::from_value(json!({"tool_choice":{"type":"tool","name":"code_execution"}}))
            .unwrap();
    let cfg = InferenceConfig::new(&api.model, max_tok(2048))
        .with_stream(false)
        .with_anthropic(&opts)
        .with_tools(ToolsConfig::from_hosted(&hosted));
    let bytes = encode(
        &api,
        &[user(
            "I need to solve the equation 3x + 11 = 14. Can you help me?",
        )],
        &cfg,
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["tools"][0]["type"], "code_execution_20260120");
    assert_eq!(body["tool_choice"]["name"], "code_execution");
    let reply = send(&api, &bytes);
    let blocks = reply["content"].as_array().unwrap();
    let call = blocks
        .iter()
        .find(|b| {
            b["type"] == "server_tool_use"
                && (b["name"] == "bash_code_execution" || b["name"] == "code_execution")
        })
        .expect("未执行代码工具");
    assert!(
        blocks.iter().any(|b| b["tool_use_id"] == call["id"]
            && b["content"]["return_code"] == 0
            && b["content"]["stdout"]
                .as_str()
                .is_some_and(|s| s.contains('1'))),
        "缺少执行结果"
    );
    assert!(blocks.iter().any(|b| {
        b["type"] == "text"
            && b["text"]
                .as_str()
                .is_some_and(|s| s.replace(' ', "").contains("x=1"))
    }));
    assert_eq!(reply["stop_reason"], "end_turn");
}

fn pause() {
    let api = endpoint(AnthropicMessages);
    let tool: AnthropicTool = serde_json::from_value(
        json!({"type":"web_search_20250305","name":"web_search","max_uses":10}),
    )
    .unwrap();
    let hosted = [HostedTool::Anthropic(&tool)];
    let cfg = InferenceConfig::new(&api.model, max_tok(4096))
        .with_stream(false)
        .with_tools(ToolsConfig::from_hosted(&hosted));
    // 只有官方 server tools 场景确实发生暂停时才发送续传，不能把 end_turn 人为改成暂停。
    let mut items = vec![user(
        "Search for comprehensive information about quantum computing breakthroughs in 2025",
    )];
    let bytes = encode(&api, &items, &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["tools"][0]["max_uses"], 10);
    let reply = send(&api, &bytes);
    assert_eq!(reply["stop_reason"], "pause_turn", "没有可续传的暂停轮次");
    let blocks: Vec<MessagesContentBlock> =
        serde_json::from_value(reply["content"].clone()).unwrap();
    let id = reply["container"]["id"]
        .as_str()
        .map(|id| ContainerId::try_new(id).unwrap());
    items.push(ConversationItem::MessagesPause(MessagesPauseHistory::new(
        Arc::from(blocks),
        id,
    )));
    let bytes = encode(&api, &items, &cfg);
    let follow: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(follow["tools"], body["tools"]);
    assert_eq!(follow["container"], reply["container"]["id"]);
    assert!(follow["messages"][1]["content"] == reply["content"]);
    let result = send(&api, &bytes);
    assert_eq!(result["stop_reason"], "end_turn");
    assert!(result["content"].as_array().unwrap().iter().any(|b| {
        b["text"]
            .as_str()
            .is_some_and(|s| s.to_lowercase().contains("quantum"))
    }));
}

fn breakpoints() {
    let api = endpoint(AnthropicMessages);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let messages = &recorded_chat(&entries, "prompt_cache_implicit_system_breakpoint_write")["request"]
        ["messages"];
    let prefix = messages[0]["content"][0]["text"].as_str().unwrap();
    let source =
        PromptSegmentSource::try_new(Arc::<str>::from(messages[0]["role"].as_str().unwrap()))
            .unwrap();
    let items = [user(messages[1]["content"].as_str().unwrap())];
    let short = short_cache_read(&api, &entries);
    let mut parts = Vec::new();
    let mut hits = Vec::new();
    let mut diagnostics = stderr();
    // 先重读前半段，再补齐录制的余下部分。端点只报告总读量，不能据此拆分每个断点的命中量。
    let midpoint = prefix
        .match_indices('\n')
        .nth(prefix.lines().count() / 2)
        .unwrap()
        .0;
    let (a, b) = prefix.split_at(midpoint);
    for segment in [a, b] {
        parts.push(
            SystemPromptSegment::new(source.clone(), segment)
                .with_cache_control(CacheControl::ephemeral()),
        );
        let system = SystemPrompt::new(parts.clone());
        let cfg = InferenceConfig::new(&api.model, max_tok(512))
            .with_stream(false)
            .with_system(&system);
        let bytes = encode(&api, &items, &cfg);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let sent = body["system"].as_array().unwrap();
        assert_eq!(sent.len(), parts.len());
        assert!(
            sent.iter()
                .all(|s| s["cache_control"]["type"] == "ephemeral")
        );
        for _ in 0..2 {
            let reply = send(&api, &bytes);
            assert_eq!(completed_text(api.protocol, &reply).unwrap().trim(), "OK");
            hits.push(
                reply["usage"]["cache_read_input_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            );
        }
    }
    writeln!(
        diagnostics,
        "Messages 短前缀 {short}，分段写入和重读 {hits:?}"
    )
    .unwrap();
    assert!(
        hits[1] > short && hits[2] >= hits[1] && hits[3] > hits[1],
        "分段重读未显示缓存读量增长"
    );
}

live_cases! {
    messages_adaptive_signed_history => reasoning(None,false),
    messages_manual_budget_history => reasoning(Some(1024),false),
    messages_interleaved_manual_budget => reasoning(Some(4096),true),
    messages_redacted_history => redacted(),
    messages_deferred_tool_search => orchestrated(AnthropicMessages,false),
    responses_deferred_tool_search => orchestrated(OpenAiResponses,false),
    messages_programmatic => orchestrated(AnthropicMessages,true),
    responses_programmatic => orchestrated(OpenAiResponses,true),
    messages_citations => document_citations(),
    messages_server_execution => code_execution(),
    messages_pause_turn => pause(),
    messages_two_cache_breakpoints => breakpoints(),
}
