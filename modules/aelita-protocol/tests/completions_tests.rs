#![allow(clippy::unwrap_used, clippy::panic)]

use aelita_protocol::openai::completions::types::{
    ChatCompletionAnnotation, ChatCompletionDeleted, ChatCompletionMessageToolCall,
    ChatCompletionResponse, ChatCompletionStreamResponse, FinishReason, Role, ServiceTier,
};
use aelita_protocol::openai::errors::{
    ErrorCode, ErrorResponse, MisalignmentErrorType, RetryAfterHeaders,
};
use aelita_protocol::openai::models::{ModelDeleted, ModelsListResponse};
use aelita_protocol::openai::responses::events::RoutingHeaders;
use aelita_protocol::openai::utils::ModerationOutcome;
use serde_json::Value;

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
    assert_eq!(resp.object, "chat.completion");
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
    assert_eq!(choice.message.role, Role::Assistant);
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
    assert_eq!(parsed[0].object.as_deref(), Some("chat.completion.chunk"));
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
        ChatCompletionAnnotation::UrlCitation { url_citation } => {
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
        ChatCompletionMessageToolCall::Function { id, function } => {
            assert_eq!(id, "call_fn_1");
            assert_eq!(function.name, "get_weather");
            assert_eq!(function.arguments, r#"{"city":"Tokyo"}"#);
        }
        other => panic!("expected Function tool call, got {other:?}"),
    }
    match &calls[1] {
        ChatCompletionMessageToolCall::Custom { id, custom } => {
            assert_eq!(id, "call_custom_1");
            assert_eq!(custom.name, "sql_exec");
            assert_eq!(custom.input, "SELECT 42");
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
    assert_eq!(tc.r#type.as_deref(), Some("custom"));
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
    assert_eq!(del_chat.object, "chat.completion.deleted");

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
