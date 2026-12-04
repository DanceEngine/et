//! Anthropic Messages 协议块到 `aelita-types` 的直接字段移动转换。

use aelita_protocol::anthropic::types::content as proto;
use aelita_types::anthropic as types;

fn convert_citation(citation: proto::Citation) -> types::Citation {
    match citation {
        proto::Citation::CharLocation(c) => {
            types::Citation::CharLocation(types::CitationCharLocation {
                cited_text: c.cited_text,
                document_index: c.document_index,
                document_title: c.document_title,
                end_char_index: c.end_char_index,
                file_id: c.file_id,
                start_char_index: c.start_char_index,
            })
        }
        proto::Citation::PageLocation(c) => {
            types::Citation::PageLocation(types::CitationPageLocation {
                cited_text: c.cited_text,
                document_index: c.document_index,
                document_title: c.document_title,
                end_page_number: c.end_page_number,
                file_id: c.file_id,
                start_page_number: c.start_page_number,
            })
        }
        proto::Citation::ContentBlockLocation(c) => {
            types::Citation::ContentBlockLocation(types::CitationContentBlockLocation {
                cited_text: c.cited_text,
                document_index: c.document_index,
                document_title: c.document_title,
                end_block_index: c.end_block_index,
                file_id: c.file_id,
                start_block_index: c.start_block_index,
            })
        }
        proto::Citation::WebSearchResultLocation(c) => {
            types::Citation::WebSearchResultLocation(types::CitationWebSearchResultLocation {
                cited_text: c.cited_text,
                encrypted_index: c.encrypted_index,
                title: c.title,
                url: c.url,
            })
        }
        proto::Citation::SearchResultLocation(c) => {
            types::Citation::SearchResultLocation(types::CitationSearchResultLocation {
                cited_text: c.cited_text,
                end_block_index: c.end_block_index,
                search_result_index: c.search_result_index,
                source: c.source,
                start_block_index: c.start_block_index,
                title: c.title,
            })
        }
        proto::Citation::Unknown => types::Citation::Unknown,
    }
}

fn convert_citations(citations: Option<Vec<proto::Citation>>) -> Option<Vec<types::Citation>> {
    citations.map(|items| items.into_iter().map(convert_citation).collect())
}

fn convert_tool_caller(caller: proto::ToolCaller) -> types::ToolCaller {
    match caller {
        proto::ToolCaller::Direct => types::ToolCaller::Direct,
        proto::ToolCaller::CodeExecution20250825 { tool_id } => {
            types::ToolCaller::CodeExecution20250825 { tool_id }
        }
        proto::ToolCaller::CodeExecution20260120 { tool_id } => {
            types::ToolCaller::CodeExecution20260120 { tool_id }
        }
        proto::ToolCaller::CodeExecution20260521 { tool_id } => {
            types::ToolCaller::CodeExecution20260521 { tool_id }
        }
        proto::ToolCaller::Unknown => types::ToolCaller::Unknown,
    }
}

fn convert_web_search_error_code(
    code: proto::WebSearchToolResultErrorCode,
) -> types::WebSearchToolResultErrorCode {
    match code {
        proto::WebSearchToolResultErrorCode::InvalidToolInput => {
            types::WebSearchToolResultErrorCode::InvalidToolInput
        }
        proto::WebSearchToolResultErrorCode::Unavailable => {
            types::WebSearchToolResultErrorCode::Unavailable
        }
        proto::WebSearchToolResultErrorCode::MaxUsesExceeded => {
            types::WebSearchToolResultErrorCode::MaxUsesExceeded
        }
        proto::WebSearchToolResultErrorCode::TooManyRequests => {
            types::WebSearchToolResultErrorCode::TooManyRequests
        }
        proto::WebSearchToolResultErrorCode::QueryTooLong => {
            types::WebSearchToolResultErrorCode::QueryTooLong
        }
        proto::WebSearchToolResultErrorCode::RequestTooLarge => {
            types::WebSearchToolResultErrorCode::RequestTooLarge
        }
        proto::WebSearchToolResultErrorCode::Unknown(raw) => {
            types::WebSearchToolResultErrorCode::Unknown(raw)
        }
    }
}

fn convert_web_fetch_error_code(
    code: proto::WebFetchToolResultErrorCode,
) -> types::WebFetchToolResultErrorCode {
    match code {
        proto::WebFetchToolResultErrorCode::InvalidToolInput => {
            types::WebFetchToolResultErrorCode::InvalidToolInput
        }
        proto::WebFetchToolResultErrorCode::UrlTooLong => {
            types::WebFetchToolResultErrorCode::UrlTooLong
        }
        proto::WebFetchToolResultErrorCode::UrlNotAllowed => {
            types::WebFetchToolResultErrorCode::UrlNotAllowed
        }
        proto::WebFetchToolResultErrorCode::UrlNotInPriorContext => {
            types::WebFetchToolResultErrorCode::UrlNotInPriorContext
        }
        proto::WebFetchToolResultErrorCode::UrlNotAccessible => {
            types::WebFetchToolResultErrorCode::UrlNotAccessible
        }
        proto::WebFetchToolResultErrorCode::UnsupportedContentType => {
            types::WebFetchToolResultErrorCode::UnsupportedContentType
        }
        proto::WebFetchToolResultErrorCode::TooManyRequests => {
            types::WebFetchToolResultErrorCode::TooManyRequests
        }
        proto::WebFetchToolResultErrorCode::MaxUsesExceeded => {
            types::WebFetchToolResultErrorCode::MaxUsesExceeded
        }
        proto::WebFetchToolResultErrorCode::Unavailable => {
            types::WebFetchToolResultErrorCode::Unavailable
        }
        proto::WebFetchToolResultErrorCode::ContentTooLarge => {
            types::WebFetchToolResultErrorCode::ContentTooLarge
        }
        proto::WebFetchToolResultErrorCode::Unknown(raw) => {
            types::WebFetchToolResultErrorCode::Unknown(raw)
        }
    }
}

fn convert_code_exec_error_code(
    code: proto::CodeExecutionToolResultErrorCode,
) -> types::CodeExecutionToolResultErrorCode {
    match code {
        proto::CodeExecutionToolResultErrorCode::InvalidToolInput => {
            types::CodeExecutionToolResultErrorCode::InvalidToolInput
        }
        proto::CodeExecutionToolResultErrorCode::Unavailable => {
            types::CodeExecutionToolResultErrorCode::Unavailable
        }
        proto::CodeExecutionToolResultErrorCode::TooManyRequests => {
            types::CodeExecutionToolResultErrorCode::TooManyRequests
        }
        proto::CodeExecutionToolResultErrorCode::ExecutionTimeExceeded => {
            types::CodeExecutionToolResultErrorCode::ExecutionTimeExceeded
        }
        proto::CodeExecutionToolResultErrorCode::Unknown(raw) => {
            types::CodeExecutionToolResultErrorCode::Unknown(raw)
        }
    }
}

fn convert_bash_error_code(
    code: proto::BashCodeExecutionToolResultErrorCode,
) -> types::BashCodeExecutionToolResultErrorCode {
    match code {
        proto::BashCodeExecutionToolResultErrorCode::InvalidToolInput => {
            types::BashCodeExecutionToolResultErrorCode::InvalidToolInput
        }
        proto::BashCodeExecutionToolResultErrorCode::Unavailable => {
            types::BashCodeExecutionToolResultErrorCode::Unavailable
        }
        proto::BashCodeExecutionToolResultErrorCode::TooManyRequests => {
            types::BashCodeExecutionToolResultErrorCode::TooManyRequests
        }
        proto::BashCodeExecutionToolResultErrorCode::ExecutionTimeExceeded => {
            types::BashCodeExecutionToolResultErrorCode::ExecutionTimeExceeded
        }
        proto::BashCodeExecutionToolResultErrorCode::OutputFileTooLarge => {
            types::BashCodeExecutionToolResultErrorCode::OutputFileTooLarge
        }
        proto::BashCodeExecutionToolResultErrorCode::Unknown(raw) => {
            types::BashCodeExecutionToolResultErrorCode::Unknown(raw)
        }
    }
}

fn convert_text_editor_error_code(
    code: proto::TextEditorCodeExecutionToolResultErrorCode,
) -> types::TextEditorCodeExecutionToolResultErrorCode {
    match code {
        proto::TextEditorCodeExecutionToolResultErrorCode::InvalidToolInput => {
            types::TextEditorCodeExecutionToolResultErrorCode::InvalidToolInput
        }
        proto::TextEditorCodeExecutionToolResultErrorCode::Unavailable => {
            types::TextEditorCodeExecutionToolResultErrorCode::Unavailable
        }
        proto::TextEditorCodeExecutionToolResultErrorCode::TooManyRequests => {
            types::TextEditorCodeExecutionToolResultErrorCode::TooManyRequests
        }
        proto::TextEditorCodeExecutionToolResultErrorCode::ExecutionTimeExceeded => {
            types::TextEditorCodeExecutionToolResultErrorCode::ExecutionTimeExceeded
        }
        proto::TextEditorCodeExecutionToolResultErrorCode::FileNotFound => {
            types::TextEditorCodeExecutionToolResultErrorCode::FileNotFound
        }
        proto::TextEditorCodeExecutionToolResultErrorCode::Unknown(raw) => {
            types::TextEditorCodeExecutionToolResultErrorCode::Unknown(raw)
        }
    }
}

fn convert_text_editor_file_type(ft: proto::TextEditorFileType) -> types::TextEditorFileType {
    match ft {
        proto::TextEditorFileType::Text => types::TextEditorFileType::Text,
        proto::TextEditorFileType::Image => types::TextEditorFileType::Image,
        proto::TextEditorFileType::Pdf => types::TextEditorFileType::Pdf,
        proto::TextEditorFileType::Unknown(raw) => types::TextEditorFileType::Unknown(raw),
    }
}

fn convert_tool_search_error_code(
    code: proto::ToolSearchToolResultErrorCode,
) -> types::ToolSearchToolResultErrorCode {
    match code {
        proto::ToolSearchToolResultErrorCode::InvalidToolInput => {
            types::ToolSearchToolResultErrorCode::InvalidToolInput
        }
        proto::ToolSearchToolResultErrorCode::Unavailable => {
            types::ToolSearchToolResultErrorCode::Unavailable
        }
        proto::ToolSearchToolResultErrorCode::TooManyRequests => {
            types::ToolSearchToolResultErrorCode::TooManyRequests
        }
        proto::ToolSearchToolResultErrorCode::ExecutionTimeExceeded => {
            types::ToolSearchToolResultErrorCode::ExecutionTimeExceeded
        }
        proto::ToolSearchToolResultErrorCode::Unknown(raw) => {
            types::ToolSearchToolResultErrorCode::Unknown(raw)
        }
    }
}

fn convert_advisor_error_code(
    code: proto::AdvisorToolResultErrorCode,
) -> types::AdvisorToolResultErrorCode {
    match code {
        proto::AdvisorToolResultErrorCode::MaxUsesExceeded => {
            types::AdvisorToolResultErrorCode::MaxUsesExceeded
        }
        proto::AdvisorToolResultErrorCode::PromptTooLong => {
            types::AdvisorToolResultErrorCode::PromptTooLong
        }
        proto::AdvisorToolResultErrorCode::TooManyRequests => {
            types::AdvisorToolResultErrorCode::TooManyRequests
        }
        proto::AdvisorToolResultErrorCode::Overloaded => {
            types::AdvisorToolResultErrorCode::Overloaded
        }
        proto::AdvisorToolResultErrorCode::Unavailable => {
            types::AdvisorToolResultErrorCode::Unavailable
        }
        proto::AdvisorToolResultErrorCode::ExecutionTimeExceeded => {
            types::AdvisorToolResultErrorCode::ExecutionTimeExceeded
        }
        proto::AdvisorToolResultErrorCode::ModelNotFound => {
            types::AdvisorToolResultErrorCode::ModelNotFound
        }
        proto::AdvisorToolResultErrorCode::Unknown(raw) => {
            types::AdvisorToolResultErrorCode::Unknown(raw)
        }
    }
}

fn convert_refusal_category(cat: proto::RefusalCategory) -> types::RefusalCategory {
    match cat {
        proto::RefusalCategory::Cyber => types::RefusalCategory::Cyber,
        proto::RefusalCategory::Bio => types::RefusalCategory::Bio,
        proto::RefusalCategory::FrontierLlm => types::RefusalCategory::FrontierLlm,
        proto::RefusalCategory::ReasoningExtraction => types::RefusalCategory::ReasoningExtraction,
        proto::RefusalCategory::GeneralHarms => types::RefusalCategory::GeneralHarms,
        proto::RefusalCategory::Unknown(raw) => types::RefusalCategory::Unknown(raw),
    }
}

pub(crate) fn convert_proto_block(block: proto::ContentBlock) -> types::MessagesContentBlock {
    match block {
        proto::ContentBlock::Text(b) => types::MessagesContentBlock::Text(types::TextBlock {
            text: b.text,
            citations: convert_citations(b.citations),
            cache_control: None,
        }),
        proto::ContentBlock::Thinking(b) => {
            types::MessagesContentBlock::Thinking(types::ThinkingBlock {
                thinking: b.thinking,
                signature: b.signature,
            })
        }
        proto::ContentBlock::RedactedThinking(b) => {
            types::MessagesContentBlock::RedactedThinking(types::RedactedThinkingBlock {
                data: b.data,
            })
        }
        proto::ContentBlock::ToolUse(b) => {
            types::MessagesContentBlock::ToolUse(types::ToolUseBlock {
                id: b.id,
                input: b.input,
                name: b.name,
                caller: b.caller.map(convert_tool_caller),
                toolset_name: b.toolset_name,
                cache_control: None,
            })
        }
        proto::ContentBlock::ServerToolUse(b) => {
            types::MessagesContentBlock::ServerToolUse(types::ServerToolUseBlock {
                id: b.id,
                input: b.input,
                name: b.name,
                caller: b.caller.map(convert_tool_caller),
                cache_control: None,
            })
        }
        proto::ContentBlock::WebSearchToolResult(b) => {
            let content = match b.content {
                proto::WebSearchToolResultContent::Error(err) => {
                    types::WebSearchToolResultContent::Error(types::WebSearchToolResultError {
                        ty: err.ty,
                        error_code: convert_web_search_error_code(err.error_code),
                    })
                }
                proto::WebSearchToolResultContent::Results(results) => {
                    types::WebSearchToolResultContent::Results(
                        results
                            .into_iter()
                            .map(|r| types::WebSearchResultBlock {
                                ty: r.ty,
                                encrypted_content: r.encrypted_content,
                                title: r.title,
                                url: r.url,
                                page_age: r.page_age,
                            })
                            .collect(),
                    )
                }
            };
            types::MessagesContentBlock::WebSearchToolResult(types::WebSearchToolResultBlock {
                tool_use_id: b.tool_use_id,
                content,
                caller: b.caller.map(convert_tool_caller),
                cache_control: None,
            })
        }
        proto::ContentBlock::WebFetchToolResult(b) => {
            let content = match b.content {
                proto::WebFetchToolResultContent::Error(err) => {
                    types::WebFetchToolResultContent::Error(types::WebFetchToolResultErrorBlock {
                        error_code: convert_web_fetch_error_code(err.error_code),
                    })
                }
                proto::WebFetchToolResultContent::Result(res) => {
                    let source = match res.content.source {
                        proto::DocumentSource::Base64 { data, media_type } => {
                            types::DocumentSource::Base64 { data, media_type }
                        }
                        proto::DocumentSource::Text { data, media_type } => {
                            types::DocumentSource::Text { data, media_type }
                        }
                        proto::DocumentSource::Unknown => types::DocumentSource::Unknown,
                    };
                    types::WebFetchToolResultContent::Result(types::WebFetchBlock {
                        content: types::DocumentBlock {
                            ty: res.content.ty,
                            citations: res
                                .content
                                .citations
                                .map(|c| types::CitationsConfig { enabled: c.enabled }),
                            source,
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
            types::MessagesContentBlock::WebFetchToolResult(types::WebFetchToolResultBlock {
                tool_use_id: b.tool_use_id,
                content,
                caller: b.caller.map(convert_tool_caller),
                cache_control: None,
            })
        }
        proto::ContentBlock::CodeExecutionToolResult(b) => {
            let content = match b.content {
                proto::CodeExecutionToolResultContent::Error(err) => {
                    types::CodeExecutionToolResultContent::Error(
                        types::CodeExecutionToolResultError {
                            error_code: convert_code_exec_error_code(err.error_code),
                        },
                    )
                }
                proto::CodeExecutionToolResultContent::Result(res) => {
                    types::CodeExecutionToolResultContent::Result(types::CodeExecutionResultBlock {
                        content: res
                            .content
                            .into_iter()
                            .map(|o| types::CodeExecutionOutputBlock {
                                ty: o.ty,
                                file_id: o.file_id,
                            })
                            .collect(),
                        return_code: res.return_code,
                        stderr: res.stderr,
                        stdout: res.stdout,
                    })
                }
                proto::CodeExecutionToolResultContent::EncryptedResult(res) => {
                    types::CodeExecutionToolResultContent::EncryptedResult(
                        types::EncryptedCodeExecutionResultBlock {
                            content: res
                                .content
                                .into_iter()
                                .map(|o| types::CodeExecutionOutputBlock {
                                    ty: o.ty,
                                    file_id: o.file_id,
                                })
                                .collect(),
                            encrypted_stdout: res.encrypted_stdout,
                            return_code: res.return_code,
                            stderr: res.stderr,
                        },
                    )
                }
                proto::CodeExecutionToolResultContent::Unknown => {
                    types::CodeExecutionToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::CodeExecutionToolResult(
                types::CodeExecutionToolResultBlock {
                    tool_use_id: b.tool_use_id,
                    content,
                    cache_control: None,
                },
            )
        }
        proto::ContentBlock::BashCodeExecutionToolResult(b) => {
            let content = match b.content {
                proto::BashCodeExecutionToolResultContent::Error(err) => {
                    types::BashCodeExecutionToolResultContent::Error(
                        types::BashCodeExecutionToolResultError {
                            error_code: convert_bash_error_code(err.error_code),
                        },
                    )
                }
                proto::BashCodeExecutionToolResultContent::Result(res) => {
                    types::BashCodeExecutionToolResultContent::Result(
                        types::BashCodeExecutionResultBlock {
                            content: res
                                .content
                                .into_iter()
                                .map(|o| types::BashCodeExecutionOutputBlock {
                                    ty: o.ty,
                                    file_id: o.file_id,
                                })
                                .collect(),
                            return_code: res.return_code,
                            stderr: res.stderr,
                            stdout: res.stdout,
                        },
                    )
                }
                proto::BashCodeExecutionToolResultContent::Unknown => {
                    types::BashCodeExecutionToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::BashCodeExecutionToolResult(
                types::BashCodeExecutionToolResultBlock {
                    tool_use_id: b.tool_use_id,
                    content,
                    cache_control: None,
                },
            )
        }
        proto::ContentBlock::TextEditorCodeExecutionToolResult(b) => {
            let content = match b.content {
                proto::TextEditorCodeExecutionToolResultContent::Error(err) => {
                    types::TextEditorCodeExecutionToolResultContent::Error(
                        types::TextEditorCodeExecutionToolResultError {
                            error_code: convert_text_editor_error_code(err.error_code),
                            error_message: err.error_message,
                        },
                    )
                }
                proto::TextEditorCodeExecutionToolResultContent::ViewResult(res) => {
                    types::TextEditorCodeExecutionToolResultContent::ViewResult(
                        types::TextEditorCodeExecutionViewResultBlock {
                            content: res.content,
                            file_type: convert_text_editor_file_type(res.file_type),
                            num_lines: res.num_lines,
                            start_line: res.start_line,
                            total_lines: res.total_lines,
                        },
                    )
                }
                proto::TextEditorCodeExecutionToolResultContent::CreateResult(res) => {
                    types::TextEditorCodeExecutionToolResultContent::CreateResult(
                        types::TextEditorCodeExecutionCreateResultBlock {
                            is_file_update: res.is_file_update,
                        },
                    )
                }
                proto::TextEditorCodeExecutionToolResultContent::StrReplaceResult(res) => {
                    types::TextEditorCodeExecutionToolResultContent::StrReplaceResult(
                        types::TextEditorCodeExecutionStrReplaceResultBlock {
                            lines: res.lines,
                            new_lines: res.new_lines,
                            new_start: res.new_start,
                            old_lines: res.old_lines,
                            old_start: res.old_start,
                        },
                    )
                }
                proto::TextEditorCodeExecutionToolResultContent::Unknown => {
                    types::TextEditorCodeExecutionToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::TextEditorCodeExecutionToolResult(
                types::TextEditorCodeExecutionToolResultBlock {
                    tool_use_id: b.tool_use_id,
                    content,
                    cache_control: None,
                },
            )
        }
        proto::ContentBlock::ToolSearchToolResult(b) => {
            let content = match b.content {
                proto::ToolSearchToolResultContent::Error(err) => {
                    types::ToolSearchToolResultContent::Error(types::ToolSearchToolResultError {
                        error_code: convert_tool_search_error_code(err.error_code),
                        error_message: err.error_message,
                    })
                }
                proto::ToolSearchToolResultContent::Result(res) => {
                    types::ToolSearchToolResultContent::Result(
                        types::ToolSearchToolSearchResultBlock {
                            tool_references: res
                                .tool_references
                                .into_iter()
                                .map(|r| types::ToolReferenceBlock {
                                    ty: r.ty,
                                    tool_name: r.tool_name,
                                })
                                .collect(),
                        },
                    )
                }
                proto::ToolSearchToolResultContent::Unknown => {
                    types::ToolSearchToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::ToolSearchToolResult(types::ToolSearchToolResultBlock {
                tool_use_id: b.tool_use_id,
                content,
                cache_control: None,
            })
        }
        proto::ContentBlock::ContainerUpload(b) => {
            types::MessagesContentBlock::ContainerUpload(types::ContainerUploadBlock {
                file_id: b.file_id,
                cache_control: None,
            })
        }
        proto::ContentBlock::AdvisorToolResult(b) => {
            let content = match b.content {
                proto::AdvisorToolResultContent::Error(err) => {
                    types::AdvisorToolResultContent::Error(types::AdvisorToolResultError {
                        error_code: convert_advisor_error_code(err.error_code),
                    })
                }
                proto::AdvisorToolResultContent::Result(res) => {
                    types::AdvisorToolResultContent::Result(types::AdvisorResultBlock {
                        stop_reason: res.stop_reason,
                        text: res.text,
                    })
                }
                proto::AdvisorToolResultContent::RedactedResult(res) => {
                    types::AdvisorToolResultContent::RedactedResult(
                        types::AdvisorRedactedResultBlock {
                            encrypted_content: res.encrypted_content,
                            stop_reason: res.stop_reason,
                        },
                    )
                }
                proto::AdvisorToolResultContent::Unknown => {
                    types::AdvisorToolResultContent::Unknown
                }
            };
            types::MessagesContentBlock::AdvisorToolResult(types::AdvisorToolResultBlock {
                tool_use_id: b.tool_use_id,
                content,
                cache_control: None,
            })
        }
        proto::ContentBlock::McpToolUse(b) => {
            types::MessagesContentBlock::McpToolUse(types::McpToolUseBlock {
                id: b.id,
                input: b.input,
                name: b.name,
                server_name: b.server_name,
                cache_control: None,
            })
        }
        proto::ContentBlock::McpToolResult(b) => {
            let content = match b.content {
                proto::McpToolResultContent::Text(text) => types::McpToolResultContent::Text(text),
                proto::McpToolResultContent::Blocks(blocks) => types::McpToolResultContent::Blocks(
                    blocks
                        .into_iter()
                        .map(|t| types::McpToolResultTextBlock {
                            ty: t.ty,
                            text: t.text,
                            citations: convert_citations(t.citations),
                        })
                        .collect(),
                ),
            };
            types::MessagesContentBlock::McpToolResult(types::McpToolResultBlock {
                content,
                is_error: b.is_error,
                tool_use_id: b.tool_use_id,
                cache_control: None,
            })
        }
        proto::ContentBlock::McpToolListing(b) => {
            types::MessagesContentBlock::McpToolListing(types::McpToolListingBlock {
                mcp_server_name: b.mcp_server_name,
                tools: b
                    .tools
                    .into_iter()
                    .map(|t| types::McpToolDefinition {
                        input_schema: t.input_schema,
                        name: t.name,
                        description: t.description,
                    })
                    .collect(),
            })
        }
        proto::ContentBlock::Compaction(b) => {
            types::MessagesContentBlock::Compaction(types::CompactionBlock {
                content: b.content,
                encrypted_content: b.encrypted_content,
                signature: b.signature,
                tool_changes: b.tool_changes,
            })
        }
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
