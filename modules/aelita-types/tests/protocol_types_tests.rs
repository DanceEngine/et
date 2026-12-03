#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::sync::Arc;

use aelita_types::anthropic::{
    CacheControl, Citation, CitationWebSearchResultLocation, CodeExecutionOutputBlock,
    CodeExecutionResultBlock, CodeExecutionToolResultBlock, CodeExecutionToolResultContent,
    CompactionBlock, MessagesContentBlock, RedactedThinkingBlock, ServerToolUseBlock, TextBlock,
    ThinkingBlock, ToolCaller, ToolUseBlock, WebSearchResultBlock, WebSearchToolResultBlock,
    WebSearchToolResultContent,
};
use aelita_types::context::CompactionOrigin;
use aelita_types::id::{EndpointUrl, ModelId};
use aelita_types::openai::responses::{
    Annotation, CompactContentBlock, CompactItem, CompactMessageContent, LogProb, McpToolCall,
    OutputItem, ReasoningItem, ReasoningTextContent, ResponseTopLogProb, ResponsesToolCall,
    SummaryTextContent,
};
use aelita_types::protocol::{ApiProtocol, AssistantPhase};
use serde_json::{Value, json};

#[test]
fn openai_responses_reasoning_wire_shape_and_replay_strips_status() {
    let reasoning = ReasoningItem {
        id: "rs_abc".to_owned(),
        summary: vec![SummaryTextContent::new("summary line")],
        content: vec![ReasoningTextContent::new("raw thought")],
        encrypted_content: Some("enc_data".to_owned()),
        status: Some("completed".to_owned()),
    };

    let output_item = OutputItem::Reasoning(reasoning);
    let replay_item = output_item.for_input_replay();

    let value = serde_json::to_value(&replay_item).unwrap();
    assert_eq!(value["type"], json!("reasoning"));
    assert_eq!(value["id"], json!("rs_abc"));
    assert_eq!(value["summary"][0]["type"], json!("summary_text"));
    assert_eq!(value["summary"][0]["text"], json!("summary line"));
    assert_eq!(value["content"][0]["type"], json!("reasoning_text"));
    assert_eq!(value["content"][0]["text"], json!("raw thought"));
    assert_eq!(value["encrypted_content"], json!("enc_data"));
    assert!(value.get("status").is_none());

    let back: OutputItem = serde_json::from_value(value).unwrap();
    assert_eq!(back, replay_item);
}

#[test]
fn openai_responses_compact_items_alias_and_rich_content_roundtrip() {
    let wire = json!([
        {
            "type": "compaction_summary",
            "id": "cmp_legacy",
            "encrypted_content": "opaque_cipher"
        },
        {
            "type": "message",
            "id": "msg_1",
            "role": "assistant",
            "phase": "final_answer",
            "content": [
                {
                    "type": "output_text",
                    "text": "answer",
                    "annotations": [
                        {
                            "type": "url_citation",
                            "url": "https://example.com",
                            "start_index": 0,
                            "end_index": 6,
                            "title": "Example"
                        }
                    ],
                    "logprobs": [
                        {
                            "token": "answer",
                            "bytes": [97],
                            "logprob": -0.1,
                            "top_logprobs": [
                                {"token": "answer", "bytes": [97], "logprob": -0.1}
                            ]
                        }
                    ]
                }
            ]
        }
    ]);

    let items: Vec<CompactItem> = serde_json::from_value(wire).unwrap();
    assert_eq!(items.len(), 2);
    assert!(matches!(
        &items[0],
        CompactItem::Compaction {
            id: Some(id),
            encrypted_content
        } if id == "cmp_legacy" && encrypted_content == "opaque_cipher"
    ));

    let expected_msg = CompactItem::Message {
        id: Some("msg_1".to_owned()),
        role: "assistant".to_owned(),
        content: CompactMessageContent::Blocks(vec![CompactContentBlock::OutputText {
            text: "answer".to_owned(),
            annotations: Some(vec![Annotation::UrlCitation {
                url: "https://example.com".to_owned(),
                start_index: 0,
                end_index: 6,
                title: Some("Example".to_owned()),
            }]),
            logprobs: Some(vec![LogProb {
                token: "answer".to_owned(),
                bytes: vec![97],
                logprob: -0.1,
                top_logprobs: vec![ResponseTopLogProb {
                    token: Some("answer".to_owned()),
                    bytes: vec![97],
                    logprob: Some(-0.1),
                }],
            }]),
        }]),
        status: None,
        phase: Some(AssistantPhase::FinalAnswer),
    };
    assert_eq!(items[1], expected_msg);

    let reserialized = serde_json::to_string(&items).unwrap();
    let roundtrip: Vec<CompactItem> = serde_json::from_str(&reserialized).unwrap();
    assert_eq!(roundtrip, items);
}

#[test]
fn openai_responses_tools_identity_and_unknown_forward_compat() {
    let mcp = ResponsesToolCall::McpCall(McpToolCall {
        id: "mcp_1".to_owned(),
        arguments: r#"{"k":"v"}"#.to_owned(),
        name: "search".to_owned(),
        server_label: "docs".to_owned(),
        approval_request_id: None,
        error: None,
        output: Some("ok".to_owned()),
        status: Some("completed".to_owned()),
    });
    assert_eq!(mcp.identity(), (Some("mcp_1"), "mcp_call"));

    let unknown: OutputItem =
        serde_json::from_str(r#"{"type":"future_item_2030","payload":123}"#).unwrap();
    assert_eq!(unknown, OutputItem::Unknown);
}

#[test]
fn anthropic_messages_blocks_wire_roundtrip_and_cache_breakpoint_targeting() {
    let mut blocks = vec![
        MessagesContentBlock::Thinking(ThinkingBlock::new("step", Some("sig_a".to_owned()))),
        MessagesContentBlock::RedactedThinking(RedactedThinkingBlock::new("redacted_blob")),
        MessagesContentBlock::Text(TextBlock {
            text: "hello".to_owned(),
            citations: Some(vec![Citation::WebSearchResultLocation(
                CitationWebSearchResultLocation {
                    cited_text: "hello".to_owned(),
                    encrypted_index: "idx_1".to_owned(),
                    title: Some("Title".to_owned()),
                    url: "https://example.com".to_owned(),
                },
            )]),
            cache_control: None,
        }),
        MessagesContentBlock::ServerToolUse(ServerToolUseBlock {
            id: "srvtoolu_1".to_owned(),
            input: json!({"query": "rust"}),
            name: "web_search".to_owned(),
            caller: Some(ToolCaller::Direct),
            cache_control: None,
        }),
        MessagesContentBlock::WebSearchToolResult(WebSearchToolResultBlock {
            tool_use_id: "srvtoolu_1".to_owned(),
            content: WebSearchToolResultContent::Results(vec![WebSearchResultBlock {
                ty: Some("web_search_result".to_owned()),
                encrypted_content: "enc_res".to_owned(),
                title: "Rust".to_owned(),
                url: "https://rust-lang.org".to_owned(),
                page_age: None,
            }]),
            caller: None,
            cache_control: None,
        }),
        MessagesContentBlock::CodeExecutionToolResult(CodeExecutionToolResultBlock {
            tool_use_id: "srvtoolu_2".to_owned(),
            content: CodeExecutionToolResultContent::Result(CodeExecutionResultBlock {
                content: vec![CodeExecutionOutputBlock {
                    ty: Some("code_execution_output".to_owned()),
                    file_id: "file_99".to_owned(),
                }],
                return_code: 0,
                stderr: String::new(),
                stdout: "42\n".to_owned(),
            }),
            cache_control: None,
        }),
        MessagesContentBlock::ToolUse(ToolUseBlock {
            id: "toolu_1".to_owned(),
            input: json!({"path": "Cargo.toml"}),
            name: "read".to_owned(),
            caller: None,
            toolset_name: None,
            cache_control: None,
        }),
        MessagesContentBlock::Compaction(CompactionBlock::signed("summary", "sig_cmp")),
    ];

    assert!(blocks[0].cache_control_mut().is_none());
    assert!(blocks[1].cache_control_mut().is_none());
    assert!(blocks[7].cache_control_mut().is_none());

    // 从后向前跳过不可缓存块（Compaction）并打在 ToolUse 上
    let marked = blocks.iter_mut().rev().find_map(|block| {
        block.cache_control_mut().map(|slot| {
            *slot = Some(CacheControl::ephemeral());
        })
    });
    assert!(marked.is_some());

    let serialized: Value = serde_json::to_value(&blocks).unwrap();
    assert_eq!(serialized[0]["type"], json!("thinking"));
    assert_eq!(serialized[1]["type"], json!("redacted_thinking"));
    assert_eq!(serialized[2]["type"], json!("text"));
    assert_eq!(serialized[6]["cache_control"]["type"], json!("ephemeral"));
    assert_eq!(serialized[7]["type"], json!("compaction"));

    let decoded: Vec<MessagesContentBlock> = serde_json::from_value(serialized).unwrap();
    assert_eq!(decoded, blocks);

    let unknown: MessagesContentBlock =
        serde_json::from_str(r#"{"type":"future_anthropic_block","x":1}"#).unwrap();
    assert_eq!(unknown, MessagesContentBlock::Unknown);
}

#[test]
fn compaction_origin_matches_same_protocol_and_endpoint_only() {
    let ep_a = EndpointUrl::try_new(Arc::<str>::from("https://api.openai.com/v1")).unwrap();
    let ep_b = EndpointUrl::try_new(Arc::<str>::from("https://proxy.example.com/v1")).unwrap();
    let origin = CompactionOrigin::new(
        ApiProtocol::OpenAiResponses,
        ep_a.clone(),
        ModelId::try_new(Arc::<str>::from("gpt-5.4")).unwrap(),
    );

    assert!(origin.matches_endpoint(ApiProtocol::OpenAiResponses, &ep_a));
    assert!(!origin.matches_endpoint(ApiProtocol::AnthropicMessages, &ep_a));
    assert!(!origin.matches_endpoint(ApiProtocol::OpenAiResponses, &ep_b));
}
