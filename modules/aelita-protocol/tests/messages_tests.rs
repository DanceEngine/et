#![allow(clippy::unwrap_used, clippy::panic)]

use aelita_protocol::anthropic::types::content::{
    AdvisorToolResultContent, AdvisorToolResultErrorCode, BashCodeExecutionToolResultContent,
    CacheMissReason, Citation, CodeExecutionToolResultContent, ContainerSkillType, ContentBlock,
    ContextManagementEditResponse, DocumentSource, InputTransformation, InputTransformationReason,
    McpToolResultContent, RawMessage, RefusalCategory, TextEditorCodeExecutionToolResultContent,
    TextEditorFileType, ToolCaller, ToolSearchToolResultContent, WebFetchToolResultContent,
    WebSearchToolResultContent, WebSearchToolResultErrorCode,
};
use aelita_protocol::anthropic::types::error::{ErrorResponse, ErrorType};
use aelita_protocol::anthropic::types::event::StopReason;
use aelita_protocol::anthropic::types::model::{ModelLifecycle, ModelLine, ModelsListResponse};
use aelita_protocol::anthropic::types::usage::{
    FallbackCreditNotAppliedReason, FallbackCreditStatus, MessageTokensCount, ServiceTier, Speed,
    UsageIteration,
};
use serde_json::json;

#[test]
fn real_anthropic_recorded_messages_response_tool_runner_fixture() {
    let raw = r#"{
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
          "input": {
            "value": "test"
          }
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

    let msg: RawMessage = serde_json::from_str(raw).unwrap();
    assert_eq!(msg.id, "msg_012foMGXNQ1eqhaq3QvA5dY6");
    assert_eq!(msg.ty, "message");
    assert_eq!(msg.role, "assistant");
    assert_eq!(msg.model, "claude-opus-4-8");
    assert_eq!(msg.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(msg.stop_sequence, None);
    assert_eq!(msg.container, None);
    assert_eq!(msg.diagnostics, None);
    assert_eq!(msg.stop_details, None);
    assert_eq!(msg.context_management, None);
    assert_eq!(msg.content.len(), 2);

    match &msg.content[0] {
        ContentBlock::Text(tb) => {
            assert_eq!(
                tb.text,
                "I'll use the test_tool with the value \"test\" as requested, then provide a final response."
            );
            assert_eq!(tb.citations, None);
        }
        other => panic!("expected Text, got {other:?}"),
    }

    match &msg.content[1] {
        ContentBlock::ToolUse(tu) => {
            assert_eq!(tu.id, "toolu_011LF2VkWpAfJnTKJcmh1PNf");
            assert_eq!(tu.name, "test_tool");
            assert_eq!(tu.input, json!({"value": "test"}));
            assert_eq!(tu.caller, None);
            assert_eq!(tu.toolset_name, None);
        }
        other => panic!("expected ToolUse, got {other:?}"),
    }

    assert_eq!(msg.usage.input_tokens, 415);
    assert_eq!(msg.usage.output_tokens, 76);
    assert_eq!(msg.usage.cache_creation_input_tokens, Some(0));
    assert_eq!(msg.usage.cache_read_input_tokens, Some(0));
    let cc = msg.usage.cache_creation.as_ref().unwrap();
    assert_eq!(cc.ephemeral_5m_input_tokens, 0);
    assert_eq!(cc.ephemeral_1h_input_tokens, 0);
    assert_eq!(msg.usage.service_tier, Some(ServiceTier::Standard));
}

#[test]
fn real_anthropic_full_ga_and_beta_content_blocks_and_metadata() {
    let raw = r#"{
      "id": "msg_full_2026_01",
      "type": "message",
      "role": "assistant",
      "model": "claude-opus-4-8",
      "container": {
        "id": "cntr_01ABC",
        "expires_at": "2026-12-04T00:00:00Z",
        "skills": [
          {"skill_id": "pdf", "type": "anthropic", "version": "2026-01-01"},
          {"skill_id": "custom_lint", "type": "custom", "version": "1"}
        ]
      },
      "diagnostics": {
        "cache_miss_reason": {
          "type": "tools_changed",
          "cache_missed_input_tokens": 1200
        }
      },
      "context_management": {
        "applied_edits": [
          {"type": "clear_tool_uses_20250919", "cleared_input_tokens": 500, "cleared_tool_uses": 3},
          {"type": "clear_thinking_20251015", "cleared_input_tokens": 250, "cleared_thinking_turns": 2}
        ]
      },
      "input_transformations": [
        {"type": "thinking_dropped", "path": "messages[1].content[0]", "reason": "model_binding_mismatch"}
      ],
      "stop_reason": "refusal",
      "stop_sequence": null,
      "stop_details": {
        "type": "refusal",
        "category": "cyber",
        "explanation": "Policy refusal",
        "fallback_credit_token": "tok_fallback_99",
        "fallback_has_prefill_claim": false,
        "recommended_model": "claude-sonnet-4-6"
      },
      "content": [
        {
          "type": "thinking",
          "thinking": "Evaluating request",
          "signature": "sig_xyz"
        },
        {
          "type": "redacted_thinking",
          "data": "opaque_base64"
        },
        {
          "type": "text",
          "text": "Cited answer",
          "citations": [
            {"type": "char_location", "cited_text": "a", "document_index": 0, "document_title": "Doc", "start_char_index": 1, "end_char_index": 2, "file_id": "file_1"},
            {"type": "page_location", "cited_text": "b", "document_index": 1, "document_title": null, "start_page_number": 3, "end_page_number": 4, "file_id": null},
            {"type": "content_block_location", "cited_text": "c", "document_index": 2, "document_title": "Notes", "start_block_index": 0, "end_block_index": 1, "file_id": null},
            {"type": "web_search_result_location", "cited_text": "d", "encrypted_index": "eidx_1", "title": "Example", "url": "https://example.com"},
            {"type": "search_result_location", "cited_text": "e", "end_block_index": 2, "search_result_index": 0, "source": "kb://1", "start_block_index": 1, "title": "KB"}
          ]
        },
        {
          "type": "tool_use",
          "id": "toolu_1",
          "name": "run_sql",
          "input": {"q": "SELECT 1"},
          "caller": {"type": "code_execution_20260120", "tool_id": "srvtoolu_ce_1"},
          "toolset_name": "analytics"
        },
        {
          "type": "server_tool_use",
          "id": "srvtoolu_wf_1",
          "name": "web_fetch",
          "input": {"url": "https://example.com/doc"},
          "caller": {"type": "direct"}
        },
        {
          "type": "web_search_tool_result",
          "tool_use_id": "srvtoolu_ws_err",
          "caller": {"type": "direct"},
          "content": {"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"}
        },
        {
          "type": "web_fetch_tool_result",
          "tool_use_id": "srvtoolu_wf_1",
          "caller": {"type": "direct"},
          "content": {
            "type": "web_fetch_result",
            "url": "https://example.com/doc",
            "retrieved_at": "2026-12-03T10:00:00Z",
            "content": {
              "type": "document",
              "title": "Spec",
              "citations": {"enabled": true},
              "source": {"type": "text", "media_type": "text/plain", "data": "hello spec"}
            }
          }
        },
        {
          "type": "code_execution_tool_result",
          "tool_use_id": "srvtoolu_ce_1",
          "content": {
            "type": "encrypted_code_execution_result",
            "content": [{"type": "code_execution_output", "file_id": "file_out_1"}],
            "encrypted_stdout": "enc_out",
            "return_code": 0,
            "stderr": ""
          }
        },
        {
          "type": "bash_code_execution_tool_result",
          "tool_use_id": "srvtoolu_bash_1",
          "content": {
            "type": "bash_code_execution_result",
            "content": [{"type": "bash_code_execution_output", "file_id": "file_bash_1"}],
            "return_code": 0,
            "stderr": "",
            "stdout": "ok\n"
          }
        },
        {
          "type": "text_editor_code_execution_tool_result",
          "tool_use_id": "srvtoolu_te_1",
          "content": {
            "type": "text_editor_code_execution_view_result",
            "content": "fn main() {}",
            "file_type": "text",
            "num_lines": 1,
            "start_line": 1,
            "total_lines": 1
          }
        },
        {
          "type": "tool_search_tool_result",
          "tool_use_id": "srvtoolu_ts_1",
          "content": {
            "type": "tool_search_tool_search_result",
            "tool_references": [{"type": "tool_reference", "tool_name": "get_weather"}]
          }
        },
        {
          "type": "container_upload",
          "file_id": "file_up_1"
        },
        {
          "type": "advisor_tool_result",
          "tool_use_id": "srvtoolu_adv_1",
          "content": {"type": "advisor_tool_result_error", "error_code": "model_not_found"}
        },
        {
          "type": "mcp_tool_use",
          "id": "mcptu_1",
          "name": "list_issues",
          "server_name": "github",
          "input": {"repo": "aelita"}
        },
        {
          "type": "mcp_tool_result",
          "tool_use_id": "mcptu_1",
          "is_error": false,
          "content": [{"type": "text", "text": "issue #1"}]
        },
        {
          "type": "mcp_tool_listing",
          "mcp_server_name": "github",
          "tools": [{"name": "list_issues", "description": "List repo issues", "input_schema": {"type": "object"}}]
        },
        {
          "type": "compaction",
          "content": "compacted summary",
          "encrypted_content": "enc_compact",
          "signature": "sig_c"
        },
        {
          "type": "fallback",
          "from": {"model": "claude-fable-5"},
          "to": {"model": "claude-opus-4-8"},
          "trigger": {"type": "refusal", "category": "general_harms"}
        }
      ],
      "usage": {
        "input_tokens": 1000,
        "output_tokens": 350,
        "cache_creation_input_tokens": 100,
        "cache_read_input_tokens": 200,
        "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 0},
        "inference_geo": "us",
        "output_tokens_details": {"thinking_tokens": 120},
        "server_tool_use": {"web_search_requests": 2, "web_fetch_requests": 1},
        "service_tier": "priority",
        "speed": "fast",
        "fallback_credit": {
          "status": {
            "type": "not_applied",
            "reason": "expired",
            "remove_to_redeem": ["thinking"]
          }
        },
        "iterations": [
          {
            "type": "advisor_message",
            "model": "claude-opus-4-8",
            "input_tokens": 400,
            "output_tokens": 80,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cache_creation": null
          }
        ]
      }
    }"#;

    let msg: RawMessage = serde_json::from_str(raw).unwrap();
    assert_eq!(msg.id, "msg_full_2026_01");
    assert_eq!(msg.content.len(), 18);

    let container = msg.container.as_ref().unwrap();
    assert_eq!(container.id, "cntr_01ABC");
    assert_eq!(container.expires_at, "2026-12-04T00:00:00Z");
    let skills = container.skills.as_ref().unwrap();
    assert_eq!(skills.len(), 2);
    assert_eq!(skills[0].skill_id, "pdf");
    assert_eq!(skills[0].ty, ContainerSkillType::Anthropic);
    assert_eq!(skills[1].ty, ContainerSkillType::Custom);

    assert_eq!(
        msg.diagnostics.as_ref().unwrap().cache_miss_reason,
        Some(CacheMissReason::ToolsChanged {
            cache_missed_input_tokens: 1200
        })
    );

    let cm = msg.context_management.as_ref().unwrap();
    assert_eq!(cm.applied_edits.len(), 2);
    assert_eq!(
        cm.applied_edits[0],
        ContextManagementEditResponse::ClearToolUses20250919 {
            cleared_input_tokens: 500,
            cleared_tool_uses: 3,
        }
    );
    assert_eq!(
        cm.applied_edits[1],
        ContextManagementEditResponse::ClearThinking20251015 {
            cleared_input_tokens: 250,
            cleared_thinking_turns: 2,
        }
    );

    assert_eq!(
        msg.input_transformations.as_ref().unwrap()[0],
        InputTransformation::ThinkingDropped {
            path: "messages[1].content[0]".to_owned(),
            reason: InputTransformationReason::ModelBindingMismatch,
        }
    );

    let sd = msg.stop_details.as_ref().unwrap();
    assert_eq!(sd.category, Some(RefusalCategory::Cyber));
    assert_eq!(sd.explanation.as_deref(), Some("Policy refusal"));
    assert_eq!(sd.fallback_credit_token.as_deref(), Some("tok_fallback_99"));
    assert_eq!(sd.fallback_has_prefill_claim, Some(false));
    assert_eq!(sd.recommended_model.as_deref(), Some("claude-sonnet-4-6"));

    match &msg.content[2] {
        ContentBlock::Text(tb) => {
            let cits = tb.citations.as_ref().unwrap();
            assert_eq!(cits.len(), 5);
            assert!(matches!(cits[0], Citation::CharLocation(_)));
            assert!(matches!(cits[1], Citation::PageLocation(_)));
            assert!(matches!(cits[2], Citation::ContentBlockLocation(_)));
            assert!(matches!(cits[3], Citation::WebSearchResultLocation(_)));
            assert!(matches!(cits[4], Citation::SearchResultLocation(_)));
        }
        other => panic!("expected Text, got {other:?}"),
    }

    match &msg.content[3] {
        ContentBlock::ToolUse(tu) => {
            assert_eq!(
                tu.caller,
                Some(ToolCaller::CodeExecution20260120 {
                    tool_id: "srvtoolu_ce_1".to_owned()
                })
            );
            assert_eq!(tu.toolset_name.as_deref(), Some("analytics"));
        }
        other => panic!("expected ToolUse, got {other:?}"),
    }

    match &msg.content[5] {
        ContentBlock::WebSearchToolResult(ws) => match &ws.content {
            WebSearchToolResultContent::Error(err) => {
                assert_eq!(err.ty.as_deref(), Some("web_search_tool_result_error"));
                assert_eq!(
                    err.error_code,
                    WebSearchToolResultErrorCode::MaxUsesExceeded
                );
            }
            other => panic!("expected Error, got {other:?}"),
        },
        other => panic!("expected WebSearchToolResult, got {other:?}"),
    }

    match &msg.content[6] {
        ContentBlock::WebFetchToolResult(wf) => match &wf.content {
            WebFetchToolResultContent::Result(res) => {
                assert_eq!(res.url, "https://example.com/doc");
                assert_eq!(res.retrieved_at.as_deref(), Some("2026-12-03T10:00:00Z"));
                assert_eq!(res.content.title.as_deref(), Some("Spec"));
                assert!(res.content.citations.as_ref().unwrap().enabled);
                assert_eq!(
                    res.content.source,
                    DocumentSource::Text {
                        data: "hello spec".to_owned(),
                        media_type: "text/plain".to_owned(),
                    }
                );
            }
            other => panic!("expected WebFetchBlock, got {other:?}"),
        },
        other => panic!("expected WebFetchToolResult, got {other:?}"),
    }

    match &msg.content[7] {
        ContentBlock::CodeExecutionToolResult(ce) => match &ce.content {
            CodeExecutionToolResultContent::EncryptedResult(enc) => {
                assert_eq!(enc.encrypted_stdout, "enc_out");
                assert_eq!(enc.return_code, 0);
                assert_eq!(enc.content[0].file_id, "file_out_1");
            }
            other => panic!("expected EncryptedResult, got {other:?}"),
        },
        other => panic!("expected CodeExecutionToolResult, got {other:?}"),
    }

    match &msg.content[8] {
        ContentBlock::BashCodeExecutionToolResult(b) => match &b.content {
            BashCodeExecutionToolResultContent::Result(r) => {
                assert_eq!(r.stdout, "ok\n");
                assert_eq!(r.content[0].file_id, "file_bash_1");
            }
            other => panic!("expected BashResult, got {other:?}"),
        },
        other => panic!("expected BashCodeExecutionToolResult, got {other:?}"),
    }

    match &msg.content[9] {
        ContentBlock::TextEditorCodeExecutionToolResult(te) => match &te.content {
            TextEditorCodeExecutionToolResultContent::ViewResult(v) => {
                assert_eq!(v.content, "fn main() {}");
                assert_eq!(v.file_type, TextEditorFileType::Text);
                assert_eq!(v.num_lines, Some(1));
                assert_eq!(v.start_line, Some(1));
                assert_eq!(v.total_lines, Some(1));
            }
            other => panic!("expected ViewResult, got {other:?}"),
        },
        other => panic!("expected TextEditorCodeExecutionToolResult, got {other:?}"),
    }

    match &msg.content[10] {
        ContentBlock::ToolSearchToolResult(ts) => match &ts.content {
            ToolSearchToolResultContent::Result(r) => {
                assert_eq!(r.tool_references.len(), 1);
                assert_eq!(r.tool_references[0].tool_name, "get_weather");
            }
            other => panic!("expected ToolSearchResult, got {other:?}"),
        },
        other => panic!("expected ToolSearchToolResult, got {other:?}"),
    }

    match &msg.content[12] {
        ContentBlock::AdvisorToolResult(adv) => match &adv.content {
            AdvisorToolResultContent::Error(err) => {
                assert_eq!(err.error_code, AdvisorToolResultErrorCode::ModelNotFound);
            }
            other => panic!("expected Advisor error, got {other:?}"),
        },
        other => panic!("expected AdvisorToolResult, got {other:?}"),
    }

    match &msg.content[13] {
        ContentBlock::McpToolUse(m) => {
            assert_eq!(m.id, "mcptu_1");
            assert_eq!(m.name, "list_issues");
            assert_eq!(m.server_name, "github");
            assert_eq!(m.input, json!({"repo": "aelita"}));
        }
        other => panic!("expected McpToolUse, got {other:?}"),
    }

    match &msg.content[14] {
        ContentBlock::McpToolResult(mr) => {
            assert!(!mr.is_error);
            match &mr.content {
                McpToolResultContent::Blocks(blocks) => {
                    assert_eq!(blocks.len(), 1);
                    assert_eq!(blocks[0].text, "issue #1");
                }
                other => panic!("expected Blocks, got {other:?}"),
            }
        }
        other => panic!("expected McpToolResult, got {other:?}"),
    }

    match &msg.content[15] {
        ContentBlock::McpToolListing(ml) => {
            assert_eq!(ml.mcp_server_name, "github");
            assert_eq!(ml.tools[0].name, "list_issues");
            assert_eq!(ml.tools[0].description.as_deref(), Some("List repo issues"));
        }
        other => panic!("expected McpToolListing, got {other:?}"),
    }

    match &msg.content[16] {
        ContentBlock::Compaction(c) => {
            assert_eq!(c.content.as_deref(), Some("compacted summary"));
            assert_eq!(c.encrypted_content.as_deref(), Some("enc_compact"));
            assert_eq!(c.signature.as_deref(), Some("sig_c"));
        }
        other => panic!("expected Compaction, got {other:?}"),
    }

    match &msg.content[17] {
        ContentBlock::Fallback(fb) => {
            assert_eq!(fb.from.model, "claude-fable-5");
            assert_eq!(fb.to.model, "claude-opus-4-8");
            assert_eq!(fb.trigger.category, Some(RefusalCategory::GeneralHarms));
        }
        other => panic!("expected Fallback, got {other:?}"),
    }

    assert_eq!(msg.usage.service_tier, Some(ServiceTier::Priority));
    assert_eq!(msg.usage.speed, Some(Speed::Fast));
    assert_eq!(
        msg.usage
            .output_tokens_details
            .as_ref()
            .unwrap()
            .thinking_tokens,
        120
    );
    assert_eq!(
        msg.usage
            .server_tool_use
            .as_ref()
            .unwrap()
            .web_search_requests,
        2
    );
    assert_eq!(
        msg.usage
            .server_tool_use
            .as_ref()
            .unwrap()
            .web_fetch_requests,
        1
    );
    assert_eq!(
        msg.usage.fallback_credit.as_ref().unwrap().status,
        FallbackCreditStatus::NotApplied {
            reason: FallbackCreditNotAppliedReason::Expired,
            remove_to_redeem: Some(vec!["thinking".to_owned()]),
        }
    );
    assert_eq!(
        msg.usage.iterations.as_ref().unwrap()[0],
        UsageIteration::AdvisorMessage {
            cache_creation: None,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_tokens: 400,
            model: "claude-opus-4-8".to_owned(),
            output_tokens: 80,
        }
    );
}

#[test]
fn real_anthropic_models_list_and_empty_page_and_count_tokens_and_error() {
    let models_raw = r#"{
      "data": [
        {
          "type": "model",
          "id": "claude-sonnet-4-6",
          "display_name": "Claude Sonnet 4.6",
          "created_at": "2026-03-01T00:00:00Z",
          "deprecated_at": null,
          "retires_at": null,
          "lifecycle": "active",
          "line": "sonnet",
          "max_input_tokens": 1000000,
          "max_tokens": 128000,
          "capabilities": {
            "batch": {"supported": true},
            "citations": {"supported": true},
            "code_execution": {"supported": true},
            "image_input": {"supported": true},
            "pdf_input": {"supported": true},
            "structured_outputs": {"supported": true},
            "server_tools": {
              "supported": true,
              "code_execution": {"supported": true},
              "web_search": {"supported": true}
            },
            "thinking": {
              "supported": true,
              "types": {
                "adaptive": {"supported": true},
                "between_tools": {"supported": true},
                "disabled": {"supported": true},
                "enabled": {"supported": true}
              }
            }
          }
        }
      ],
      "has_more": false,
      "first_id": "claude-sonnet-4-6",
      "last_id": "claude-sonnet-4-6"
    }"#;

    let list: ModelsListResponse = serde_json::from_str(models_raw).unwrap();
    assert_eq!(list.data.len(), 1);
    assert!(!list.has_more);
    assert_eq!(list.first_id.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(list.last_id.as_deref(), Some("claude-sonnet-4-6"));
    let m = &list.data[0];
    assert_eq!(m.id, "claude-sonnet-4-6");
    assert_eq!(m.ty, "model");
    assert_eq!(m.display_name, "Claude Sonnet 4.6");
    assert_eq!(m.lifecycle, Some(ModelLifecycle::Active));
    assert_eq!(m.line, Some(ModelLine::Sonnet));
    assert_eq!(m.max_input_tokens, Some(1_000_000));
    assert_eq!(m.max_tokens, Some(128_000));
    assert!(m.supports_reasoning());
    assert!(m.supports_image_in());
    let caps = m.capabilities.as_ref().unwrap();
    let st = caps.server_tools.as_ref().unwrap();
    assert!(st.supported);
    assert!(st.web_search.as_ref().unwrap().supported);
    let tt = caps.thinking.as_ref().unwrap().types.as_ref().unwrap();
    assert!(tt.between_tools.as_ref().unwrap().supported);
    assert!(tt.disabled.as_ref().unwrap().supported);

    let empty_raw = r#"{"data":[],"has_more":false,"first_id":null,"last_id":null}"#;
    let empty: ModelsListResponse = serde_json::from_str(empty_raw).unwrap();
    assert!(empty.data.is_empty());
    assert_eq!(empty.first_id, None);
    assert_eq!(empty.last_id, None);

    let count_raw = r#"{"input_tokens":2095,"context_management":{"original_input_tokens":4200}}"#;
    let count: MessageTokensCount = serde_json::from_str(count_raw).unwrap();
    assert_eq!(count.input_tokens, 2095);
    assert_eq!(
        count
            .context_management
            .as_ref()
            .unwrap()
            .original_input_tokens,
        4200
    );

    let err_raw = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Number of request tokens has exceeded your per-minute rate limit"},"request_id":"req_011CVLotQepAqEAyhJpvkpZN"}"#;
    let err: ErrorResponse = serde_json::from_str(err_raw).unwrap();
    assert_eq!(err.ty, "error");
    assert_eq!(err.error.error_type, ErrorType::RateLimitError);
    assert_eq!(
        err.error.message,
        "Number of request tokens has exceeded your per-minute rate limit"
    );
    assert_eq!(
        err.request_id.as_deref(),
        Some("req_011CVLotQepAqEAyhJpvkpZN")
    );
}
