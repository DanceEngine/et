#![allow(clippy::unwrap_used, clippy::panic)]

use aelita_protocol::openai::responses::types::{
    Annotation, ApplyPatchOperation, AssistantPhase, CodeInterpreterOutput, CompactedResponse,
    ComputerAction, IncompleteReason, ItemCaller, ItemStatus, McpCallError, McpToolCallError,
    MouseButton, MultiAgentAction, OutputContent, OutputItem, PromptCacheDiagnostics,
    PromptCacheMissReason, PromptCacheRetention, PromptCacheTtl, ReasoningEffort, Response,
    ResponseErrorCode, ResponseInstructions, ResponseObject, ResponseStatus, ResponseTextFormat,
    ResponsesStreamEvent, ServiceTier, ShellEnvironment, ShellOutcome, SpecificToolChoice,
    ToolCallOutputContent, ToolChoice, ToolChoiceMode, ToolSearchExecution, Truncation,
    UnixTimestamp, WebSearchAction,
};
use serde_json::json;

#[test]
fn real_openai_responses_recorded_reasoning_stream_snapshot_field_by_field() {
    let raw_events = [
        r#"{"response":{"id":"resp_reason_1","object":"response","created_at":1723031666,"model":"o3","output":[],"output_text":"","error":null,"incomplete_details":null,"instructions":null,"metadata":null,"parallel_tool_calls":false,"temperature":null,"tools":[],"top_p":null,"status":"in_progress","usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}},"sequence_number":0,"type":"response.created"}"#,
        r#"{"item":{"id":"r1","type":"reasoning","summary":[],"status":"in_progress"},"output_index":0,"sequence_number":1,"type":"response.output_item.added"}"#,
        r#"{"content_index":0,"item_id":"r1","output_index":0,"part":{"type":"reasoning_text","text":""},"sequence_number":2,"type":"response.content_part.added"}"#,
        r#"{"content_index":0,"delta":"Chain: Step 1. ","item_id":"r1","output_index":0,"sequence_number":3,"type":"response.reasoning_text.delta"}"#,
        r#"{"content_index":0,"delta":"Step 2.","item_id":"r1","output_index":0,"sequence_number":4,"type":"response.reasoning_text.delta"}"#,
        r#"{"item":{"id":"msg_2","type":"message","role":"assistant","status":"in_progress","content":[]},"output_index":1,"sequence_number":5,"type":"response.output_item.added"}"#,
        r#"{"content_index":0,"item_id":"msg_2","output_index":1,"part":{"type":"output_text","text":"","annotations":[]},"sequence_number":6,"type":"response.content_part.added"}"#,
        r#"{"content_index":0,"delta":"The answer is ","item_id":"msg_2","logprobs":[],"output_index":1,"sequence_number":7,"type":"response.output_text.delta"}"#,
        r#"{"content_index":0,"delta":"42","item_id":"msg_2","logprobs":[],"output_index":1,"sequence_number":8,"type":"response.output_text.delta"}"#,
        r#"{"content_index":0,"item_id":"msg_2","logprobs":[],"output_index":1,"sequence_number":9,"text":"The answer is 42","type":"response.output_text.done"}"#,
        r#"{"response":{"id":"resp_reason_1","object":"response","created_at":1723031666,"model":"o3","output":[{"id":"r1","type":"reasoning","summary":[],"status":"completed","content":[{"type":"reasoning_text","text":"Chain: Step 1. Step 2."}]},{"id":"msg_2","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"The answer is 42","annotations":[]}]}],"output_text":"The answer is 42","error":null,"incomplete_details":null,"instructions":null,"metadata":null,"parallel_tool_calls":false,"temperature":null,"tools":[],"top_p":null,"status":"completed","usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":6,"output_tokens_details":{"reasoning_tokens":2},"total_tokens":6}},"sequence_number":10,"type":"response.completed"}"#,
    ];

    let events: Vec<ResponsesStreamEvent> = raw_events
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(events.len(), 11);

    match &events[0] {
        ResponsesStreamEvent::Created {
            response,
            sequence_number,
        } => {
            assert_eq!(*sequence_number, 0);
            assert_eq!(response.id, "resp_reason_1");
            assert_eq!(response.object, Some(ResponseObject::Response));
            assert_eq!(response.created_at, Some(UnixTimestamp::Seconds(1_723_031_666)));
            assert_eq!(response.model.as_deref(), Some("o3"));
            assert_eq!(response.status, ResponseStatus::InProgress);
            assert_eq!(response.parallel_tool_calls, Some(false));
            assert_eq!(response.output_text.as_deref(), Some(""));
            assert!(response.output.is_empty());
        }
        other => panic!("expected Created, got {other:?}"),
    }

    match &events[3] {
        ResponsesStreamEvent::ReasoningTextDelta {
            item_id,
            output_index,
            content_index,
            delta,
            obfuscation,
            sequence_number,
        } => {
            assert_eq!(item_id, "r1");
            assert_eq!(*output_index, 0);
            assert_eq!(*content_index, 0);
            assert_eq!(delta, "Chain: Step 1. ");
            assert_eq!(*obfuscation, None);
            assert_eq!(*sequence_number, 3);
        }
        other => panic!("expected ReasoningTextDelta, got {other:?}"),
    }

    match &events[7] {
        ResponsesStreamEvent::OutputTextDelta {
            item_id,
            output_index,
            content_index,
            delta,
            logprobs,
            obfuscation,
            sequence_number,
        } => {
            assert_eq!(item_id, "msg_2");
            assert_eq!(*output_index, 1);
            assert_eq!(*content_index, 0);
            assert_eq!(delta, "The answer is ");
            assert!(logprobs.is_empty());
            assert_eq!(*obfuscation, None);
            assert_eq!(*sequence_number, 7);
        }
        other => panic!("expected OutputTextDelta, got {other:?}"),
    }

    match &events[9] {
        ResponsesStreamEvent::OutputTextDone {
            item_id,
            text,
            logprobs,
            sequence_number,
            ..
        } => {
            assert_eq!(item_id, "msg_2");
            assert_eq!(text, "The answer is 42");
            assert!(logprobs.is_empty());
            assert_eq!(*sequence_number, 9);
        }
        other => panic!("expected OutputTextDone, got {other:?}"),
    }

    match &events[10] {
        ResponsesStreamEvent::Completed {
            response,
            sequence_number,
        } => {
            assert_eq!(*sequence_number, 10);
            assert_eq!(response.status, ResponseStatus::Completed);
            assert_eq!(response.output_text.as_deref(), Some("The answer is 42"));
            assert_eq!(response.output.len(), 2);
            match &response.output[0] {
                OutputItem::Reasoning { id, content, .. } => {
                    assert_eq!(id, "r1");
                    assert_eq!(content[0].text, "Chain: Step 1. Step 2.");
                }
                other => panic!("expected Reasoning, got {other:?}"),
            }
            let usage = response.usage.as_ref().unwrap();
            assert_eq!(usage.output_tokens, 6);
            assert_eq!(
                usage
                    .output_tokens_details
                    .as_ref()
                    .unwrap()
                    .reasoning_tokens,
                2
            );
            assert_eq!(usage.total_tokens, 6);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn real_openai_responses_full_response_and_compacted_response() {
    let raw = r#"{
      "id": "resp_686eef60237881a2bd1180bb8b13de430e34c516d176ff86",
      "object": "response",
      "created_at": 1752100704,
      "completed_at": 1752100705,
      "status": "incomplete",
      "model": "gpt-6.2-astra",
      "background": false,
      "store": true,
      "parallel_tool_calls": true,
      "temperature": 0.7,
      "top_p": 0.95,
      "top_logprobs": 2,
      "max_output_tokens": 4096,
      "max_tool_calls": 10,
      "instructions": "Be concise.",
      "metadata": {"session": "s_1"},
      "tool_choice": {"type": "function", "name": "lookup"},
      "tools": [{"type": "function", "name": "lookup"}],
      "conversation": {"id": "conv_1"},
      "previous_response_id": "resp_prev",
      "prompt": {"id": "pmpt_1", "version": "2", "variables": {"lang": "rust"}},
      "prompt_cache_diagnostics": {
        "type": "cache_miss",
        "cache_missed_tokens": 256,
        "reason": "tools_changed",
        "comparison_reusable_tokens": 512
      },
      "prompt_cache_key": "cache_key_1",
      "prompt_cache_options": {"mode": "explicit", "ttl": "12h", "comparison_response_id": "resp_prev"},
      "prompt_cache_retention": "24h",
      "reasoning": {"effort": "high", "summary": "detailed", "mode": "pro", "context": "all_turns"},
      "safety_identifier": "user_hash_1",
      "service_tier": "ultrafast",
      "text": {"format": {"type": "json_schema", "name": "out", "schema": {"type": "object"}, "strict": true}, "verbosity": "medium"},
      "truncation": "auto",
      "user": "u_42",
      "access_programs": {"cyber": "standard"},
      "image": {"context_compression": "enabled"},
      "input_transformations": [{"id": "rs_old", "action": "removed", "reason": "turn_boundary", "type": "reasoning"}],
      "incomplete_details": {"reason": "max_output_tokens"},
      "error": null,
      "end_turn": true,
      "tool_usage": {
        "image_gen": {
          "input_tokens": 100,
          "input_tokens_details": {"image_tokens": 60, "text_tokens": 40},
          "output_tokens": 200,
          "total_tokens": 300,
          "cached_tokens": 20,
          "cached_tokens_details": {"cached_image_tokens": 10, "cached_text_tokens": 10},
          "output_tokens_details": {"image_tokens": 200, "text_tokens": 0}
        },
        "web_search": {"num_requests": 3}
      },
      "usage": {
        "input_tokens": 1000,
        "input_tokens_details": {
          "cached_tokens": 400,
          "cache_write_tokens": 300,
          "cache_write_tokens_details": {"ttl_12h_tokens": 200, "ttl_30m_tokens": 100}
        },
        "output_tokens": 500,
        "output_tokens_details": {"reasoning_tokens": 220},
        "total_tokens": 1500
      },
      "output": [
        {
          "id": "msg_1",
          "type": "message",
          "status": "completed",
          "role": "assistant",
          "phase": "final_answer",
          "content": [
            {
              "type": "output_text",
              "text": "Done [1]",
              "annotations": [
                {"type": "file_citation", "file_id": "file_1", "index": 5, "filename": "a.pdf"},
                {"type": "url_citation", "url": "https://example.com", "start_index": 0, "end_index": 4, "title": "Ex"},
                {"type": "container_file_citation", "container_id": "cntr_1", "file_id": "cfile_1", "filename": "out.csv", "start_index": 5, "end_index": 8},
                {"type": "file_path", "file_id": "file_2", "index": 8}
              ],
              "logprobs": [
                {
                  "token": "Done",
                  "bytes": [68, 111, 110, 101],
                  "logprob": -0.01,
                  "top_logprobs": [{"token": "Done", "bytes": [68, 111, 110, 101], "logprob": -0.01}]
                }
              ]
            },
            {"type": "refusal", "refusal": "partial"}
          ]
        }
      ]
    }"#;

    let resp: Response = serde_json::from_str(raw).unwrap();
    assert_eq!(
        resp.id,
        "resp_686eef60237881a2bd1180bb8b13de430e34c516d176ff86"
    );
    assert_eq!(resp.created_at, Some(UnixTimestamp::Seconds(1_752_100_704)));
    assert_eq!(resp.completed_at, Some(UnixTimestamp::Seconds(1_752_100_705)));
    assert_eq!(resp.status, ResponseStatus::Incomplete);
    assert_eq!(resp.model.as_deref(), Some("gpt-6.2-astra"));
    assert_eq!(resp.background, Some(false));
    assert_eq!(resp.store, Some(true));
    assert_eq!(resp.parallel_tool_calls, Some(true));
    assert_eq!(resp.temperature, Some(0.7));
    assert_eq!(resp.top_p, Some(0.95));
    assert_eq!(resp.top_logprobs, Some(2));
    assert_eq!(resp.max_output_tokens, Some(4096));
    assert_eq!(resp.max_tool_calls, Some(10));
    assert_eq!(
        resp.instructions,
        Some(ResponseInstructions::Text("Be concise.".to_owned()))
    );
    assert_eq!(
        resp.tool_choice,
        Some(ToolChoice::Specific(SpecificToolChoice::Function {
            name: "lookup".to_owned()
        }))
    );
    assert_eq!(resp.conversation.as_ref().unwrap().id, "conv_1");
    assert_eq!(resp.previous_response_id.as_deref(), Some("resp_prev"));
    assert_eq!(resp.prompt.as_ref().unwrap().version.as_deref(), Some("2"));
    assert_eq!(
        resp.prompt_cache_diagnostics,
        Some(PromptCacheDiagnostics::CacheMiss {
            cache_missed_tokens: 256,
            reason: PromptCacheMissReason::ToolsChanged,
            comparison_reusable_tokens: Some(512),
        })
    );
    assert_eq!(resp.prompt_cache_key.as_deref(), Some("cache_key_1"));
    assert_eq!(
        resp.prompt_cache_options.as_ref().unwrap().ttl,
        PromptCacheTtl::Ttl12h
    );
    assert_eq!(resp.prompt_cache_retention, Some(PromptCacheRetention::Hours24));
    assert_eq!(
        resp.reasoning.as_ref().unwrap().effort,
        Some(ReasoningEffort::High)
    );
    assert_eq!(resp.service_tier, Some(ServiceTier::Ultrafast));
    assert_eq!(resp.truncation, Some(Truncation::Auto));
    assert_eq!(resp.end_turn, Some(true));
    assert_eq!(
        resp.incomplete_details.as_ref().unwrap().reason,
        Some(IncompleteReason::MaxOutputTokens)
    );
    match resp.text.as_ref().unwrap().format.as_ref().unwrap() {
        ResponseTextFormat::JsonSchema { name, strict, .. } => {
            assert_eq!(name, "out");
            assert_eq!(*strict, Some(true));
        }
        other => panic!("expected JsonSchema, got {other:?}"),
    }
    assert_eq!(
        resp.tool_usage
            .as_ref()
            .unwrap()
            .web_search
            .as_ref()
            .unwrap()
            .num_requests,
        3
    );
    let usage = resp.usage.as_ref().unwrap();
    let cwd = usage
        .input_tokens_details
        .as_ref()
        .unwrap()
        .cache_write_tokens_details
        .as_ref()
        .unwrap();
    assert_eq!(cwd.ttl_12h_tokens, 200);
    assert_eq!(cwd.ttl_30m_tokens, 100);

    match &resp.output[0] {
        OutputItem::Message { phase, content, .. } => {
            assert_eq!(*phase, Some(AssistantPhase::FinalAnswer));
            match &content[0] {
                OutputContent::OutputText {
                    text,
                    annotations,
                    logprobs,
                } => {
                    assert_eq!(text, "Done [1]");
                    assert_eq!(annotations.len(), 4);
                    assert!(matches!(
                        annotations[2],
                        Annotation::ContainerFileCitation { .. }
                    ));
                    assert_eq!(logprobs[0].bytes, vec![68, 111, 110, 101]);
                    assert_eq!(logprobs[0].top_logprobs[0].token.as_deref(), Some("Done"));
                }
                other => panic!("expected OutputText, got {other:?}"),
            }
        }
        other => panic!("expected Message, got {other:?}"),
    }

    let compacted_raw = r#"{
      "id": "cmp_01",
      "created_at": 1752100800,
      "object": "response.compaction",
      "output": [{"id": "cmp_item_1", "type": "compaction", "encrypted_content": "enc_blob", "created_by": "system"}],
      "usage": {"input_tokens": 5000, "output_tokens": 400, "total_tokens": 5400},
      "image": {"context_compression": "enabled"},
      "safety_identifier": "sid_1",
      "service_tier": "default"
    }"#;
    let compacted: CompactedResponse = serde_json::from_str(compacted_raw).unwrap();
    assert_eq!(compacted.id, "cmp_01");
    assert_eq!(compacted.object, "response.compaction");
    assert_eq!(compacted.service_tier, Some(ServiceTier::Default));
    assert_eq!(compacted.output.len(), 1);
    assert_eq!(
        serde_json::from_str::<ToolChoice>(r#""auto""#).unwrap(),
        ToolChoice::Mode(ToolChoiceMode::Auto)
    );
}

#[test]
fn openai_responses_all_output_item_variants_deserialized_and_checked() {
    let items_json = json!([
        {"id": "fc_1", "type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}", "status": "completed", "async": true, "caller": {"type": "program", "caller_id": "p1"}, "namespace": "ns1"},
        {"id": "fco_1", "type": "function_call_output", "call_id": "c1", "output": "ok", "status": "completed", "caller": {"type": "direct"}, "created_by": "u", "name": "f", "namespace": "ns1"},
        {"id": "ws_1", "type": "web_search_call", "status": "completed", "action": {"type": "search", "query": "rust", "queries": ["rust"], "sources": [{"type": "url", "url": "https://rust-lang.org"}]}},
        {"id": "fs_1", "type": "file_search_call", "queries": ["q1"], "status": "completed", "results": [{"file_id": "f1", "filename": "a.md", "score": 0.9, "text": "hit"}]},
        {"id": "cc_1", "type": "computer_call", "call_id": "cc_call", "pending_safety_checks": [{"id": "sc_1", "code": "c", "message": "m"}], "status": "completed", "action": {"type": "click", "button": "left", "x": 10, "y": 20}},
        {"id": "cco_1", "type": "computer_call_output", "call_id": "cc_call", "output": {"type": "computer_screenshot", "file_id": "img_1"}, "status": "completed"},
        {"id": "ci_1", "type": "code_interpreter_call", "code": "print(1)", "container_id": "cntr_1", "outputs": [{"type": "logs", "logs": "1\n"}, {"type": "image", "url": "https://img"}], "status": "completed"},
        {"id": "ig_1", "type": "image_generation_call", "result": "base64data", "status": "completed", "output_format": "png", "size": "1024x1024"},
        {"id": "lsc_1", "type": "local_shell_call", "call_id": "lsc_call", "status": "completed", "action": {"type": "exec", "command": ["ls", "-la"], "env": {"A": "1"}, "timeout_ms": 5000}},
        {"id": "lsco_1", "type": "local_shell_call_output", "output": "README.md", "status": "completed"},
        {"id": "sh_1", "type": "shell_call", "call_id": "sh_call", "action": {"commands": ["echo hi"], "max_output_length": 1000, "timeout_ms": 3000}, "environment": {"type": "container_reference", "container_id": "cntr_2"}, "status": "completed"},
        {"id": "sho_1", "type": "shell_call_output", "call_id": "sh_call", "max_output_length": 1000, "output": [{"outcome": {"type": "exit", "exit_code": 0}, "stdout": "hi\n", "stderr": ""}], "status": "completed"},
        {"id": "ap_1", "type": "apply_patch_call", "call_id": "ap_call", "operation": {"type": "update_file", "path": "src/lib.rs", "diff": "@@ -1 +1 @@"}, "status": "completed"},
        {"id": "apo_1", "type": "apply_patch_call_output", "call_id": "ap_call", "status": "completed", "output": "applied"},
        {"id": "mcp_1", "type": "mcp_call", "arguments": "{}", "name": "ping", "server_label": "srv", "error": {"type": "http_error", "code": 502, "message": "bad gateway"}, "status": "failed"},
        {"id": "mcp_2", "type": "mcp_call", "arguments": "{}", "name": "ping", "server_label": "srv", "error": "legacy string error", "status": "failed"},
        {"id": "mlt_1", "type": "mcp_list_tools", "server_label": "srv", "tools": [{"name": "ping", "input_schema": {"type": "object"}, "description": "Ping"}]},
        {"id": "mar_1", "type": "mcp_approval_request", "arguments": "{}", "name": "deploy", "server_label": "srv"},
        {"id": "maresp_1", "type": "mcp_approval_response", "approval_request_id": "mar_1", "approve": true, "reason": "ok"},
        {"id": "ct_1", "type": "custom_tool_call", "call_id": "ct_call", "input": "SELECT 1", "name": "sql"},
        {"id": "cto_1", "type": "custom_tool_call_output", "call_id": "ct_call", "output": "1", "status": "completed"},
        {"id": "prg_1", "type": "program", "call_id": "p_call", "code": "x = 1", "fingerprint": "fp_1"},
        {"id": "prgo_1", "type": "program_output", "call_id": "p_call", "result": "1", "status": "completed"},
        {"id": "ts_1", "type": "tool_search_call", "arguments": {"query": "git"}, "call_id": "ts_call", "execution": "server", "status": "completed"},
        {"id": "tso_1", "type": "tool_search_output", "call_id": "ts_call", "execution": "server", "status": "completed", "tools": [{"type": "function", "name": "git_status"}]},
        {"id": "at_1", "type": "additional_tools", "role": "developer", "tools": [{"type": "function", "name": "extra"}]},
        {"id": "am_1", "type": "agent_message", "author": "coord", "recipient": "worker", "content": [{"type": "text", "text": "go"}], "agent": {"agent_name": "worker"}},
        {"id": "mac_1", "type": "multi_agent_call", "action": "spawn_agent", "arguments": "{}", "call_id": "ma_1"},
        {"id": "maco_1", "type": "multi_agent_call_output", "action": "spawn_agent", "call_id": "ma_1", "output": [{"type": "output_text", "text": "spawned", "annotations": []}]},
        {"id": "u_1", "type": "future_item_type", "foo": 123}
    ]);

    let items: Vec<OutputItem> = serde_json::from_value(items_json).unwrap();
    assert_eq!(items.len(), 30);

    match &items[0] {
        OutputItem::FunctionCall {
            is_async,
            caller,
            namespace,
            ..
        } => {
            assert_eq!(*is_async, Some(true));
            assert_eq!(
                *caller,
                Some(ItemCaller::Program {
                    caller_id: "p1".to_owned()
                })
            );
            assert_eq!(namespace.as_deref(), Some("ns1"));
        }
        other => panic!("expected FunctionCall, got {other:?}"),
    }
    match &items[1] {
        OutputItem::FunctionCallOutput { output, caller, .. } => {
            assert_eq!(*output, Some(ToolCallOutputContent::Text("ok".to_owned())));
            assert_eq!(*caller, Some(ItemCaller::Direct));
        }
        other => panic!("expected FunctionCallOutput, got {other:?}"),
    }
    match &items[2] {
        OutputItem::WebSearchCall { action, .. } => match action.as_ref().unwrap() {
            WebSearchAction::Search { sources, .. } => {
                assert_eq!(sources[0].url, "https://rust-lang.org");
            }
            other => panic!("expected Search, got {other:?}"),
        },
        other => panic!("expected WebSearchCall, got {other:?}"),
    }
    match &items[4] {
        OutputItem::ComputerCall { action, .. } => {
            assert_eq!(
                *action,
                Some(ComputerAction::Click {
                    button: MouseButton::Left,
                    x: 10,
                    y: 20,
                    keys: None,
                })
            );
        }
        other => panic!("expected ComputerCall, got {other:?}"),
    }
    match &items[6] {
        OutputItem::CodeInterpreterCall { outputs, .. } => {
            let outs = outputs.as_ref().unwrap();
            assert_eq!(
                outs[0],
                CodeInterpreterOutput::Logs {
                    logs: "1\n".to_owned()
                }
            );
            assert_eq!(
                outs[1],
                CodeInterpreterOutput::Image {
                    url: "https://img".to_owned()
                }
            );
        }
        other => panic!("expected CodeInterpreterCall, got {other:?}"),
    }
    match &items[10] {
        OutputItem::ShellCall { environment, .. } => {
            assert_eq!(
                *environment,
                Some(ShellEnvironment::ContainerReference {
                    container_id: "cntr_2".to_owned()
                })
            );
        }
        other => panic!("expected ShellCall, got {other:?}"),
    }
    match &items[11] {
        OutputItem::ShellCallOutput { output, .. } => {
            assert_eq!(output[0].outcome, ShellOutcome::Exit { exit_code: 0 });
            assert_eq!(output[0].stdout, "hi\n");
        }
        other => panic!("expected ShellCallOutput, got {other:?}"),
    }
    match &items[12] {
        OutputItem::ApplyPatchCall { operation, .. } => {
            assert_eq!(
                *operation,
                ApplyPatchOperation::UpdateFile {
                    diff: "@@ -1 +1 @@".to_owned(),
                    path: "src/lib.rs".to_owned(),
                }
            );
        }
        other => panic!("expected ApplyPatchCall, got {other:?}"),
    }
    match &items[14] {
        OutputItem::McpCall { error, .. } => {
            assert_eq!(
                *error,
                Some(McpCallError::Structured(McpToolCallError::HttpError {
                    code: 502,
                    message: "bad gateway".to_owned(),
                }))
            );
        }
        other => panic!("expected McpCall structured error, got {other:?}"),
    }
    match &items[15] {
        OutputItem::McpCall { error, .. } => {
            assert_eq!(
                *error,
                Some(McpCallError::Message("legacy string error".to_owned()))
            );
        }
        other => panic!("expected McpCall legacy string error, got {other:?}"),
    }
    match &items[23] {
        OutputItem::ToolSearchCall { execution, .. } => {
            assert_eq!(*execution, ToolSearchExecution::Server);
        }
        other => panic!("expected ToolSearchCall, got {other:?}"),
    }
    match &items[27] {
        OutputItem::MultiAgentCall { action, .. } => {
            assert_eq!(*action, MultiAgentAction::SpawnAgent);
        }
        other => panic!("expected MultiAgentCall, got {other:?}"),
    }
    assert!(matches!(items[29], OutputItem::Unknown));
}

#[test]
fn openai_responses_all_additional_stream_events_verified() {
    let cases = [
        r#"{"type":"response.reasoning_summary_part.done","item_id":"rs_1","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":"summary"},"status":"incomplete","sequence_number":5}"#,
        r#"{"type":"response.output_text.annotation.added","item_id":"msg_1","output_index":0,"content_index":0,"annotation_index":0,"annotation":null,"sequence_number":6}"#,
        r#"{"type":"response.audio.delta","delta":"AAAA","sequence_number":7}"#,
        r#"{"type":"response.audio.done","sequence_number":8}"#,
        r#"{"type":"response.audio.transcript.delta","delta":"hi","sequence_number":9}"#,
        r#"{"type":"response.audio.transcript.done","sequence_number":10}"#,
        r#"{"type":"response.code_interpreter_call.in_progress","item_id":"ci_1","output_index":0,"sequence_number":11}"#,
        r#"{"type":"response.code_interpreter_call.interpreting","item_id":"ci_1","output_index":0,"sequence_number":12}"#,
        r#"{"type":"response.code_interpreter_call.completed","item_id":"ci_1","output_index":0,"sequence_number":13}"#,
        r#"{"type":"response.code_interpreter_call_code.delta","item_id":"ci_1","output_index":0,"delta":"x=1","sequence_number":14}"#,
        r#"{"type":"response.code_interpreter_call_code.done","item_id":"ci_1","output_index":0,"code":"x=1","sequence_number":15}"#,
        r#"{"type":"response.compaction.compacting","item_id":"cmp_1","output_index":0,"sequence_number":16}"#,
        r#"{"type":"response.image_generation_call.in_progress","item_id":"ig_1","output_index":0,"sequence_number":17}"#,
        r#"{"type":"response.image_generation_call.generating","item_id":"ig_1","output_index":0,"sequence_number":18}"#,
        r#"{"type":"response.image_generation_call.completed","item_id":"ig_1","output_index":0,"sequence_number":19}"#,
        r#"{"type":"response.image_generation_call.partial_image","item_id":"ig_1","output_index":0,"partial_image_b64":"img","partial_image_index":0,"output_format":"png","size":"1024x1024","sequence_number":20}"#,
        r#"{"type":"response.mcp_call.in_progress","item_id":"m_1","output_index":0,"sequence_number":21}"#,
        r#"{"type":"response.mcp_call.completed","item_id":"m_1","output_index":0,"sequence_number":22}"#,
        r#"{"type":"response.mcp_call.failed","item_id":"m_1","output_index":0,"sequence_number":23}"#,
        r#"{"type":"response.mcp_call_arguments.delta","item_id":"m_1","output_index":0,"delta":"{\"a\":","sequence_number":24}"#,
        r#"{"type":"response.mcp_call_arguments.done","item_id":"m_1","output_index":0,"arguments":"{\"a\":1}","sequence_number":25}"#,
        r#"{"type":"response.mcp_list_tools.in_progress","item_id":"ml_1","output_index":0,"sequence_number":26}"#,
        r#"{"type":"response.mcp_list_tools.completed","item_id":"ml_1","output_index":0,"sequence_number":27}"#,
        r#"{"type":"response.mcp_list_tools.failed","item_id":"ml_1","output_index":0,"sequence_number":28}"#,
        r#"{"type":"response.custom_tool_call_input.delta","item_id":"ct_1","output_index":0,"delta":"SEL","sequence_number":29}"#,
        r#"{"type":"response.custom_tool_call_input.done","item_id":"ct_1","output_index":0,"input":"SELECT 1","sequence_number":30}"#,
        r#"{"type":"response.shell_call_command.added","command":"ls","command_index":0,"output_index":0,"sequence_number":31}"#,
        r#"{"type":"response.shell_call_command.delta","command_index":0,"delta":" -la","output_index":0,"obfuscation":"xy","sequence_number":32}"#,
        r#"{"type":"response.shell_call_command.done","command":"ls -la","command_index":0,"output_index":0,"sequence_number":33}"#,
        r#"{"type":"response.shell_call_output_content.delta","command_index":0,"delta":{"stdout":"ok"},"item_id":"sho_1","output_index":0,"sequence_number":34}"#,
        r#"{"type":"response.shell_call_output_content.done","command_index":0,"item_id":"sho_1","output":[{"outcome":{"type":"timeout"},"stdout":"","stderr":"timed out"}],"output_index":0,"sequence_number":35}"#,
        r#"{"type":"codex.response.metadata","headers":{"X-Codex-Turn-State":"turn_abc","x-ignored":"1"}}"#,
        r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down","param":null,"headers":{"Retry-After":"5"},"sequence_number":36}"#,
    ];

    let parsed: Vec<ResponsesStreamEvent> = cases
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();

    assert!(matches!(
        parsed[0],
        ResponsesStreamEvent::ReasoningSummaryPartDone {
            status: Some(ref s),
            sequence_number: 5,
            ..
        } if *s == ItemStatus::Incomplete
    ));
    assert!(matches!(
        parsed[1],
        ResponsesStreamEvent::OutputTextAnnotationAdded {
            annotation: None,
            sequence_number: 6,
            ..
        }
    ));
    assert!(matches!(
        parsed[15],
        ResponsesStreamEvent::ImageGenerationCallPartialImage {
            partial_image_index: 0,
            ref partial_image_b64,
            ..
        } if partial_image_b64 == "img"
    ));
    assert!(matches!(
        parsed[25],
        ResponsesStreamEvent::CustomToolCallInputDone { ref input, .. } if input == "SELECT 1"
    ));
    assert!(matches!(
        parsed[29],
        ResponsesStreamEvent::ShellCallOutputContentDelta { ref delta, .. }
            if delta.stdout.as_deref() == Some("ok")
    ));
    assert!(matches!(
        parsed[30],
        ResponsesStreamEvent::ShellCallOutputContentDone { ref output, .. }
            if output[0].outcome == ShellOutcome::Timeout
    ));
    match &parsed[31] {
        ResponsesStreamEvent::Metadata { headers } => {
            assert_eq!(
                headers.as_ref().unwrap().turn_state.as_deref(),
                Some("turn_abc")
            );
        }
        other => panic!("expected Metadata, got {other:?}"),
    }
    match &parsed[32] {
        ResponsesStreamEvent::ResponseError {
            code,
            message,
            headers,
            sequence_number,
            ..
        } => {
            assert_eq!(*code, Some(ResponseErrorCode::RateLimitExceeded));
            assert_eq!(message, "slow down");
            assert_eq!(headers.as_ref().unwrap().retry_after.as_deref(), Some("5"));
            assert_eq!(*sequence_number, 36);
        }
        other => panic!("expected ResponseError, got {other:?}"),
    }
    assert!(matches!(
        serde_json::from_str::<ResponsesStreamEvent>(r#"{"type":"response.future_event"}"#)
            .unwrap(),
        ResponsesStreamEvent::Unknown
    ));
}
