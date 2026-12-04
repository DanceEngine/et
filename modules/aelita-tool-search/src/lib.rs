//! Aelita 动态工具发现、零锁多通道混合语义检索（BM25F+词干+CJK+概念词簇+3-gram+可选稠密向量 RRF）、三模式自适应投影与元工具。

pub mod coercion;
pub mod delta;
pub mod index;
pub mod meta_tools;
pub mod projection;
pub mod query;
pub mod semantic;

pub use coercion::{MAX_COERCE_DEPTH, MAX_COERCE_NODES, coerce_arguments_by_schema};
pub use delta::{MAX_CATALOG_RENDER_BYTES, MAX_NAMESPACE_DESC_CHARS, build_deferred_catalog_delta};
pub use index::{
    ArenaBm25SearchIndex, FIELD_DESCRIPTION, FIELD_NAME_PART, FIELD_SCHEMA_PROP, FIELD_SEARCH_HINT,
    SearchDiagnostics, ToolSearchEngine, ToolSearchScratch,
};
pub use meta_tools::{
    MAX_FALLBACK_NAMESPACES, TOOL_SEARCH_MAX_RESULT_CHARS, ToolSearchService, ToolSearchTool,
    UseTool, UseToolInput, format_search_results_json, register_tool_search_meta_tools,
    resolve_use_tool_target,
};
pub use projection::{
    DEFAULT_MAX_SEARCH_SCHEMA_BYTES, ToolProjectionConfig, on_compacted_tools, project_turn_tools,
};
pub use query::{
    DEFAULT_MAX_RESULTS, HARD_MAX_RESULTS, MAX_QUERY_CHARS, MAX_QUERY_TERMS, MAX_SELECT_NAMES,
    ParsedQuery, TOOL_SEARCH_NAME, ToolSearchHit, ToolSearchQuery, USE_TOOL_NAME,
    bound_query_slice, parse_query, split_identifier_tokens,
};
pub use semantic::{
    DenseToolEmbeddings, EmbeddingError, ToolEmbeddingProvider, build_tool_embedding_text,
    is_cjk_char, is_stopword, lookup_concepts, split_multilingual_tokens, stem_english_ascii,
};
