//! `OpenAI` Responses 请求载荷与工具/输入条目约束校验（依据 `crate_responses.md`）。

use std::collections::BTreeMap;

use aelita_protocol::openai::responses::input::{
    AdditionalToolsInputRole, ConfigurationUpdateTextFormat, InputItem, InputShellEnvironment,
};
use aelita_protocol::openai::responses::items::{
    ApplyPatchOperation, FileSearchAttributeValue, FileSearchResult,
};
use aelita_protocol::openai::responses::request::{
    BackgroundCompletionWindow, BackgroundOptions, ContextManagementEntry, CreateResponseRequest,
    MAX_CONTAINER_FILE_IDS, MAX_METADATA_ENTRIES, MAX_METADATA_KEY_LEN, MAX_METADATA_VALUE_LEN,
    MAX_SAFETY_IDENTIFIER_LEN, MAX_SHELL_SKILLS, MAX_STORAGE_ROUTING_KEY_LEN, MAX_TEMPERATURE,
    MAX_TOP_LOGPROBS, MAX_TOP_P, MIN_COMPACT_THRESHOLD, MIN_MAX_OUTPUT_TOKENS,
    MIN_STORAGE_ROUTING_KEY_LEN, MIN_TEMPERATURE, MIN_TOP_P, ResponseInput,
    ResponsesRequestOptions, StorageRouting, StreamOptions,
};
use aelita_protocol::openai::responses::tools::{
    CodeInterpreterContainer, ContainerNetworkPolicy, ContainerSkill, CustomToolInputFormat,
    NamespaceTool, ShellToolEnvironment, Tool, ToolCallerKind,
};
use aelita_protocol::openai::responses::types::{
    ResponseTextFormat, SpecificToolChoice, ToolChoice,
};
use serde::ser::Error as SerializeError;

const MAX_FILE_SEARCH_ATTRIBUTE_STR_LEN: usize = 512;
const TUNNEL_ID_SUFFIX_LEN: usize = 32;

pub(super) fn validate_max_output_tokens<E: SerializeError>(value: u32) -> Result<(), E> {
    if value < MIN_MAX_OUTPUT_TOKENS {
        return Err(E::custom(format!(
            "OpenAI Responses max_output_tokens ({value}) must be >= {MIN_MAX_OUTPUT_TOKENS}"
        )));
    }
    Ok(())
}

pub(super) fn validate_allowed_callers<E: SerializeError>(
    callers: &[ToolCallerKind],
) -> Result<(), E> {
    if callers.is_empty() {
        return Err(E::custom(
            "OpenAI Responses allowed_callers must contain at least 1 item",
        ));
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
    if let FileSearchAttributeValue::String(text) = value
        && text.chars().count() > MAX_FILE_SEARCH_ATTRIBUTE_STR_LEN
    {
        return Err(E::custom(format!(
            "OpenAI Responses file_search attribute string exceeds {MAX_FILE_SEARCH_ATTRIBUTE_STR_LEN} characters"
        )));
    }
    Ok(())
}

fn validate_file_search_results<E: SerializeError>(results: &[FileSearchResult]) -> Result<(), E> {
    for result in results {
        if let Some(attributes) = result.attributes.as_ref() {
            for value in attributes.values() {
                validate_file_search_attribute_value(value)?;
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
            if let Some(secrets) = domain_secrets.as_deref() {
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
    if matches!(format, CustomToolInputFormat::Unknown) {
        return Err(E::custom(
            "cannot serialize unknown OpenAI Responses custom tool format",
        ));
    }
    Ok(())
}

pub(super) fn validate_tool<E: SerializeError>(tool: &Tool) -> Result<(), E> {
    match tool {
        Tool::Function(func) => {
            if let Some(callers) = func.allowed_callers.as_deref() {
                validate_allowed_callers(callers)?;
            }
        }
        Tool::FileSearch(_)
        | Tool::Computer
        | Tool::ComputerUsePreview(_)
        | Tool::ProgrammaticToolCalling
        | Tool::WebSearchPreview(_)
        | Tool::WebSearchPreview20250311(_)
        | Tool::ToolSearch(_) => {}
        Tool::WebSearch(ws) | Tool::WebSearch20250826(ws) => {
            if let Some(img) = ws.image_settings.as_ref()
                && img.max_results == Some(0)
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
            if let Some(callers) = mcp.allowed_callers.as_deref() {
                validate_allowed_callers(callers)?;
            }
            if let Some(tunnel_id) = mcp.tunnel_id.as_deref()
                && !is_valid_tunnel_id(tunnel_id)
            {
                return Err(E::custom(
                    "OpenAI Responses mcp.tunnel_id must match ^tunnel_[a-z0-9]{32}$",
                ));
            }
        }
        Tool::CodeInterpreter(ci) => {
            if let Some(callers) = ci.allowed_callers.as_deref() {
                validate_allowed_callers(callers)?;
            }
            if let CodeInterpreterContainer::Auto(auto) = &ci.container {
                if let Some(ids) = auto.file_ids.as_deref() {
                    validate_container_file_ids(ids)?;
                }
                if let Some(policy) = auto.network_policy.as_ref() {
                    validate_network_policy(policy)?;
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
        }
        Tool::Shell(shell) => {
            if let Some(callers) = shell.allowed_callers.as_deref() {
                validate_allowed_callers(callers)?;
            }
            if let Some(env) = shell.environment.as_ref() {
                match env {
                    ShellToolEnvironment::ContainerAuto {
                        file_ids,
                        network_policy,
                        skills,
                        ..
                    } => {
                        if let Some(ids) = file_ids.as_deref() {
                            validate_container_file_ids(ids)?;
                        }
                        if let Some(policy) = network_policy.as_ref() {
                            validate_network_policy(policy)?;
                        }
                        if let Some(list) = skills.as_deref() {
                            if list.len() > MAX_SHELL_SKILLS {
                                return Err(E::custom(format!(
                                    "OpenAI Responses shell skills supports at most {MAX_SHELL_SKILLS} items"
                                )));
                            }
                            if list.iter().any(|s| matches!(s, ContainerSkill::Unknown)) {
                                return Err(E::custom(
                                    "cannot serialize unknown OpenAI Responses container skill",
                                ));
                            }
                        }
                    }
                    ShellToolEnvironment::Local { skills } => {
                        if skills.as_deref().is_some_and(|s| s.len() > MAX_SHELL_SKILLS) {
                            return Err(E::custom(format!(
                                "OpenAI Responses local shell skills supports at most {MAX_SHELL_SKILLS} items"
                            )));
                        }
                    }
                    ShellToolEnvironment::ContainerReference { .. } => {}
                    ShellToolEnvironment::Unknown => {
                        return Err(E::custom(
                            "cannot serialize unknown OpenAI Responses shell environment",
                        ));
                    }
                }
            }
        }
        Tool::Custom(custom) => {
            if let Some(callers) = custom.allowed_callers.as_deref() {
                validate_allowed_callers(callers)?;
            }
            if let Some(format) = custom.format.as_ref() {
                validate_custom_format(format)?;
            }
        }
        Tool::Namespace(ns) => {
            if ns.name.is_empty() {
                return Err(E::custom(
                    "OpenAI Responses namespace tool name must be non-empty",
                ));
            }
            if ns.tools.is_empty() {
                return Err(E::custom(
                    "OpenAI Responses namespace tool must contain at least 1 tool",
                ));
            }
            for inner in &ns.tools {
                match inner {
                    NamespaceTool::Function(func) => {
                        if let Some(callers) = func.allowed_callers.as_deref() {
                            validate_allowed_callers(callers)?;
                        }
                    }
                    NamespaceTool::Custom(custom) => {
                        if let Some(callers) = custom.allowed_callers.as_deref() {
                            validate_allowed_callers(callers)?;
                        }
                        if let Some(format) = custom.format.as_ref() {
                            validate_custom_format(format)?;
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
        Tool::ApplyPatch(ap) => {
            if let Some(callers) = ap.allowed_callers.as_deref() {
                validate_allowed_callers(callers)?;
            }
        }
        Tool::Unknown => {
            return Err(E::custom("cannot serialize unknown OpenAI Responses tool"));
        }
    }
    Ok(())
}

pub(super) fn validate_tool_choice<E: SerializeError>(choice: &ToolChoice) -> Result<(), E> {
    if matches!(choice, ToolChoice::Specific(SpecificToolChoice::Unknown)) {
        return Err(E::custom(
            "cannot serialize unknown OpenAI Responses tool_choice",
        ));
    }
    Ok(())
}

pub(super) fn validate_input<E: SerializeError>(input: &ResponseInput) -> Result<(), E> {
    let ResponseInput::Items(items) = input else {
        return Ok(());
    };
    for item in items {
        validate_input_item(item)?;
    }
    Ok(())
}

fn validate_patch_operation<E: SerializeError>(op: &ApplyPatchOperation) -> Result<(), E> {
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
    if path.is_empty() {
        return Err(E::custom(
            "OpenAI Responses apply_patch operation path must be non-empty",
        ));
    }
    Ok(())
}

fn validate_input_item<E: SerializeError>(item: &InputItem) -> Result<(), E> {
    match item {
        InputItem::FileSearchCall(fs) => {
            if let Some(results) = fs.results.as_deref() {
                validate_file_search_results(results)?;
            }
        }
        InputItem::ToolSearchOutput(tso) => {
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
            for tool in &at.tools {
                validate_tool(tool)?;
            }
        }
        InputItem::ConfigurationUpdate(cfg) => {
            if matches!(
                cfg.text.as_ref().map(|t| &t.format),
                Some(ConfigurationUpdateTextFormat::Unknown)
            ) {
                return Err(E::custom(
                    "cannot serialize unknown OpenAI Responses configuration_update text.format",
                ));
            }
        }
        InputItem::ShellCall(sc) => match sc.environment.as_ref() {
            Some(InputShellEnvironment::Local { skills })
                if skills.as_deref().is_some_and(|s| s.len() > MAX_SHELL_SKILLS) =>
            {
                return Err(E::custom(format!(
                    "OpenAI Responses shell_call local skills supports at most {MAX_SHELL_SKILLS} items"
                )));
            }
            Some(InputShellEnvironment::Unknown) => {
                return Err(E::custom(
                    "cannot serialize unknown OpenAI Responses shell_call environment",
                ));
            }
            _ => {}
        },
        InputItem::ApplyPatchCall(ap) => validate_patch_operation(&ap.operation)?,
        InputItem::Unknown => {
            return Err(E::custom(
                "cannot serialize unknown OpenAI Responses input item",
            ));
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_shared_request_fields<E: SerializeError>(
    background: Option<bool>,
    background_options: Option<&BackgroundOptions>,
    context_management: Option<&[ContextManagementEntry]>,
    metadata: Option<&BTreeMap<String, String>>,
    safety_identifier: Option<&str>,
    storage_routing: Option<&StorageRouting>,
    stream: Option<bool>,
    is_http: bool,
    stream_options: Option<&StreamOptions>,
    service_tier: Option<&str>,
    tool_choice: Option<&ToolChoice>,
    tools: Option<&[Tool]>,
    top_logprobs: Option<u8>,
) -> Result<(), E> {
    if let Some(bg_opts) = background_options
        && matches!(
            bg_opts.completion_window,
            Some(BackgroundCompletionWindow::Hours2 | BackgroundCompletionWindow::Hours8)
        )
    {
        let standard_tier = matches!(service_tier, None | Some("auto" | "default"));
        if background != Some(true) || stream == Some(true) || !standard_tier {
            return Err(E::custom(
                "OpenAI Responses background_options completion_window 2h/8h requires background=true, standard/auto service_tier, and stream!=true",
            ));
        }
    }
    if let Some(entries) = context_management {
        if entries.is_empty() {
            return Err(E::custom(
                "OpenAI Responses context_management must contain at least 1 item",
            ));
        }
        for entry in entries {
            if let Some(threshold) = entry.compact_threshold
                && threshold < MIN_COMPACT_THRESHOLD
            {
                return Err(E::custom(format!(
                    "OpenAI Responses context_management.compact_threshold ({threshold}) must be >= {MIN_COMPACT_THRESHOLD}"
                )));
            }
        }
    }
    if let Some(meta) = metadata {
        validate_metadata(meta)?;
    }
    if let Some(sid) = safety_identifier
        && sid.chars().count() > MAX_SAFETY_IDENTIFIER_LEN
    {
        return Err(E::custom(format!(
            "OpenAI Responses safety_identifier exceeds {MAX_SAFETY_IDENTIFIER_LEN} characters"
        )));
    }
    if let Some(key) = storage_routing.and_then(|r| r.routing_key.as_deref()) {
        let len = key.chars().count();
        if !(MIN_STORAGE_ROUTING_KEY_LEN..=MAX_STORAGE_ROUTING_KEY_LEN).contains(&len) {
            return Err(E::custom(format!(
                "OpenAI Responses storage_routing.routing_key length must be {MIN_STORAGE_ROUTING_KEY_LEN}..={MAX_STORAGE_ROUTING_KEY_LEN}"
            )));
        }
    }
    if is_http && stream_options.is_some() && stream != Some(true) {
        return Err(E::custom(
            "OpenAI Responses stream_options requires stream=true on HTTP requests",
        ));
    }
    if let Some(tc) = tool_choice {
        validate_tool_choice(tc)?;
    }
    if let Some(list) = tools {
        for tool in list {
            validate_tool(tool)?;
        }
    }
    if let Some(n) = top_logprobs
        && n > MAX_TOP_LOGPROBS
    {
        return Err(E::custom(format!(
            "OpenAI Responses top_logprobs ({n}) must be <= {MAX_TOP_LOGPROBS}"
        )));
    }
    Ok(())
}

pub(super) fn validate_responses_options<E: SerializeError>(
    opts: &ResponsesRequestOptions,
    is_http: bool,
    stream: Option<bool>,
    service_tier: Option<&str>,
) -> Result<(), E> {
    if let Some(input) = opts.input.as_ref() {
        validate_input(input)?;
    }
    validate_shared_request_fields(
        opts.background,
        opts.background_options.as_ref(),
        opts.context_management.as_deref(),
        opts.metadata.as_ref(),
        opts.safety_identifier.as_deref(),
        opts.storage_routing.as_ref(),
        stream,
        is_http,
        opts.stream_options.as_ref(),
        service_tier,
        opts.tool_choice.as_ref(),
        opts.tools.as_deref(),
        opts.top_logprobs,
    )
}

pub(super) fn validate_create_request<E: SerializeError>(
    req: &CreateResponseRequest,
) -> Result<(), E> {
    if let Some(input) = req.input.as_ref() {
        validate_input(input)?;
    }
    if let Some(max_out) = req.max_output_tokens {
        validate_max_output_tokens(max_out)?;
    }
    if let Some(temp) = req.temperature
        && (!temp.is_finite() || !(MIN_TEMPERATURE..=MAX_TEMPERATURE).contains(&temp))
    {
        return Err(E::custom(format!(
            "OpenAI Responses temperature must be finite and within {MIN_TEMPERATURE}..={MAX_TEMPERATURE}"
        )));
    }
    if let Some(top_p) = req.top_p
        && (!top_p.is_finite() || !(MIN_TOP_P..=MAX_TOP_P).contains(&top_p))
    {
        return Err(E::custom(format!(
            "OpenAI Responses top_p must be finite and within {MIN_TOP_P}..={MAX_TOP_P}"
        )));
    }
    if matches!(
        req.text.as_ref().and_then(|t| t.format.as_ref()),
        Some(ResponseTextFormat::Unknown)
    ) {
        return Err(E::custom(
            "cannot serialize unknown OpenAI Responses text.format",
        ));
    }
    validate_shared_request_fields(
        req.background,
        req.background_options.as_ref(),
        req.context_management.as_deref(),
        req.metadata.as_ref(),
        req.safety_identifier.as_deref(),
        req.storage_routing.as_ref(),
        req.stream,
        true,
        req.stream_options.as_ref(),
        req.service_tier.as_ref().map(|tier| tier.as_str()),
        req.tool_choice.as_ref(),
        req.tools.as_deref(),
        req.top_logprobs,
    )
}
