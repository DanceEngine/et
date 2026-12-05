//! Anthropic Messages 协议块到 `aelita-types` 的直接字段移动转换。

use aelita_protocol::anthropic::types::content as proto;
use aelita_types::anthropic as types;

use crate::stream::map_vec;

convert_open_enum!(proto => types;
    convert_web_search_err: WebSearchToolResultErrorCode { InvalidToolInput, Unavailable, MaxUsesExceeded, TooManyRequests, QueryTooLong, RequestTooLarge };
    convert_web_fetch_err: WebFetchToolResultErrorCode { InvalidToolInput, UrlTooLong, UrlNotAllowed, UrlNotInPriorContext, UrlNotAccessible, UnsupportedContentType, TooManyRequests, MaxUsesExceeded, Unavailable, ContentTooLarge };
    convert_code_exec_err: CodeExecutionToolResultErrorCode { InvalidToolInput, Unavailable, TooManyRequests, ExecutionTimeExceeded };
    convert_bash_err: BashCodeExecutionToolResultErrorCode { InvalidToolInput, Unavailable, TooManyRequests, ExecutionTimeExceeded, OutputFileTooLarge };
    convert_text_editor_err: TextEditorCodeExecutionToolResultErrorCode { InvalidToolInput, Unavailable, TooManyRequests, ExecutionTimeExceeded, FileNotFound };
    convert_text_editor_file_type: TextEditorFileType { Text, Image, Pdf };
    convert_tool_search_err: ToolSearchToolResultErrorCode { InvalidToolInput, Unavailable, TooManyRequests, ExecutionTimeExceeded };
    convert_advisor_err: AdvisorToolResultErrorCode { MaxUsesExceeded, PromptTooLong, TooManyRequests, Overloaded, Unavailable, ExecutionTimeExceeded, ModelNotFound };
    convert_refusal_category: RefusalCategory { Cyber, Bio, FrontierLlm, ReasoningExtraction, GeneralHarms };
);

fn convert_citation(c: proto::Citation) -> types::Citation {
    match c {
        proto::Citation::CharLocation(c) => types::Citation::CharLocation(map_struct!(
            c => types::CitationCharLocation { cited_text, document_index, document_title, end_char_index, file_id, start_char_index }
        )),
        proto::Citation::PageLocation(c) => types::Citation::PageLocation(map_struct!(
            c => types::CitationPageLocation { cited_text, document_index, document_title, end_page_number, file_id, start_page_number }
        )),
        proto::Citation::ContentBlockLocation(c) => {
            types::Citation::ContentBlockLocation(map_struct!(
                c => types::CitationContentBlockLocation { cited_text, document_index, document_title, end_block_index, file_id, start_block_index }
            ))
        }
        proto::Citation::WebSearchResultLocation(c) => {
            types::Citation::WebSearchResultLocation(map_struct!(
                c => types::CitationWebSearchResultLocation { cited_text, encrypted_index, title, url }
            ))
        }
        proto::Citation::SearchResultLocation(c) => {
            types::Citation::SearchResultLocation(map_struct!(
                c => types::CitationSearchResultLocation { cited_text, end_block_index, search_result_index, source, start_block_index, title }
            ))
        }
        proto::Citation::Unknown => types::Citation::Unknown,
    }
}

fn convert_citations(c: Option<Vec<proto::Citation>>) -> Option<Vec<types::Citation>> {
    c.map(|items| map_vec(items, convert_citation))
}

fn convert_caller(caller: proto::ToolCaller) -> types::ToolCaller {
    map_enum!(caller, proto => types, ToolCaller {
        Direct, CodeExecution20250825 { tool_id; }, CodeExecution20260120 { tool_id; }, CodeExecution20260521 { tool_id; }, Unknown,
    })
}

fn convert_code_exec_out(o: proto::CodeExecutionOutputBlock) -> types::CodeExecutionOutputBlock {
    map_struct!(o => types::CodeExecutionOutputBlock { ty, file_id })
}

pub(crate) fn convert_proto_block(block: proto::ContentBlock) -> types::MessagesContentBlock {
    match block {
        proto::ContentBlock::Text(b) => types::MessagesContentBlock::Text(map_struct!(
            b => types::TextBlock { text; citations: convert_citations(b.citations), cache_control: None }
        )),
        proto::ContentBlock::Thinking(b) => types::MessagesContentBlock::Thinking(
            map_struct!(b => types::ThinkingBlock { thinking, signature }),
        ),
        proto::ContentBlock::RedactedThinking(b) => types::MessagesContentBlock::RedactedThinking(
            map_struct!(b => types::RedactedThinkingBlock { data }),
        ),
        proto::ContentBlock::ToolUse(b) => types::MessagesContentBlock::ToolUse(map_struct!(
            b => types::ToolUseBlock { id, input, name, toolset_name; caller: b.caller.map(convert_caller), cache_control: None }
        )),
        proto::ContentBlock::ServerToolUse(b) => {
            types::MessagesContentBlock::ServerToolUse(map_struct!(
                b => types::ServerToolUseBlock { id, input, name; caller: b.caller.map(convert_caller), cache_control: None }
            ))
        }
        proto::ContentBlock::WebSearchToolResult(b) => {
            let content = match b.content {
                proto::WebSearchToolResultContent::Error(e) => {
                    types::WebSearchToolResultContent::Error(types::WebSearchToolResultError {
                        ty: e.ty,
                        error_code: convert_web_search_err(e.error_code),
                    })
                }
                proto::WebSearchToolResultContent::Results(rs) => {
                    types::WebSearchToolResultContent::Results(map_vec(
                        rs,
                        |r| map_struct!(r => types::WebSearchResultBlock { ty, encrypted_content, title, url, page_age }),
                    ))
                }
            };
            types::MessagesContentBlock::WebSearchToolResult(map_struct!(
                b => types::WebSearchToolResultBlock { tool_use_id; content: content, caller: b.caller.map(convert_caller), cache_control: None }
            ))
        }
        proto::ContentBlock::WebFetchToolResult(b) => {
            let content = match b.content {
                proto::WebFetchToolResultContent::Error(e) => {
                    types::WebFetchToolResultContent::Error(types::WebFetchToolResultErrorBlock {
                        error_code: convert_web_fetch_err(e.error_code),
                    })
                }
                proto::WebFetchToolResultContent::Result(res) => {
                    types::WebFetchToolResultContent::Result(types::WebFetchBlock {
                        content: types::DocumentBlock {
                            ty: res.content.ty,
                            citations: res
                                .content
                                .citations
                                .map(|c| types::CitationsConfig { enabled: c.enabled }),
                            source: map_enum!(res.content.source, proto => types, DocumentSource { Base64 { data, media_type; }, Text { data, media_type; }, Unknown }),
                            title: res.content.title,
                        },
                        url: res.url,
                        retrieved_at: res.retrieved_at,
                    })
                }
                proto::WebFetchToolResultContent::Unknown => {
                    types::WebFetchToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::WebFetchToolResult(map_struct!(
                b => types::WebFetchToolResultBlock { tool_use_id; content: content, caller: b.caller.map(convert_caller), cache_control: None }
            ))
        }
        proto::ContentBlock::CodeExecutionToolResult(b) => {
            let content = match b.content {
                proto::CodeExecutionToolResultContent::Error(e) => {
                    types::CodeExecutionToolResultContent::Error(
                        types::CodeExecutionToolResultError {
                            error_code: convert_code_exec_err(e.error_code),
                        },
                    )
                }
                proto::CodeExecutionToolResultContent::Result(r) => {
                    types::CodeExecutionToolResultContent::Result(map_struct!(
                        r => types::CodeExecutionResultBlock { return_code, stderr, stdout; content: map_vec(r.content, convert_code_exec_out) }
                    ))
                }
                proto::CodeExecutionToolResultContent::EncryptedResult(r) => {
                    types::CodeExecutionToolResultContent::EncryptedResult(map_struct!(
                        r => types::EncryptedCodeExecutionResultBlock { encrypted_stdout, return_code, stderr; content: map_vec(r.content, convert_code_exec_out) }
                    ))
                }
                proto::CodeExecutionToolResultContent::Unknown => {
                    types::CodeExecutionToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::CodeExecutionToolResult(
                map_struct!(b => types::CodeExecutionToolResultBlock { tool_use_id; content: content, cache_control: None }),
            )
        }
        proto::ContentBlock::BashCodeExecutionToolResult(b) => {
            let content = match b.content {
                proto::BashCodeExecutionToolResultContent::Error(e) => {
                    types::BashCodeExecutionToolResultContent::Error(
                        types::BashCodeExecutionToolResultError {
                            error_code: convert_bash_err(e.error_code),
                        },
                    )
                }
                proto::BashCodeExecutionToolResultContent::Result(r) => {
                    types::BashCodeExecutionToolResultContent::Result(map_struct!(
                        r => types::BashCodeExecutionResultBlock {
                            return_code, stderr, stdout;
                            content: map_vec(r.content, |o| map_struct!(o => types::BashCodeExecutionOutputBlock { ty, file_id }))
                        }
                    ))
                }
                proto::BashCodeExecutionToolResultContent::Unknown => {
                    types::BashCodeExecutionToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::BashCodeExecutionToolResult(
                map_struct!(b => types::BashCodeExecutionToolResultBlock { tool_use_id; content: content, cache_control: None }),
            )
        }
        proto::ContentBlock::TextEditorCodeExecutionToolResult(b) => {
            let content = match b.content {
                proto::TextEditorCodeExecutionToolResultContent::Error(e) => {
                    types::TextEditorCodeExecutionToolResultContent::Error(map_struct!(
                        e => types::TextEditorCodeExecutionToolResultError { error_message; error_code: convert_text_editor_err(e.error_code) }
                    ))
                }
                proto::TextEditorCodeExecutionToolResultContent::ViewResult(r) => {
                    types::TextEditorCodeExecutionToolResultContent::ViewResult(map_struct!(
                        r => types::TextEditorCodeExecutionViewResultBlock { content, num_lines, start_line, total_lines; file_type: convert_text_editor_file_type(r.file_type) }
                    ))
                }
                proto::TextEditorCodeExecutionToolResultContent::CreateResult(r) => {
                    types::TextEditorCodeExecutionToolResultContent::CreateResult(map_struct!(
                        r => types::TextEditorCodeExecutionCreateResultBlock { is_file_update }
                    ))
                }
                proto::TextEditorCodeExecutionToolResultContent::StrReplaceResult(r) => {
                    types::TextEditorCodeExecutionToolResultContent::StrReplaceResult(map_struct!(
                        r => types::TextEditorCodeExecutionStrReplaceResultBlock { lines, new_lines, new_start, old_lines, old_start }
                    ))
                }
                proto::TextEditorCodeExecutionToolResultContent::Unknown => {
                    types::TextEditorCodeExecutionToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::TextEditorCodeExecutionToolResult(
                map_struct!(b => types::TextEditorCodeExecutionToolResultBlock { tool_use_id; content: content, cache_control: None }),
            )
        }
        proto::ContentBlock::ToolSearchToolResult(b) => {
            let content = match b.content {
                proto::ToolSearchToolResultContent::Error(e) => {
                    types::ToolSearchToolResultContent::Error(map_struct!(
                        e => types::ToolSearchToolResultError { error_message; error_code: convert_tool_search_err(e.error_code) }
                    ))
                }
                proto::ToolSearchToolResultContent::Result(r) => {
                    types::ToolSearchToolResultContent::Result(
                        types::ToolSearchToolSearchResultBlock {
                            tool_references: map_vec(
                                r.tool_references,
                                |t| map_struct!(t => types::ToolReferenceBlock { ty, tool_name }),
                            ),
                        },
                    )
                }
                proto::ToolSearchToolResultContent::Unknown => {
                    types::ToolSearchToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::ToolSearchToolResult(
                map_struct!(b => types::ToolSearchToolResultBlock { tool_use_id; content: content, cache_control: None }),
            )
        }
        proto::ContentBlock::ContainerUpload(b) => types::MessagesContentBlock::ContainerUpload(
            map_struct!(b => types::ContainerUploadBlock { file_id; cache_control: None }),
        ),
        proto::ContentBlock::AdvisorToolResult(b) => {
            let content = match b.content {
                proto::AdvisorToolResultContent::Error(e) => {
                    types::AdvisorToolResultContent::Error(types::AdvisorToolResultError {
                        error_code: convert_advisor_err(e.error_code),
                    })
                }
                proto::AdvisorToolResultContent::Result(r) => {
                    types::AdvisorToolResultContent::Result(
                        map_struct!(r => types::AdvisorResultBlock { stop_reason, text }),
                    )
                }
                proto::AdvisorToolResultContent::RedactedResult(r) => {
                    types::AdvisorToolResultContent::RedactedResult(
                        map_struct!(r => types::AdvisorRedactedResultBlock { encrypted_content, stop_reason }),
                    )
                }
                proto::AdvisorToolResultContent::Unknown => {
                    types::AdvisorToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::AdvisorToolResult(
                map_struct!(b => types::AdvisorToolResultBlock { tool_use_id; content: content, cache_control: None }),
            )
        }
        proto::ContentBlock::McpToolUse(b) => types::MessagesContentBlock::McpToolUse(
            map_struct!(b => types::McpToolUseBlock { id, input, name, server_name; cache_control: None }),
        ),
        proto::ContentBlock::McpToolResult(b) => {
            let content = match b.content {
                proto::McpToolResultContent::Text(t) => types::McpToolResultContent::Text(t),
                proto::McpToolResultContent::Blocks(bs) => {
                    types::McpToolResultContent::Blocks(map_vec(
                        bs,
                        |t| map_struct!(t => types::McpToolResultTextBlock { ty, text; citations: convert_citations(t.citations) }),
                    ))
                }
            };
            types::MessagesContentBlock::McpToolResult(
                map_struct!(b => types::McpToolResultBlock { is_error, tool_use_id; content: content, cache_control: None }),
            )
        }
        proto::ContentBlock::McpToolListing(b) => {
            types::MessagesContentBlock::McpToolListing(map_struct!(
                b => types::McpToolListingBlock { mcp_server_name; tools: map_vec(b.tools, |t| map_struct!(t => types::McpToolDefinition { input_schema, name, description })) }
            ))
        }
        proto::ContentBlock::Compaction(b) => types::MessagesContentBlock::Compaction(
            map_struct!(b => types::CompactionBlock { content, encrypted_content, signature, tool_changes }),
        ),
        proto::ContentBlock::Fallback(b) => {
            types::MessagesContentBlock::Fallback(types::FallbackBlock {
                from: types::FallbackInfo {
                    model: b.from.model,
                },
                to: types::FallbackInfo { model: b.to.model },
                trigger: types::FallbackRefusalTrigger {
                    ty: b.trigger.ty,
                    category: b.trigger.category.map(convert_refusal_category),
                },
            })
        }
        proto::ContentBlock::Unknown => types::MessagesContentBlock::Unknown,
    }
}
