#![allow(clippy::unwrap_used, clippy::panic, clippy::str_to_string, clippy::string_slice)]

use std::{env, fs};

use aelita_protocol::openai::completions::request::CreateChatCompletionRequest;
use aelita_protocol::openai::completions::types::{
    AssistantRole, ChatCompletionAnnotation, ChatCompletionChunkObject, ChatCompletionDeleted,
    ChatCompletionDeletedObject, ChatCompletionMessageToolCall, ChatCompletionObject,
    ChatCompletionResponse, ChatCompletionStreamResponse, FinishReason, Role, ServiceTier,
    ToolCallType,
};
use aelita_protocol::openai::errors::{
    ErrorCode, ErrorResponse, MisalignmentErrorType, RetryAfterHeaders,
};
use aelita_protocol::openai::models::{ModelDeleted, ModelsListResponse};
use aelita_protocol::openai::responses::events::RoutingHeaders;
use aelita_protocol::openai::utils::ModerationOutcome;
use serde_json::{Value, json};

#[test]
fn real_openai_chat_completion_recorded_snapshot_field_by_field() {
    let raw = r#"{
      "id": "chatcmpl-A6zyLEtubMlUvGplOmr92S0mK0kiG",
      "object": "chat.completion",
      "created": 1726231553,
      "model": "gpt-4o-2024-08-06",
      "choices": [
        {
          "index": 0,
          "message": {
            "role": "assistant",
            "content": "{\"first\":{\"baz\":true},\"second\":{\"baz\":false}}",
            "refusal": null
          },
          "logprobs": null,
          "finish_reason": "stop"
        }
      ],
      "usage": {
        "prompt_tokens": 167,
        "completion_tokens": 13,
        "total_tokens": 180,
        "completion_tokens_details": {
          "reasoning_tokens": 0
        }
      },
      "system_fingerprint": "fp_143bb8492c"
    }"#;

    let resp: ChatCompletionResponse = serde_json::from_str(raw).unwrap();
    assert_eq!(resp.id, "chatcmpl-A6zyLEtubMlUvGplOmr92S0mK0kiG");
    assert_eq!(resp.object, ChatCompletionObject::ChatCompletion);
    assert_eq!(resp.created, 1_726_231_553);
    assert_eq!(resp.model, "gpt-4o-2024-08-06");
    assert_eq!(resp.system_fingerprint.as_deref(), Some("fp_143bb8492c"));
    assert_eq!(resp.service_tier, None);
    assert_eq!(resp.metadata, None);
    assert_eq!(resp.moderation, None);
    assert_eq!(resp.choices.len(), 1);

    let choice = &resp.choices[0];
    assert_eq!(choice.index, 0);
    assert_eq!(choice.logprobs, None);
    assert_eq!(choice.finish_reason, Some(FinishReason::Stop));
    assert_eq!(choice.message.role, AssistantRole::Assistant);
    assert_eq!(
        choice.message.content.as_deref(),
        Some(r#"{"first":{"baz":true},"second":{"baz":false}}"#)
    );
    assert_eq!(choice.message.refusal, None);
    assert_eq!(choice.message.annotations, None);
    assert_eq!(choice.message.audio, None);
    assert_eq!(choice.message.tool_calls, None);

    let usage = resp.usage.as_ref().unwrap();
    assert_eq!(usage.prompt_tokens, 167);
    assert_eq!(usage.completion_tokens, 13);
    assert_eq!(usage.total_tokens, 180);
    assert_eq!(
        usage
            .completion_tokens_details
            .as_ref()
            .unwrap()
            .reasoning_tokens,
        Some(0)
    );
}

#[test]
fn real_openai_chat_completion_streaming_logprobs_and_refusal_snapshots() {
    let content_chunks = [
        r#"{"id":"chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76","object":"chat.completion.chunk","created":1723031665,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_845eaabc1f","choices":[{"index":0,"delta":{"role":"assistant","content":"","refusal":null},"logprobs":{"content":[],"refusal":null},"finish_reason":null}]}"#,
        r#"{"id":"chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76","object":"chat.completion.chunk","created":1723031665,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_845eaabc1f","choices":[{"index":0,"delta":{"content":"{\""},"logprobs":{"content":[{"token":"{\"","logprob":-0.0036115935,"bytes":[123,34],"top_logprobs":[]}],"refusal":null},"finish_reason":null}]}"#,
        r#"{"id":"chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76","object":"chat.completion.chunk","created":1723031665,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_845eaabc1f","choices":[{"index":0,"delta":{"content":"San Francisco"},"logprobs":{"content":[{"token":"San Francisco","logprob":-0.00003190179,"bytes":[83,97,110,32,70,114,97,110,99,105,115,99,111],"top_logprobs":[]}],"refusal":null},"finish_reason":null}]}"#,
        r#"{"id":"chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76","object":"chat.completion.chunk","created":1723031665,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_845eaabc1f","choices":[{"index":0,"delta":{},"logprobs":null,"finish_reason":"stop"}]}"#,
        r#"{"id":"chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76","object":"chat.completion.chunk","created":1723031665,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_845eaabc1f","choices":[],"usage":{"prompt_tokens":17,"completion_tokens":10,"total_tokens":27}}"#,
    ];

    let parsed: Vec<ChatCompletionStreamResponse> = content_chunks
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();

    assert_eq!(parsed[0].id, "chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76");
    assert_eq!(
        parsed[0].object,
        Some(ChatCompletionChunkObject::ChatCompletionChunk)
    );
    assert_eq!(parsed[0].created, 1_723_031_665);
    assert_eq!(parsed[0].choices[0].delta.role, Some(Role::Assistant));
    assert_eq!(parsed[0].choices[0].delta.content.as_deref(), Some(""));
    assert!(
        parsed[0].choices[0]
            .logprobs
            .as_ref()
            .unwrap()
            .content
            .as_ref()
            .unwrap()
            .is_empty()
    );

    let tok = &parsed[1].choices[0]
        .logprobs
        .as_ref()
        .unwrap()
        .content
        .as_ref()
        .unwrap()[0];
    assert_eq!(tok.token, "{\"");
    assert!((tok.logprob - (-0.003_611_593_5)).abs() < 1e-12);
    assert_eq!(tok.bytes, Some(vec![123, 34]));
    assert!(tok.top_logprobs.is_empty());

    assert_eq!(parsed[3].choices[0].finish_reason, Some(FinishReason::Stop));
    assert!(parsed[4].choices.is_empty());
    let usage = parsed[4].usage.as_ref().unwrap();
    assert_eq!(usage.prompt_tokens, 17);
    assert_eq!(usage.completion_tokens, 10);
    assert_eq!(usage.total_tokens, 27);

    let refusal_chunk = r#"{"id":"chatcmpl-9tZXGacdbmJYO8K50haE4OauaJmPn","object":"chat.completion.chunk","created":1723031666,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_2a322c9ffc","choices":[{"index":0,"delta":{"refusal":"I'm"},"logprobs":{"content":null,"refusal":[{"token":"I'm","logprob":-0.0020705638,"bytes":[73,39,109],"top_logprobs":[]}]},"finish_reason":null}]}"#;
    let rchunk: ChatCompletionStreamResponse = serde_json::from_str(refusal_chunk).unwrap();
    assert_eq!(rchunk.choices[0].delta.refusal.as_deref(), Some("I'm"));
    let rlp = &rchunk.choices[0]
        .logprobs
        .as_ref()
        .unwrap()
        .refusal
        .as_ref()
        .unwrap()[0];
    assert_eq!(rlp.token, "I'm");
    assert!((rlp.logprob - (-0.002_070_563_8)).abs() < 1e-12);
    assert_eq!(rlp.bytes, Some(vec![73, 39, 109]));
}

#[test]
fn real_openai_chat_completion_full_fields_tool_calls_audio_annotations_moderation() {
    let raw = r#"{
      "id": "chatcmpl-full-2026",
      "object": "chat.completion",
      "created": 1764770000,
      "model": "gpt-5.4",
      "service_tier": "priority",
      "system_fingerprint": "fp_2026",
      "metadata": {"env": "prod", "trace": "t1"},
      "moderation": {
        "input": {
          "type": "moderation_results",
          "model": "omni-moderation-latest",
          "results": [{
            "type": "moderation_result",
            "model": "omni-moderation-latest",
            "flagged": false,
            "categories": {"violence": false},
            "category_applied_input_types": {"violence": ["text"]},
            "category_scores": {"violence": 0.0001}
          }]
        },
        "output": {
          "type": "error",
          "code": "skipped",
          "message": "not run"
        }
      },
      "choices": [
        {
          "index": 0,
          "finish_reason": "tool_calls",
          "logprobs": {
            "content": [{
              "token": "ok",
              "bytes": [111, 107],
              "logprob": -0.05,
              "top_logprobs": [{"token": "ok", "bytes": [111, 107], "logprob": -0.05}]
            }],
            "refusal": null
          },
          "message": {
            "role": "assistant",
            "content": "See reference.",
            "refusal": null,
            "reasoning_content": "step 1",
            "annotations": [
              {
                "type": "url_citation",
                "url_citation": {
                  "start_index": 4,
                  "end_index": 13,
                  "title": "Docs",
                  "url": "https://example.com/docs"
                }
              }
            ],
            "audio": {
              "id": "audio_01",
              "data": "UklGRg==",
              "expires_at": 1764773600,
              "transcript": "See reference."
            },
            "function_call": {
              "name": "legacy_fn",
              "arguments": "{}"
            },
            "tool_calls": [
              {
                "id": "call_fn_1",
                "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"Tokyo\"}"}
              },
              {
                "id": "call_custom_1",
                "type": "custom",
                "custom": {"name": "sql_exec", "input": "SELECT 42"}
              }
            ]
          }
        }
      ],
      "usage": {
        "prompt_tokens": 200,
        "completion_tokens": 50,
        "total_tokens": 250,
        "prompt_tokens_details": {
          "cached_tokens": 120,
          "cache_write_tokens": 30,
          "audio_tokens": 10,
          "image_tokens": 40,
          "text_tokens": 150
        },
        "completion_tokens_details": {
          "accepted_prediction_tokens": 5,
          "audio_tokens": 8,
          "reasoning_tokens": 20,
          "rejected_prediction_tokens": 2,
          "text_tokens": 22
        }
      }
    }"#;

    let resp: ChatCompletionResponse = serde_json::from_str(raw).unwrap();
    assert_eq!(resp.service_tier, Some(ServiceTier::Priority));
    assert_eq!(
        resp.metadata
            .as_ref()
            .unwrap()
            .get("env")
            .map(String::as_str),
        Some("prod")
    );

    let mod_info = resp.moderation.as_ref().unwrap();
    match &mod_info.input {
        ModerationOutcome::ModerationResults { model, results } => {
            assert_eq!(model, "omni-moderation-latest");
            assert_eq!(results.len(), 1);
            assert!(!results[0].flagged);
            assert_eq!(results[0].categories.get("violence"), Some(&false));
        }
        other => panic!("expected ModerationResults, got {other:?}"),
    }
    match &mod_info.output {
        ModerationOutcome::Error { code, message } => {
            assert_eq!(code, "skipped");
            assert_eq!(message, "not run");
        }
        other => panic!("expected Error, got {other:?}"),
    }

    let msg = &resp.choices[0].message;
    assert_eq!(msg.reasoning(), Some("step 1"));
    match &msg.annotations.as_ref().unwrap()[0] {
        ChatCompletionAnnotation::UrlCitation(ann) => {
            let url_citation = &ann.url_citation;
            assert_eq!(url_citation.start_index, 4);
            assert_eq!(url_citation.end_index, 13);
            assert_eq!(url_citation.title, "Docs");
            assert_eq!(url_citation.url, "https://example.com/docs");
        }
        other => panic!("expected UrlCitation, got {other:?}"),
    }
    let audio = msg.audio.as_ref().unwrap();
    assert_eq!(audio.id, "audio_01");
    assert_eq!(audio.data, "UklGRg==");
    assert_eq!(audio.expires_at, 1_764_773_600);
    assert_eq!(audio.transcript, "See reference.");
    assert_eq!(msg.function_call.as_ref().unwrap().name, "legacy_fn");

    let calls = msg.tool_calls.as_ref().unwrap();
    assert_eq!(calls.len(), 2);
    match &calls[0] {
        ChatCompletionMessageToolCall::Function(call) => {
            assert_eq!(call.id, "call_fn_1");
            assert_eq!(call.function.name, "get_weather");
            assert_eq!(call.function.arguments, r#"{"city":"Tokyo"}"#);
        }
        other => panic!("expected Function tool call, got {other:?}"),
    }
    match &calls[1] {
        ChatCompletionMessageToolCall::Custom(call) => {
            assert_eq!(call.id, "call_custom_1");
            assert_eq!(call.custom.name, "sql_exec");
            assert_eq!(call.custom.input, "SELECT 42");
        }
        other => panic!("expected Custom tool call, got {other:?}"),
    }

    let usage = resp.usage.as_ref().unwrap();
    assert_eq!(usage.cache_read_tokens(), 120);
    assert_eq!(usage.cache_write_tokens(), 30);
    let ptd = usage.prompt_tokens_details.as_ref().unwrap();
    assert_eq!(ptd.audio_tokens, Some(10));
    assert_eq!(ptd.image_tokens, Some(40));
    assert_eq!(ptd.text_tokens, Some(150));
    let ctd = usage.completion_tokens_details.as_ref().unwrap();
    assert_eq!(ctd.accepted_prediction_tokens, Some(5));
    assert_eq!(ctd.audio_tokens, Some(8));
    assert_eq!(ctd.reasoning_tokens, Some(20));
    assert_eq!(ctd.rejected_prediction_tokens, Some(2));
    assert_eq!(ctd.text_tokens, Some(22));

    let chunk_custom = r#"{"id":"chatcmpl-c1","object":"chat.completion.chunk","created":1764770001,"model":"gpt-5.4","obfuscation":"ab12","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_custom_1","type":"custom","custom":{"name":"sql_exec","input":"SELECT"}}]},"finish_reason":null}]}"#;
    let cc: ChatCompletionStreamResponse = serde_json::from_str(chunk_custom).unwrap();
    assert_eq!(cc.obfuscation.as_deref(), Some("ab12"));
    let tc = &cc.choices[0].delta.tool_calls.as_ref().unwrap()[0];
    assert_eq!(tc.r#type, Some(ToolCallType::Custom));
    assert_eq!(
        tc.custom.as_ref().unwrap().name.as_deref(),
        Some("sql_exec")
    );
    assert_eq!(tc.custom.as_ref().unwrap().input.as_deref(), Some("SELECT"));
}

#[test]
fn real_openai_models_deleted_and_error_with_misalignment() {
    let models_raw = r#"{
      "object": "list",
      "data": [
        {"id": "gpt-4o-2024-08-06", "object": "model", "created": 1722814719, "owned_by": "system", "shutdown_date": null}
      ]
    }"#;
    let models: ModelsListResponse = serde_json::from_str(models_raw).unwrap();
    assert_eq!(models.object, "list");
    assert_eq!(models.data.len(), 1);
    assert_eq!(models.data[0].id, "gpt-4o-2024-08-06");
    assert_eq!(models.data[0].created, 1_722_814_719);
    assert_eq!(models.data[0].owned_by, "system");
    assert_eq!(models.data[0].shutdown_date, None);

    let del_chat: ChatCompletionDeleted = serde_json::from_str(
        r#"{"id":"chatcmpl-123","deleted":true,"object":"chat.completion.deleted"}"#,
    )
    .unwrap();
    assert_eq!(del_chat.id, "chatcmpl-123");
    assert!(del_chat.deleted);
    assert_eq!(
        del_chat.object,
        ChatCompletionDeletedObject::ChatCompletionDeleted
    );

    let del_model: ModelDeleted =
        serde_json::from_str(r#"{"id":"ft:gpt-4o","deleted":true,"object":"model"}"#).unwrap();
    assert!(del_model.deleted);

    let err_raw = r#"{
      "error": {
        "message": "Action blocked by safety monitor",
        "type": "invalid_request_error",
        "param": "input",
        "code": "misalignment_policy_violation",
        "misalignment": {
          "detailed_explanation": "Unintended exfiltration",
          "error_type": "potentially_unintended_data_transfer",
          "review_target": "call_1",
          "steer": {"message": "Confirm with user first"}
        },
        "headers": {"Retry-After": "12", "x-ratelimit-reset-tokens": "4s"}
      }
    }"#;
    let err: ErrorResponse = serde_json::from_str(err_raw).unwrap();
    assert_eq!(
        err.error.code,
        Some(ErrorCode::Text("misalignment_policy_violation".to_owned()))
    );
    assert_eq!(err.error.param.as_deref(), Some("input"));
    assert_eq!(
        err.error.error_type.as_deref(),
        Some("invalid_request_error")
    );
    let mis = err.error.misalignment.as_ref().unwrap();
    assert_eq!(
        mis.error_type,
        Some(MisalignmentErrorType::PotentiallyUnintendedDataTransfer)
    );
    assert_eq!(mis.review_target.as_deref(), Some("call_1"));
    assert_eq!(
        mis.steer.as_ref().unwrap().message,
        "Confirm with user first"
    );
    let hdr = err.error.headers.as_ref().unwrap();
    assert_eq!(hdr.retry_after.as_deref(), Some("12"));
    assert_eq!(hdr.x_ratelimit_reset_tokens.as_deref(), Some("4s"));
}

#[test]
fn retry_after_and_routing_headers_json_roundtrip_preserves_all_fields() {
    let original = RetryAfterHeaders {
        retry_after: Some("12".to_owned()),
        retry_after_ms: Some("1250".to_owned()),
        x_ratelimit_reset_requests: Some("2s".to_owned()),
        x_ratelimit_reset_tokens: Some("4s".to_owned()),
    };

    let serialized_val: Value = serde_json::to_value(&original).unwrap();
    let obj = serialized_val.as_object().unwrap();
    assert_eq!(obj.len(), 4);
    assert_eq!(obj.get("retry-after").and_then(Value::as_str), Some("12"));
    assert_eq!(
        obj.get("retry-after-ms").and_then(Value::as_str),
        Some("1250")
    );
    assert_eq!(
        obj.get("x-ratelimit-reset-requests")
            .and_then(Value::as_str),
        Some("2s")
    );
    assert_eq!(
        obj.get("x-ratelimit-reset-tokens").and_then(Value::as_str),
        Some("4s")
    );

    let json = serde_json::to_string(&original).unwrap();
    let roundtripped: RetryAfterHeaders = serde_json::from_str(&json).unwrap();
    assert_eq!(roundtripped, original);

    let mixed_case = r#"{
        "Retry-After": "12",
        "RETRY-AFTER-MS": "1250",
        "X-RateLimit-Reset-Requests": "2s",
        "X-RateLimit-Reset-Tokens": "4s",
        "X-Unknown-Header": "ignored"
    }"#;
    let parsed_mixed: RetryAfterHeaders = serde_json::from_str(mixed_case).unwrap();
    assert_eq!(parsed_mixed, original);

    let partial = RetryAfterHeaders {
        retry_after: Some("5".to_owned()),
        ..RetryAfterHeaders::default()
    };
    let partial_val: Value = serde_json::to_value(&partial).unwrap();
    assert_eq!(partial_val.as_object().unwrap().len(), 1);
    assert_eq!(
        serde_json::from_value::<RetryAfterHeaders>(partial_val).unwrap(),
        partial
    );

    let routing = RoutingHeaders {
        turn_state: Some("turn_xyz".to_owned()),
    };
    let routing_json = serde_json::to_string(&routing).unwrap();
    assert_eq!(routing_json, r#"{"x-codex-turn-state":"turn_xyz"}"#);
    let routing_rt: RoutingHeaders = serde_json::from_str(&routing_json).unwrap();
    assert_eq!(routing_rt, routing);
}

const OFFICIAL_COMPLETION_DOC: &str = include_str!("../../../Doc/References/openai/completion.md");

const LOCAL_PROMPT_DETAILS_TELEMETRY_KEYS: &[&str] = &[
    "prefix_tokens",
    "state_source",
    "lost_state",
    "reuse_end",
    "reuse_end_tokens",
];

fn extract_completion_doc_requests(doc: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(fence) = rest.find("```http") {
        let after = &rest[fence + "```http".len()..];
        let end = after.find("```").unwrap();
        let block = &after[..end];
        if let Some(d_pos) = block.find("-d '") {
            let after_d = &block[d_pos + 4..];
            let close = after_d.rfind('\'').unwrap();
            let raw = after_d[..close].trim();
            out.push(serde_json::from_str(raw).unwrap());
        }
        rest = &after[end + 3..];
    }
    out
}

fn extract_completion_doc_responses_and_chunks(doc: &str) -> (Vec<Value>, Vec<Value>) {
    let mut responses = Vec::new();
    let mut chunks = Vec::new();
    let mut rest = doc;
    while let Some(hdr) = rest.find("#### Response example") {
        let after_hdr = &rest[hdr + "#### Response example".len()..];
        let fence = after_hdr.find("```json").unwrap();
        let after_fence = &after_hdr[fence + "```json".len()..];
        let end = after_fence.find("```").unwrap();
        let body = after_fence[..end].trim();
        if body.starts_with("data:") {
            for line in body.lines() {
                if let Some(payload) = line.strip_prefix("data:") {
                    let trimmed = payload.trim();
                    if trimmed != "[DONE]" {
                        chunks.push(serde_json::from_str(trimmed).unwrap());
                    }
                }
            }
        } else {
            responses.push(serde_json::from_str(body).unwrap());
        }
        rest = &after_fence[end + 3..];
    }
    (responses, chunks)
}

fn assert_json_types_and_values(expected: &Value, actual: &Value, path: &str, ignore_nulls: bool) {
    match (expected, actual) {
        (Value::Null, Value::Null) => {}
        (Value::Null, _) if ignore_nulls => {}
        (Value::Bool(eb), Value::Bool(ab)) => assert_eq!(eb, ab, "bool mismatch at {path}"),
        (Value::String(es), Value::String(as_)) => assert_eq!(es, as_, "string mismatch at {path}"),
        (Value::Number(en), Value::Number(an)) => {
            assert_eq!(en.is_u64(), an.is_u64(), "u64 kind mismatch at {path}: {en} vs {an}");
            assert_eq!(en.is_i64(), an.is_i64(), "i64 kind mismatch at {path}: {en} vs {an}");
            assert_eq!(en.is_f64(), an.is_f64(), "f64 kind mismatch at {path}: {en} vs {an}");
            assert_eq!(en, an, "number mismatch at {path}");
        }
        (Value::Array(ea), Value::Array(aa)) => {
            assert_eq!(ea.len(), aa.len(), "array length mismatch at {path}");
            for (idx, (ev, av)) in ea.iter().zip(aa.iter()).enumerate() {
                assert_json_types_and_values(ev, av, &format!("{path}[{idx}]"), ignore_nulls);
            }
        }
        (Value::Object(em), Value::Object(am)) => {
            for (k, ev) in em {
                if ignore_nulls && ev.is_null() {
                    continue;
                }
                let av = am
                    .get(k)
                    .unwrap_or_else(|| panic!("missing key {path}.{k} in actual: {actual}"));
                assert_json_types_and_values(ev, av, &format!("{path}.{k}"), ignore_nulls);
            }
            for (k, av) in am {
                if !em.contains_key(k) {
                    if ignore_nulls && av.is_null() {
                        continue;
                    }
                    panic!("unexpected key {path}.{k} = {av}");
                }
            }
        }
        (exp, act) => panic!("JSON type mismatch at {path}: expected {exp}, got {act}"),
    }
}

fn strip_local_chat_telemetry(value: &Value) -> Value {
    let mut cloned = value.clone();
    if let Some(obj) = cloned.as_object_mut() {
        obj.remove("metrics");
        obj.remove("timings");
        if let Some(ptd) = obj
            .get_mut("usage")
            .and_then(Value::as_object_mut)
            .and_then(|u| u.get_mut("prompt_tokens_details"))
            .and_then(Value::as_object_mut)
        {
            for key in LOCAL_PROMPT_DETAILS_TELEMETRY_KEYS {
                ptd.remove(*key);
            }
        }
    }
    cloned
}

#[test]
fn official_openai_completion_md_requests_responses_and_sse_exact_roundtrip() {
    let requests = extract_completion_doc_requests(OFFICIAL_COMPLETION_DOC);
    let (responses, chunks) = extract_completion_doc_responses_and_chunks(OFFICIAL_COMPLETION_DOC);
    assert_eq!(requests.len(), 5, "expected 5 cURL requests in completion.md");
    assert_eq!(responses.len(), 4, "expected 4 JSON responses in completion.md");
    assert_eq!(chunks.len(), 3, "expected 3 SSE chunks in completion.md");

    for (idx, expected) in requests.iter().enumerate() {
        let parsed: CreateChatCompletionRequest = serde_json::from_value(expected.clone())
            .unwrap_or_else(|e| panic!("completion.md request[{idx}] deserialize failed: {e}"));
        let roundtripped = serde_json::to_value(&parsed).unwrap();
        assert_json_types_and_values(
            expected,
            &roundtripped,
            &format!("completion.md.request[{idx}]"),
            false,
        );
    }

    for (idx, expected) in responses.iter().enumerate() {
        let parsed: ChatCompletionResponse = serde_json::from_value(expected.clone())
            .unwrap_or_else(|e| panic!("completion.md response[{idx}] deserialize failed: {e}"));
        assert_eq!(parsed.object, ChatCompletionObject::ChatCompletion);
        assert_eq!(parsed.choices[0].message.role, AssistantRole::Assistant);
        let roundtripped = serde_json::to_value(&parsed).unwrap();
        assert_json_types_and_values(
            expected,
            &roundtripped,
            &format!("completion.md.response[{idx}]"),
            true,
        );
    }

    for (idx, expected) in chunks.iter().enumerate() {
        let parsed: ChatCompletionStreamResponse = serde_json::from_value(expected.clone())
            .unwrap_or_else(|e| panic!("completion.md chunk[{idx}] deserialize failed: {e}"));
        assert_eq!(
            parsed.object,
            Some(ChatCompletionChunkObject::ChatCompletionChunk)
        );
        let roundtripped = serde_json::to_value(&parsed).unwrap();
        assert_json_types_and_values(
            expected,
            &roundtripped,
            &format!("completion.md.chunk[{idx}]"),
            true,
        );
    }
}

#[test]
fn openai_completion_strong_typing_rejects_invalid_mutations_of_doc_payloads() {
    let requests = extract_completion_doc_requests(OFFICIAL_COMPLETION_DOC);
    let (responses, chunks) = extract_completion_doc_responses_and_chunks(OFFICIAL_COMPLETION_DOC);

    // ultrafast is Responses-only; Chat Completions rejects it and rejects unknown top-level keys.
    let mut bad_tier = requests[0].clone();
    bad_tier["service_tier"] = json!("ultrafast");
    assert!(serde_json::from_value::<CreateChatCompletionRequest>(bad_tier).is_err());

    let mut unknown_key = requests[0].clone();
    unknown_key["unknown_field"] = json!(1);
    assert!(serde_json::from_value::<CreateChatCompletionRequest>(unknown_key).is_err());

    // prompt_cache_options.ttl only permits "30m", while per-block breakpoint permits "30m" or "12h".
    let mut bad_cache_ttl = requests[0].clone();
    bad_cache_ttl["prompt_cache_options"] = json!({"mode": "explicit", "ttl": "12h"});
    assert!(serde_json::from_value::<CreateChatCompletionRequest>(bad_cache_ttl).is_err());

    let mut valid_cache = requests[0].clone();
    valid_cache["prompt_cache_options"] = json!({"mode": "explicit", "ttl": "30m"});
    valid_cache["messages"][0]["content"] = json!([{
        "type": "text",
        "text": "You are a helpful assistant.",
        "prompt_cache_breakpoint": {"mode": "explicit", "ttl": "12h"}
    }]);
    let parsed_cache: CreateChatCompletionRequest =
        serde_json::from_value(valid_cache.clone()).unwrap();
    assert_json_types_and_values(
        &valid_cache,
        &serde_json::to_value(&parsed_cache).unwrap(),
        "completion.cache_breakpoint",
        false,
    );

    // image_url.detail accepts "original" and rejects unsupported strings.
    let mut orig_detail = requests[2].clone();
    orig_detail["messages"][0]["content"][1]["image_url"]["detail"] = json!("original");
    assert!(serde_json::from_value::<CreateChatCompletionRequest>(orig_detail).is_ok());

    let mut bad_detail = requests[2].clone();
    bad_detail["messages"][0]["content"][1]["image_url"]["detail"] = json!("ultra");
    assert!(serde_json::from_value::<CreateChatCompletionRequest>(bad_detail).is_err());

    // Non-object function tool parameters must fail deserialization.
    let mut bad_params = requests[1].clone();
    bad_params["tools"][0]["function"]["parameters"] = json!([]);
    assert!(serde_json::from_value::<CreateChatCompletionRequest>(bad_params).is_err());

    // Wrong literal object/role and float token count mutated onto completion.md response[0] / chunk[0].
    let mut bad_obj = responses[0].clone();
    bad_obj["object"] = json!("response");
    assert!(serde_json::from_value::<ChatCompletionResponse>(bad_obj).is_err());

    let mut bad_role = responses[0].clone();
    bad_role["choices"][0]["message"]["role"] = json!("user");
    assert!(serde_json::from_value::<ChatCompletionResponse>(bad_role).is_err());

    let mut float_tokens = responses[0].clone();
    float_tokens["usage"]["prompt_tokens"] = json!(19.5);
    assert!(serde_json::from_value::<ChatCompletionResponse>(float_tokens).is_err());

    let mut bad_chunk_obj = chunks[0].clone();
    bad_chunk_obj["object"] = json!("chat.completion");
    assert!(serde_json::from_value::<ChatCompletionStreamResponse>(bad_chunk_obj).is_err());
}

#[test]
fn live_openai_completion_capture_deserializes_with_exact_field_types_and_values() {
    let Ok(path) = env::var("AELITA_LIVE_COMPLETION_CAPTURE_PATH") else {
        return;
    };
    let raw = fs::read_to_string(&path).unwrap();
    let root: Value = serde_json::from_str(&raw).unwrap();
    let mut verified_unary = 0usize;
    let mut verified_chunks = 0usize;

    for (ep_name, ep_val) in root["endpoints"].as_object().unwrap() {
        for (case_name, case_val) in ep_val["cases"].as_object().unwrap() {
            let status = case_val["status"].as_i64().unwrap();
            let req_val = &case_val["request"];
            let parsed_req: CreateChatCompletionRequest =
                serde_json::from_value(req_val.clone()).unwrap();
            assert_json_types_and_values(
                req_val,
                &serde_json::to_value(&parsed_req).unwrap(),
                &format!("{ep_name}.{case_name}.request"),
                false,
            );
            if status == 200 {
                if let Some(resp_val) = case_val.get("response") {
                    let parsed: ChatCompletionResponse =
                        serde_json::from_value(resp_val.clone()).unwrap();
                    let stripped = strip_local_chat_telemetry(resp_val);
                    assert_json_types_and_values(
                        &stripped,
                        &serde_json::to_value(&parsed).unwrap(),
                        &format!("{ep_name}.{case_name}.response"),
                        true,
                    );
                    verified_unary += 1;
                } else if let Some(chunks) = case_val.get("chunks").and_then(Value::as_array) {
                    for (idx, chunk) in chunks.iter().enumerate() {
                        let parsed: ChatCompletionStreamResponse =
                            serde_json::from_value(chunk.clone()).unwrap();
                        let stripped = strip_local_chat_telemetry(chunk);
                        assert_json_types_and_values(
                            &stripped,
                            &serde_json::to_value(&parsed).unwrap(),
                            &format!("{ep_name}.{case_name}.chunks[{idx}]"),
                            true,
                        );
                        verified_chunks += 1;
                    }
                }
            } else if status >= 400
                && let Some(err_val) = case_val.get("response")
            {
                let parsed: ErrorResponse = serde_json::from_value(err_val.clone()).unwrap();
                assert_json_types_and_values(
                    err_val,
                    &serde_json::to_value(&parsed).unwrap(),
                    &format!("{ep_name}.{case_name}.error"),
                    true,
                );
            }
        }
    }
    assert!(verified_unary > 0, "expected HTTP 200 unary chat completions");
    assert!(verified_chunks > 0, "expected HTTP 200 streamed chat completion chunks");
}

const OSS_RECORDED_CHAT_CASSETTES: &str =
    include_str!("fixtures/openai_chat_recorded_cassettes.json");

#[test]
fn oss_recorded_openai_chat_cassettes_roundtrip_with_exact_types_and_values() {
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    assert_eq!(entries.len(), 24, "expected 24 verbatim recorded fixtures");

    let mut req_ok = 0usize;
    let mut resp_ok = 0usize;
    let mut chunk_ok = 0usize;
    let mut err_ok = 0usize;

    for entry in &entries {
        let name = entry["name"].as_str().unwrap();
        let status = entry["status"].as_i64().unwrap();

        if let Some(req) = entry.get("request").filter(|v| v.is_object()) {
            if name == "service_tier_ultrafast_rejected_400" {
                assert_eq!(status, 400);
                assert!(serde_json::from_value::<CreateChatCompletionRequest>(req.clone()).is_err());
            } else {
                let parsed: CreateChatCompletionRequest = serde_json::from_value(req.clone())
                    .unwrap_or_else(|err| panic!("{name}.request deserialize failed: {err}"));
                let roundtripped = serde_json::to_value(&parsed).unwrap();
                let allow_omitted_optional_null =
                    name == "allowed_tools_turn1_assistant_null_content";
                assert_json_types_and_values(
                    req,
                    &roundtripped,
                    &format!("{name}.request"),
                    allow_omitted_optional_null,
                );
                req_ok += 1;
            }
        }

        if status == 200 {
            if let Some(resp) = entry.get("response").filter(|v| v.is_object()) {
                let parsed: ChatCompletionResponse = serde_json::from_value(resp.clone())
                    .unwrap_or_else(|err| panic!("{name}.response deserialize failed: {err}"));
                assert_eq!(parsed.object, ChatCompletionObject::ChatCompletion);
                assert_eq!(parsed.choices[0].message.role, AssistantRole::Assistant);
                let roundtripped = serde_json::to_value(&parsed).unwrap();
                assert_json_types_and_values(resp, &roundtripped, &format!("{name}.response"), true);
                match name {
                    "annotations_unary" => match &parsed.choices[0].message.annotations.as_ref().unwrap()[0] {
                        ChatCompletionAnnotation::UrlCitation(ann) => {
                            let url_citation = &ann.url_citation;
                            assert_eq!(url_citation.start_index, 119);
                            assert_eq!(url_citation.end_index, 205);
                            assert!(url_citation.url.contains("pydantic/pydantic-ai"));
                        }
                        other => panic!("expected UrlCitation in {name}, got {other:?}"),
                    },
                    "moderation_unary_clean" => {
                        let moderation = parsed.moderation.as_ref().unwrap();
                        match &moderation.input {
                            ModerationOutcome::ModerationResults { model, results } => {
                                assert_eq!(model, "omni-moderation-latest");
                                assert!(!results[0].flagged);
                            }
                            other => panic!("expected ModerationResults in {name}, got {other:?}"),
                        }
                    }
                    "moderation_unary_block_policy_flagged" => {
                        let moderation = parsed.moderation.as_ref().unwrap();
                        match &moderation.input {
                            ModerationOutcome::ModerationResults { results, .. } => {
                                assert!(results[0].flagged);
                                assert_eq!(results[0].categories.get("violence"), Some(&true));
                            }
                            other => panic!("expected ModerationResults in {name}, got {other:?}"),
                        }
                    }
                    "prompt_cache_explicit_write" => {
                        let usage = parsed.usage.as_ref().unwrap();
                        assert_eq!(usage.cache_write_tokens(), 4012);
                        assert_eq!(usage.cache_read_tokens(), 0);
                    }
                    "prompt_cache_explicit_hit" => {
                        let usage = parsed.usage.as_ref().unwrap();
                        assert_eq!(usage.cache_write_tokens(), 0);
                        assert_eq!(usage.cache_read_tokens(), 4012);
                    }
                    "prompt_cache_implicit_system_breakpoint_write" => {
                        let usage = parsed.usage.as_ref().unwrap();
                        assert_eq!(usage.cache_write_tokens(), 4021);
                    }
                    "deprecated_functions_and_function_call" => {
                        let choice = &parsed.choices[0];
                        assert_eq!(choice.finish_reason, Some(FinishReason::FunctionCall));
                        assert_eq!(
                            choice.message.function_call.as_ref().unwrap().name,
                            "get_current_weather"
                        );
                    }
                    "refusal_unary" => {
                        assert_eq!(parsed.choices[0].message.content, None);
                        assert!(
                            parsed.choices[0]
                                .message
                                .refusal
                                .as_deref()
                                .unwrap()
                                .contains("can't assist")
                        );
                    }
                    "refusal_logprobs_unary" => {
                        assert!(parsed.choices[0].message.refusal.is_some());
                        assert!(
                            !parsed.choices[0]
                                .logprobs
                                .as_ref()
                                .unwrap()
                                .refusal
                                .as_ref()
                                .unwrap()
                                .is_empty()
                        );
                    }
                    "service_tier_fast" => {
                        assert_eq!(parsed.service_tier, Some(ServiceTier::Fast));
                    }
                    _ => {}
                }
                resp_ok += 1;
            }
            if let Some(chunks) = entry.get("chunks").and_then(Value::as_array) {
                let mut saw_stream_annotation = false;
                let mut saw_stream_moderation = false;
                let mut saw_stream_refusal = false;
                for (ci, ch) in chunks.iter().enumerate() {
                    let parsed: ChatCompletionStreamResponse = serde_json::from_value(ch.clone())
                        .unwrap_or_else(|err| panic!("{name}.chunks[{ci}] deserialize failed: {err}"));
                    assert_eq!(
                        parsed.object,
                        Some(ChatCompletionChunkObject::ChatCompletionChunk)
                    );
                    let roundtripped = serde_json::to_value(&parsed).unwrap();
                    assert_json_types_and_values(
                        ch,
                        &roundtripped,
                        &format!("{name}.chunks[{ci}]"),
                        true,
                    );
                    if parsed.moderation.is_some() {
                        saw_stream_moderation = true;
                    }
                    if let Some(choice) = parsed.choices.first() {
                        if let Some(anns) = choice.delta.annotations.as_ref()
                            && let Some(ChatCompletionAnnotation::UrlCitation(ann)) = anns.first()
                        {
                            let url_citation = &ann.url_citation;
                            assert_eq!(url_citation.start_index, 249);
                            assert_eq!(url_citation.end_index, 335);
                            saw_stream_annotation = true;
                        }
                        if choice.delta.refusal.as_deref().is_some_and(|s| !s.is_empty()) {
                            saw_stream_refusal = true;
                        }
                    }
                    chunk_ok += 1;
                }
                match name {
                    "annotations_stream" => assert!(saw_stream_annotation),
                    "moderation_stream" => assert!(saw_stream_moderation),
                    "refusal_stream" | "refusal_logprobs_stream" => assert!(saw_stream_refusal),
                    _ => {}
                }
            }
        } else if status >= 400
            && let Some(resp) = entry.get("response").filter(|v| v.is_object())
        {
            let parsed: ErrorResponse = serde_json::from_value(resp.clone()).unwrap();
            assert_eq!(parsed.error.param.as_deref(), Some("service_tier"));
            assert_eq!(parsed.error.error_type.as_deref(), Some("invalid_request_error"));
            err_ok += 1;
        }
    }

    assert_eq!(req_ok, 19);
    assert_eq!(resp_ok, 19);
    assert!(chunk_ok >= 35, "expected recorded SSE chunks, got {chunk_ok}");
    assert_eq!(err_ok, 1);
}
