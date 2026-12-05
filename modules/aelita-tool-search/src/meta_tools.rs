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

pub const TOOL_SEARCH_MAX_RESULT_CHARS: usize = 100_000;
pub const MAX_FALLBACK_NAMESPACES: usize = 20;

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

fn make_meta_name(raw: &'static str) -> Result<ToolName, ToolRegistryError> {
    ToolName::try_new(Arc::<str>::from(raw)).map_err(|e| ToolRegistryError::InvalidToolName {
        raw: raw.to_owned(),
        detail: e.to_string(),
    })
}
fn push_json_field(out: &mut String, prefix: &str, val: &str) {
    out.push_str(prefix);
    push_json_escaped_str(out, val);
}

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
    let (mut matched, mut out) = (SmallVec::new(), String::with_capacity(512));
    push_json_field(&mut out, "{\"query\":", query);
    let _w = write!(out, ",\"total_deferred_tools\":{total_deferred_tools}");
    for (flag, field) in [
        (diagnostics.relaxed_required, ",\"relaxed_required\":true"),
        (diagnostics.fuzzy_fallback, ",\"fuzzy_fallback\":true"),
        (
            diagnostics.used_dense_semantic,
            ",\"used_dense_semantic\":true",
        ),
    ] {
        if flag {
            out.push_str(field);
        }
    }
    if let Some(err) = embedding_fallback_error {
        push_json_field(&mut out, ",\"embedding_fallback_error\":", err);
    }
    out.push_str(",\"matches\":[");

    let (mut used, mut omitted, mut first) = (0usize, 0usize, true);
    for hit in hits {
        let idx = hit.tool_index as usize;
        let Some(tool) = registry.entries.get(idx) else {
            continue;
        };
        let raw_schema = registry
            .raw_schema_at(idx)
            .unwrap_or_else(|| tool.raw_schema_json());
        if !first && used.saturating_add(raw_schema.len()) > max_schema_bytes {
            omitted += 1;
            continue;
        }
        used = used.saturating_add(raw_schema.len());
        if !first {
            out.push(',');
        }
        first = false;
        let desc = tool.descriptor();
        matched.push(desc.name.clone());
        push_json_field(&mut out, "{\"name\":", desc.name.as_str());
        if let Some(ns) = desc.namespace.as_deref() {
            push_json_field(&mut out, ",\"namespace\":", ns);
        }
        push_json_field(&mut out, ",\"description\":", desc.description.as_ref());
        out.push_str(",\"parameters\":");
        out.push_str(raw_schema);
        out.push('}');
    }
    out.push(']');
    if omitted > 0 {
        let _w = write!(out, ",\"omitted_due_to_budget\":{omitted}");
    }
    if matched.is_empty() && !registry.namespace_groups.is_empty() {
        let mut ns_list: Vec<(&str, usize)> = registry
            .namespace_groups
            .iter()
            .map(|(ns, l)| (ns.as_ref(), l.len()))
            .collect();
        ns_list.sort_unstable_by(|a, b| a.0.cmp(b.0));
        out.push_str(",\"available_namespaces\":[");
        for (i, (ns, count)) in ns_list.iter().take(MAX_FALLBACK_NAMESPACES).enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_field(&mut out, "{\"name\":", ns);
            let _w = write!(out, ",\"tool_count\":{count}}}");
        }
        out.push(']');
        if ns_list.len() > MAX_FALLBACK_NAMESPACES {
            let _w = write!(out, ",\"total_namespaces\":{}", ns_list.len());
        }
    }
    out.push('}');
    (out, matched)
}

fn push_json_escaped_str(out: &mut String, s: &str) {
    out.push('"');
    let mut start = 0usize;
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
        if let Some(plain) = s.get(start..idx) {
            out.push_str(plain);
        }
        match esc {
            Some(seq) => out.push_str(seq),
            None => {
                let _w = write!(out, "\\u{:04x}", ch as u32);
            }
        }
        start = idx + ch.len_utf8();
    }
    if let Some(tail) = s.get(start..) {
        out.push_str(tail);
    }
    out.push('"');
}
#[derive(Debug)]
pub struct ToolSearchTool {
    name: ToolName,
}
impl ToolSearchTool {
    pub fn try_new() -> Result<Self, ToolRegistryError> {
        Ok(Self {
            name: make_meta_name(TOOL_SEARCH_NAME)?,
        })
    }
}
impl TypedTool for ToolSearchTool {
    type Input = ToolSearchQuery;
    fn descriptor(&self) -> ToolDescriptor {
        let mut d = ToolDescriptor::core(
            self.name.clone(),
            "Search available deferred tools by keyword, 'mcp__<prefix>', or 'select:<name1>,<name2>' to obtain their exact parameter schemas before calling.",
            ToolKind::MetaSearch,
        );
        d.max_result_chars = Some(TOOL_SEARCH_MAX_RESULT_CHARS);
        d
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
            let (mut query_vec, mut embed_err) = (None, None);
            if svc.index.has_dense_embeddings()
                && let Some(provider) = svc.embedding_provider.as_ref()
            {
                match provider.embed_texts(&[input.query.as_str()]).await {
                    Ok(mut vecs) => match vecs.pop() {
                        Some(v) => query_vec = Some(v),
                        None => {
                            embed_err =
                                Some("embedding provider returned empty vector batch".to_owned())
                        }
                    },
                    Err(err) => embed_err = Some(err.to_string()),
                }
            }
            let (mut scratch, mut hits) = (
                ToolSearchScratch::with_capacity(svc.registry.len()),
                SmallVec::new(),
            );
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
                embed_err.as_deref(),
            );
            let mut output = ToolOutput::ok_text(json_text);
            output.discovered_tools = matched_names;
            Ok(output)
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct UseToolInput {
    pub name: String,
    pub arguments: Option<Value>,
}
#[derive(Debug)]
pub struct UseTool {
    name: ToolName,
}
impl UseTool {
    pub fn try_new() -> Result<Self, ToolRegistryError> {
        Ok(Self {
            name: make_meta_name(USE_TOOL_NAME)?,
        })
    }
}
fn validate_target_name(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target tool name must not be empty".to_owned());
    }
    if trimmed == USE_TOOL_NAME || trimmed == TOOL_SEARCH_NAME {
        return Err(format!(
            "cannot invoke meta tool '{trimmed}' recursively through {USE_TOOL_NAME}"
        ));
    }
    Ok(trimmed)
}
pub fn resolve_use_tool_target(
    registry: &ToolRegistry,
    raw_target_name: &str,
) -> Result<Arc<dyn DynTool>, String> {
    let target_name = validate_target_name(raw_target_name)?;
    let Some(target) = registry
        .find_by_str(target_name)
        .filter(|t| !t.descriptor().exposure.is_hidden())
        .map(Arc::clone)
    else {
        return Err(format!(
            "Unknown deferred tool '{target_name}'. Use {TOOL_SEARCH_NAME} to inspect available tools."
        ));
    };
    let desc = target.descriptor();
    if desc.source == ToolSource::Core && desc.exposure == ToolExposure::Direct {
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
        let _valid = validate_target_name(&input.name).map_err(ToolValidationError::semantic)?;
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
            let mut tool_input = ToolInput::new(match input.arguments {
                Some(v) => v,
                None => Value::Object(Map::new()),
            });
            let err = match Arc::clone(&target).prepare(None, &tool_input, &ctx.services) {
                Ok(p) => return p.inner.execute(ctx).await,
                Err(first) => {
                    if coerce_arguments_by_schema(&mut tool_input.0, target.schema_value()) {
                        match Arc::clone(&target).prepare(None, &tool_input, &ctx.services) {
                            Ok(p) => return p.inner.execute(ctx).await,
                            Err(second) => second,
                        }
                    } else {
                        first
                    }
                }
            };
            Ok(ToolOutput::error_text(format_validation_error_with_hint(
                target.as_ref(),
                &err.to_string(),
                TOOL_SEARCH_NAME,
            )))
        })
    }
}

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
