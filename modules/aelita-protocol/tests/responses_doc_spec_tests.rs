#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string,
    clippy::float_cmp
)]

use std::collections::BTreeMap;
use std::{env, fs};

use aelita_protocol::openai::errors::ErrorResponse;
use aelita_protocol::openai::responses::compaction::{
    CompactContentBlock, CompactItem, CompactMessageContent, CompactMessageRole,
};
use aelita_protocol::openai::responses::events::ResponsesStreamEvent;
use aelita_protocol::openai::responses::input::{
    InputItem, InputReasoningItem, ResponseInputContent,
};
use aelita_protocol::openai::responses::items::{
    AdditionalToolsOutputRole, Annotation, ApplyPatchCallOutputStatus, ApplyPatchCallStatus,
    AssistantPhase, CodeInterpreterCallStatus, ComputerAction, CustomToolCall, FileInputDetail,
    FileSearchAttributeValue, FileSearchCallStatus, ImageDetail, ImageGenerationCallStatus,
    ImageModerationStage, ItemStatus, McpCallStatus, OutputContent, OutputItem,
    ProgramOutputStatus, ReasoningItem, ReasoningTextContent, SummaryTextContent, WebSearchAction,
    WebSearchCallStatus, WebSearchResult,
};
use aelita_protocol::openai::responses::request::{CreateResponseRequest, ResponseInput};
use aelita_protocol::openai::responses::tools::{
    ComparisonFilterType, ComparisonFilterValue, CompoundFilterType, FileSearchFilter,
    FileSearchRanker, ImageGenerationAction, ImageGenerationBackground, ImageGenerationComplexity,
    ImageGenerationModel, ImageInputFidelity, ImageModeration, ImageOutputFormat, ImageQuality,
    ImageSize, McpConnectorId, McpRequireApproval, McpToolApprovalSetting, ResponsesToolCall,
    SearchContentType, SearchContextSize, Tool, ToolCallerKind,
};
use aelita_protocol::openai::responses::types::{
    AccessPrograms, AllowedToolDefinition, AllowedToolSelector, AllowedToolsMode,
    CyberAccessProgram, InputTransformationAction, InputTransformationReason,
    InputTransformationType, PromptCacheDiagnostics, PromptCacheMissReason, PromptCacheMode,
    PromptCacheTtl, ReasoningEffort, Response, ResponseErrorCode, ResponseImageContextCompression,
    ResponseInstructions, ResponseObject, ResponsePromptVariable, ResponseStatus,
    SpecificToolChoice, ToolChoice, ToolChoiceMode, Truncation, UnixTimestamp,
};
use aelita_protocol::openai::utils::{ModerationInputType, ModerationOutcome, ServiceTier, WireNumber};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const OFFICIAL_DOC: &str = include_str!("../../../Doc/References/openai/crate_responses.md");

const FLOAT_NUMBER_FIELDS: &[&str] = &[
    "temperature",
    "top_p",
    "score",
    "score_threshold",
    "embedding_weight",
    "text_weight",
    "logprob",
];

fn is_float_field(path: &str) -> bool {
    let leaf = path.rsplit('.').next().unwrap_or(path);
    FLOAT_NUMBER_FIELDS.contains(&leaf) || path.contains(".category_scores.")
}

fn assert_json_types_and_values(expected: &Value, actual: &Value, path: &str, ignore_nulls: bool) {
    match (expected, actual) {
        (Value::Null, Value::Null) => {}
        (Value::Null, _) if ignore_nulls => {}
        (Value::Object(exp_map), Value::Object(act_map)) => {
            for (key, exp_val) in exp_map {
                let child = format!("{path}.{key}");
                if ignore_nulls && exp_val.is_null() {
                    continue;
                }
                let act_val = act_map.get(key).unwrap_or_else(|| {
                    panic!("missing key {child} in serialized output: {actual}")
                });
                assert_json_types_and_values(exp_val, act_val, &child, ignore_nulls);
            }
            if !ignore_nulls {
                for (key, act_val) in act_map {
                    if !exp_map.contains_key(key) {
                        panic!("unexpected key {path}.{key} = {act_val}");
                    }
                }
            }
        }
        (Value::Array(exp_arr), Value::Array(act_arr)) => {
            assert_eq!(exp_arr.len(), act_arr.len(), "length mismatch at {path}");
            for (idx, (exp_item, act_item)) in exp_arr.iter().zip(act_arr.iter()).enumerate() {
                assert_json_types_and_values(exp_item, act_item, &format!("{path}[{idx}]"), ignore_nulls);
            }
        }
        (Value::Number(en), Value::Number(an)) => {
            if is_float_field(path) {
                assert_eq!(
                    en.as_f64(),
                    an.as_f64(),
                    "float mismatch at {path}: expected {en}, got {an}"
                );
            } else {
                assert_eq!(
                    en.is_i64() || en.is_u64(),
                    an.is_i64() || an.is_u64(),
                    "numeric kind mismatch at {path}: expected {en}, got {an}"
                );
                assert_eq!(en, an, "number mismatch at {path}");
            }
        }
        (exp, act) => {
            assert_eq!(exp, act, "value/type mismatch at {path}");
        }
    }
}

fn roundtrip_strict<T: DeserializeOwned + Serialize>(raw: &str, label: &str, ignore_nulls: bool) -> T {
    let expected: Value = serde_json::from_str(raw)
        .unwrap_or_else(|e| panic!("{label}: invalid fixture JSON: {e}"));
    let parsed: T = serde_json::from_str(raw)
        .unwrap_or_else(|e| panic!("{label}: failed to deserialize: {e}\nRAW: {raw}"));
    let actual = serde_json::to_value(&parsed)
        .unwrap_or_else(|e| panic!("{label}: failed to serialize: {e}"));
    assert_json_types_and_values(&expected, &actual, label, ignore_nulls);
    parsed
}

type LabeledJson = Vec<(String, String)>;

fn extract_doc_examples() -> (LabeledJson, LabeledJson, Vec<String>) {
    let (_, tail) = OFFICIAL_DOC
        .split_once("\n### Example")
        .expect("missing `### Example` marker in crate_responses.md");
    let mut section = String::from("Example");
    let mut requests = Vec::new();
    let mut responses = Vec::new();
    let mut sse_events = Vec::new();
    let mut fence_kind: Option<&str> = None;
    let mut buf = String::new();

    for raw_line in tail.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(heading) = line.strip_prefix("### ") {
            heading.trim().clone_into(&mut section);
            continue;
        }
        if let Some(kind) = fence_kind {
            if line == "```" {
                match kind {
                    "http" => {
                        let (_, after_d) = buf
                            .split_once("-d '")
                            .unwrap_or_else(|| panic!("{section}: missing curl -d payload"));
                        let json_body = after_d
                            .rsplit_once('\'')
                            .map(|(body, _)| body.trim().to_owned())
                            .unwrap_or_else(|| panic!("{section}: unterminated curl payload"));
                        requests.push((section.clone(), json_body));
                    }
                    "json" => {
                        if buf.contains("\ndata: ") || buf.starts_with("event: ") {
                            for sse_line in buf.lines() {
                                if let Some(payload) = sse_line.strip_prefix("data: ") {
                                    sse_events.push(payload.trim().to_owned());
                                }
                            }
                        } else {
                            responses.push((section.clone(), buf.clone()));
                        }
                    }
                    _ => {}
                }
                fence_kind = None;
                buf.clear();
            } else {
                buf.push_str(line);
                buf.push('\n');
            }
        } else if let Some(lang) = line.strip_prefix("```") {
            let trimmed = lang.trim();
            if matches!(trimmed, "http" | "json") {
                fence_kind = Some(trimmed);
                buf.clear();
            }
        }
    }
    (requests, responses, sse_events)
}

#[test]
fn official_doc_all_requests_responses_and_sse_roundtrip_with_exact_types() {
    let (requests, responses, sse_events) = extract_doc_examples();
    assert_eq!(requests.len(), 9, "expected 9 curl request examples in doc");
    assert_eq!(responses.len(), 8, "expected 8 JSON response examples in doc");
    assert_eq!(sse_events.len(), 9, "expected 9 SSE data events in doc");

    for (section, body) in &requests {
        let ignore_nulls = section == "Functions";
        let req: CreateResponseRequest =
            roundtrip_strict(body, &format!("doc.request.{section}"), ignore_nulls);
        assert_eq!(req.model.as_deref(), Some("gpt-6.2-astra"));
        if section == "File input" {
            match req.input.as_ref().unwrap() {
                ResponseInput::Items(items) => match &items[0] {
                    InputItem::EasyInputMessage(msg) => assert_eq!(msg.ty, None),
                    other => panic!("expected EasyInputMessage, got {other:?}"),
                },
                other => panic!("expected Items input, got {other:?}"),
            }
        }
    }

    for (section, body) in &responses {
        let resp: Response = roundtrip_strict(body, &format!("doc.response.{section}"), true);
        assert_eq!(resp.object, Some(ResponseObject::Response));
        assert_eq!(resp.status, ResponseStatus::Completed);
        assert_eq!(resp.model.as_deref(), Some("gpt-6.2-astra"));
        assert_eq!(resp.truncation, Some(Truncation::Disabled));
        assert_eq!(resp.tool_choice, Some(ToolChoice::Mode(ToolChoiceMode::Auto)));

        match section.as_str() {
            "Example" => {
                assert_eq!(resp.id, "resp_67ccd3a9da748190baa7f1570fe91ac604becb25c45c1d41");
                assert_eq!(resp.created_at, Some(UnixTimestamp::Seconds(1_741_476_777)));
                assert_eq!(resp.completed_at, Some(UnixTimestamp::Seconds(1_741_476_778)));
                assert_eq!(resp.service_tier, Some(ServiceTier::Auto));
                assert_eq!(
                    resp.image.as_ref().unwrap().context_compression,
                    ResponseImageContextCompression::Enabled
                );
                let tf = &resp.input_transformations.as_ref().unwrap()[0];
                assert_eq!(tf.action, InputTransformationAction::Removed);
                assert_eq!(tf.reason, InputTransformationReason::OrganizationMismatch);
                assert_eq!(tf.ty, InputTransformationType::Reasoning);
                match &resp.moderation.as_ref().unwrap().input {
                    ModerationOutcome::ModerationResult {
                        categories,
                        category_applied_input_types,
                        category_scores,
                        flagged,
                        model,
                    } => {
                        assert_eq!(categories.get("foo"), Some(&true));
                        assert_eq!(
                            category_applied_input_types.get("foo"),
                            Some(&vec![ModerationInputType::Text])
                        );
                        assert_eq!(category_scores.get("foo"), Some(&0.0));
                        assert!(*flagged);
                        assert_eq!(model, "model");
                    }
                    other => panic!("expected ModerationResult, got {other:?}"),
                }
                assert_eq!(
                    resp.prompt_cache_diagnostics,
                    Some(PromptCacheDiagnostics::CacheMiss {
                        cache_missed_tokens: 0,
                        reason: PromptCacheMissReason::ModelChanged,
                        comparison_reusable_tokens: Some(0),
                    })
                );
                let cache_opts = resp.prompt_cache_options.as_ref().unwrap();
                assert_eq!(cache_opts.mode, PromptCacheMode::Implicit);
                assert_eq!(cache_opts.ttl, PromptCacheTtl::Ttl30m);
                assert_eq!(
                    cache_opts.comparison_response_id.as_deref(),
                    Some("comparison_response_id")
                );
            }
            "File input" => {
                assert_eq!(resp.top_logprobs, Some(0));
                assert_eq!(resp.background, Some(false));
                assert_eq!(resp.service_tier, Some(ServiceTier::Default));
                assert_eq!(resp.usage.as_ref().unwrap().input_tokens, 8438);
            }
            "File search" => {
                match &resp.output[0] {
                    OutputItem::FileSearchCall(fs_call) => {
                        assert_eq!(fs_call.status, Some(FileSearchCallStatus::Completed));
                        assert_eq!(fs_call.queries, &["attributes of an ancient brown dragon"]);
                        assert_eq!(fs_call.results, None);
                    }
                    other => panic!("expected FileSearchCall, got {other:?}"),
                }
                match &resp.tools[0] {
                    Tool::FileSearch(fs) => {
                        assert_eq!(fs.vector_store_ids, ["vs_1234567890"]);
                        assert_eq!(fs.max_num_results, Some(20));
                        let ranking = fs.ranking_options.as_ref().unwrap();
                        assert_eq!(ranking.ranker, Some(FileSearchRanker::Auto));
                        assert_eq!(ranking.score_threshold, Some(0.0));
                    }
                    other => panic!("expected Tool::FileSearch, got {other:?}"),
                }
            }
            "Functions" => {
                match &resp.tools[0] {
                    Tool::Function(func) => {
                        assert_eq!(func.name, "get_current_weather");
                        assert_eq!(func.strict, Some(true));
                        assert!(func.parameters.as_ref().unwrap().contains_key("properties"));
                    }
                    other => panic!("expected Tool::Function, got {other:?}"),
                }
                match &resp.output[0] {
                    OutputItem::FunctionCall(call) => {
                        assert_eq!(call.name.as_deref(), Some("get_current_weather"));
                        assert_eq!(call.status, Some(ItemStatus::Completed));
                    }
                    other => panic!("expected FunctionCall, got {other:?}"),
                }
            }
            "Reasoning" => {
                assert_eq!(
                    resp.reasoning.as_ref().unwrap().effort,
                    Some(ReasoningEffort::High)
                );
                assert_eq!(
                    resp.usage
                        .as_ref()
                        .unwrap()
                        .output_tokens_details
                        .as_ref()
                        .unwrap()
                        .reasoning_tokens,
                    832
                );
            }
            "Web search" => {
                match &resp.tools[0] {
                    Tool::WebSearchPreview(wsp) => {
                        assert_eq!(wsp.domains, Some(Vec::new()));
                        assert_eq!(wsp.search_context_size, Some(SearchContextSize::Medium));
                        assert_eq!(
                            wsp.user_location.as_ref().unwrap().country.as_deref(),
                            Some("US")
                        );
                    }
                    other => panic!("expected Tool::WebSearchPreview, got {other:?}"),
                }
                match &resp.output[1] {
                    OutputItem::Message(msg) => match &msg.content[0] {
                        OutputContent::OutputText { annotations, .. } => {
                            assert_eq!(annotations.len(), 3);
                            assert!(matches!(annotations[0], Annotation::UrlCitation { start_index: 442, end_index: 557, .. }));
                        }
                        other => panic!("expected OutputText, got {other:?}"),
                    },
                    other => panic!("expected Message, got {other:?}"),
                }
            }
            _ => {}
        }
    }

    for (idx, raw_ev) in sse_events.iter().enumerate() {
        let _: ResponsesStreamEvent =
            roundtrip_strict(raw_ev, &format!("doc.sse[{idx}]"), true);
    }
}

#[test]
fn all_15_tool_definitions_and_17_wire_tags_roundtrip_strongly_typed() {
    let raw = json!([
        {
            "type": "function",
            "name": "query_db",
            "parameters": {"type": "object", "properties": {"sql": {"type": "string"}}},
            "strict": true,
            "allowed_callers": ["direct", "programmatic"],
            "async": true,
            "defer_loading": false,
            "description": "Run query",
            "output_schema": {"type": "object"}
        },
        {
            "type": "file_search",
            "vector_store_ids": ["vs_1"],
            "max_num_results": 10,
            "filters": {
                "type": "and",
                "filters": [
                    {"type": "eq", "key": "lang", "value": "rust"},
                    {"type": "gte", "key": "year", "value": 2026},
                    {"type": "lte", "key": "score", "value": 0.95},
                    {"type": "eq", "key": "active", "value": true},
                    {"type": "in", "key": "tag", "value": ["a", 1]}
                ]
            },
            "ranking_options": {
                "ranker": "default-2024-11-15",
                "score_threshold": 0.25,
                "hybrid_search": {"embedding_weight": 0.7, "text_weight": 0.3}
            }
        },
        {"type": "computer"},
        {"type": "computer_use_preview", "display_width": 1280, "display_height": 720, "environment": "linux"},
        {
            "type": "web_search",
            "external_web_access": true,
            "filters": {"allowed_domains": ["openai.com"]},
            "image_settings": {"caption": true, "max_results": 4},
            "search_content_types": ["text", "image"],
            "search_context_size": "high",
            "user_location": {"type": "approximate", "city": "SF", "country": "US", "region": "CA", "timezone": "America/Los_Angeles"}
        },
        {"type": "web_search_2025_08_26", "search_context_size": "low"},
        {
            "type": "mcp",
            "server_label": "docs",
            "server_url": "https://mcp.example.com",
            "server_description": "Docs MCP",
            "authorization": "Bearer tok",
            "connector_id": "connector_googledrive",
            "allowed_callers": ["direct"],
            "allowed_tools": {"read_only": true, "tool_names": ["search"]},
            "defer_loading": true,
            "headers": {"X-Env": "prod"},
            "require_approval": {"always": {"tool_names": ["write"]}, "never": {"read_only": true}},
            "tunnel_id": "tunnel_0123456789abcdef0123456789abcdef"
        },
        {
            "type": "code_interpreter",
            "allowed_callers": ["programmatic"],
            "container": {
                "type": "auto",
                "file_ids": ["file_1"],
                "memory_limit": "16g",
                "network_policy": {
                    "type": "allowlist",
                    "allowed_domains": ["pypi.org"],
                    "domain_secrets": [{"domain": "pypi.org", "name": "TOKEN", "value": "sec"}]
                }
            }
        },
        {"type": "programmatic_tool_calling"},
        {
            "type": "image_generation",
            "action": "generate",
            "background": "transparent",
            "complexity": "high",
            "frame_count": 9,
            "frame_duration_ms": 200,
            "input_fidelity": "high",
            "input_image_mask": {"file_id": "file_mask"},
            "model": "gpt-image-2.6-sunburst",
            "moderation": "low",
            "output_compression": 90,
            "output_format": "svg",
            "partial_images": 2,
            "quality": "xhigh",
            "size": "1536x1024",
            "svg": {"model": "gpt-6.2-astra", "reasoning": {"effort": "high"}}
        },
        {
            "type": "shell",
            "allowed_callers": ["direct"],
            "environment": {
                "type": "container_auto",
                "file_ids": ["file_2"],
                "memory_limit": "4g",
                "network_policy": {"type": "disabled"},
                "skills": [
                    {"type": "skill_reference", "skill_id": "sk_1", "version": "1"},
                    {"type": "inline", "name": "zip_skill", "description": "desc", "source": {"type": "base64", "media_type": "application/zip", "data": "UEsDBAo="}}
                ]
            }
        },
        {
            "type": "custom",
            "name": "sql_grammar",
            "allowed_callers": ["direct"],
            "async": false,
            "defer_loading": false,
            "description": "Strict SQL",
            "format": {"type": "grammar", "syntax": "lark", "definition": "start: \"SELECT 1\""}
        },
        {
            "type": "namespace",
            "name": "crm",
            "description": "CRM tools",
            "tools": [
                {"type": "function", "name": "get_user", "strict": true, "parameters": {"type": "object"}},
                {"type": "custom", "name": "note", "format": {"type": "text"}}
            ]
        },
        {"type": "tool_search", "execution": "client", "description": "Find tool", "parameters": {"type": "object"}},
        {"type": "web_search_preview", "search_content_types": ["text"], "search_context_size": "medium"},
        {"type": "web_search_preview_2025_03_11", "search_context_size": "low"},
        {"type": "apply_patch", "allowed_callers": ["direct", "programmatic"]}
    ]);

    let tools: Vec<Tool> = roundtrip_strict(&raw.to_string(), "tools_all_17", false);
    assert_eq!(tools.len(), 17);
    match &tools[1] {
        Tool::FileSearch(fs) => match fs.filters.as_ref().unwrap() {
            FileSearchFilter::Compound(cmp) => {
                assert_eq!(cmp.op, CompoundFilterType::And);
                match &cmp.filters[1] {
                    FileSearchFilter::Comparison(c) => {
                        assert_eq!(c.op, ComparisonFilterType::Gte);
                        assert_eq!(c.value, ComparisonFilterValue::Number(WireNumber::Int(2026)));
                    }
                    other => panic!("expected Comparison, got {other:?}"),
                }
            }
            other => panic!("expected Compound, got {other:?}"),
        },
        other => panic!("expected FileSearch, got {other:?}"),
    }
    match &tools[4] {
        Tool::WebSearch(ws) => {
            assert_eq!(ws.image_settings.as_ref().unwrap().max_results, Some(4));
            assert_eq!(
                ws.search_content_types,
                Some(vec![SearchContentType::Text, SearchContentType::Image])
            );
        }
        other => panic!("expected WebSearch, got {other:?}"),
    }
    match &tools[6] {
        Tool::Mcp(mcp) => assert_eq!(mcp.connector_id, Some(McpConnectorId::ConnectorGoogledrive)),
        other => panic!("expected Mcp, got {other:?}"),
    }
    match &tools[9] {
        Tool::ImageGeneration(ig) => {
            assert_eq!(ig.action, Some(ImageGenerationAction::Generate));
            assert_eq!(ig.background, Some(ImageGenerationBackground::Transparent));
            assert_eq!(ig.complexity, Some(ImageGenerationComplexity::High));
            assert_eq!(ig.input_fidelity, Some(ImageInputFidelity::High));
            assert_eq!(ig.model, Some(ImageGenerationModel::GptImage2_6Sunburst));
            assert_eq!(ig.moderation, Some(ImageModeration::Low));
            assert_eq!(ig.output_format, Some(ImageOutputFormat::Svg));
            assert_eq!(ig.quality, Some(ImageQuality::Xhigh));
            assert_eq!(ig.size, Some(ImageSize::Size1536x1024));
        }
        other => panic!("expected ImageGeneration, got {other:?}"),
    }
    assert!(matches!(tools[16], Tool::ApplyPatch(ref ap) if ap.allowed_callers == Some(vec![ToolCallerKind::Direct, ToolCallerKind::Programmatic])));

    let mcp_setting: Tool = roundtrip_strict(
        r#"{"type":"mcp","server_label":"s","allowed_tools":["a","b"],"require_approval":"never"}"#,
        "mcp_setting",
        false,
    );
    assert!(matches!(mcp_setting, Tool::Mcp(m) if matches!(m.require_approval, Some(McpRequireApproval::Setting(McpToolApprovalSetting::Never)))));
}

#[test]
fn all_31_input_items_and_response_instructions_roundtrip_strongly_typed() {
    let raw = json!([
        {"role": "user", "content": "hi"},
        {"type": "message", "role": "developer", "status": "completed", "content": [
            {"type": "input_text", "text": "rules", "prompt_cache_breakpoint": {"mode": "explicit", "ttl": "12h"}},
            {"type": "input_image", "image_url": "https://example.com/a.png", "detail": "original"},
            {"type": "input_file", "file_id": "file_1", "detail": "high"}
        ]},
        {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "phase": "commentary", "content": [
            {"type": "output_text", "text": "ok", "annotations": [], "logprobs": []},
            {"type": "refusal", "refusal": "no"}
        ]},
        {"type": "file_search_call", "id": "fs_1", "queries": ["q"], "status": "searching", "results": [
            {"file_id": "f1", "filename": "doc.md", "score": 0.8, "text": "hit", "attributes": {"k": "v", "n": 3, "f": 1.5, "b": false}}
        ]},
        {"type": "computer_call", "id": "cc_1", "call_id": "c_1", "pending_safety_checks": [], "status": "completed", "action": {"type": "double_click", "keys": null, "x": 12, "y": 34}},
        {"type": "computer_call_output", "call_id": "c_1", "output": {"type": "computer_screenshot", "file_id": "img_1"}},
        {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "find_in_page", "pattern": "rust"}, "results": [
            {"type": "text_result", "title": "Rust", "url": "https://rust-lang.org", "snippet": "fast"},
            {"type": "image_result", "caption": null, "image_url": "https://example.com/i.png", "source_website_url": "https://example.com", "thumbnail_url": null, "image_width": 640, "image_height": 480}
        ]},
        {"type": "function_call", "call_id": "fc_c", "name": "fn_a", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "fc_c", "output": [
            {"type": "input_image", "image_url": "https://example.com/tool.png"}
        ]},
        {"type": "tool_search_call", "arguments": {"q": "mail"}, "execution": "server"},
        {"type": "tool_search_output", "execution": "client", "tools": [{"type": "computer"}]},
        {"type": "additional_tools", "role": "developer", "tools": [{"type": "programmatic_tool_calling"}]},
        {"type": "configuration_update", "id": "cfg_1", "reasoning": {"effort": "xhigh"}, "text": {"format": {"type": "json_schema", "name": "s", "schema": {"type": "object"}, "strict": true}}},
        {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "sum"}], "content": [{"type": "reasoning_text", "text": "raw"}], "encrypted_content": "enc", "status": "completed"},
        {"type": "compaction", "encrypted_content": "cmp_enc", "id": "cmp_1"},
        {"type": "image_generation_call", "id": "ig_1", "result": null, "status": "failed", "error": {"code": "err", "message": "blocked", "param": null, "type": "safety", "moderation_details": {"categories": ["x"], "moderation_stage": "input"}}},
        {"type": "code_interpreter_call", "id": "ci_1", "code": null, "container_id": "cntr_1", "outputs": null, "status": "interpreting"},
        {"type": "shell_call", "call_id": "sh_c", "action": {"commands": ["ls"]}, "environment": {"type": "local", "skills": [{"name": "s", "description": "d", "path": "/tmp/s"}]}},
        {"type": "shell_call_output", "call_id": "sh_c", "output": [{"outcome": {"type": "exit", "exit_code": 0}, "stdout": "ok", "stderr": ""}]},
        {"type": "apply_patch_call", "call_id": "ap_c", "status": "in_progress", "operation": {"type": "create_file", "path": "a.rs", "diff": "+hi"}},
        {"type": "apply_patch_call_output", "call_id": "ap_c", "status": "failed", "output": "conflict"},
        {"type": "mcp_list_tools", "id": "ml_1", "server_label": "srv", "tools": [{"name": "t", "input_schema": {"type": "object"}}]},
        {"type": "mcp_approval_request", "id": "mar_1", "arguments": "{}", "name": "t", "server_label": "srv"},
        {"type": "mcp_approval_response", "approval_request_id": "mar_1", "approve": true},
        {"type": "mcp_call", "id": "mc_1", "arguments": "{}", "name": "t", "server_label": "srv", "status": "calling", "error": {"type": "mcp_protocol_error", "code": -32600, "message": "invalid"}},
        {"type": "custom_tool_call_output", "call_id": "ct_c", "output": "done"},
        {"type": "custom_tool_call", "call_id": "ct_c", "input": "raw", "name": "custom_t"},
        {"type": "compaction_trigger", "id": "tr_1"},
        {"id": "item_ref_1"},
        {"type": "program", "id": "p_1", "call_id": "pc_1", "code": "x=1", "fingerprint": "fp"},
        {"type": "program_output", "id": "po_1", "call_id": "pc_1", "result": "1", "status": "incomplete"}
    ]);

    let items: Vec<InputItem> = roundtrip_strict(&raw.to_string(), "input_items_all_31", false);
    assert_eq!(items.len(), 31);
    assert!(matches!(items[4], InputItem::ComputerCall(ref c) if matches!(c.action, Some(ComputerAction::DoubleClick { keys: None, x: 12, y: 34 }))));
    match &items[6] {
        InputItem::WebSearchCall(ws) => {
            assert_eq!(ws.status, WebSearchCallStatus::Completed);
            assert_eq!(
                ws.action,
                Some(WebSearchAction::FindInPage {
                    pattern: "rust".to_owned(),
                    url: None,
                })
            );
            assert!(matches!(
                ws.results.as_deref(),
                Some([WebSearchResult::TextResult { .. }, WebSearchResult::ImageResult { caption: None, thumbnail_url: None, .. }])
            ));
        }
        other => panic!("expected WebSearchCall, got {other:?}"),
    }
    match &items[3] {
        InputItem::FileSearchCall(fs) => {
            let attrs = fs.results.as_ref().unwrap()[0].attributes.as_ref().unwrap();
            assert_eq!(attrs.get("k"), Some(&FileSearchAttributeValue::String("v".to_owned())));
            assert_eq!(attrs.get("n"), Some(&FileSearchAttributeValue::Number(WireNumber::Int(3))));
            assert_eq!(attrs.get("b"), Some(&FileSearchAttributeValue::Bool(false)));
        }
        other => panic!("expected FileSearchCall, got {other:?}"),
    }
    assert!(matches!(items[15], InputItem::ImageGenerationCall(ref ig) if ig.status == ImageGenerationCallStatus::Failed && ig.error.as_ref().unwrap().moderation_details.as_ref().unwrap().moderation_stage == ImageModerationStage::Input));
    assert!(matches!(items[16], InputItem::CodeInterpreterCall(ref ci) if ci.status == CodeInterpreterCallStatus::Interpreting));
    assert!(matches!(items[19], InputItem::ApplyPatchCall(ref ap) if ap.status == ApplyPatchCallStatus::InProgress));
    assert!(matches!(items[20], InputItem::ApplyPatchCallOutput(ref ap) if ap.status == ApplyPatchCallOutputStatus::Failed));
    assert!(matches!(items[24], InputItem::McpCall(ref mc) if mc.status == Some(McpCallStatus::Calling)));
    assert!(matches!(items[30], InputItem::ProgramOutput(ref po) if po.status == ProgramOutputStatus::Incomplete));

    let resp_with_item_instructions: Response = serde_json::from_value(json!({
        "id": "resp_inst",
        "access_programs": {"cyber": "daybreak_blue"},
        "created_at": 1_752_100_704.25,
        "instructions": raw,
        "prompt": {
            "id": "pmpt_1",
            "variables": {
                "plain": "hello",
                "txt": {"type": "input_text", "text": "t"},
                "img": {"type": "input_image", "image_url": "https://example.com/x.png", "detail": "low"},
                "file": {"type": "input_file", "file_id": "file_2", "detail": "auto"}
            }
        },
        "tool_choice": {
            "type": "allowed_tools",
            "mode": "required",
            "tools": [
                {"type": "function", "name": "get_weather"},
                {"type": "mcp", "server_label": "deepwiki"},
                {"type": "image_generation"},
                {"type": "custom_dynamic_selector", "flag": true}
            ]
        },
        "output": [
            {"id": "at_1", "type": "additional_tools", "role": "critic", "tools": [{"type": "computer"}]}
        ]
    }))
    .unwrap();
    assert_eq!(
        resp_with_item_instructions.access_programs,
        Some(AccessPrograms {
            cyber: CyberAccessProgram::DaybreakBlue
        })
    );
    assert_eq!(
        resp_with_item_instructions.created_at,
        Some(UnixTimestamp::Fractional(1_752_100_704.25))
    );
    assert!(matches!(resp_with_item_instructions.instructions, Some(ResponseInstructions::Items(ref v)) if v.len() == 31));
    let vars = resp_with_item_instructions.prompt.as_ref().unwrap().variables.as_ref().unwrap();
    assert_eq!(vars.get("plain"), Some(&ResponsePromptVariable::Text("hello".to_owned())));
    assert!(matches!(vars.get("img"), Some(ResponsePromptVariable::Content(ResponseInputContent::InputImage { detail: Some(ImageDetail::Low), .. }))));
    assert!(matches!(vars.get("file"), Some(ResponsePromptVariable::Content(ResponseInputContent::InputFile { detail: Some(FileInputDetail::Auto), .. }))));
    match resp_with_item_instructions.tool_choice.as_ref().unwrap() {
        ToolChoice::Specific(SpecificToolChoice::AllowedTools { mode, tools }) => {
            assert_eq!(*mode, AllowedToolsMode::Required);
            assert_eq!(
                tools[0],
                AllowedToolDefinition::Known(AllowedToolSelector::Function {
                    name: "get_weather".to_owned()
                })
            );
            assert_eq!(
                tools[1],
                AllowedToolDefinition::Known(AllowedToolSelector::Mcp {
                    server_label: "deepwiki".to_owned(),
                    name: None
                })
            );
            assert_eq!(
                tools[2],
                AllowedToolDefinition::Known(AllowedToolSelector::ImageGeneration)
            );
            let mut expected_extra = BTreeMap::new();
            expected_extra.insert("type".to_owned(), json!("custom_dynamic_selector"));
            expected_extra.insert("flag".to_owned(), json!(true));
            assert_eq!(tools[3], AllowedToolDefinition::Other(expected_extra));
        }
        other => panic!("expected AllowedTools, got {other:?}"),
    }
    assert!(matches!(
        &resp_with_item_instructions.output[0],
        OutputItem::AdditionalTools(item) if item.role == AdditionalToolsOutputRole::Critic
    ));
}

#[test]
fn error_codes_cancelled_event_obfuscation_and_negative_typing_cases() {
    let codes = [
        ("server_error", ResponseErrorCode::ServerError),
        ("rate_limit_exceeded", ResponseErrorCode::RateLimitExceeded),
        ("invalid_prompt", ResponseErrorCode::InvalidPrompt),
        ("data_residency_mismatch", ResponseErrorCode::DataResidencyMismatch),
        ("bio_policy", ResponseErrorCode::BioPolicy),
        ("misalignment_policy_violation", ResponseErrorCode::MisalignmentPolicyViolation),
        ("vector_store_timeout", ResponseErrorCode::VectorStoreTimeout),
        ("invalid_image", ResponseErrorCode::InvalidImage),
        ("invalid_image_format", ResponseErrorCode::InvalidImageFormat),
        ("invalid_base64_image", ResponseErrorCode::InvalidBase64Image),
        ("invalid_image_url", ResponseErrorCode::InvalidImageUrl),
        ("image_too_large", ResponseErrorCode::ImageTooLarge),
        ("image_too_small", ResponseErrorCode::ImageTooSmall),
        ("image_parse_error", ResponseErrorCode::ImageParseError),
        ("image_content_policy_violation", ResponseErrorCode::ImageContentPolicyViolation),
        ("invalid_image_mode", ResponseErrorCode::InvalidImageMode),
        ("image_file_too_large", ResponseErrorCode::ImageFileTooLarge),
        ("unsupported_image_media_type", ResponseErrorCode::UnsupportedImageMediaType),
        ("empty_image_file", ResponseErrorCode::EmptyImageFile),
        ("failed_to_download_image", ResponseErrorCode::FailedToDownloadImage),
        ("image_file_not_found", ResponseErrorCode::ImageFileNotFound),
    ];
    for (wire, expected) in codes {
        let parsed: ResponseErrorCode = serde_json::from_value(json!(wire)).unwrap();
        assert_eq!(parsed, expected);
    }

    let cancelled: ResponsesStreamEvent = roundtrip_strict(
        r#"{"type":"response.cancelled","response":{"id":"resp_c","status":"cancelled","output":[],"tools":[]},"sequence_number":4}"#,
        "sse.cancelled",
        false,
    );
    assert!(matches!(cancelled, ResponsesStreamEvent::Cancelled { response, sequence_number: 4 } if response.status == ResponseStatus::Cancelled));

    let obf: ResponsesStreamEvent = roundtrip_strict(
        r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"hi","logprobs":[],"obfuscation":"pad_xyz","sequence_number":2}"#,
        "sse.obfuscation",
        false,
    );
    assert!(matches!(obf, ResponsesStreamEvent::OutputTextDelta { obfuscation: Some(ref s), .. } if s == "pad_xyz"));

    // Negative strong-typing rejections
    assert!(serde_json::from_str::<OutputItem>(r#"{"id":"fco_1","type":"function_call_output","output":{"bad":1}}"#).is_err());
    assert!(serde_json::from_str::<OutputItem>(r#"{"id":"fs_1","type":"file_search_call","queries":[],"results":[{"attributes":{"nested":{"a":1}}}]}"#).is_err());
    assert!(serde_json::from_str::<InputItem>(r#"{"type":123}"#).is_err());
    assert!(serde_json::from_str::<InputItem>(r#"{}"#).is_err());

    // Compact items, ResponsesToolCall subset, Reasoning helpers, OutputItem identity/replay, and Display.
    let compact = CompactItem::Message {
        id: Some("msg_c1".to_owned()),
        role: CompactMessageRole::User,
        content: CompactMessageContent::Blocks(vec![
            CompactContentBlock::InputText { text: "hi".to_owned() },
            CompactContentBlock::Refusal { refusal: "no".to_owned() },
        ]),
        status: Some(ItemStatus::Completed),
        phase: None,
    };
    let compact_rt: CompactItem =
        serde_json::from_str(&serde_json::to_string(&compact).unwrap()).unwrap();
    assert_eq!(compact_rt, compact);

    let custom = CustomToolCall {
        call_id: "call_c1".to_owned(),
        input: "SELECT 1".to_owned(),
        name: "sql".to_owned(),
        id: None,
        is_async: None,
        caller: None,
        namespace: None,
    };
    assert_eq!(
        ResponsesToolCall::CustomToolCall(custom.clone()).identity(),
        (Some("call_c1"), "custom_tool_call")
    );
    assert_eq!(
        OutputItem::CustomToolCall(custom).identity(),
        (Some("call_c1"), "custom_tool_call")
    );
    assert_eq!(OutputItem::Unknown.identity(), (None, "unknown"));

    let mut input_reasoning = InputReasoningItem::synthesized("sum");
    input_reasoning.content = Some(vec![ReasoningTextContent::new("body")]);
    input_reasoning.status = Some(ItemStatus::Completed);
    assert!(!input_reasoning.is_empty());
    assert!(InputReasoningItem::default().is_empty());
    assert_eq!(input_reasoning.plain_text(), "sum\nbody");
    assert_eq!(input_reasoning.for_input_replay().status, None);

    let out_reasoning = OutputItem::Reasoning(ReasoningItem {
        id: "rs_1".to_owned(),
        summary: vec![SummaryTextContent::new("s")],
        content: Vec::new(),
        encrypted_content: None,
        status: Some(ItemStatus::Completed),
    });
    assert!(matches!(
        out_reasoning.for_input_replay(),
        OutputItem::Reasoning(ref r) if r.status.is_none()
    ));
    assert!(AssistantPhase::Commentary.is_nonterminal());
    assert!(!AssistantPhase::FinalAnswer.is_nonterminal());
    assert_eq!(format!("{}", AssistantPhase::Commentary), "commentary");
}

fn strip_local_gateway_telemetry(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    obj.remove("timings");
    if let Some(details) = obj
        .get_mut("usage")
        .and_then(Value::as_object_mut)
        .and_then(|u| u.get_mut("input_tokens_details"))
        .and_then(Value::as_object_mut)
    {
        for key in [
            "prefix_tokens",
            "state_source",
            "lost_state",
            "reuse_end",
            "reuse_end_tokens",
        ] {
            details.remove(key);
        }
    }
    if let Some(nested) = obj.get_mut("response") {
        strip_local_gateway_telemetry(nested);
    }
}

#[test]
fn live_captured_responses_and_sse_frames_match_types_and_values() {
    let Ok(path) = env::var("AELITA_LIVE_CAPTURE_PATH") else {
        return;
    };
    let raw = fs::read_to_string(&path).expect("read AELITA_LIVE_CAPTURE_PATH");
    let entries: Vec<Value> = serde_json::from_str(&raw).expect("parse capture array");
    let mut unary_checked = 0usize;
    let mut sse_checked = 0usize;
    let mut req_checked = 0usize;

    for entry in &entries {
        let endpoint = entry["endpoint"].as_str().unwrap();
        let case = entry["case"].as_str().unwrap();
        let req_raw = serde_json::to_string(&entry["request"]).unwrap();
        let _: CreateResponseRequest =
            roundtrip_strict(&req_raw, &format!("live.{endpoint}.{case}.request"), false);
        req_checked += 1;

        if entry["status"].as_u64() != Some(200) {
            let err_body: ErrorResponse =
                serde_json::from_str(entry["body"].as_str().unwrap()).unwrap();
            assert!(!err_body.error.message.is_empty());
            continue;
        }
        let body = entry["body"].as_str().unwrap();
        if body.contains("data: ") {
            for (idx, line) in body.lines().enumerate() {
                let Some(payload) = line.strip_prefix("data: ") else {
                    continue;
                };
                let mut expected: Value = serde_json::from_str(payload).unwrap();
                strip_local_gateway_telemetry(&mut expected);
                let parsed: ResponsesStreamEvent = serde_json::from_str(payload).unwrap();
                assert!(!matches!(parsed, ResponsesStreamEvent::Unknown), "unknown SSE at {endpoint}.{case}[{idx}]: {payload}");
                let actual = serde_json::to_value(&parsed).unwrap();
                assert_json_types_and_values(
                    &expected,
                    &actual,
                    &format!("live.{endpoint}.{case}.sse[{idx}]"),
                    true,
                );
                sse_checked += 1;
            }
        } else {
            let mut expected: Value = serde_json::from_str(body).unwrap();
            strip_local_gateway_telemetry(&mut expected);
            let parsed: Response = serde_json::from_str(body).unwrap();
            let actual = serde_json::to_value(&parsed).unwrap();
            assert_json_types_and_values(
                &expected,
                &actual,
                &format!("live.{endpoint}.{case}.response"),
                true,
            );
            unary_checked += 1;
        }
    }
    assert_eq!(req_checked, 6);
    assert_eq!(unary_checked, 2);
    assert_eq!(sse_checked, 43);
}
