//! OpenAI Responses 协议条目到 `aelita-types` 的直接字段移动转换。

use aelita_protocol::openai::responses::items as proto;
use aelita_types::openai::responses as types;
use aelita_types::protocol::AssistantPhase;

use crate::stream::{map_opt_vec, map_vec};

convert_open_enum!(proto => types;
    convert_image_detail: ImageDetail { Low, High, Auto, Original };
    convert_tool_search_exec: ToolSearchExecution { Server, Client };
    convert_multi_agent_action: MultiAgentAction { SpawnAgent, InterruptAgent, ListAgents, SendMessage, FollowupTask, WaitAgent };
    convert_mouse_button: MouseButton { Left, Right, Wheel, Back, Forward };
);

macro_rules! output_arms {
    ($item:expr; $(
        $v:ident => $st:ident { $($f:ident),* $(,)?; $($k:ident : $e:expr),* $(,)? }
    ),+ $(,)?; $($extra:tt)*) => {
        match $item {
            $(proto::OutputItem::$v { $($f,)* $($k,)* } => types::OutputItem::$v(types::$st { $($f,)* $($k: $e,)* }),)+
            $($extra)*
        }
    };
}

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

fn convert_caller(v: proto::ItemCaller) -> types::ItemCaller {
    map_enum!(v, proto => types, ItemCaller { Direct, Program { caller_id; }, Unknown })
}

fn convert_bp(bp: proto::PromptCacheBreakpoint) -> types::PromptCacheBreakpoint {
    map_struct!(bp => types::PromptCacheBreakpoint { mode, ttl })
}

fn convert_tool_output_part(v: proto::ToolOutputContentPart) -> types::ToolOutputContentPart {
    map_enum!(v, proto => types, ToolOutputContentPart {
        InputText { text; prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_bp) },
        InputImage { file_id, image_url; detail: convert_image_detail(detail), prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_bp) },
        InputFile { detail, file_data, file_id, file_url, filename; prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_bp) },
        Unknown,
    })
}

fn convert_tool_output(content: proto::ToolCallOutputContent) -> types::ToolCallOutputContent {
    match content {
        proto::ToolCallOutputContent::Text(t) => types::ToolCallOutputContent::Text(t),
        proto::ToolCallOutputContent::Items(items) => {
            types::ToolCallOutputContent::Items(map_vec(items, convert_tool_output_part))
        }
        proto::ToolCallOutputContent::Other(v) => types::ToolCallOutputContent::Other(v),
    }
}

fn convert_web_search(v: proto::WebSearchAction) -> types::WebSearchAction {
    map_enum!(v, proto => types, WebSearchAction {
        Search { query, queries; sources: map_vec(sources, |s| map_struct!(s => types::WebSearchSource { ty, url })) },
        OpenPage { url; },
        FindInPage { pattern, url; },
        Unknown,
    })
}

fn convert_computer_action(v: proto::ComputerAction) -> types::ComputerAction {
    map_enum!(v, proto => types, ComputerAction {
        Click { x, y, keys; button: convert_mouse_button(button) },
        DoubleClick { x, y, keys; },
        Drag { keys; path: map_vec(path, |p| map_struct!(p => types::ComputerDragPoint { x, y })) },
        Keypress { keys; },
        Move { x, y, keys; },
        Screenshot,
        Scroll { scroll_x, scroll_y, x, y, keys; },
        Type { text; },
        Wait,
        Unknown,
    })
}

fn convert_safety(c: proto::ComputerSafetyCheck) -> types::ComputerSafetyCheck {
    map_struct!(c => types::ComputerSafetyCheck { id, code, message })
}

fn convert_code_out(v: proto::CodeInterpreterOutput) -> types::CodeInterpreterOutput {
    map_enum!(v, proto => types, CodeInterpreterOutput { Logs { logs; }, Image { url; }, Unknown })
}

fn convert_shell_env(v: proto::ShellEnvironment) -> types::ShellEnvironment {
    map_enum!(v, proto => types, ShellEnvironment { Local, ContainerReference { container_id; }, Unknown })
}

fn convert_shell_outcome(v: proto::ShellOutcome) -> types::ShellOutcome {
    map_enum!(v, proto => types, ShellOutcome { Exit { exit_code; }, Timeout, Unknown })
}

fn convert_patch_op(v: proto::ApplyPatchOperation) -> types::ApplyPatchOperation {
    map_enum!(v, proto => types, ApplyPatchOperation { CreateFile { diff, path; }, DeleteFile { path; }, UpdateFile { diff, path; }, Unknown })
}

fn convert_mcp_err(err: proto::McpCallError) -> types::McpCallError {
    match err {
        proto::McpCallError::Structured(inner) => types::McpCallError::Structured(map_enum!(
            inner, proto => types, McpToolCallError { McpProtocolError { code, message; }, McpToolExecutionError { content; }, HttpError { code, message; }, Unknown }
        )),
        proto::McpCallError::Message(msg) => types::McpCallError::Message(msg),
    }
}

fn convert_agent(info: proto::AgentInfo) -> types::AgentInfo {
    map_struct!(info => types::AgentInfo { agent_name })
}

fn convert_annotation(v: proto::Annotation) -> types::Annotation {
    map_enum!(v, proto => types, Annotation {
        FileCitation { file_id, index, filename; },
        UrlCitation { url, start_index, end_index, title; },
        ContainerFileCitation { container_id, file_id, filename, start_index, end_index; },
        FilePath { file_id, index; },
        Unknown,
    })
}

fn convert_logprob(lp: proto::LogProb) -> types::LogProb {
    map_struct!(lp => types::LogProb {
        token, bytes, logprob;
        top_logprobs: map_vec(lp.top_logprobs, |t| map_struct!(t => types::ResponseTopLogProb { token, bytes, logprob }))
    })
}

fn convert_output_text(t: proto::ResponseOutputText) -> types::ResponseOutputText {
    map_struct!(t => types::ResponseOutputText {
        ty, text; annotations: map_vec(t.annotations, convert_annotation), logprobs: map_vec(t.logprobs, convert_logprob)
    })
}

fn convert_output_content(v: proto::OutputContent) -> types::OutputContent {
    map_enum!(v, proto => types, OutputContent {
        OutputText { text; annotations: map_vec(annotations, convert_annotation), logprobs: map_vec(logprobs, convert_logprob) },
        Refusal { refusal; }, SummaryText { text; }, ReasoningText { text; }, Unknown,
    })
}

fn convert_agent_msg_content(v: proto::AgentMessageContent) -> types::AgentMessageContent {
    map_enum!(v, proto => types, AgentMessageContent {
        InputText { text; prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_bp) },
        OutputText { text; annotations: map_vec(annotations, convert_annotation), logprobs: map_vec(logprobs, convert_logprob) },
        Text { text; }, SummaryText { text; }, ReasoningText { text; }, Refusal { refusal; },
        InputImage { file_id, image_url; detail: convert_image_detail(detail), prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_bp) },
        ComputerScreenshot { file_id, image_url; detail: convert_image_detail(detail), prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_bp) },
        InputFile { detail, file_data, file_id, file_url, filename; prompt_cache_breakpoint: prompt_cache_breakpoint.map(convert_bp) },
        EncryptedContent { encrypted_content; }, Unknown,
    })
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
        summary: map_vec(summary, |p| types::SummaryTextContent::new(p.text)),
        content: map_vec(content, |p| types::ReasoningTextContent::new(p.text)),
        encrypted_content,
        status,
    }
}

pub(crate) fn convert_proto_output_item(item: proto::OutputItem) -> types::OutputItem {
    output_arms!(item;
        Compaction => CompactionOutputItem { id, encrypted_content, created_by; },
        Message => OutputMessageItem { id, role, status; phase: convert_phase(phase), content: map_vec(content, convert_output_content) },
        FunctionCall => FunctionCallItem { id, call_id, name, arguments, status, is_async, namespace; caller: caller.map(convert_caller) },
        FunctionCallOutput => FunctionCallOutputItem { id, call_id, status, created_by, name, namespace; output: output.map(convert_tool_output), caller: caller.map(convert_caller) },
        WebSearchCall => WebSearchToolCall { id, status; action: action.map(convert_web_search) },
        FileSearchCall => FileSearchToolCall { id, queries, status; results: map_opt_vec(results, |r| map_struct!(r => types::FileSearchResult { attributes, file_id, filename, score, text })) },
        ComputerCall => ComputerToolCall { id, call_id, status; pending_safety_checks: map_vec(pending_safety_checks, convert_safety), action: action.map(convert_computer_action), actions: map_opt_vec(actions, convert_computer_action) },
        ComputerCallOutput => ComputerToolCallOutput { id, call_id, status, created_by; output: map_struct!(output => types::ComputerScreenshot { ty, file_id, image_url }), acknowledged_safety_checks: map_opt_vec(acknowledged_safety_checks, convert_safety) },
        CodeInterpreterCall => CodeInterpreterToolCall { id, code, container_id, status; outputs: map_opt_vec(outputs, convert_code_out) },
        ImageGenerationCall => ImageGenerationToolCall {
            id, result, status, action, background, output_format, quality, revised_prompt, size;
            error: error.map(|e| Box::new(map_struct!(e => types::ImageGenerationError {
                code, message, param, error_type;
                moderation_details: e.moderation_details.map(|m| map_struct!(m => types::ImageGenerationModerationDetails { categories, moderation_stage }))
            }))),
            svg_usage: svg_usage.map(|u| Box::new(map_struct!(u => types::ImageGenerationSvgUsage { input_tokens, model, output_tokens, reasoning_tokens, total_tokens })))
        },
        LocalShellCall => LocalShellToolCall { id, call_id, status; action: map_struct!(action => types::LocalShellAction { ty, command, env, timeout_ms, user, working_directory }) },
        LocalShellCallOutput => LocalShellToolCallOutput { id, output, status; },
        ShellCall => ShellToolCall { id, call_id, status, created_by; action: map_struct!(action => types::ShellAction { commands, max_output_length, timeout_ms }), environment: environment.map(convert_shell_env), caller: caller.map(convert_caller) },
        ShellCallOutput => ShellToolCallOutput { id, call_id, max_output_length, status, created_by; output: map_vec(output, |c| map_struct!(c => types::ShellOutputChunk { stderr, stdout, created_by; outcome: convert_shell_outcome(c.outcome) })), caller: caller.map(convert_caller) },
        ApplyPatchCall => ApplyPatchToolCall { id, call_id, status, created_by; operation: convert_patch_op(operation), caller: caller.map(convert_caller) },
        ApplyPatchCallOutput => ApplyPatchToolCallOutput { id, call_id, status, output, created_by; caller: caller.map(convert_caller) },
        McpCall => McpToolCall { id, arguments, name, server_label, approval_request_id, output, status; error: error.map(convert_mcp_err) },
        McpListTools => McpListTools { id, server_label, error; tools: map_vec(tools, |t| map_struct!(t => types::McpToolInfo { input_schema, name, annotations, description })) },
        McpApprovalRequest => McpApprovalRequest { id, arguments, name, server_label; },
        McpApprovalResponse => McpApprovalResponse { id, approval_request_id, approve, reason; },
        CustomToolCall => CustomToolCall { id, call_id, input, name, is_async, namespace; caller: caller.map(convert_caller) },
        CustomToolCallOutput => CustomToolCallOutput { id, call_id, status, created_by; output: convert_tool_output(output), caller: caller.map(convert_caller) },
        Program => ProgramCall { id, call_id, code, fingerprint; },
        ProgramOutput => ProgramOutput { id, call_id, result, status; },
        ToolSearchCall => ToolSearchCall { id, arguments, call_id, status, created_by; execution: convert_tool_search_exec(execution) },
        ToolSearchOutput => ToolSearchOutput { id, call_id, status, tools, created_by; execution: convert_tool_search_exec(execution) },
        AdditionalTools => AdditionalToolsItem { id, role, tools; },
        AgentMessage => AgentMessageItem { id, author, recipient; content: map_vec(content, convert_agent_msg_content), agent: agent.map(convert_agent) },
        MultiAgentCall => MultiAgentCall { id, arguments, call_id; action: convert_multi_agent_action(action), agent: agent.map(convert_agent) },
        MultiAgentCallOutput => MultiAgentCallOutput { id, call_id; action: convert_multi_agent_action(action), output: map_vec(output, convert_output_text), agent: agent.map(convert_agent) };
        proto::OutputItem::Reasoning { id, summary, content, encrypted_content, status } => {
            types::OutputItem::Reasoning(convert_proto_reasoning(id, summary, content, encrypted_content, status))
        }
        proto::OutputItem::Unknown => types::OutputItem::Unknown,
    )
}
