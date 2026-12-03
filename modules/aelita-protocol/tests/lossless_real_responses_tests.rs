#![allow(clippy::unwrap_used, clippy::panic)]

use aelita_protocol::anthropic::types::content::RawMessage;
use aelita_protocol::anthropic::types::event::StreamEvent;
use aelita_protocol::anthropic::types::model::ModelsListResponse;
use aelita_protocol::openai::completions::types::{
    ChatCompletionResponse, ChatCompletionStreamResponse,
};
use aelita_protocol::openai::responses::types::{Response, ResponsesStreamEvent};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

/// Recursively verifies that every non-null field present in the real wire JSON
/// is preserved with identical value after deserialization into `T` and re-serialization.
fn assert_wire_value_preserved(expected: &Value, actual: &Value, path: &str) {
    match (expected, actual) {
        (Value::Null, _) => {}
        (Value::Object(exp_map), Value::Object(act_map)) => {
            for (k, exp_v) in exp_map {
                let child = format!("{path}.{k}");
                if exp_v.is_null() {
                    continue;
                }
                let act_v = act_map
                    .get(k)
                    .unwrap_or_else(|| panic!("missing key {child} in re-serialized output: {actual}"));
                assert_wire_value_preserved(exp_v, act_v, &child);
            }
        }
        (Value::Array(exp_arr), Value::Array(act_arr)) => {
            assert_eq!(
                exp_arr.len(),
                act_arr.len(),
                "array length mismatch at {path}"
            );
            for (i, (ev, av)) in exp_arr.iter().zip(act_arr.iter()).enumerate() {
                assert_wire_value_preserved(ev, av, &format!("{path}[{i}]"));
            }
        }
        (Value::Number(en), Value::Number(an)) => {
            if let (Some(ef), Some(af)) = (en.as_f64(), an.as_f64()) {
                assert!(
                    (ef - af).abs() < 1e-12,
                    "number mismatch at {path}: expected {en}, got {an}"
                );
            } else {
                assert_eq!(en, an, "number mismatch at {path}");
            }
        }
        (exp, act) => {
            assert_eq!(exp, act, "value mismatch at {path}");
        }
    }
}

fn verify_lossless_roundtrip<T: DeserializeOwned + Serialize>(raw: &str, label: &str) -> T {
    let expected: Value = serde_json::from_str(raw).unwrap();
    let parsed: T = serde_json::from_str(raw).unwrap();
    let actual: Value = serde_json::to_value(&parsed).unwrap();
    assert_wire_value_preserved(&expected, &actual, label);
    parsed
}

#[test]
fn lossless_check_real_anthropic_messages_and_sse_and_models() {
    let tool_runner_turn1 = r#"{
      "model": "claude-opus-4-8",
      "id": "msg_012foMGXNQ1eqhaq3QvA5dY6",
      "type": "message",
      "role": "assistant",
      "content": [
        {
          "type": "text",
          "text": "I'll use the test_tool with the value \"test\" as requested, then provide a final response."
        },
        {
          "type": "tool_use",
          "id": "toolu_011LF2VkWpAfJnTKJcmh1PNf",
          "name": "test_tool",
          "input": {"value": "test"}
        }
      ],
      "stop_reason": "tool_use",
      "stop_sequence": null,
      "usage": {
        "input_tokens": 415,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "cache_creation": {
          "ephemeral_5m_input_tokens": 0,
          "ephemeral_1h_input_tokens": 0
        },
        "output_tokens": 76,
        "service_tier": "standard"
      }
    }"#;
    let _: RawMessage = verify_lossless_roundtrip(tool_runner_turn1, "anthropic.tool_runner_turn1");

    let sse_frames = [
        r#"{"type":"message_start","message":{"model":"claude-fable-5","id":"msg_fixture_a_0001","type":"message","role":"assistant","content":[],"stop_reason":null,"stop_sequence":null,"stop_details":null,"usage":{"input_tokens":28,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0},"output_tokens":5,"service_tier":"standard","inference_geo":"global"}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"ping"}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Step 1"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig123"}}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","title":"Eclipse","url":"https://www.example.com","encrypted_content":"enc","page_age":"April 30, 2026"}],"caller":{"type":"direct"}}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_sequence":null,"stop_details":{"type":"refusal","category":null,"explanation":null,"fallback_credit_token":"tok_1","fallback_has_prefill_claim":true}},"usage":{"input_tokens":28,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":106,"output_tokens_details":{"thinking_tokens":67},"iterations":[{"input_tokens":28,"output_tokens":106,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0},"type":"message"}]}}"#,
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    for (i, frame) in sse_frames.iter().enumerate() {
        let _: StreamEvent = verify_lossless_roundtrip(frame, &format!("anthropic.sse[{i}]"));
    }

    let models_json = r#"{
      "data": [{
        "type": "model",
        "id": "claude-sonnet-4-6",
        "display_name": "Claude Sonnet 4.6",
        "created_at": "2026-03-01T00:00:00Z",
        "max_input_tokens": 1000000,
        "max_tokens": 128000,
        "lifecycle": "active",
        "line": "sonnet",
        "capabilities": {
          "server_tools": {
            "supported": true,
            "code_execution": {"supported": true},
            "web_search": {"supported": true}
          },
          "thinking": {
            "supported": true,
            "types": {"adaptive": {"supported": true}, "disabled": {"supported": true}}
          }
        }
      }],
      "has_more": false,
      "first_id": "claude-sonnet-4-6",
      "last_id": "claude-sonnet-4-6"
    }"#;
    let _: ModelsListResponse = verify_lossless_roundtrip(models_json, "anthropic.models");
}

#[test]
fn lossless_check_real_openai_chat_completions_and_chunks() {
    let completion = r#"{
      "id": "chatcmpl-A6zyLEtubMlUvGplOmr92S0mK0kiG",
      "object": "chat.completion",
      "created": 1726231553,
      "model": "gpt-4o-2024-08-06",
      "choices": [{
        "index": 0,
        "message": {
          "role": "assistant",
          "content": "{\"first\":{\"baz\":true},\"second\":{\"baz\":false}}",
          "refusal": null
        },
        "logprobs": null,
        "finish_reason": "stop"
      }],
      "usage": {
        "prompt_tokens": 167,
        "completion_tokens": 13,
        "total_tokens": 180,
        "completion_tokens_details": {"reasoning_tokens": 0}
      },
      "system_fingerprint": "fp_143bb8492c"
    }"#;
    let _: ChatCompletionResponse =
        verify_lossless_roundtrip(completion, "openai.chat.completion");

    let chunks = [
        r#"{"id":"chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76","object":"chat.completion.chunk","created":1723031665,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_845eaabc1f","choices":[{"index":0,"delta":{"content":"{\""},"logprobs":{"content":[{"token":"{\"","logprob":-0.0036115935,"bytes":[123,34],"top_logprobs":[]}],"refusal":null},"finish_reason":null}]}"#,
        r#"{"id":"chatcmpl-9tZXGacdbmJYO8K50haE4OauaJmPn","object":"chat.completion.chunk","created":1723031666,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_2a322c9ffc","choices":[{"index":0,"delta":{"refusal":"I'm"},"logprobs":{"content":null,"refusal":[{"token":"I'm","logprob":-0.0020705638,"bytes":[73,39,109],"top_logprobs":[]}]},"finish_reason":null}]}"#,
        r#"{"id":"chatcmpl-9tZXFsqeQOozn5YU8I6SbjkmDnN76","object":"chat.completion.chunk","created":1723031665,"model":"gpt-4o-2024-08-06","system_fingerprint":"fp_845eaabc1f","choices":[],"usage":{"prompt_tokens":17,"completion_tokens":10,"total_tokens":27}}"#,
    ];
    for (i, chunk) in chunks.iter().enumerate() {
        let _: ChatCompletionStreamResponse =
            verify_lossless_roundtrip(chunk, &format!("openai.chat.chunk[{i}]"));
    }
}

#[test]
fn lossless_check_real_openai_responses_and_stream_events() {
    let response_json = r#"{
      "id": "resp_686eef60237881a2bd1180bb8b13de430e34c516d176ff86",
      "object": "response",
      "created_at": 1752100704,
      "status": "completed",
      "completed_at": 1752100705,
      "background": false,
      "error": null,
      "incomplete_details": null,
      "instructions": null,
      "max_output_tokens": null,
      "max_tool_calls": null,
      "model": "gpt-6.2-astra",
      "parallel_tool_calls": true,
      "previous_response_id": null,
      "store": true,
      "output": [{
        "id": "msg_686eef60d3e081a29283bdcbc4322fd90e34c516d176ff86",
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": [{
          "type": "output_text",
          "text": "The response generated from the OpenAI Responses API model call.",
          "annotations": [],
          "logprobs": []
        }]
      }]
    }"#;
    let _: Response = verify_lossless_roundtrip(response_json, "openai.responses.full");

    let stream_events = [
        r#"{"response":{"id":"resp_reason_1","object":"response","created_at":1723031666,"model":"o3","output":[],"output_text":"","error":null,"incomplete_details":null,"instructions":null,"metadata":null,"parallel_tool_calls":false,"temperature":null,"tools":[],"top_p":null,"status":"in_progress","usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}},"sequence_number":0,"type":"response.created"}"#,
        r#"{"item":{"id":"r1","type":"reasoning","summary":[],"status":"in_progress"},"output_index":0,"sequence_number":1,"type":"response.output_item.added"}"#,
        r#"{"content_index":0,"item_id":"r1","output_index":0,"part":{"type":"reasoning_text","text":""},"sequence_number":2,"type":"response.content_part.added"}"#,
        r#"{"content_index":0,"delta":"Chain: Step 1. ","item_id":"r1","output_index":0,"sequence_number":3,"type":"response.reasoning_text.delta"}"#,
        r#"{"content_index":0,"delta":"The answer is ","item_id":"msg_2","logprobs":[],"output_index":1,"sequence_number":7,"type":"response.output_text.delta"}"#,
        r#"{"content_index":0,"item_id":"msg_2","logprobs":[],"output_index":1,"sequence_number":9,"text":"The answer is 42","type":"response.output_text.done"}"#,
        r#"{"response":{"id":"resp_reason_1","object":"response","created_at":1723031666,"model":"o3","output":[{"id":"r1","type":"reasoning","summary":[],"status":"completed","content":[{"type":"reasoning_text","text":"Chain: Step 1. Step 2."}]},{"id":"msg_2","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"The answer is 42","annotations":[]}]}],"output_text":"The answer is 42","error":null,"incomplete_details":null,"instructions":null,"metadata":null,"parallel_tool_calls":false,"temperature":null,"tools":[],"top_p":null,"status":"completed","usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":6,"output_tokens_details":{"reasoning_tokens":2},"total_tokens":6}},"sequence_number":10,"type":"response.completed"}"#,
    ];
    for (i, ev) in stream_events.iter().enumerate() {
        let _: ResponsesStreamEvent =
            verify_lossless_roundtrip(ev, &format!("openai.responses.sse[{i}]"));
    }

    let standard_stream_events = [
        r#"{"response":{"id":"resp_test_1","object":"response","created_at":1723031665,"model":"gpt-4o-2024-08-06","output":[],"error":null,"incomplete_details":null,"instructions":null,"metadata":null,"parallel_tool_calls":false,"temperature":null,"tools":[],"top_p":null,"status":"in_progress","usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}},"sequence_number":0,"type":"response.created"}"#,
        r#"{"item":{"id":"msg_1","type":"message","role":"assistant","status":"in_progress","content":[]},"output_index":0,"sequence_number":1,"type":"response.output_item.added"}"#,
        r#"{"content_index":0,"item_id":"msg_1","output_index":0,"part":{"type":"output_text","text":"","annotations":[]},"sequence_number":2,"type":"response.content_part.added"}"#,
        r#"{"content_index":0,"delta":"Hello ","item_id":"msg_1","logprobs":[],"output_index":0,"sequence_number":3,"type":"response.output_text.delta"}"#,
        r#"{"content_index":0,"delta":"world","item_id":"msg_1","logprobs":[],"output_index":0,"sequence_number":4,"type":"response.output_text.delta"}"#,
        r#"{"content_index":0,"item_id":"msg_1","logprobs":[],"output_index":0,"sequence_number":5,"text":"Hello world","type":"response.output_text.done"}"#,
        r#"{"item":{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Hello world","annotations":[]}]},"output_index":0,"sequence_number":6,"type":"response.output_item.done"}"#,
        r#"{"response":{"id":"resp_test_1","object":"response","created_at":1723031665,"model":"gpt-4o-2024-08-06","output":[{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Hello world","annotations":[]}]}],"error":null,"incomplete_details":null,"instructions":null,"metadata":null,"parallel_tool_calls":false,"temperature":null,"tools":[],"top_p":null,"status":"completed","usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":0},"output_tokens":2,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":12}},"sequence_number":7,"type":"response.completed"}"#,
    ];
    for (i, ev) in standard_stream_events.iter().enumerate() {
        let _: ResponsesStreamEvent =
            verify_lossless_roundtrip(ev, &format!("openai.responses.std_sse[{i}]"));
    }

    // Null array fields returned by some gateways must deserialize cleanly to empty Vec
    let null_arrays_raw = r#"{
      "id": "resp_nulls",
      "status": "completed",
      "tools": null,
      "output": [
        {"id": "rs_1", "type": "reasoning", "summary": null, "content": null, "status": "completed"},
        {"id": "ws_1", "type": "web_search_call", "status": "completed", "action": {"type": "search", "query": "q", "queries": null, "sources": null}},
        {"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok", "annotations": null, "logprobs": null}]}
      ]
    }"#;
    let resp_nulls: Response = serde_json::from_str(null_arrays_raw).unwrap();
    assert!(resp_nulls.tools.is_empty());
    assert_eq!(resp_nulls.output.len(), 3);

    let null_delta_logprobs = r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"x","logprobs":null,"sequence_number":1}"#;
    let delta_ev: ResponsesStreamEvent = serde_json::from_str(null_delta_logprobs).unwrap();
    assert!(matches!(
        delta_ev,
        ResponsesStreamEvent::OutputTextDelta { ref logprobs, .. } if logprobs.is_empty()
    ));
}
