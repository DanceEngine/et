//! 内置动态工具发现与调用元工具（`tool_search` 与 `use_tool`）。

use std::fmt::Write as _;
use std::sync::Arc;

use aelita_tools::{
    DynTool, ServiceMap, ToolCallContext, ToolDescriptor, ToolExecError, ToolExposure, ToolKind,
    ToolOutput, ToolRegistry, ToolRegistryBuilder, ToolRegistryError, ToolSource,
    ToolValidationError, TypedTool, format_validation_error_with_hint,
};
use aelita_types::basic_types::ToolInput;
use aelita_types::id::ToolName;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use smallvec::SmallVec;

use crate::coercion::coerce_arguments_by_schema;
use crate::index::{ArenaBm25SearchIndex, SearchDiagnostics, ToolSearchEngine, ToolSearchScratch};
use crate::projection::DEFAULT_MAX_SEARCH_SCHEMA_BYTES;
use crate::query::{TOOL_SEARCH_NAME, ToolSearchHit, ToolSearchQuery, USE_TOOL_NAME};
use crate::semantic::ToolEmbeddingProvider;

/// `tool_search` 单条返回字符上限（允许携带多条完整参数 Schema）。
pub const TOOL_SEARCH_MAX_RESULT_CHARS: usize = 100_000;
/// 零命中兜底返回的最大命名空间提示数量（防止超大目录刷屏）。
pub const MAX_FALLBACK_NAMESPACES: usize = 20;

/// 经 `ServiceMap` 透传给 `tool_search` 与 `use_tool` 的只读搜索服务快照（零锁）。
#[derive(Debug)]
pub struct ToolSearchService {
    pub registry: Arc<ToolRegistry>,
    pub index: Arc<ArenaBm25SearchIndex>,
    pub embedding_provider: Option<Arc<dyn ToolEmbeddingProvider>>,
    pub max_returned_schema_bytes: usize,
}

impl ToolSearchService {
    #[must_use]
    pub fn new(registry: Arc<ToolRegistry>, index: Arc<ArenaBm25SearchIndex>) -> Self {
        Self {
            registry,
            index,
            embedding_provider: None,
            max_returned_schema_bytes: DEFAULT_MAX_SEARCH_SCHEMA_BYTES,
        }
    }

    #[must_use]
    pub fn with_embedding_provider(mut self, provider: Arc<dyn ToolEmbeddingProvider>) -> Self {
        self.embedding_provider = Some(provider);
        self
    }
}

/// 将命中的延迟工具打包为紧凑 JSON（直接拼接预编码 `raw_schema_json` 与零临时分配 JSON 转义，附带诊断与零命中命名空间引导，对齐 G1/G8）。
#[must_use]
pub fn format_search_results_json(
    registry: &ToolRegistry,
    query: &str,
    hits: &[ToolSearchHit],
    max_schema_bytes: usize,
    total_deferred_tools: u32,
    diagnostics: SearchDiagnostics,
    embedding_fallback_error: Option<&str>,
) -> (String, SmallVec<[ToolName; 4]>) {
    let mut matched_names: SmallVec<[ToolName; 4]> = SmallVec::new();
    let mut out = String::with_capacity(512);
    out.push_str("{\"query\":");
    push_json_escaped_str(&mut out, query);
    let _w = write!(out, ",\"total_deferred_tools\":{total_deferred_tools}");
    if diagnostics.relaxed_required {
        out.push_str(",\"relaxed_required\":true");
    }
    if diagnostics.fuzzy_fallback {
        out.push_str(",\"fuzzy_fallback\":true");
    }
    if diagnostics.used_dense_semantic {
        out.push_str(",\"used_dense_semantic\":true");
    }
    if let Some(err_text) = embedding_fallback_error {
        out.push_str(",\"embedding_fallback_error\":");
        push_json_escaped_str(&mut out, err_text);
    }
    out.push_str(",\"matches\":[");

    let mut used_schema_bytes = 0usize;
    let mut omitted = 0usize;
    let mut first = true;

    for hit in hits {
        let idx = hit.tool_index as usize;
        let Some(tool) = registry.entries.get(idx) else {
            continue;
        };
        let raw_schema = registry
            .raw_schema_at(idx)
            .unwrap_or_else(|| tool.raw_schema_json());
        if !first && used_schema_bytes.saturating_add(raw_schema.len()) > max_schema_bytes {
            omitted += 1;
            continue;
        }
        used_schema_bytes = used_schema_bytes.saturating_add(raw_schema.len());

        if !first {
            out.push(',');
        }
        first = false;

        let desc = tool.descriptor();
        matched_names.push(desc.name.clone());

        out.push_str("{\"name\":");
        push_json_escaped_str(&mut out, desc.name.as_str());
        if let Some(ns) = desc.namespace.as_deref() {
            out.push_str(",\"namespace\":");
            push_json_escaped_str(&mut out, ns);
        }
        out.push_str(",\"description\":");
        push_json_escaped_str(&mut out, desc.description.as_ref());
        out.push_str(",\"parameters\":");
        out.push_str(raw_schema);
        out.push('}');
    }

    out.push(']');
    if omitted > 0 {
        let _w = write!(out, ",\"omitted_due_to_budget\":{omitted}");
    }
    // 零命中时附带可用命名空间摘要，消除“有工具但盲搜找不到”死胡同（G1 / G6 / G8）。
    if matched_names.is_empty() && !registry.namespace_groups.is_empty() {
        let mut namespaces: Vec<(&str, usize)> = registry
            .namespace_groups
            .iter()
            .map(|(ns, list)| (ns.as_ref(), list.len()))
            .collect();
        namespaces.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let total_ns = namespaces.len();
        out.push_str(",\"available_namespaces\":[");
        for (idx, (ns, count)) in namespaces.iter().take(MAX_FALLBACK_NAMESPACES).enumerate() {
            if idx > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            push_json_escaped_str(&mut out, ns);
            let _w = write!(out, ",\"tool_count\":{count}}}");
        }
        out.push(']');
        if total_ns > MAX_FALLBACK_NAMESPACES {
            let _w = write!(out, ",\"total_namespaces\":{total_ns}");
        }
    }
    out.push('}');
    (out, matched_names)
}

/// 零中间堆分配 RFC 8259 JSON 字符串转义写入器（不可失败）。
fn push_json_escaped_str(out: &mut String, s: &str) {
    out.push('"');
    let mut chunk_start = 0usize;
    for (idx, ch) in s.char_indices() {
        let esc = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{08}' => Some("\\b"),
            '\u{0C}' => Some("\\f"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            c if (c as u32) < 0x20 => None,
            _ => continue,
        };
        if let Some(plain) = s.get(chunk_start..idx) {
            out.push_str(plain);
        }
        if let Some(seq) = esc {
            out.push_str(seq);
        } else {
            let _w = write!(out, "\\u{:04x}", ch as u32);
        }
        chunk_start = idx + ch.len_utf8();
    }
    if let Some(tail) = s.get(chunk_start..) {
        out.push_str(tail);
    }
    out.push('"');
}

/// 内置延迟工具发现元工具 `tool_search`（并发安全只读）。
#[derive(Debug)]
pub struct ToolSearchTool {
    name: ToolName,
}

impl ToolSearchTool {
    pub fn try_new() -> Result<Self, ToolRegistryError> {
        let name = ToolName::try_new(Arc::<str>::from(TOOL_SEARCH_NAME)).map_err(|err| {
            ToolRegistryError::InvalidToolName {
                raw: TOOL_SEARCH_NAME.to_owned(),
                detail: err.to_string(),
            }
        })?;
        Ok(Self { name })
    }
}

impl TypedTool for ToolSearchTool {
    type Input = ToolSearchQuery;

    fn descriptor(&self) -> ToolDescriptor {
        let mut desc = ToolDescriptor::core(
            self.name.clone(),
            "Search available deferred tools by keyword, 'mcp__<prefix>', or 'select:<name1>,<name2>' to obtain their exact parameter schemas before calling.",
            ToolKind::MetaSearch,
        );
        desc.max_result_chars = Some(TOOL_SEARCH_MAX_RESULT_CHARS);
        desc
    }

    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        true
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        Box::pin(async move {
            let Some(svc) = ctx.services.find::<ToolSearchService>() else {
                return Err(ToolExecError::MissingService {
                    service: "ToolSearchService",
                });
            };

            let mut query_vec: Option<Vec<f32>> = None;
            let mut embed_fallback_err: Option<String> = None;
            if svc.index.has_dense_embeddings()
                && let Some(provider) = svc.embedding_provider.as_ref()
            {
                let batch = [input.query.as_str()];
                match provider.embed_texts(&batch).await {
                    Ok(mut vecs) => {
                        if let Some(v) = vecs.pop() {
                            query_vec = Some(v);
                        } else {
                            embed_fallback_err =
                                Some("embedding provider returned empty vector batch".to_owned());
                        }
                    }
                    Err(err) => {
                        embed_fallback_err = Some(err.to_string());
                    }
                }
            }

            let mut scratch = ToolSearchScratch::with_capacity(svc.registry.len());
            let mut hits: SmallVec<[ToolSearchHit; 8]> = SmallVec::new();
            let diag = svc.index.search_hybrid(
                &svc.registry,
                &input,
                query_vec.as_deref(),
                &mut scratch,
                &mut hits,
            );
            let (json_text, matched_names) = format_search_results_json(
                &svc.registry,
                &input.query,
                &hits,
                svc.max_returned_schema_bytes,
                svc.index.deferred_doc_count(),
                diag,
                embed_fallback_err.as_deref(),
            );
            let mut output = ToolOutput::ok_text(json_text);
            output.discovered_tools = matched_names;
            Ok(output)
        })
    }
}

/// `use_tool` 元工具输入（协议无关延迟工具调用路由）。
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct UseToolInput {
    /// 目标延迟工具完整名称（先经 `tool_search` 查得）。
    pub name: String,
    /// 符合目标工具 JSON Schema 的参数对象（无参数工具可省略）。
    pub arguments: Option<Value>,
}

/// 协议无关的延迟工具路由调用元工具 `use_tool`（内置自动类型 Coercion 与误用纠偏）。
#[derive(Debug)]
pub struct UseTool {
    name: ToolName,
}

impl UseTool {
    pub fn try_new() -> Result<Self, ToolRegistryError> {
        let name = ToolName::try_new(Arc::<str>::from(USE_TOOL_NAME)).map_err(|err| {
            ToolRegistryError::InvalidToolName {
                raw: USE_TOOL_NAME.to_owned(),
                detail: err.to_string(),
            }
        })?;
        Ok(Self { name })
    }
}

/// 校验并解析 `use_tool` 目标工具（`UseTool` 与执行器透明解包共用单一事实来源）。
pub fn resolve_use_tool_target(
    registry: &ToolRegistry,
    raw_target_name: &str,
) -> Result<Arc<dyn DynTool>, String> {
    let target_name = raw_target_name.trim();
    if target_name.is_empty() {
        return Err("target tool name must not be empty".to_owned());
    }
    if target_name == USE_TOOL_NAME || target_name == TOOL_SEARCH_NAME {
        return Err(format!(
            "cannot invoke meta tool '{target_name}' recursively through {USE_TOOL_NAME}"
        ));
    }
    let Some(target) = registry.find_by_str(target_name).map(Arc::clone) else {
        return Err(format!(
            "Unknown deferred tool '{target_name}'. Use {TOOL_SEARCH_NAME} to inspect available tools."
        ));
    };
    let target_desc = target.descriptor();
    if target_desc.source == ToolSource::Core && target_desc.exposure == ToolExposure::Direct {
        return Err(format!(
            "Tool '{target_name}' is a direct built-in tool; invoke '{target_name}' directly instead of wrapping it in {USE_TOOL_NAME}."
        ));
    }
    Ok(target)
}

impl TypedTool for UseTool {
    type Input = UseToolInput;

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::core(
            self.name.clone(),
            "Invoke a deferred tool discovered via tool_search by providing its exact name and JSON arguments object.",
            ToolKind::MetaInvoke,
        )
    }

    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        false
    }

    fn validate(
        &self,
        input: &Self::Input,
        _services: &ServiceMap,
    ) -> Result<(), ToolValidationError> {
        let trimmed = input.name.trim();
        if trimmed.is_empty() {
            return Err(ToolValidationError::semantic("target tool name must not be empty"));
        }
        if trimmed == USE_TOOL_NAME || trimmed == TOOL_SEARCH_NAME {
            return Err(ToolValidationError::semantic(format!(
                "cannot invoke meta tool '{trimmed}' recursively through {USE_TOOL_NAME}"
            )));
        }
        Ok(())
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        Box::pin(async move {
            let Some(svc) = ctx.services.find::<ToolSearchService>() else {
                return Err(ToolExecError::MissingService {
                    service: "ToolSearchService",
                });
            };
            let target = match resolve_use_tool_target(&svc.registry, &input.name) {
                Ok(t) => t,
                Err(msg) => return Ok(ToolOutput::error_text(msg)),
            };

            let args_value = match input.arguments {
                Some(v) => v,
                None => Value::Object(Map::new()),
            };
            let mut tool_input = ToolInput::new(args_value);
            let prepared = match Arc::clone(&target).prepare(None, &tool_input, &ctx.services) {
                Ok(p) => p,
                Err(first_err) => {
                    if coerce_arguments_by_schema(&mut tool_input.0, target.schema_value()) {
                        match Arc::clone(&target).prepare(None, &tool_input, &ctx.services) {
                            Ok(p) => p,
                            Err(second_err) => {
                                return Ok(ToolOutput::error_text(
                                    format_validation_error_with_hint(
                                        target.as_ref(),
                                        &second_err.to_string(),
                                        TOOL_SEARCH_NAME,
                                    ),
                                ));
                            }
                        }
                    } else {
                        return Ok(ToolOutput::error_text(
                            format_validation_error_with_hint(
                                target.as_ref(),
                                &first_err.to_string(),
                                TOOL_SEARCH_NAME,
                            ),
                        ));
                    }
                }
            };

            prepared.inner.execute(ctx).await
        })
    }
}

/// 便捷注册函数：向 [`ToolRegistryBuilder`] 注册 `tool_search` 与可选 `use_tool`。
pub fn register_tool_search_meta_tools(
    builder: &mut ToolRegistryBuilder,
    enable_use_tool: bool,
) -> Result<(), ToolRegistryError> {
    let _b = builder.register_core(ToolSearchTool::try_new()?)?;
    if enable_use_tool {
        let _b2 = builder.register_core(UseTool::try_new()?)?;
    }
    Ok(())
}
