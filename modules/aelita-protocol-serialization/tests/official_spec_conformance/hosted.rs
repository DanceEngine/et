//! 对照官方示例核验托管工具与调度。只读取本轮返回的资源，不执行模型给出的动作。

use super::super::{AnthropicRequestOptions, AnthropicTool, HostedTool, SCHEMA_ANTHROPIC_BETA};
use super::capabilities::{encode, sample_question, send};
use super::{
    AnthropicMessages, ApiProtocol, Command, InferenceConfig, OpenAiChatCompletions,
    OpenAiResponses, ResponsesRequestOptions, ServiceTier, ToolsConfig, Value, Write,
    compile_schema, completed_text, endpoint, exchange, json, max_tok, stderr, user,
};
use aelita_types::id::ContainerId;
use std::{thread, time::Duration};

const EXACT_OK: &str = "prompt_cache_implicit_system_breakpoint_write";
const EQUATION: &str = "I need to solve the equation 3x + 11 = 14. Can you help me?";
const DOCS_MCP: &str = "https://developers.openai.com/mcp";
const DOCS_QUERY: &str =
    "Search the OpenAI docs for Responses API streaming and return the relevant links.";
const REPO: &str = "github.com/pydantic/pydantic-ai";

// 逐一比对原生工具参数和发往端点的字节，避免通用配置意外覆盖专属选项。
fn responses(query: &str, options: Value) -> Value {
    let api = endpoint(OpenAiResponses);
    let native: ResponsesRequestOptions = serde_json::from_value(options.clone()).unwrap();
    let cfg = InferenceConfig::new(&api.model, max_tok(2048))
        .with_stream(false)
        .with_openai_responses(&native);
    let bytes = encode(&api, &[user(query)], &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    for (k, v) in options.as_object().unwrap() {
        assert!(body[k] == *v, "未按示例发送 {k}");
    }
    let reply = send(&api, &bytes);
    assert_eq!(reply["status"], "completed");
    reply
}

fn output<'a>(reply: &'a Value, kind: &str) -> &'a Value {
    let items = reply["output"].as_array().unwrap();
    items
        .iter()
        .find(|item| item["type"] == kind)
        .unwrap_or_else(|| {
            let types: Vec<_> = items.iter().filter_map(|i| i["type"].as_str()).collect();
            panic!("缺少 {kind}，实际返回 {types:?}")
        })
}

fn final_text(reply: &Value) -> String {
    let message = reply["output"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|item| item["type"] == "message" && item["role"] == "assistant")
        .unwrap();
    assert!(message["status"].is_null() || message["status"] == "completed");
    message["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| {
            assert_eq!(part["type"], "output_text");
            part["text"].as_str().unwrap()
        })
        .collect()
}

fn search(protocol: ApiProtocol) {
    let api = endpoint(protocol);
    let question = sample_question("annotations_unary");
    let mut cfg = InferenceConfig::new(&api.model, max_tok(2048))
        .with_stream(false)
        .with_tools(ToolsConfig::from_hosted(&[HostedTool::WebSearch]));
    let opts: ResponsesRequestOptions = serde_json::from_value(
        json!({"include":["web_search_call.action.sources"],"tool_choice":"required"}),
    )
    .unwrap();
    if protocol == OpenAiResponses {
        cfg = cfg.with_openai_responses(&opts);
    }
    let bytes = encode(&api, &[user(&question)], &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    match protocol {
        OpenAiChatCompletions => {
            assert_eq!(body["web_search_options"], json!({}));
            assert!(body.get("tools").is_none());
            let reply = send(&api, &bytes);
            let msg = &reply["choices"][0]["message"];
            let text = completed_text(protocol, &reply).unwrap().to_lowercase();
            assert!(text.contains("pydantic"));
            assert!(
                msg["annotations"].as_array().is_some_and(|list| list
                    .iter()
                    .any(|a| a["type"] == "url_citation" && repo_url(&a["url_citation"]["url"]))),
                "没有仓库对应的结构化引用"
            );
        }
        OpenAiResponses => {
            assert_eq!(body["tools"][0]["type"], "web_search");
            assert_eq!(body["include"], json!(["web_search_call.action.sources"]));
            let reply = send(&api, &bytes);
            assert_eq!(reply["status"], "completed");
            let search = output(&reply, "web_search_call");
            assert_eq!(search["status"], "completed");
            assert_eq!(search["action"]["type"], "search");
            assert!(
                final_text(&reply).to_lowercase().contains(REPO),
                "未回答正确的仓库地址"
            );
            let sources = search["action"]["sources"].as_array().map_or(0, Vec::len);
            let citations = reply["output"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|i| i["content"].as_array())
                .flatten()
                .filter_map(|c| c["annotations"].as_array())
                .flatten()
                .filter(|a| a["type"] == "url_citation" && repo_url(&a["url"]))
                .count();
            assert!(
                sources > 0 && citations > 0,
                "搜索完成，返回 {sources} 个来源，目标引用 {citations} 个"
            );
        }
        AnthropicMessages => {
            assert_eq!(body["tools"][0]["type"], "web_search_20250305");
            let reply = send(&api, &bytes);
            let blocks = reply["content"].as_array().unwrap();
            let call = blocks
                .iter()
                .find(|b| b["type"] == "server_tool_use" && b["name"] == "web_search")
                .expect("未触发服务端搜索");
            assert!(blocks.iter().any(|b| {
                b["type"] == "web_search_tool_result"
                    && b["tool_use_id"] == call["id"]
                    && b["content"]
                        .as_array()
                        .is_some_and(|results| results.iter().any(|r| repo_url(&r["url"])))
            }));
            assert!(blocks.iter().any(|b| {
                b["citations"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|c| repo_url(&c["url"])))
            }));
            assert_eq!(reply["stop_reason"], "end_turn");
        }
    }
}
fn repo_url(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| s.to_lowercase().starts_with(&format!("https://{REPO}")))
}

fn interpreter() {
    let api = endpoint(OpenAiResponses);
    let options: ResponsesRequestOptions = serde_json::from_value(json!({
        "tool_choice":{"type":"code_interpreter"}, "include":["code_interpreter_call.outputs"]
    }))
    .unwrap();
    let config = InferenceConfig::new(&api.model, max_tok(2048))
        .with_stream(false)
        .with_tools(ToolsConfig::from_hosted(&[HostedTool::CodeExecution]))
        .with_openai_responses(&options);
    let items = [user(EQUATION)];
    let bytes = encode(&api, &items, &config);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body["tools"],
        json!([{"type":"code_interpreter","container":{"type":"auto"}}])
    );
    assert_eq!(body["tool_choice"], json!({"type":"code_interpreter"}));
    assert_eq!(body["include"], json!(["code_interpreter_call.outputs"]));
    let reply = send(&api, &bytes);
    assert_eq!(reply["status"], "completed");
    let call = output(&reply, "code_interpreter_call");
    assert_eq!(call["status"], "completed");
    assert!(call["code"].as_str().is_some_and(|s| !s.trim().is_empty()));
    assert!(call["outputs"].as_array().is_some_and(|a| {
        a.iter()
            .any(|v| v["type"] == "logs" && v["logs"].as_str().is_some_and(|s| s.contains('1')))
    }));
    assert!(final_text(&reply).replace(' ', "").contains("x=1"));
    // 只复用本次真实调用返回的容器，官方文档中的示例 ID 不发往端点。
    let id = ContainerId::try_new(call["container_id"].as_str().unwrap()).unwrap();
    let bytes = encode(&api, &items, &config.with_container_id(&id));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["tools"][0]["container"], call["container_id"]);
    let second = send(&api, &bytes);
    let reused = output(&second, "code_interpreter_call");
    assert_eq!(reused["status"], "completed");
    assert_eq!(reused["container_id"], call["container_id"]);
    assert!(final_text(&second).replace(' ', "").contains("x=1"));
}

fn computer() {
    let reply = responses(
        "Check whether the Filters panel is open. If it is not open, click Show filters. Then type penguin in the search box. Use the computer tool for UI interaction.",
        json!({"tools":[{"type":"computer"}],"tool_choice":{"type":"computer"}}),
    );
    let call = output(&reply, "computer_call");
    assert!(call["call_id"].as_str().is_some_and(|s| !s.is_empty()));
    // 官方示例的首步需要观察屏幕。测试只验证请求截图的动作，不访问真实桌面。
    assert!(call["actions"][0]["type"] == "screenshot" || call["action"]["type"] == "screenshot");
}

fn generate_image() {
    let reply = responses(
        "Generate an image of gray tabby cat hugging an otter with an orange scarf",
        json!({"tools":[{"type":"image_generation","quality":"low","output_format":"png"}],
            "tool_choice":{"type":"image_generation"},"max_tool_calls":1}),
    );
    let call = output(&reply, "image_generation_call");
    assert_eq!(call["status"], "completed");
    assert!(
        call["result"]
            .as_str()
            .is_some_and(|b| b.starts_with("iVBORw0KGgo") && b.len() > 1024),
        "缺少 PNG 图片数据"
    );
}

fn mcp(protocol: ApiProtocol) {
    if protocol == OpenAiResponses {
        let reply = responses(
            DOCS_QUERY,
            json!({"tools":[{"type":"mcp","server_label":"openai_docs","server_url":DOCS_MCP,
            "require_approval":"never"}],"tool_choice":{"type":"mcp","server_label":"openai_docs"}}),
        );
        let list = output(&reply, "mcp_list_tools");
        assert_eq!(list["server_label"], "openai_docs");
        let call = output(&reply, "mcp_call");
        assert_eq!(call["server_label"], "openai_docs");
        assert_eq!(call["status"], "completed");
        assert!(
            list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == call["name"])
        );
        assert!(
            call["error"].is_null()
                && call["output"]
                    .as_str()
                    .is_some_and(|s| s.contains("developers.openai.com"))
        );
        assert!(final_text(&reply).contains("developers.openai.com"));
    } else {
        let mut api = endpoint(protocol);
        api.schema = compile_schema(SCHEMA_ANTHROPIC_BETA);
        let opts: AnthropicRequestOptions = serde_json::from_value(
            json!({"mcp_servers":[{"type":"url","name":"openai_docs","url":DOCS_MCP}]}),
        )
        .unwrap();
        let tool: AnthropicTool =
            serde_json::from_value(json!({"type":"mcp_toolset","mcp_server_name":"openai_docs"}))
                .unwrap();
        let hosted = [HostedTool::Anthropic(&tool)];
        let config = InferenceConfig::new(&api.model, max_tok(2048))
            .with_stream(false)
            .with_tools(ToolsConfig::from_hosted(&hosted))
            .with_anthropic(&opts);
        let bytes = encode(&api, &[user(DOCS_QUERY)], &config);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["mcp_servers"][0]["url"], DOCS_MCP);
        assert_eq!(body["tools"][0]["mcp_server_name"], "openai_docs");
        let reply = send(&api, &bytes);
        let blocks = reply["content"].as_array().unwrap();
        let call = blocks
            .iter()
            .find(|b| b["type"] == "mcp_tool_use" && b["server_name"] == "openai_docs")
            .expect("未调用公开文档 MCP");
        assert!(blocks.iter().any(|b| b["type"] == "mcp_tool_result"
            && b["tool_use_id"] == call["id"]
            && b["is_error"] != true
            && b["content"].to_string().contains("developers.openai.com")));
        assert_eq!(reply["stop_reason"], "end_turn");
    }
}

// 使用官方示例中的占位 ID。普通文本回答不能算作文件命中。
fn file_search_sample() {
    let doc = include_str!("../../../../Doc/References/openai/crate_responses.md");
    let example = doc
        .split_once("### File search")
        .unwrap()
        .1
        .split_once("-d '")
        .unwrap()
        .1
        .split_once('\'')
        .unwrap()
        .0;
    let request: Value = serde_json::from_str(example).unwrap();
    let sample = &request["tools"][0];
    assert_eq!(sample["type"], "file_search");
    assert_eq!(sample["vector_store_ids"], json!(["vs_1234567890"]));
    let reply = responses(
        request["input"].as_str().unwrap(),
        json!({"tools":[sample],"include":["file_search_call.results"],"tool_choice":{"type":"file_search"}}),
    );
    let call = output(&reply, "file_search_call");
    assert_eq!(call["status"], "completed");
    assert!(call["queries"].as_array().is_some_and(|v| !v.is_empty()));
    assert!(
        call["results"]
            .as_array()
            .is_some_and(|r| r.iter().any(|f| f["text"]
                .as_str()
                .is_some_and(|s| s.to_lowercase().contains("brown dragon"))
                && f["file_id"].as_str().is_some_and(|s| !s.is_empty()))),
        "没有来自目标文件的命中"
    );
}

// 后台任务只轮询本次创建的 ID，必须取得相同 ID 的最终正文。
fn background() {
    let api = endpoint(OpenAiResponses);
    let opts = ResponsesRequestOptions {
        background: Some(true),
        ..Default::default()
    };
    let cfg = InferenceConfig::new(&api.model, max_tok(512))
        .with_store(true)
        .with_stream(false)
        .with_openai_responses(&opts);
    let bytes = encode(&api, &[user(&sample_question(EXACT_OK))], &cfg);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["background"], true);
    assert_eq!(body["store"], true);
    let mut reply = send(&api, &bytes);
    let id = reply["id"].as_str().unwrap().to_owned();
    assert!(
        id.starts_with("resp_")
            && id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    );
    assert_eq!(reply["background"], true, "服务端未确认后台模式");
    for _ in 0..12 {
        if reply["status"] == "completed" {
            break;
        }
        assert!(reply["status"] == "queued" || reply["status"] == "in_progress");
        thread::sleep(Duration::from_secs(2));
        let output = Command::new("curl")
            .args([
                "-q",
                "-fsS",
                "--max-time",
                "30",
                "--variable",
                "%AELITA_LIVE_API_KEY",
                "--expand-header",
                "Authorization: Bearer {{AELITA_LIVE_API_KEY}}",
                "--url",
                &format!("{}/{id}", api.url),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "无法查询本轮后台任务");
        reply = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["id"], id);
    }
    assert_eq!(completed_text(api.protocol, &reply).unwrap().trim(), "OK");
}

// 某一档被拒不应中断其余请求。只记录服务端公开的档位、HTTP 状态和精确正文匹配结果。
fn tiers(protocol: ApiProtocol) {
    let mut api = endpoint(protocol);
    if protocol == AnthropicMessages {
        api.schema = compile_schema(SCHEMA_ANTHROPIC_BETA);
    }
    let items = [user(&sample_question(EXACT_OK))];
    let mut failed = Vec::new();
    let mut diagnostics = stderr();
    for (tier, openai) in [
        (ServiceTier::Auto, "auto"),
        (ServiceTier::Standard, "default"),
        (ServiceTier::Flex, "flex"),
        (ServiceTier::Scale, "scale"),
        (ServiceTier::Priority, "priority"),
        (ServiceTier::Fast, "fast"),
        (ServiceTier::Ultrafast, "ultrafast"),
    ] {
        let (service, speed) = match (protocol, tier) {
            (AnthropicMessages, ServiceTier::Standard) => (Some("standard_only"), None),
            (AnthropicMessages, ServiceTier::Auto) => (Some("auto"), None),
            (AnthropicMessages, ServiceTier::Fast) => (None, Some("fast")),
            (AnthropicMessages, _) | (OpenAiChatCompletions, ServiceTier::Ultrafast) => {
                (None, None)
            }
            _ => (Some(openai), None),
        };
        let cfg = InferenceConfig::new(&api.model, max_tok(512)).with_stream(false);
        let bytes = encode(&api, &items, &cfg.with_service_tier(tier));
        if service.is_none() && speed.is_none() {
            assert_eq!(bytes, encode(&api, &items, &cfg));
            continue;
        }
        let (request, status, raw) = exchange(&api, &bytes);
        assert_eq!(
            request.get("service_tier"),
            service.map(Value::from).as_ref()
        );
        assert_eq!(request.get("speed"), speed.map(Value::from).as_ref());
        let Ok(reply) = serde_json::from_str::<Value>(&raw) else {
            failed.push(tier);
            continue;
        };
        let actual = if protocol == AnthropicMessages {
            &reply["usage"]["service_tier"]
        } else {
            &reply["service_tier"]
        };
        let got_speed = &reply["usage"]["speed"];
        let ok = completed_text(protocol, &reply).is_some_and(|s| s.trim() == "OK");
        let observed = match (protocol, tier) {
            (AnthropicMessages, ServiceTier::Standard) => actual == "standard",
            (AnthropicMessages, ServiceTier::Fast) => got_speed == "fast",
            (_, ServiceTier::Auto) => actual.as_str().is_some_and(|v| !v.is_empty()),
            (_, ServiceTier::Fast) => {
                actual == "priority" || (protocol == OpenAiChatCompletions && actual == "fast")
            }
            _ => actual == openai,
        };
        writeln!(
            diagnostics,
            "{protocol:?} {tier:?} {status} 正文匹配={ok} 实际档位={actual} speed={got_speed}"
        )
        .unwrap();
        if !status.starts_with("200 application/json") || !observed || !ok {
            failed.push(tier);
        }
    }
    assert!(failed.is_empty(), "以下档位未获有效回执 {failed:?}");
}

live_cases! {
    chat_web_search => search(OpenAiChatCompletions),
    responses_web_search => search(OpenAiResponses),
    messages_web_search => search(AnthropicMessages),
    responses_code_interpreter => interpreter(),
    responses_computer_first_action => computer(),
    responses_image_generation => generate_image(),
    responses_mcp => mcp(OpenAiResponses),
    messages_mcp => mcp(AnthropicMessages),
    responses_file_search_documented_example => file_search_sample(),
    responses_background => background(),
    chat_tiers => tiers(OpenAiChatCompletions),
    responses_tiers => tiers(OpenAiResponses),
    messages_tiers => tiers(AnthropicMessages),
}
