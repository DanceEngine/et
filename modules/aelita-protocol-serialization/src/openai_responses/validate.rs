//! `OpenAI` Responses 请求载荷与工具/输入条目约束校验（依据 `crate_responses.md`）。

use std::collections::BTreeMap;

use aelita_json::{SchemaDialect, validate_map_strict_schema, validate_value_strict_schema};
use aelita_protocol::openai::responses::input::{
    AdditionalToolsInputRole, ConfigurationUpdateTextFormat, EasyInputMessageContent, InputItem,
    InputShellEnvironment, ResponseInputContent, ResponseOutputMessageContent,
};
use aelita_protocol::openai::responses::items::{
    Annotation, ApplyPatchOperation, CodeInterpreterOutput, ComputerAction,
    FileSearchAttributeValue, FileSearchResult, ItemCaller, McpToolCallError, ShellEnvironment,
    ShellOutcome, ToolCallOutputContent, ToolOutputContentPart, WebSearchAction, WebSearchResult,
};
use aelita_protocol::openai::responses::request::{
    BackgroundCompletionWindow, BackgroundOptions, ContextManagementEntry, ConversationParam,
    CreateResponseRequest, MAX_CONTAINER_FILE_IDS, MAX_METADATA_ENTRIES, MAX_METADATA_KEY_LEN,
    MAX_METADATA_VALUE_LEN, MAX_SAFETY_IDENTIFIER_LEN, MAX_SHELL_SKILLS,
    MAX_STORAGE_ROUTING_KEY_LEN, MAX_TEMPERATURE, MAX_TOP_LOGPROBS, MAX_TOP_P,
    MIN_COMPACT_THRESHOLD, MIN_MAX_OUTPUT_TOKENS, MIN_STORAGE_ROUTING_KEY_LEN, MIN_TEMPERATURE,
    MIN_TOP_P, RequestPromptCacheOptions, ResponseInput, ResponsesRequestOptions, StorageRouting,
};
use aelita_protocol::openai::responses::tools::{
    CodeInterpreterContainer, ContainerNetworkPolicy, ContainerSkill, CustomToolInputFormat,
    NamespaceTool, ShellToolEnvironment, Tool, ToolCallerKind,
};
use aelita_protocol::openai::responses::types::{
    ResponsePrompt, ResponseTextFormat, SpecificToolChoice, ToolChoice,
};
use serde::ser::Error as SerializeError;

use super::input::ResponsesContextScan;
use crate::config::SchemaName;
use crate::openai_common::validate_prompt_cache_key;

const MAX_FILE_SEARCH_ATTRIBUTE_STR_LEN: usize = 512;
const MIN_FILE_SEARCH_RESULTS: u64 = 1;
const MAX_FILE_SEARCH_RESULTS: u64 = 50;
const MAX_IMAGE_PARTIAL_IMAGES: u64 = 3;
const MAX_IMAGE_COMPRESSION: u64 = 100;
const TUNNEL_ID_SUFFIX_LEN: usize = 32;

fn require_non_empty<E: SerializeError>(value: &str, field: &str) -> Result<(), E> {
    if value.is_empty() {
        return Err(E::custom(format!(
            "OpenAI Responses {field} must be non-empty"
        )));
    }
    Ok(())
}

pub(super) fn validate_max_output_tokens<E: SerializeError>(value: u32) -> Result<(), E> {
    if value < MIN_MAX_OUTPUT_TOKENS {
        return Err(E::custom(format!(
            "OpenAI Responses max_output_tokens ({value}) must be >= {MIN_MAX_OUTPUT_TOKENS}"
        )));
    }
    Ok(())
}

pub(super) fn validate_metadata<E: SerializeError>(
    metadata: &BTreeMap<String, String>,
) -> Result<(), E> {
    if metadata.len() > MAX_METADATA_ENTRIES {
        return Err(E::custom(format!(
            "OpenAI Responses metadata supports at most {MAX_METADATA_ENTRIES} entries"
        )));
    }
    for (key, value) in metadata {
        if key.chars().count() > MAX_METADATA_KEY_LEN {
            return Err(E::custom(format!(
                "OpenAI Responses metadata key exceeds {MAX_METADATA_KEY_LEN} characters"
            )));
        }
        if value.chars().count() > MAX_METADATA_VALUE_LEN {
            return Err(E::custom(format!(
                "OpenAI Responses metadata value exceeds {MAX_METADATA_VALUE_LEN} characters"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_file_search_attribute_value<E: SerializeError>(
    value: &FileSearchAttributeValue,
) -> Result<(), E> {
    match value {
        FileSearchAttributeValue::String(text)
            if text.chars().count() > MAX_FILE_SEARCH_ATTRIBUTE_STR_LEN =>
        {
            Err(E::custom(format!(
                "OpenAI Responses file_search attribute string exceeds {MAX_FILE_SEARCH_ATTRIBUTE_STR_LEN} characters"
            )))
        }
        FileSearchAttributeValue::String(_)
        | FileSearchAttributeValue::Number(_)
        | FileSearchAttributeValue::Bool(_) => Ok(()),
    }
}

fn validate_file_search_results<E: SerializeError>(results: &[FileSearchResult]) -> Result<(), E> {
    for result in results {
        match result.attributes.as_ref() {
            Some(attributes) => {
                for value in attributes.values() {
                    validate_file_search_attribute_value(value)?;
                }
            }
            None => {
                // 结果项未携带属性过滤字段。
            }
        }
    }
    Ok(())
}

fn is_valid_tunnel_id(id: &str) -> bool {
    id.strip_prefix("tunnel_").is_some_and(|suffix| {
        suffix.len() == TUNNEL_ID_SUFFIX_LEN
            && suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

const fn is_unknown_container_skill(skill: &ContainerSkill) -> bool {
    match skill {
        ContainerSkill::Unknown => true,
        ContainerSkill::SkillReference { .. } | ContainerSkill::Inline { .. } => false,
    }
}

fn validate_network_policy<E: SerializeError>(policy: &ContainerNetworkPolicy) -> Result<(), E> {
    match policy {
        ContainerNetworkPolicy::Disabled => Ok(()),
        ContainerNetworkPolicy::Allowlist {
            allowed_domains,
            domain_secrets,
        } => {
            if allowed_domains.is_empty() {
                return Err(E::custom(
                    "OpenAI Responses network_policy.allowed_domains must contain at least 1 item",
                ));
            }
            match domain_secrets.as_deref() {
                Some(secrets) => {
                    if secrets.is_empty() {
                        return Err(E::custom(
                            "OpenAI Responses network_policy.domain_secrets must contain at least 1 item",
                        ));
                    }
                    for secret in secrets {
                        if secret.domain.is_empty() || secret.name.is_empty() {
                            return Err(E::custom(
                                "OpenAI Responses domain_secrets entries require non-empty domain and name",
                            ));
                        }
                    }
                }
                None => {
                    // 未配置域名密钥注入。
                }
            }
            Ok(())
        }
        ContainerNetworkPolicy::Unknown => Err(E::custom(
            "cannot serialize unknown OpenAI Responses container network_policy",
        )),
    }
}

fn validate_container_file_ids<E: SerializeError>(file_ids: &[String]) -> Result<(), E> {
    if file_ids.len() > MAX_CONTAINER_FILE_IDS {
        return Err(E::custom(format!(
            "OpenAI Responses container file_ids supports at most {MAX_CONTAINER_FILE_IDS} items"
        )));
    }
    Ok(())
}

fn validate_custom_format<E: SerializeError>(format: &CustomToolInputFormat) -> Result<(), E> {
    match format {
        CustomToolInputFormat::Unknown => Err(E::custom(
            "cannot serialize unknown OpenAI Responses custom tool format",
        )),
        CustomToolInputFormat::Grammar { definition, .. } => {
            require_non_empty(definition, "custom tool format.grammar.definition")
        }
        CustomToolInputFormat::Text => Ok(()),
    }
}

fn validate_item_caller<E: SerializeError>(caller: Option<&ItemCaller>) -> Result<(), E> {
    match caller {
        Some(ItemCaller::Unknown) => Err(E::custom(
            "cannot serialize unknown OpenAI Responses item caller",
        )),
        Some(ItemCaller::Direct | ItemCaller::Program { .. }) | None => Ok(()),
    }
}

pub(super) const fn is_unknown_annotation(annotation: &Annotation) -> bool {
    match annotation {
        Annotation::Unknown => true,
        Annotation::FileCitation { .. }
        | Annotation::UrlCitation { .. }
        | Annotation::ContainerFileCitation { .. }
        | Annotation::FilePath { .. } => false,
    }
}

// 用户输入与工具输出共用相同的媒体来源约束。
fn validate_image_source<E: SerializeError>(
    file_id: Option<&str>,
    image_url: Option<&str>,
) -> Result<(), E> {
    if file_id.is_none() && image_url.is_none() {
        return Err(E::custom(
            "OpenAI Responses input_image requires file_id or image_url",
        ));
    }
    validate_non_empty_opt(file_id, "input_image.file_id")?;
    validate_non_empty_opt(image_url, "input_image.image_url")
}

fn validate_file_source<E: SerializeError>(
    file_id: Option<&str>,
    file_data: Option<&str>,
    file_url: Option<&str>,
) -> Result<(), E> {
    if file_id.is_none() && file_data.is_none() && file_url.is_none() {
        return Err(E::custom(
            "OpenAI Responses input_file requires file_id, file_data, or file_url",
        ));
    }
    validate_non_empty_opt(file_id, "input_file.file_id")?;
    validate_non_empty_opt(file_data, "input_file.file_data")?;
    validate_non_empty_opt(file_url, "input_file.file_url")
}

pub(super) fn validate_tool_output_part<E: SerializeError>(
    part: &ToolOutputContentPart,
) -> Result<(), E> {
    match part {
        ToolOutputContentPart::InputText { .. } => Ok(()),
        ToolOutputContentPart::InputImage {
            file_id, image_url, ..
        } => validate_image_source(file_id.as_deref(), image_url.as_deref()),
        ToolOutputContentPart::InputFile {
            file_id,
            file_data,
            file_url,
            ..
        } => validate_file_source(
            file_id.as_deref(),
            file_data.as_deref(),
            file_url.as_deref(),
        ),
        ToolOutputContentPart::Unknown => Err(E::custom(
            "cannot serialize unknown OpenAI Responses tool call output content part",
        )),
    }
}

fn validate_tool_call_output<E: SerializeError>(output: &ToolCallOutputContent) -> Result<(), E> {
    match output {
        ToolCallOutputContent::Text(_) => Ok(()),
        ToolCallOutputContent::Items(parts) => parts.iter().try_for_each(validate_tool_output_part),
    }
}

pub(super) fn validate_web_search_results<E: SerializeError>(
    results: &[WebSearchResult],
) -> Result<(), E> {
    for result in results {
        match result {
            WebSearchResult::Unknown => {
                return Err(E::custom(
                    "cannot serialize unknown OpenAI Responses web_search_call result",
                ));
            }
            WebSearchResult::TextResult { .. } | WebSearchResult::ImageResult { .. } => {
                // 已知网页检索结果项合法。
            }
        }
    }
    Ok(())
}

pub(super) fn validate_code_interpreter_outputs<E: SerializeError>(
    outputs: &[CodeInterpreterOutput],
) -> Result<(), E> {
    for output in outputs {
        match output {
            CodeInterpreterOutput::Unknown => {
                return Err(E::custom(
                    "cannot serialize unknown OpenAI Responses code_interpreter_call output",
                ));
            }
            CodeInterpreterOutput::Logs { .. } | CodeInterpreterOutput::Image { .. } => {
                // 已知代码执行输出项合法。
            }
        }
    }
    Ok(())
}

pub(super) fn validate_shell_environment<E: SerializeError>(
    env: &ShellEnvironment,
) -> Result<(), E> {
    match env {
        ShellEnvironment::Local => Ok(()),
        ShellEnvironment::ContainerReference { container_id } => {
            require_non_empty(container_id, "shell_call.environment.container_id")
        }
        ShellEnvironment::Unknown => Err(E::custom(
            "cannot serialize unknown OpenAI Responses shell_call environment",
        )),
    }
}

pub(super) fn validate_shell_outcome<E: SerializeError>(outcome: &ShellOutcome) -> Result<(), E> {
    match outcome {
        ShellOutcome::Exit { .. } | ShellOutcome::Timeout => Ok(()),
        ShellOutcome::Unknown => Err(E::custom(
            "cannot serialize unknown OpenAI Responses shell_call_output outcome",
        )),
    }
}

pub(super) fn validate_mcp_tool_call_error<E: SerializeError>(
    err: &McpToolCallError,
) -> Result<(), E> {
    match err {
        McpToolCallError::McpProtocolError { .. }
        | McpToolCallError::McpToolExecutionError { .. }
        | McpToolCallError::HttpError { .. } => Ok(()),
        McpToolCallError::Unknown => Err(E::custom(
            "cannot serialize unknown OpenAI Responses mcp_call error",
        )),
    }
}

fn validate_response_input_content<E: SerializeError>(
    parts: &[ResponseInputContent],
) -> Result<(), E> {
    for part in parts {
        match part {
            ResponseInputContent::InputText { .. } => {
                // 文本输入块允许任意字符串。
            }
            ResponseInputContent::InputImage {
                file_id, image_url, ..
            } => {
                validate_image_source(file_id.as_deref(), image_url.as_deref())?;
            }
            ResponseInputContent::InputFile {
                file_id,
                file_data,
                file_url,
                ..
            } => {
                validate_file_source(
                    file_id.as_deref(),
                    file_data.as_deref(),
                    file_url.as_deref(),
                )?;
            }
            ResponseInputContent::Unknown => {
                return Err(E::custom(
                    "cannot serialize unknown OpenAI Responses input content part",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_non_empty_opt<E: SerializeError>(
    value: Option<&str>,
    field: &str,
) -> Result<(), E> {
    match value {
        Some(raw) => require_non_empty(raw, field),
        None => Ok(()),
    }
}

fn validate_conversation_param<E: SerializeError>(conv: &ConversationParam) -> Result<(), E> {
    match conv {
        ConversationParam::Id(id) => require_non_empty(id, "conversation"),
        ConversationParam::Object(obj) => require_non_empty(&obj.id, "conversation.id"),
    }
}

fn validate_optional_callers<E: SerializeError>(
    callers: Option<&[ToolCallerKind]>,
) -> Result<(), E> {
    if callers.is_some_and(|list| list.is_empty()) {
        return Err(E::custom(
            "OpenAI Responses allowed_callers must contain at least 1 item",
        ));
    }
    Ok(())
}

pub(super) fn validate_tool<E: SerializeError>(tool: &Tool) -> Result<(), E> {
    match tool {
        Tool::Function(func) => {
            require_non_empty(&func.name, "function tool name")?;
            validate_optional_callers(func.allowed_callers.as_deref())?;
            if func.strict == Some(true) {
                let Some(params) = func.parameters.as_ref() else {
                    return Err(E::custom(
                        "OpenAI Responses strict function tool requires parameters schema",
                    ));
                };
                validate_map_strict_schema(params, SchemaDialect::OpenAiStrict)
                    .map_err(E::custom)?;
            }
        }
        Tool::FileSearch(fs) => match fs.max_num_results {
            Some(n) if !(MIN_FILE_SEARCH_RESULTS..=MAX_FILE_SEARCH_RESULTS).contains(&n) => {
                return Err(E::custom(format!(
                    "OpenAI Responses file_search.max_num_results ({n}) must be within {MIN_FILE_SEARCH_RESULTS}..={MAX_FILE_SEARCH_RESULTS}"
                )));
            }
            Some(_) | None => {
                // 未设置或处于 `1..=50` 合法范围内。
            }
        },
        Tool::Computer
        | Tool::ComputerUsePreview(_)
        | Tool::ProgrammaticToolCalling
        | Tool::WebSearchPreview(_)
        | Tool::WebSearchPreview20250311(_)
        | Tool::ToolSearch(_) => {
            // 字段已由协议结构体类型约束。
        }
        Tool::WebSearch(ws) | Tool::WebSearch20250826(ws) => {
            if ws
                .image_settings
                .as_ref()
                .is_some_and(|img| img.max_results == Some(0))
            {
                return Err(E::custom(
                    "OpenAI Responses web_search.image_settings.max_results must be >= 1",
                ));
            }
            if ws
                .search_content_types
                .as_deref()
                .is_some_and(<[_]>::is_empty)
            {
                return Err(E::custom(
                    "OpenAI Responses web_search.search_content_types must contain at least 1 item",
                ));
            }
        }
        Tool::Mcp(mcp) => {
            require_non_empty(&mcp.server_label, "mcp.server_label")?;
            validate_optional_callers(mcp.allowed_callers.as_deref())?;
            if mcp.server_url.as_deref() == Some("") {
                return Err(E::custom(
                    "OpenAI Responses mcp.server_url must be non-empty when specified",
                ));
            }
            if mcp.tunnel_id.as_deref() == Some("") {
                return Err(E::custom(
                    "OpenAI Responses mcp.tunnel_id must be non-empty when specified",
                ));
            }
            let target_count = usize::from(mcp.server_url.is_some())
                + usize::from(mcp.connector_id.is_some())
                + usize::from(mcp.tunnel_id.is_some());
            if target_count != 1 {
                return Err(E::custom(
                    "OpenAI Responses mcp tool must specify exactly one of server_url, connector_id, or tunnel_id",
                ));
            }
            match mcp.tunnel_id.as_deref() {
                Some(tunnel_id) if !is_valid_tunnel_id(tunnel_id) => {
                    return Err(E::custom(
                        "OpenAI Responses mcp.tunnel_id must match ^tunnel_[a-z0-9]{32}$",
                    ));
                }
                Some(_) | None => {
                    // `tunnel_id` 格式合法或未设置。
                }
            }
        }
        Tool::CodeInterpreter(ci) => {
            validate_optional_callers(ci.allowed_callers.as_deref())?;
            match &ci.container {
                CodeInterpreterContainer::Auto(auto) => {
                    match auto.file_ids.as_deref() {
                        Some(ids) => validate_container_file_ids(ids)?,
                        None => {
                            // 未预挂载容器文件。
                        }
                    }
                    match auto.network_policy.as_ref() {
                        Some(policy) => validate_network_policy(policy)?,
                        None => {
                            // 未显式指定网络策略。
                        }
                    }
                }
                CodeInterpreterContainer::Id(id) => {
                    require_non_empty(id, "code_interpreter.container")?;
                }
            }
        }
        Tool::ImageGeneration(ig) => {
            if ig
                .svg
                .as_ref()
                .and_then(|svg| svg.model.as_deref())
                .is_some_and(str::is_empty)
            {
                return Err(E::custom(
                    "OpenAI Responses image_generation.svg.model must be non-empty",
                ));
            }
            match ig.partial_images {
                Some(n) if n > MAX_IMAGE_PARTIAL_IMAGES => {
                    return Err(E::custom(format!(
                        "OpenAI Responses image_generation.partial_images ({n}) must be <= {MAX_IMAGE_PARTIAL_IMAGES}"
                    )));
                }
                Some(_) | None => {
                    // `partial_images` 处于 `0..=3` 或未设置。
                }
            }
            match ig.output_compression {
                Some(n) if n > MAX_IMAGE_COMPRESSION => {
                    return Err(E::custom(format!(
                        "OpenAI Responses image_generation.output_compression ({n}) must be <= {MAX_IMAGE_COMPRESSION}"
                    )));
                }
                Some(_) | None => {
                    // `output_compression` 处于 `0..=100` 或未设置。
                }
            }
        }
        Tool::Shell(shell) => {
            validate_optional_callers(shell.allowed_callers.as_deref())?;
            match shell.environment.as_ref() {
                Some(ShellToolEnvironment::ContainerAuto {
                    file_ids,
                    network_policy,
                    skills,
                    ..
                }) => {
                    match file_ids.as_deref() {
                        Some(ids) => validate_container_file_ids(ids)?,
                        None => {
                            // 未预挂载容器文件。
                        }
                    }
                    match network_policy.as_ref() {
                        Some(policy) => validate_network_policy(policy)?,
                        None => {
                            // 未指定网络策略。
                        }
                    }
                    match skills.as_deref() {
                        Some(list) => {
                            if list.len() > MAX_SHELL_SKILLS {
                                return Err(E::custom(format!(
                                    "OpenAI Responses shell skills supports at most {MAX_SHELL_SKILLS} items"
                                )));
                            }
                            if list.iter().any(is_unknown_container_skill) {
                                return Err(E::custom(
                                    "cannot serialize unknown OpenAI Responses container skill",
                                ));
                            }
                        }
                        None => {
                            // 未挂载容器技能。
                        }
                    }
                }
                Some(ShellToolEnvironment::Local { skills }) => {
                    if skills
                        .as_deref()
                        .is_some_and(|s| s.len() > MAX_SHELL_SKILLS)
                    {
                        return Err(E::custom(format!(
                            "OpenAI Responses local shell skills supports at most {MAX_SHELL_SKILLS} items"
                        )));
                    }
                }
                Some(ShellToolEnvironment::ContainerReference { container_id }) => {
                    require_non_empty(container_id, "shell.environment.container_id")?;
                }
                Some(ShellToolEnvironment::Unknown) => {
                    return Err(E::custom(
                        "cannot serialize unknown OpenAI Responses shell environment",
                    ));
                }
                None => {
                    // 使用服务端默认 shell 环境。
                }
            }
        }
        Tool::Custom(custom) => {
            require_non_empty(&custom.name, "custom tool name")?;
            validate_optional_callers(custom.allowed_callers.as_deref())?;
            match custom.format.as_ref() {
                Some(format) => validate_custom_format(format)?,
                None => {
                    // 省略自定义工具输入格式。
                }
            }
        }
        Tool::Namespace(ns) => {
            require_non_empty(&ns.name, "namespace tool name")?;
            if ns.tools.is_empty() {
                return Err(E::custom(
                    "OpenAI Responses namespace tool must contain at least 1 tool",
                ));
            }
            for inner in &ns.tools {
                match inner {
                    NamespaceTool::Function(func) => {
                        require_non_empty(&func.name, "namespace function tool name")?;
                        validate_optional_callers(func.allowed_callers.as_deref())?;
                        if func.strict == Some(true) {
                            let Some(params) = func.parameters.as_ref() else {
                                return Err(E::custom(
                                    "OpenAI Responses strict namespace function tool requires parameters schema",
                                ));
                            };
                            validate_value_strict_schema(params, SchemaDialect::OpenAiStrict)
                                .map_err(E::custom)?;
                        }
                    }
                    NamespaceTool::Custom(custom) => {
                        require_non_empty(&custom.name, "namespace custom tool name")?;
                        validate_optional_callers(custom.allowed_callers.as_deref())?;
                        match custom.format.as_ref() {
                            Some(format) => validate_custom_format(format)?,
                            None => {
                                // 省略自定义子工具输入格式。
                            }
                        }
                    }
                    NamespaceTool::Unknown => {
                        return Err(E::custom(
                            "cannot serialize unknown OpenAI Responses namespace child tool",
                        ));
                    }
                }
            }
        }
        Tool::ApplyPatch(ap) => validate_optional_callers(ap.allowed_callers.as_deref())?,
        Tool::Unknown => {
            return Err(E::custom("cannot serialize unknown OpenAI Responses tool"));
        }
    }
    Ok(())
}

pub(super) fn validate_tool_choice<E: SerializeError>(choice: &ToolChoice) -> Result<(), E> {
    match choice {
        ToolChoice::Mode(_) => Ok(()),
        ToolChoice::Specific(spec) => match spec {
            SpecificToolChoice::Function { name } => require_non_empty(name, "tool_choice.name"),
            SpecificToolChoice::Custom { name } => require_non_empty(name, "tool_choice.name"),
            SpecificToolChoice::Mcp { server_label, .. } => {
                require_non_empty(server_label, "tool_choice.server_label")
            }
            SpecificToolChoice::AllowedTools { tools, .. } => {
                if tools.is_empty() {
                    return Err(E::custom(
                        "OpenAI Responses tool_choice.allowed_tools.tools must contain at least 1 item",
                    ));
                }
                Ok(())
            }
            SpecificToolChoice::ApplyPatch
            | SpecificToolChoice::Shell
            | SpecificToolChoice::ProgrammaticToolCalling
            | SpecificToolChoice::FileSearch
            | SpecificToolChoice::WebSearchPreview
            | SpecificToolChoice::WebSearchPreview20250311
            | SpecificToolChoice::Computer
            | SpecificToolChoice::ComputerUsePreview
            | SpecificToolChoice::ComputerUse
            | SpecificToolChoice::ImageGeneration
            | SpecificToolChoice::CodeInterpreter => Ok(()),
            SpecificToolChoice::Unknown => Err(E::custom(
                "cannot serialize unknown OpenAI Responses tool_choice",
            )),
        },
    }
}

// 在校验原生 input 的同一趟遍历中记录推理与追加工具，供统一入口选择顶层字段。
pub(super) fn validate_input<E: SerializeError>(
    input: Option<&ResponseInput>,
) -> Result<ResponsesContextScan, E> {
    let mut scan = ResponsesContextScan {
        has_reasoning: false,
        has_input_tools: false,
        system_range: None,
    };
    let Some(ResponseInput::Items(items)) = input else {
        return Ok(scan);
    };
    let last_idx = items.len().saturating_sub(1);
    for (idx, item) in items.iter().enumerate() {
        validate_input_item(item, idx == last_idx, &mut scan)?;
    }
    Ok(scan)
}

pub(super) fn validate_patch_operation<E: SerializeError>(
    op: &ApplyPatchOperation,
) -> Result<(), E> {
    let path = match op {
        ApplyPatchOperation::CreateFile { path, .. }
        | ApplyPatchOperation::DeleteFile { path }
        | ApplyPatchOperation::UpdateFile { path, .. } => path.as_str(),
        ApplyPatchOperation::Unknown => {
            return Err(E::custom(
                "cannot serialize unknown OpenAI Responses apply_patch operation",
            ));
        }
    };
    require_non_empty(path, "apply_patch operation path")
}

fn validate_computer_action<E: SerializeError>(action: &ComputerAction) -> Result<(), E> {
    match action {
        ComputerAction::Unknown => Err(E::custom(
            "cannot serialize unknown OpenAI Responses computer action",
        )),
        ComputerAction::Click { .. }
        | ComputerAction::DoubleClick { .. }
        | ComputerAction::Drag { .. }
        | ComputerAction::Keypress { .. }
        | ComputerAction::Move { .. }
        | ComputerAction::Screenshot
        | ComputerAction::Scroll { .. }
        | ComputerAction::Type { .. }
        | ComputerAction::Wait => Ok(()),
    }
}

fn validate_input_item<E: SerializeError>(
    item: &InputItem,
    is_last: bool,
    scan: &mut ResponsesContextScan,
) -> Result<(), E> {
    match item {
        InputItem::EasyInputMessage(msg) => match &msg.content {
            EasyInputMessageContent::Text(_) => {
                // 纯文本消息允许任意字符串。
            }
            EasyInputMessageContent::Parts(parts) => validate_response_input_content(parts)?,
        },
        InputItem::Message(msg) => validate_response_input_content(&msg.content)?,
        InputItem::OutputMessage(msg) => {
            for part in &msg.content {
                match part {
                    ResponseOutputMessageContent::OutputText { annotations, .. } => {
                        if annotations.iter().any(is_unknown_annotation) {
                            return Err(E::custom(
                                "cannot serialize unknown OpenAI Responses output_text annotation",
                            ));
                        }
                    }
                    ResponseOutputMessageContent::Refusal { .. } => {
                        // refusal 块由字段类型保证结构完整。
                    }
                    ResponseOutputMessageContent::Unknown => {
                        return Err(E::custom(
                            "cannot serialize unknown OpenAI Responses output message content part",
                        ));
                    }
                }
            }
        }
        InputItem::FileSearchCall(fs) => match fs.results.as_deref() {
            Some(results) => validate_file_search_results(results)?,
            None => {
                // 未回放检索结果数组。
            }
        },
        InputItem::ComputerCall(cc) => {
            match cc.action.as_ref() {
                Some(action) => validate_computer_action(action)?,
                None => {
                    // 未携带单项 `action`。
                }
            }
            match cc.actions.as_deref() {
                Some(actions) => {
                    for action in actions {
                        validate_computer_action(action)?;
                    }
                }
                None => {
                    // 未携带批量 `actions`。
                }
            }
        }
        InputItem::WebSearchCall(ws) => {
            match ws.action.as_ref() {
                Some(WebSearchAction::Unknown) => {
                    return Err(E::custom(
                        "cannot serialize unknown OpenAI Responses web_search_call action",
                    ));
                }
                Some(
                    WebSearchAction::Search { .. }
                    | WebSearchAction::OpenPage { .. }
                    | WebSearchAction::FindInPage { .. },
                )
                | None => {
                    // 合法检索动作或未指定动作。
                }
            }
            match ws.results.as_deref() {
                Some(results) => validate_web_search_results(results)?,
                None => {
                    // 未回放网页检索结果。
                }
            }
        }
        InputItem::FunctionCall(fc) => {
            require_non_empty(&fc.call_id, "function_call.call_id")?;
            require_non_empty(&fc.name, "function_call.name")?;
            validate_item_caller(fc.caller.as_ref())?;
        }
        InputItem::FunctionCallOutput(fco) => {
            validate_tool_call_output(&fco.output)?;
            validate_item_caller(fco.caller.as_ref())?;
        }
        InputItem::ToolSearchOutput(tso) => {
            scan.has_input_tools |= !tso.tools.is_empty();
            for tool in &tso.tools {
                validate_tool(tool)?;
            }
        }
        InputItem::AdditionalTools(at) => {
            if at.role != AdditionalToolsInputRole::Developer {
                return Err(E::custom(
                    "OpenAI Responses input additional_tools.role must be \"developer\"",
                ));
            }
            scan.has_input_tools |= !at.tools.is_empty();
            for tool in &at.tools {
                validate_tool(tool)?;
            }
        }
        InputItem::ConfigurationUpdate(cfg) => match cfg.text.as_ref().map(|t| &t.format) {
            Some(ConfigurationUpdateTextFormat::JsonSchema {
                name,
                schema,
                strict,
                ..
            }) => {
                let _ = SchemaName::try_new(name).map_err(|err| {
                    E::custom(format!(
                        "OpenAI Responses configuration_update text.format.name invalid: {err}"
                    ))
                })?;
                if *strict == Some(true) {
                    validate_map_strict_schema(schema, SchemaDialect::OpenAiStrict)
                        .map_err(E::custom)?;
                }
            }
            Some(ConfigurationUpdateTextFormat::Unknown) => {
                return Err(E::custom(
                    "cannot serialize unknown OpenAI Responses configuration_update text.format",
                ));
            }
            Some(ConfigurationUpdateTextFormat::Text) | None => {
                // 纯文本格式或未更新文本格式。
            }
        },
        InputItem::CodeInterpreterCall(ci) => {
            require_non_empty(&ci.container_id, "code_interpreter_call.container_id")?;
            match ci.outputs.as_deref() {
                Some(outputs) => validate_code_interpreter_outputs(outputs)?,
                None => {
                    // 未回放代码执行输出。
                }
            }
        }
        InputItem::ShellCall(sc) => {
            validate_item_caller(sc.caller.as_ref())?;
            match sc.environment.as_ref() {
                Some(InputShellEnvironment::Local { skills })
                    if skills
                        .as_deref()
                        .is_some_and(|s| s.len() > MAX_SHELL_SKILLS) =>
                {
                    return Err(E::custom(format!(
                        "OpenAI Responses shell_call local skills supports at most {MAX_SHELL_SKILLS} items"
                    )));
                }
                Some(InputShellEnvironment::ContainerReference { container_id }) => {
                    require_non_empty(container_id, "shell_call.environment.container_id")?;
                }
                Some(InputShellEnvironment::Unknown) => {
                    return Err(E::custom(
                        "cannot serialize unknown OpenAI Responses shell_call environment",
                    ));
                }
                Some(InputShellEnvironment::Local { .. }) | None => {
                    // 合法环境配置或未显式指定。
                }
            }
        }
        InputItem::ShellCallOutput(sco) => {
            validate_item_caller(sco.caller.as_ref())?;
            for chunk in &sco.output {
                validate_shell_outcome(&chunk.outcome)?;
            }
        }
        InputItem::ApplyPatchCall(ap) => {
            validate_item_caller(ap.caller.as_ref())?;
            validate_patch_operation(&ap.operation)?;
        }
        InputItem::ApplyPatchCallOutput(apo) => {
            validate_item_caller(apo.caller.as_ref())?;
        }
        InputItem::McpCall(mc) => match mc.error.as_ref() {
            Some(err) => validate_mcp_tool_call_error(err)?,
            None => {
                // 未携带 MCP 调用错误。
            }
        },
        InputItem::CustomToolCall(ctc) => {
            validate_item_caller(ctc.caller.as_ref())?;
        }
        InputItem::CustomToolCallOutput(ctco) => {
            validate_tool_call_output(&ctco.output)?;
            validate_item_caller(ctco.caller.as_ref())?;
        }
        InputItem::ItemReference(iref) => {
            require_non_empty(&iref.id, "item_reference.id")?;
        }
        InputItem::CompactionTrigger(_) if !is_last => {
            return Err(E::custom(
                "OpenAI Responses compaction_trigger must be the final input item",
            ));
        }
        InputItem::Unknown => {
            return Err(E::custom(
                "cannot serialize unknown OpenAI Responses input item",
            ));
        }
        InputItem::Reasoning(_) => scan.has_reasoning = true,
        InputItem::ComputerCallOutput(_)
        | InputItem::ToolSearchCall(_)
        | InputItem::Compaction(_)
        | InputItem::ImageGenerationCall(_)
        | InputItem::McpListTools(_)
        | InputItem::McpApprovalRequest(_)
        | InputItem::McpApprovalResponse(_)
        | InputItem::CompactionTrigger(_)
        | InputItem::Program(_)
        | InputItem::ProgramOutput(_) => {
            // 其余输入条目无额外跨字段约束。
        }
    }
    Ok(())
}

struct SharedRequestFields<'a> {
    background: Option<bool>,
    background_options: Option<&'a BackgroundOptions>,
    context_management: Option<&'a [ContextManagementEntry]>,
    conversation: Option<&'a ConversationParam>,
    metadata: Option<&'a BTreeMap<String, String>>,
    moderation_model: Option<&'a str>,
    previous_response_id: Option<&'a str>,
    prompt: Option<&'a ResponsePrompt>,
    prompt_cache_options: Option<&'a RequestPromptCacheOptions>,
    safety_identifier: Option<&'a str>,
    storage_routing: Option<&'a StorageRouting>,
    stream: Option<bool>,
    is_http: bool,
    service_tier: Option<&'a str>,
    tool_choice: Option<&'a ToolChoice>,
    tools: Option<&'a [Tool]>,
    top_logprobs: Option<u8>,
}

fn validate_shared_request_fields<E: SerializeError>(
    fields: &SharedRequestFields<'_>,
) -> Result<(), E> {
    validate_non_empty_opt(fields.previous_response_id, "previous_response_id")?;
    match fields.conversation {
        Some(conv) => validate_conversation_param(conv)?,
        None => {
            // 未绑定持久会话容器。
        }
    }
    match fields.prompt {
        Some(prompt) => require_non_empty(&prompt.id, "prompt.id")?,
        None => {
            // 未引用服务端提示模板。
        }
    }
    validate_non_empty_opt(
        fields
            .prompt_cache_options
            .and_then(|opts| opts.comparison_response_id.as_deref()),
        "prompt_cache_options.comparison_response_id",
    )?;
    if fields.is_http {
        match fields
            .background_options
            .and_then(|bg_opts| bg_opts.completion_window.as_ref())
        {
            Some(BackgroundCompletionWindow::Hours2 | BackgroundCompletionWindow::Hours8) => {
                let standard_tier = match fields.service_tier {
                    None | Some("auto" | "default") => true,
                    Some(_) => false,
                };
                if fields.background != Some(true) || fields.stream == Some(true) || !standard_tier
                {
                    return Err(E::custom(
                        "OpenAI Responses background_options completion_window 2h/8h requires background=true, standard/auto service_tier, and stream!=true",
                    ));
                }
            }
            Some(BackgroundCompletionWindow::Soonest | BackgroundCompletionWindow::Unknown(_))
            | None => {
                // 非 2h/8h 异步延迟窗口（含向前兼容扩展值）无需附加组合约束。
            }
        }
    }
    match fields.context_management {
        Some(entries) => {
            if entries.is_empty() {
                return Err(E::custom(
                    "OpenAI Responses context_management must contain at least 1 item",
                ));
            }
            for entry in entries {
                match entry.compact_threshold {
                    Some(threshold) if threshold < MIN_COMPACT_THRESHOLD => {
                        return Err(E::custom(format!(
                            "OpenAI Responses context_management.compact_threshold ({threshold}) must be >= {MIN_COMPACT_THRESHOLD}"
                        )));
                    }
                    Some(_) | None => {
                        // 压缩阈值满足下限或未设置。
                    }
                }
            }
        }
        None => {
            // 未配置 context_management。
        }
    }
    match fields.metadata {
        Some(meta) => validate_metadata(meta)?,
        None => {
            // 未配置 metadata。
        }
    }
    match fields.moderation_model {
        Some(model) => require_non_empty(model, "moderation.model")?,
        None => {
            // 未配置 moderation。
        }
    }
    match fields.safety_identifier {
        Some(sid) if sid.chars().count() > MAX_SAFETY_IDENTIFIER_LEN => {
            return Err(E::custom(format!(
                "OpenAI Responses safety_identifier exceeds {MAX_SAFETY_IDENTIFIER_LEN} characters"
            )));
        }
        Some(_) | None => {
            // `safety_identifier` 长度合法或未设置。
        }
    }
    match fields
        .storage_routing
        .and_then(|r| r.routing_key.as_deref())
    {
        Some(key) => {
            let len = key.chars().count();
            if !(MIN_STORAGE_ROUTING_KEY_LEN..=MAX_STORAGE_ROUTING_KEY_LEN).contains(&len) {
                return Err(E::custom(format!(
                    "OpenAI Responses storage_routing.routing_key length must be {MIN_STORAGE_ROUTING_KEY_LEN}..={MAX_STORAGE_ROUTING_KEY_LEN}"
                )));
            }
        }
        None => {
            // 未配置 storage_routing.routing_key。
        }
    }
    match fields.tool_choice {
        Some(tc) => validate_tool_choice(tc)?,
        None => {
            // 未显式配置 tool_choice。
        }
    }
    match fields.tools {
        Some(list) => {
            for tool in list {
                validate_tool(tool)?;
            }
        }
        None => {
            // 未声明工具列表。
        }
    }
    match fields.top_logprobs {
        Some(n) if n > MAX_TOP_LOGPROBS => Err(E::custom(format!(
            "OpenAI Responses top_logprobs ({n}) must be <= {MAX_TOP_LOGPROBS}"
        ))),
        Some(_) | None => Ok(()),
    }
}

pub(super) fn validate_responses_options<E: SerializeError>(
    opts: &ResponsesRequestOptions,
    is_http: bool,
    stream: Option<bool>,
    service_tier: Option<&str>,
) -> Result<(), E> {
    validate_shared_request_fields(&SharedRequestFields {
        background: opts.background,
        background_options: opts.background_options.as_ref(),
        context_management: opts.context_management.as_deref(),
        conversation: opts.conversation.as_ref(),
        metadata: opts.metadata.as_ref(),
        moderation_model: opts.moderation.as_ref().map(|m| m.model.as_str()),
        previous_response_id: opts.previous_response_id.as_deref(),
        prompt: opts.prompt.as_ref(),
        prompt_cache_options: opts.prompt_cache_options.as_ref(),
        safety_identifier: opts.safety_identifier.as_deref(),
        storage_routing: opts.storage_routing.as_ref(),
        stream,
        is_http,
        service_tier,
        tool_choice: opts.tool_choice.as_ref(),
        tools: opts.tools.as_deref(),
        top_logprobs: opts.top_logprobs,
    })
}

pub(super) fn validate_create_request<E: SerializeError>(
    req: &CreateResponseRequest,
) -> Result<(), E> {
    validate_prompt_cache_key(req.prompt_cache_key.as_deref())?;
    validate_non_empty_opt(req.model.as_deref(), "model")?;
    if req.previous_response_id.is_some() && req.conversation.is_some() {
        return Err(E::custom(
            "OpenAI Responses previous_response_id cannot be used in conjunction with conversation",
        ));
    }
    let input = validate_input::<E>(req.input.as_ref())?;
    if req.tools.is_some()
        && !input.has_input_tools
        && req.previous_response_id.is_none()
        && req.conversation.is_none()
        && req.prompt.is_none()
    {
        super::validate_function_choice::<E>(
            None,
            req.tool_choice.as_ref(),
            None,
            req.tools.as_deref(),
        )?;
    }
    match req.max_output_tokens {
        Some(max_out) => validate_max_output_tokens(max_out)?,
        None => {
            // 省略 max_output_tokens。
        }
    }
    match req.temperature {
        Some(temp) if !temp.is_finite() || !(MIN_TEMPERATURE..=MAX_TEMPERATURE).contains(&temp) => {
            return Err(E::custom(format!(
                "OpenAI Responses temperature must be finite and within {MIN_TEMPERATURE}..={MAX_TEMPERATURE}"
            )));
        }
        Some(_) | None => {
            // `temperature` 在合法范围内或未设置。
        }
    }
    match req.top_p {
        Some(top_p) if !top_p.is_finite() || !(MIN_TOP_P..=MAX_TOP_P).contains(&top_p) => {
            return Err(E::custom(format!(
                "OpenAI Responses top_p must be finite and within {MIN_TOP_P}..={MAX_TOP_P}"
            )));
        }
        Some(_) | None => {
            // `top_p` 在合法范围内或未设置。
        }
    }
    match req.text.as_ref().and_then(|t| t.format.as_ref()) {
        Some(ResponseTextFormat::JsonSchema {
            name,
            schema,
            strict,
            ..
        }) => {
            let _ = SchemaName::try_new(name).map_err(|err| {
                E::custom(format!("OpenAI Responses text.format.name invalid: {err}"))
            })?;
            if *strict == Some(true) {
                validate_map_strict_schema(schema, SchemaDialect::OpenAiStrict)
                    .map_err(E::custom)?;
            }
        }
        Some(ResponseTextFormat::Unknown) => {
            return Err(E::custom(
                "cannot serialize unknown OpenAI Responses text.format",
            ));
        }
        Some(ResponseTextFormat::Text | ResponseTextFormat::JsonObject) | None => {
            // 非 JSON Schema 输出格式或未指定。
        }
    }
    validate_shared_request_fields(&SharedRequestFields {
        background: req.background,
        background_options: req.background_options.as_ref(),
        context_management: req.context_management.as_deref(),
        conversation: req.conversation.as_ref(),
        metadata: req.metadata.as_ref(),
        moderation_model: req.moderation.as_ref().map(|m| m.model.as_str()),
        previous_response_id: req.previous_response_id.as_deref(),
        prompt: req.prompt.as_ref(),
        prompt_cache_options: req.prompt_cache_options.as_ref(),
        safety_identifier: req.safety_identifier.as_deref(),
        storage_routing: req.storage_routing.as_ref(),
        stream: req.stream,
        is_http: true,
        service_tier: req.service_tier.as_ref().map(|tier| tier.as_str()),
        tool_choice: req.tool_choice.as_ref(),
        tools: req.tools.as_deref(),
        top_logprobs: req.top_logprobs,
    })
}
