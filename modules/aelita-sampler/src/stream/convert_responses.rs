//! OpenAI Responses 协议条目到 `aelita-types` 的直接字段移动转换。

use aelita_protocol::openai::responses::items as proto;
use aelita_types::openai::responses as types;
use aelita_types::protocol::AssistantPhase;

fn convert_phase(phase: Option<proto::AssistantPhase>) -> Option<AssistantPhase> {
    match phase? {
        proto::AssistantPhase::Commentary => Some(AssistantPhase::Commentary),
        proto::AssistantPhase::FinalAnswer => Some(AssistantPhase::FinalAnswer),
        proto::AssistantPhase::Unknown(raw) if raw == "partial_answer" => {
            Some(AssistantPhase::PartialAnswer)
        }
        proto::AssistantPhase::Unknown(_) => None,
    }
}

fn convert_image_detail(detail: proto::ImageDetail) -> types::ImageDetail {
    match detail {
        proto::ImageDetail::Low => types::ImageDetail::Low,
        proto::ImageDetail::High => types::ImageDetail::High,
        proto::ImageDetail::Auto => types::ImageDetail::Auto,
        proto::ImageDetail::Original => types::ImageDetail::Original,
        proto::ImageDetail::Unknown(raw) => types::ImageDetail::Unknown(raw),
    }
}

fn convert_tool_search_execution(exec: proto::ToolSearchExecution) -> types::ToolSearchExecution {
    match exec {
        proto::ToolSearchExecution::Server => types::ToolSearchExecution::Server,
        proto::ToolSearchExecution::Client => types::ToolSearchExecution::Client,
        proto::ToolSearchExecution::Unknown(raw) => types::ToolSearchExecution::Unknown(raw),
    }
}

fn convert_multi_agent_action(action: proto::MultiAgentAction) -> types::MultiAgentAction {
    match action {
        proto::MultiAgentAction::SpawnAgent => types::MultiAgentAction::SpawnAgent,
        proto::MultiAgentAction::InterruptAgent => types::MultiAgentAction::InterruptAgent,
        proto::MultiAgentAction::ListAgents => types::MultiAgentAction::ListAgents,
        proto::MultiAgentAction::SendMessage => types::MultiAgentAction::SendMessage,
        proto::MultiAgentAction::FollowupTask => types::MultiAgentAction::FollowupTask,
        proto::MultiAgentAction::WaitAgent => types::MultiAgentAction::WaitAgent,
        proto::MultiAgentAction::Unknown(raw) => types::MultiAgentAction::Unknown(raw),
    }
}

fn convert_mouse_button(btn: proto::MouseButton) -> types::MouseButton {
    match btn {
        proto::MouseButton::Left => types::MouseButton::Left,
        proto::MouseButton::Right => types::MouseButton::Right,
        proto::MouseButton::Wheel => types::MouseButton::Wheel,
        proto::MouseButton::Back => types::MouseButton::Back,
        proto::MouseButton::Forward => types::MouseButton::Forward,
        proto::MouseButton::Unknown(raw) => types::MouseButton::Unknown(raw),
    }
}

fn convert_item_caller(caller: proto::ItemCaller) -> types::ItemCaller {
    match caller {
        proto::ItemCaller::Direct => types::ItemCaller::Direct,
        proto::ItemCaller::Program { caller_id } => types::ItemCaller::Program { caller_id },
        proto::ItemCaller::Unknown => types::ItemCaller::Unknown,
    }
}

fn convert_prompt_cache_breakpoint(
    bp: proto::PromptCacheBreakpoint,
) -> types::PromptCacheBreakpoint {
    types::PromptCacheBreakpoint {
        mode: bp.mode,
        ttl: bp.ttl,
    }
}

fn convert_tool_output_part(part: proto::ToolOutputContentPart) -> types::ToolOutputContentPart {
    match part {
        proto::ToolOutputContentPart::InputText {
            text,
            prompt_cache_breakpoint,
        } => types::ToolOutputContentPart::InputText {
            text,
            prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_prompt_cache_breakpoint),
        },
        proto::ToolOutputContentPart::InputImage {
            detail,
            file_id,
            image_url,
            prompt_cache_breakpoint,
        } => types::ToolOutputContentPart::InputImage {
            detail: convert_image_detail(detail),
            file_id,
            image_url,
            prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_prompt_cache_breakpoint),
        },
        proto::ToolOutputContentPart::InputFile {
            detail,
            file_data,
            file_id,
            file_url,
            filename,
            prompt_cache_breakpoint,
        } => types::ToolOutputContentPart::InputFile {
            detail,
            file_data,
            file_id,
            file_url,
            filename,
            prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_prompt_cache_breakpoint),
        },
        proto::ToolOutputContentPart::Unknown => types::ToolOutputContentPart::Unknown,
    }
}

fn convert_tool_call_output_content(
    content: proto::ToolCallOutputContent,
) -> types::ToolCallOutputContent {
    match content {
        proto::ToolCallOutputContent::Text(text) => types::ToolCallOutputContent::Text(text),
        proto::ToolCallOutputContent::Items(items) => types::ToolCallOutputContent::Items(
            items.into_iter().map(convert_tool_output_part).collect(),
        ),
        proto::ToolCallOutputContent::Other(val) => types::ToolCallOutputContent::Other(val),
    }
}

fn convert_web_search_action(action: proto::WebSearchAction) -> types::WebSearchAction {
    match action {
        proto::WebSearchAction::Search {
            query,
            queries,
            sources,
        } => types::WebSearchAction::Search {
            query,
            queries,
            sources: sources
                .into_iter()
                .map(|s| types::WebSearchSource {
                    ty: s.ty,
                    url: s.url,
                })
                .collect(),
        },
        proto::WebSearchAction::OpenPage { url } => types::WebSearchAction::OpenPage { url },
        proto::WebSearchAction::FindInPage { pattern, url } => {
            types::WebSearchAction::FindInPage { pattern, url }
        }
        proto::WebSearchAction::Unknown => types::WebSearchAction::Unknown,
    }
}

fn convert_computer_action(action: proto::ComputerAction) -> types::ComputerAction {
    match action {
        proto::ComputerAction::Click { button, x, y, keys } => types::ComputerAction::Click {
            button: convert_mouse_button(button),
            x,
            y,
            keys,
        },
        proto::ComputerAction::DoubleClick { x, y, keys } => {
            types::ComputerAction::DoubleClick { x, y, keys }
        }
        proto::ComputerAction::Drag { path, keys } => types::ComputerAction::Drag {
            path: path
                .into_iter()
                .map(|p| types::ComputerDragPoint { x: p.x, y: p.y })
                .collect(),
            keys,
        },
        proto::ComputerAction::Keypress { keys } => types::ComputerAction::Keypress { keys },
        proto::ComputerAction::Move { x, y, keys } => types::ComputerAction::Move { x, y, keys },
        proto::ComputerAction::Screenshot => types::ComputerAction::Screenshot,
        proto::ComputerAction::Scroll {
            scroll_x,
            scroll_y,
            x,
            y,
            keys,
        } => types::ComputerAction::Scroll {
            scroll_x,
            scroll_y,
            x,
            y,
            keys,
        },
        proto::ComputerAction::Type { text } => types::ComputerAction::Type { text },
        proto::ComputerAction::Wait => types::ComputerAction::Wait,
        proto::ComputerAction::Unknown => types::ComputerAction::Unknown,
    }
}

fn convert_safety_check(check: proto::ComputerSafetyCheck) -> types::ComputerSafetyCheck {
    types::ComputerSafetyCheck {
        id: check.id,
        code: check.code,
        message: check.message,
    }
}

fn convert_code_interpreter_output(
    out: proto::CodeInterpreterOutput,
) -> types::CodeInterpreterOutput {
    match out {
        proto::CodeInterpreterOutput::Logs { logs } => types::CodeInterpreterOutput::Logs { logs },
        proto::CodeInterpreterOutput::Image { url } => types::CodeInterpreterOutput::Image { url },
        proto::CodeInterpreterOutput::Unknown => types::CodeInterpreterOutput::Unknown,
    }
}

fn convert_shell_environment(env: proto::ShellEnvironment) -> types::ShellEnvironment {
    match env {
        proto::ShellEnvironment::Local => types::ShellEnvironment::Local,
        proto::ShellEnvironment::ContainerReference { container_id } => {
            types::ShellEnvironment::ContainerReference { container_id }
        }
        proto::ShellEnvironment::Unknown => types::ShellEnvironment::Unknown,
    }
}

fn convert_shell_outcome(outcome: proto::ShellOutcome) -> types::ShellOutcome {
    match outcome {
        proto::ShellOutcome::Exit { exit_code } => types::ShellOutcome::Exit { exit_code },
        proto::ShellOutcome::Timeout => types::ShellOutcome::Timeout,
        proto::ShellOutcome::Unknown => types::ShellOutcome::Unknown,
    }
}

fn convert_apply_patch_operation(op: proto::ApplyPatchOperation) -> types::ApplyPatchOperation {
    match op {
        proto::ApplyPatchOperation::CreateFile { diff, path } => {
            types::ApplyPatchOperation::CreateFile { diff, path }
        }
        proto::ApplyPatchOperation::DeleteFile { path } => {
            types::ApplyPatchOperation::DeleteFile { path }
        }
        proto::ApplyPatchOperation::UpdateFile { diff, path } => {
            types::ApplyPatchOperation::UpdateFile { diff, path }
        }
        proto::ApplyPatchOperation::Unknown => types::ApplyPatchOperation::Unknown,
    }
}

fn convert_mcp_call_error(err: proto::McpCallError) -> types::McpCallError {
    match err {
        proto::McpCallError::Structured(inner) => {
            let converted = match inner {
                proto::McpToolCallError::McpProtocolError { code, message } => {
                    types::McpToolCallError::McpProtocolError { code, message }
                }
                proto::McpToolCallError::McpToolExecutionError { content } => {
                    types::McpToolCallError::McpToolExecutionError { content }
                }
                proto::McpToolCallError::HttpError { code, message } => {
                    types::McpToolCallError::HttpError { code, message }
                }
                proto::McpToolCallError::Unknown => types::McpToolCallError::Unknown,
            };
            types::McpCallError::Structured(converted)
        }
        proto::McpCallError::Message(msg) => types::McpCallError::Message(msg),
    }
}

fn convert_agent_info(info: proto::AgentInfo) -> types::AgentInfo {
    types::AgentInfo {
        agent_name: info.agent_name,
    }
}

fn convert_annotation(ann: proto::Annotation) -> types::Annotation {
    match ann {
        proto::Annotation::FileCitation {
            file_id,
            index,
            filename,
        } => types::Annotation::FileCitation {
            file_id,
            index,
            filename,
        },
        proto::Annotation::UrlCitation {
            url,
            start_index,
            end_index,
            title,
        } => types::Annotation::UrlCitation {
            url,
            start_index,
            end_index,
            title,
        },
        proto::Annotation::ContainerFileCitation {
            container_id,
            file_id,
            filename,
            start_index,
            end_index,
        } => types::Annotation::ContainerFileCitation {
            container_id,
            file_id,
            filename,
            start_index,
            end_index,
        },
        proto::Annotation::FilePath { file_id, index } => {
            types::Annotation::FilePath { file_id, index }
        }
        proto::Annotation::Unknown => types::Annotation::Unknown,
    }
}

fn convert_logprob(lp: proto::LogProb) -> types::LogProb {
    types::LogProb {
        token: lp.token,
        bytes: lp.bytes,
        logprob: lp.logprob,
        top_logprobs: lp
            .top_logprobs
            .into_iter()
            .map(|t| types::ResponseTopLogProb {
                token: t.token,
                bytes: t.bytes,
                logprob: t.logprob,
            })
            .collect(),
    }
}

fn convert_response_output_text(text: proto::ResponseOutputText) -> types::ResponseOutputText {
    types::ResponseOutputText {
        ty: text.ty,
        text: text.text,
        annotations: text
            .annotations
            .into_iter()
            .map(convert_annotation)
            .collect(),
        logprobs: text.logprobs.into_iter().map(convert_logprob).collect(),
    }
}

fn convert_output_content(part: proto::OutputContent) -> types::OutputContent {
    match part {
        proto::OutputContent::OutputText {
            text,
            annotations,
            logprobs,
        } => types::OutputContent::OutputText {
            text,
            annotations: annotations.into_iter().map(convert_annotation).collect(),
            logprobs: logprobs.into_iter().map(convert_logprob).collect(),
        },
        proto::OutputContent::Refusal { refusal } => types::OutputContent::Refusal { refusal },
        proto::OutputContent::SummaryText { text } => types::OutputContent::SummaryText { text },
        proto::OutputContent::ReasoningText { text } => {
            types::OutputContent::ReasoningText { text }
        }
        proto::OutputContent::Unknown => types::OutputContent::Unknown,
    }
}

fn convert_agent_message_content(part: proto::AgentMessageContent) -> types::AgentMessageContent {
    match part {
        proto::AgentMessageContent::InputText {
            text,
            prompt_cache_breakpoint,
        } => types::AgentMessageContent::InputText {
            text,
            prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_prompt_cache_breakpoint),
        },
        proto::AgentMessageContent::OutputText {
            text,
            annotations,
            logprobs,
        } => types::AgentMessageContent::OutputText {
            text,
            annotations: annotations.into_iter().map(convert_annotation).collect(),
            logprobs: logprobs.into_iter().map(convert_logprob).collect(),
        },
        proto::AgentMessageContent::Text { text } => types::AgentMessageContent::Text { text },
        proto::AgentMessageContent::SummaryText { text } => {
            types::AgentMessageContent::SummaryText { text }
        }
        proto::AgentMessageContent::ReasoningText { text } => {
            types::AgentMessageContent::ReasoningText { text }
        }
        proto::AgentMessageContent::Refusal { refusal } => {
            types::AgentMessageContent::Refusal { refusal }
        }
        proto::AgentMessageContent::InputImage {
            detail,
            file_id,
            image_url,
            prompt_cache_breakpoint,
        } => types::AgentMessageContent::InputImage {
            detail: convert_image_detail(detail),
            file_id,
            image_url,
            prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_prompt_cache_breakpoint),
        },
        proto::AgentMessageContent::ComputerScreenshot {
            detail,
            file_id,
            image_url,
            prompt_cache_breakpoint,
        } => types::AgentMessageContent::ComputerScreenshot {
            detail: convert_image_detail(detail),
            file_id,
            image_url,
            prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_prompt_cache_breakpoint),
        },
        proto::AgentMessageContent::InputFile {
            detail,
            file_data,
            file_id,
            file_url,
            filename,
            prompt_cache_breakpoint,
        } => types::AgentMessageContent::InputFile {
            detail,
            file_data,
            file_id,
            file_url,
            filename,
            prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_prompt_cache_breakpoint),
        },
        proto::AgentMessageContent::EncryptedContent { encrypted_content } => {
            types::AgentMessageContent::EncryptedContent { encrypted_content }
        }
        proto::AgentMessageContent::Unknown => types::AgentMessageContent::Unknown,
    }
}

pub(crate) fn convert_proto_reasoning(
    id: String,
    summary: Vec<proto::SummaryTextContent>,
    content: Vec<proto::ReasoningTextContent>,
    encrypted_content: Option<String>,
    status: Option<String>,
) -> types::ReasoningItem {
    types::ReasoningItem {
        id,
        summary: summary
            .into_iter()
            .map(|part| types::SummaryTextContent::new(part.text))
            .collect(),
        content: content
            .into_iter()
            .map(|part| types::ReasoningTextContent::new(part.text))
            .collect(),
        encrypted_content,
        status,
    }
}

pub(crate) fn convert_proto_output_item(item: proto::OutputItem) -> types::OutputItem {
    match item {
        proto::OutputItem::Compaction {
            id,
            encrypted_content,
            created_by,
        } => types::OutputItem::Compaction(types::CompactionOutputItem {
            id,
            encrypted_content,
            created_by,
        }),
        proto::OutputItem::Message {
            id,
            phase,
            role,
            content,
            status,
        } => types::OutputItem::Message(types::OutputMessageItem {
            id,
            phase: convert_phase(phase),
            role,
            content: content.into_iter().map(convert_output_content).collect(),
            status,
        }),
        proto::OutputItem::FunctionCall {
            id,
            call_id,
            name,
            arguments,
            status,
            is_async,
            caller,
            namespace,
        } => types::OutputItem::FunctionCall(types::FunctionCallItem {
            id,
            call_id,
            name,
            arguments,
            status,
            is_async,
            caller: caller.map(convert_item_caller),
            namespace,
        }),
        proto::OutputItem::FunctionCallOutput {
            id,
            call_id,
            output,
            status,
            caller,
            created_by,
            name,
            namespace,
        } => types::OutputItem::FunctionCallOutput(types::FunctionCallOutputItem {
            id,
            call_id,
            output: output.map(convert_tool_call_output_content),
            status,
            caller: caller.map(convert_item_caller),
            created_by,
            name,
            namespace,
        }),
        proto::OutputItem::Reasoning {
            id,
            summary,
            content,
            encrypted_content,
            status,
        } => types::OutputItem::Reasoning(convert_proto_reasoning(
            id,
            summary,
            content,
            encrypted_content,
            status,
        )),
        proto::OutputItem::WebSearchCall { id, status, action } => {
            types::OutputItem::WebSearchCall(types::WebSearchToolCall {
                id,
                status,
                action: action.map(convert_web_search_action),
            })
        }
        proto::OutputItem::FileSearchCall {
            id,
            queries,
            status,
            results,
        } => types::OutputItem::FileSearchCall(types::FileSearchToolCall {
            id,
            queries,
            status,
            results: results.map(|list| {
                list.into_iter()
                    .map(|r| types::FileSearchResult {
                        attributes: r.attributes,
                        file_id: r.file_id,
                        filename: r.filename,
                        score: r.score,
                        text: r.text,
                    })
                    .collect()
            }),
        }),
        proto::OutputItem::ComputerCall {
            id,
            call_id,
            pending_safety_checks,
            status,
            action,
            actions,
        } => types::OutputItem::ComputerCall(types::ComputerToolCall {
            id,
            call_id,
            pending_safety_checks: pending_safety_checks
                .into_iter()
                .map(convert_safety_check)
                .collect(),
            status,
            action: action.map(convert_computer_action),
            actions: actions.map(|list| list.into_iter().map(convert_computer_action).collect()),
        }),
        proto::OutputItem::ComputerCallOutput {
            id,
            call_id,
            output,
            status,
            acknowledged_safety_checks,
            created_by,
        } => types::OutputItem::ComputerCallOutput(types::ComputerToolCallOutput {
            id,
            call_id,
            output: types::ComputerScreenshot {
                ty: output.ty,
                file_id: output.file_id,
                image_url: output.image_url,
            },
            status,
            acknowledged_safety_checks: acknowledged_safety_checks
                .map(|list| list.into_iter().map(convert_safety_check).collect()),
            created_by,
        }),
        proto::OutputItem::CodeInterpreterCall {
            id,
            code,
            container_id,
            outputs,
            status,
        } => types::OutputItem::CodeInterpreterCall(types::CodeInterpreterToolCall {
            id,
            code,
            container_id,
            outputs: outputs.map(|list| {
                list.into_iter()
                    .map(convert_code_interpreter_output)
                    .collect()
            }),
            status,
        }),
        proto::OutputItem::ImageGenerationCall {
            id,
            result,
            status,
            action,
            background,
            error,
            output_format,
            quality,
            revised_prompt,
            size,
            svg_usage,
        } => types::OutputItem::ImageGenerationCall(types::ImageGenerationToolCall {
            id,
            result,
            status,
            action,
            background,
            error: error.map(|e| {
                Box::new(types::ImageGenerationError {
                    code: e.code,
                    message: e.message,
                    param: e.param,
                    error_type: e.error_type,
                    moderation_details: e.moderation_details.map(|m| {
                        types::ImageGenerationModerationDetails {
                            categories: m.categories,
                            moderation_stage: m.moderation_stage,
                        }
                    }),
                })
            }),
            output_format,
            quality,
            revised_prompt,
            size,
            svg_usage: svg_usage.map(|u| {
                Box::new(types::ImageGenerationSvgUsage {
                    input_tokens: u.input_tokens,
                    model: u.model,
                    output_tokens: u.output_tokens,
                    reasoning_tokens: u.reasoning_tokens,
                    total_tokens: u.total_tokens,
                })
            }),
        }),
        proto::OutputItem::LocalShellCall {
            id,
            action,
            call_id,
            status,
        } => types::OutputItem::LocalShellCall(types::LocalShellToolCall {
            id,
            action: types::LocalShellAction {
                ty: action.ty,
                command: action.command,
                env: action.env,
                timeout_ms: action.timeout_ms,
                user: action.user,
                working_directory: action.working_directory,
            },
            call_id,
            status,
        }),
        proto::OutputItem::LocalShellCallOutput { id, output, status } => {
            types::OutputItem::LocalShellCallOutput(types::LocalShellToolCallOutput {
                id,
                output,
                status,
            })
        }
        proto::OutputItem::ShellCall {
            id,
            action,
            call_id,
            environment,
            status,
            caller,
            created_by,
        } => types::OutputItem::ShellCall(types::ShellToolCall {
            id,
            action: types::ShellAction {
                commands: action.commands,
                max_output_length: action.max_output_length,
                timeout_ms: action.timeout_ms,
            },
            call_id,
            environment: environment.map(convert_shell_environment),
            status,
            caller: caller.map(convert_item_caller),
            created_by,
        }),
        proto::OutputItem::ShellCallOutput {
            id,
            call_id,
            max_output_length,
            output,
            status,
            caller,
            created_by,
        } => types::OutputItem::ShellCallOutput(types::ShellToolCallOutput {
            id,
            call_id,
            max_output_length,
            output: output
                .into_iter()
                .map(|c| types::ShellOutputChunk {
                    outcome: convert_shell_outcome(c.outcome),
                    stderr: c.stderr,
                    stdout: c.stdout,
                    created_by: c.created_by,
                })
                .collect(),
            status,
            caller: caller.map(convert_item_caller),
            created_by,
        }),
        proto::OutputItem::ApplyPatchCall {
            id,
            call_id,
            operation,
            status,
            caller,
            created_by,
        } => types::OutputItem::ApplyPatchCall(types::ApplyPatchToolCall {
            id,
            call_id,
            operation: convert_apply_patch_operation(operation),
            status,
            caller: caller.map(convert_item_caller),
            created_by,
        }),
        proto::OutputItem::ApplyPatchCallOutput {
            id,
            call_id,
            status,
            output,
            caller,
            created_by,
        } => types::OutputItem::ApplyPatchCallOutput(types::ApplyPatchToolCallOutput {
            id,
            call_id,
            status,
            output,
            caller: caller.map(convert_item_caller),
            created_by,
        }),
        proto::OutputItem::McpCall {
            id,
            arguments,
            name,
            server_label,
            approval_request_id,
            error,
            output,
            status,
        } => types::OutputItem::McpCall(types::McpToolCall {
            id,
            arguments,
            name,
            server_label,
            approval_request_id,
            error: error.map(convert_mcp_call_error),
            output,
            status,
        }),
        proto::OutputItem::McpListTools {
            id,
            server_label,
            tools,
            error,
        } => types::OutputItem::McpListTools(types::McpListTools {
            id,
            server_label,
            tools: tools
                .into_iter()
                .map(|t| types::McpToolInfo {
                    input_schema: t.input_schema,
                    name: t.name,
                    annotations: t.annotations,
                    description: t.description,
                })
                .collect(),
            error,
        }),
        proto::OutputItem::McpApprovalRequest {
            id,
            arguments,
            name,
            server_label,
        } => types::OutputItem::McpApprovalRequest(types::McpApprovalRequest {
            id,
            arguments,
            name,
            server_label,
        }),
        proto::OutputItem::McpApprovalResponse {
            id,
            approval_request_id,
            approve,
            reason,
        } => types::OutputItem::McpApprovalResponse(types::McpApprovalResponse {
            id,
            approval_request_id,
            approve,
            reason,
        }),
        proto::OutputItem::CustomToolCall {
            id,
            call_id,
            input,
            name,
            is_async,
            caller,
            namespace,
        } => types::OutputItem::CustomToolCall(types::CustomToolCall {
            id,
            call_id,
            input,
            name,
            is_async,
            caller: caller.map(convert_item_caller),
            namespace,
        }),
        proto::OutputItem::CustomToolCallOutput {
            id,
            call_id,
            output,
            status,
            caller,
            created_by,
        } => types::OutputItem::CustomToolCallOutput(types::CustomToolCallOutput {
            id,
            call_id,
            output: convert_tool_call_output_content(output),
            status,
            caller: caller.map(convert_item_caller),
            created_by,
        }),
        proto::OutputItem::Program {
            id,
            call_id,
            code,
            fingerprint,
        } => types::OutputItem::Program(types::ProgramCall {
            id,
            call_id,
            code,
            fingerprint,
        }),
        proto::OutputItem::ProgramOutput {
            id,
            call_id,
            result,
            status,
        } => types::OutputItem::ProgramOutput(types::ProgramOutput {
            id,
            call_id,
            result,
            status,
        }),
        proto::OutputItem::ToolSearchCall {
            id,
            arguments,
            call_id,
            execution,
            status,
            created_by,
        } => types::OutputItem::ToolSearchCall(types::ToolSearchCall {
            id,
            arguments,
            call_id,
            execution: convert_tool_search_execution(execution),
            status,
            created_by,
        }),
        proto::OutputItem::ToolSearchOutput {
            id,
            call_id,
            execution,
            status,
            tools,
            created_by,
        } => types::OutputItem::ToolSearchOutput(types::ToolSearchOutput {
            id,
            call_id,
            execution: convert_tool_search_execution(execution),
            status,
            tools,
            created_by,
        }),
        proto::OutputItem::AdditionalTools { id, role, tools } => {
            types::OutputItem::AdditionalTools(types::AdditionalToolsItem { id, role, tools })
        }
        proto::OutputItem::AgentMessage {
            id,
            author,
            content,
            recipient,
            agent,
        } => types::OutputItem::AgentMessage(types::AgentMessageItem {
            id,
            author,
            content: content
                .into_iter()
                .map(convert_agent_message_content)
                .collect(),
            recipient,
            agent: agent.map(convert_agent_info),
        }),
        proto::OutputItem::MultiAgentCall {
            id,
            action,
            arguments,
            call_id,
            agent,
        } => types::OutputItem::MultiAgentCall(types::MultiAgentCall {
            id,
            action: convert_multi_agent_action(action),
            arguments,
            call_id,
            agent: agent.map(convert_agent_info),
        }),
        proto::OutputItem::MultiAgentCallOutput {
            id,
            action,
            call_id,
            output,
            agent,
        } => types::OutputItem::MultiAgentCallOutput(types::MultiAgentCallOutput {
            id,
            action: convert_multi_agent_action(action),
            call_id,
            output: output
                .into_iter()
                .map(convert_response_output_text)
                .collect(),
            agent: agent.map(convert_agent_info),
        }),
        proto::OutputItem::Unknown => types::OutputItem::Unknown,
    }
}
