#![allow(clippy::unwrap_used, clippy::panic, clippy::str_to_string, clippy::string_slice)]

use std::{env, fs};

use aelita_protocol::anthropic::types::content::{
    AdvisorToolResultContent, AdvisorToolResultErrorCode, AssistantRole,
    BashCodeExecutionToolResultContent, CacheMissReason, Citation,
    CodeExecutionToolResultContent, CompactionBlock, ContainerSkillType, ContentBlock,
    ContextManagementEditResponse, DocumentSource, InputTransformation, InputTransformationReason,
    McpToolResultContent, MessageObjectType, PlainTextMediaType, RawMessage, RefusalCategory,
    ServerToolName, TextEditorCodeExecutionToolResultContent, TextEditorFileType, ToolCaller,
    ToolSearchToolResultContent, WebFetchToolResultContent, WebSearchToolResultContent,
    WebSearchToolResultErrorCode, WebSearchToolResultErrorType,
};
use aelita_protocol::anthropic::types::error::{ErrorResponse, ErrorResponseType, ErrorType};
use aelita_protocol::anthropic::types::event::{StopReason, StreamEvent};
use aelita_protocol::anthropic::types::model::{ModelLifecycle, ModelLine, ModelsListResponse};
use aelita_protocol::anthropic::types::request::CreateMessageRequest;
use aelita_protocol::anthropic::types::tools::{
    ToolAdditionTarget, ToolChangeBlock, ToolRemovalTarget,
};
use aelita_protocol::anthropic::types::usage::{
    FallbackCreditNotAppliedReason, FallbackCreditStatus, MessageTokensCount, ServiceTier, Speed,
    UsageIteration,
};
use serde_json::{Value, json};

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
    assert_eq!(msg.ty, MessageObjectType::Message);
    assert_eq!(msg.role, AssistantRole::Assistant);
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
            assert_eq!(serde_json::to_value(&tu.input).unwrap(), json!({"value": "test"}));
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

    match &msg.content[4] {
        ContentBlock::ServerToolUse(stu) => assert_eq!(stu.name, ServerToolName::WebFetch),
        other => panic!("expected ServerToolUse, got {other:?}"),
    }

    match &msg.content[5] {
        ContentBlock::WebSearchToolResult(ws) => match &ws.content {
            WebSearchToolResultContent::Error(err) => {
                assert_eq!(err.ty, WebSearchToolResultErrorType::WebSearchToolResultError);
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
                        media_type: PlainTextMediaType::TextPlain,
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
            assert_eq!(serde_json::to_value(&m.input).unwrap(), json!({"repo": "aelita"}));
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
    assert_eq!(err.ty, ErrorResponseType::Error);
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

const OFFICIAL_MESSAGES_DOC: &str = include_str!("../../../Doc/References/Anthropic/messages.md");

const LOCAL_GATEWAY_USAGE_TELEMETRY_KEYS: &[&str] = &[
    "prefix_tokens",
    "state_source",
    "lost_state",
    "reuse_end",
    "reuse_end_tokens",
];

fn extract_doc_curl_requests(doc: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(fence_pos) = rest.find("```bash cURL") {
        let after_fence = &rest[fence_pos + "```bash cURL".len()..];
        let end_pos = after_fence.find("```").unwrap();
        let block = &after_fence[..end_pos];
        let mut cursor = block;
        while let Some(d_pos) = cursor.find("-d ") {
            let after_d = cursor[d_pos + 3..].trim_start();
            if let Some(after_quote) = after_d.strip_prefix('\'') {
                let close = after_quote.find('\'').unwrap();
                let json_str = after_quote[..close].trim();
                if json_str.starts_with('{') {
                    out.push(serde_json::from_str(json_str).unwrap());
                }
                cursor = &after_quote[close + 1..];
            } else if let Some(after_eof) = after_d.strip_prefix("@- <<EOF") {
                let close = after_eof
                    .find("\r\n  EOF")
                    .or_else(|| after_eof.find("\n  EOF"))
                    .or_else(|| after_eof.find("\r\nEOF"))
                    .or_else(|| after_eof.find("\nEOF"))
                    .unwrap();
                let json_str = after_eof[..close].trim();
                out.push(serde_json::from_str(json_str).unwrap());
                cursor = &after_eof[close..];
            } else {
                cursor = after_d;
            }
        }
        rest = &after_fence[end_pos + 3..];
    }
    out
}

fn extract_doc_json_outputs(doc: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(fence_pos) = rest.find("```json Output") {
        let after_fence = &rest[fence_pos + "```json Output".len()..];
        let end_pos = after_fence.find("```").unwrap();
        let json_str = after_fence[..end_pos].trim();
        out.push(serde_json::from_str(json_str).unwrap());
        rest = &after_fence[end_pos + 3..];
    }
    out
}

fn assert_exact_json_type_and_value(expected: &Value, actual: &Value, path: &str, ignore_nulls: bool) {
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
                assert_exact_json_type_and_value(ev, av, &format!("{path}[{idx}]"), ignore_nulls);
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
                assert_exact_json_type_and_value(ev, av, &format!("{path}.{k}"), ignore_nulls);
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

fn strip_local_gateway_telemetry(value: &Value) -> Value {
    let mut cloned = value.clone();
    if let Some(obj) = cloned.as_object_mut() {
        obj.remove("timings");
        if let Some(usage) = obj.get_mut("usage").and_then(Value::as_object_mut) {
            for key in LOCAL_GATEWAY_USAGE_TELEMETRY_KEYS {
                usage.remove(*key);
            }
        }
        if let Some(msg) = obj.get_mut("message") {
            *msg = strip_local_gateway_telemetry(msg);
        }
    }
    cloned
}

#[test]
fn official_anthropic_messages_md_requests_and_responses_exact_roundtrip() {
    let requests = extract_doc_curl_requests(OFFICIAL_MESSAGES_DOC);
    let outputs = extract_doc_json_outputs(OFFICIAL_MESSAGES_DOC);
    assert_eq!(requests.len(), 6, "expected 6 cURL request examples in messages.md");
    assert_eq!(outputs.len(), 5, "expected 5 JSON output examples in messages.md");

    for (idx, expected) in requests.iter().enumerate() {
        let parsed: CreateMessageRequest = serde_json::from_value(expected.clone())
            .unwrap_or_else(|err| panic!("messages.md request[{idx}] failed to deserialize: {err}"));
        let roundtripped = serde_json::to_value(&parsed).unwrap();
        assert_exact_json_type_and_value(
            expected,
            &roundtripped,
            &format!("messages.md.request[{idx}]"),
            false,
        );
    }

    for (idx, expected) in outputs.iter().enumerate() {
        let parsed: RawMessage = serde_json::from_value(expected.clone())
            .unwrap_or_else(|err| panic!("messages.md output[{idx}] failed to deserialize: {err}"));
        assert_eq!(parsed.ty, MessageObjectType::Message);
        assert_eq!(parsed.role, AssistantRole::Assistant);
        assert_eq!(parsed.stop_sequence, None);
        let roundtripped = serde_json::to_value(&parsed).unwrap();
        assert_exact_json_type_and_value(
            expected,
            &roundtripped,
            &format!("messages.md.output[{idx}]"),
            false,
        );
    }
}

#[test]
fn anthropic_messages_strong_typing_rejects_invalid_mutations_of_real_payloads() {
    let requests = extract_doc_curl_requests(OFFICIAL_MESSAGES_DOC);
    let outputs = extract_doc_json_outputs(OFFICIAL_MESSAGES_DOC);

    // 2026-10-21 forbids temperature, top_p, top_k and unknown fields on CreateMessageRequest.
    for (field, bad_val) in [
        ("temperature", json!(0.5)),
        ("top_p", json!(0.9)),
        ("top_k", json!(40)),
        ("unknown_field", json!(true)),
    ] {
        let mut mutated = requests[0].clone();
        mutated[field] = bad_val;
        assert!(
            serde_json::from_value::<CreateMessageRequest>(mutated).is_err(),
            "CreateMessageRequest must reject `{field}`"
        );
    }

    // Unsupported image media_type mutated onto messages.md base64 vision request.
    let mut bad_media = requests[4].clone();
    bad_media["messages"][0]["content"][0]["source"]["media_type"] = json!("image/bmp");
    assert!(serde_json::from_value::<CreateMessageRequest>(bad_media).is_err());

    // Wrong literal type/role and float token count mutated onto messages.md output[0].
    let mut bad_type = outputs[0].clone();
    bad_type["type"] = json!("chat.completion");
    assert!(serde_json::from_value::<RawMessage>(bad_type).is_err());

    let mut bad_role = outputs[0].clone();
    bad_role["role"] = json!("user");
    assert!(serde_json::from_value::<RawMessage>(bad_role).is_err());

    let mut float_tokens = outputs[0].clone();
    float_tokens["usage"]["input_tokens"] = json!(12.5);
    assert!(serde_json::from_value::<RawMessage>(float_tokens).is_err());

    // Non-object tool_use.input must be rejected on RawMessage.
    let mut bad_tool_input = outputs[0].clone();
    bad_tool_input["content"] = json!([{"type": "tool_use", "id": "toolu_011LF2VkWpAfJnTKJcmh1PNf", "name": "test_tool", "input": "not_an_object"}]);
    assert!(serde_json::from_value::<RawMessage>(bad_tool_input).is_err());

    // Wrong ErrorResponse wrapper literal must be rejected.
    let bad_err = json!({"type": "failure", "error": {"type": "rate_limit_error", "message": "limit"}});
    assert!(serde_json::from_value::<ErrorResponse>(bad_err).is_err());

    // CompactionBlock.tool_changes is strongly typed (no raw Value bypass).
    let typed_compaction: CompactionBlock = serde_json::from_value(json!({
        "content": "summary",
        "tool_changes": [
            {"type": "tool_addition", "tool": {"type": "tool_reference", "name": "get_weather"}},
            {"type": "tool_removal", "tool": {"type": "mcp_tool_reference", "name": "list_issues", "server_name": "github"}}
        ]
    }))
    .unwrap();
    let changes = typed_compaction.tool_changes.as_ref().unwrap();
    assert_eq!(changes.len(), 2);
    assert!(matches!(
        &changes[0],
        ToolChangeBlock::ToolAddition(add) if matches!(&add.tool, ToolAdditionTarget::ToolReference { name } if name == "get_weather")
    ));
    assert!(matches!(
        &changes[1],
        ToolChangeBlock::ToolRemoval(rem) if matches!(&rem.tool, ToolRemovalTarget::McpToolReference { name, server_name } if name == "list_issues" && server_name == "github")
    ));
    assert!(
        serde_json::from_value::<CompactionBlock>(json!({
            "content": "summary",
            "tool_changes": [{"unexpected": true}]
        }))
        .is_err()
    );
}

#[test]
fn live_anthropic_capture_deserializes_with_exact_field_types_and_values() {
    let Ok(path) = env::var("AELITA_LIVE_ANTHROPIC_CAPTURE_PATH") else {
        return;
    };
    let raw = fs::read_to_string(&path).unwrap();
    let root: Value = serde_json::from_str(&raw).unwrap();
    let endpoints = root["endpoints"].as_object().unwrap();

    let mut verified_unary = 0usize;
    let mut verified_events = 0usize;
    let mut verified_errors = 0usize;
    for (ep_name, ep_val) in endpoints {
        let cases = ep_val["cases"].as_object().unwrap();
        for (case_name, case_val) in cases {
            let status = case_val["status"].as_i64().unwrap();
            let req_val = &case_val["request"];
            let parsed_req: CreateMessageRequest = serde_json::from_value(req_val.clone()).unwrap();
            assert_exact_json_type_and_value(
                req_val,
                &serde_json::to_value(&parsed_req).unwrap(),
                &format!("{ep_name}.{case_name}.request"),
                false,
            );
            if status == 200 {
                if let Some(resp_val) = case_val.get("response") {
                    let parsed: RawMessage = serde_json::from_value(resp_val.clone()).unwrap();
                    let stripped = strip_local_gateway_telemetry(resp_val);
                    assert_exact_json_type_and_value(
                        &stripped,
                        &serde_json::to_value(&parsed).unwrap(),
                        &format!("{ep_name}.{case_name}.response"),
                        false,
                    );
                    verified_unary += 1;
                } else if let Some(events) = case_val.get("events").and_then(Value::as_array) {
                    for (idx, frame) in events.iter().enumerate() {
                        let data = &frame["data"];
                        let parsed: StreamEvent = serde_json::from_value(data.clone()).unwrap();
                        assert!(
                            !matches!(parsed, StreamEvent::Unknown),
                            "unexpected Unknown event at {ep_name}.{case_name}.events[{idx}]: {data}"
                        );
                        let stripped = strip_local_gateway_telemetry(data);
                        assert_exact_json_type_and_value(
                            &stripped,
                            &serde_json::to_value(&parsed).unwrap(),
                            &format!("{ep_name}.{case_name}.events[{idx}]"),
                            true,
                        );
                        verified_events += 1;
                    }
                }
            } else if status >= 400
                && let Some(err_val) = case_val.get("response")
            {
                let parsed: ErrorResponse = serde_json::from_value(err_val.clone()).unwrap();
                assert_exact_json_type_and_value(
                    err_val,
                    &serde_json::to_value(&parsed).unwrap(),
                    &format!("{ep_name}.{case_name}.error"),
                    false,
                );
                verified_errors += 1;
            }
        }
    }
    assert!(verified_unary > 0, "expected at least one HTTP 200 unary capture");
    assert!(verified_events > 0, "expected at least one HTTP 200 SSE event capture");
    let _ = verified_errors;
}

#[test]
fn anthropic_content_block_image_cache_control_and_constructors() {
    use aelita_protocol::anthropic::types::content::{
        CompactionBlock, ContentBlock, ImageBlock, ImageSource, RedactedThinkingBlock, TextBlock,
        ThinkingBlock,
    };
    use aelita_protocol::anthropic::types::tools::{CacheControlEphemeral, CacheTtl};

    let cc_default = CacheControlEphemeral::ephemeral();
    let cc_1h = CacheControlEphemeral::ephemeral_with_ttl(CacheTtl::OneHour);
    assert_eq!(serde_json::to_value(cc_default).unwrap(), json!({"type": "ephemeral"}));
    assert_eq!(serde_json::to_value(cc_1h).unwrap(), json!({"type": "ephemeral", "ttl": "1h"}));

    let mut text = ContentBlock::Text(TextBlock {
        text: "hello".to_owned(),
        citations: None,
        cache_control: None,
    });
    assert_eq!(text.plain_text(), Some("hello"));
    *text.cache_control_mut().unwrap() = Some(cc_1h);
    assert_eq!(
        serde_json::to_value(&text).unwrap(),
        json!({"type": "text", "text": "hello", "cache_control": {"type": "ephemeral", "ttl": "1h"}})
    );

    let mut image = ContentBlock::Image(ImageBlock {
        source: ImageSource::File {
            file_id: "file_123".to_owned(),
        },
        cache_control: None,
    });
    assert_eq!(image.plain_text(), None);
    *image.cache_control_mut().unwrap() = Some(cc_default);
    let image_rt: ContentBlock =
        serde_json::from_value(serde_json::to_value(&image).unwrap()).unwrap();
    assert_eq!(image_rt, image);

    let mut thinking = ContentBlock::Thinking(ThinkingBlock::new("step", Some("sig".to_owned())));
    assert!(thinking.cache_control_mut().is_none());
    let mut redacted = ContentBlock::RedactedThinking(RedactedThinkingBlock::new("opaque"));
    assert!(redacted.cache_control_mut().is_none());
    let mut compaction = ContentBlock::Compaction(CompactionBlock::signed("sum", "csig"));
    assert!(compaction.cache_control_mut().is_none());
}
