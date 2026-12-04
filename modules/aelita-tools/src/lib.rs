//! Aelita 零拷贝 Trait 化工具定义、预编码注册表与 `AgentLoop` 运行时边界契约。

pub mod context;
pub mod descriptor;
pub mod error;
pub mod registry;
pub mod runtime;
pub mod schema;
pub mod tool;

pub use context::{ServiceMap, ToolCallContext, ToolOutput, ToolProgressSink};
pub use descriptor::{BackgroundingPolicy, ToolDescriptor, ToolExposure, ToolKind, ToolSource};
pub use error::{
    SchemaBuildError, SpillError, ToolExecError, ToolRegistryError, ToolValidationError,
};
pub use registry::{
    NamespaceFingerprint, ProjectedSlotSource, ProjectedToolDefs, ProjectedToolSlot,
    ToolFilterPolicy, ToolRegistry, ToolRegistryBuilder, fnv1a_hash_bytes, fnv1a_hash_str,
};
pub use runtime::{
    ContentReplacementState, DeferredToolOutcome, DepartedToolSchema, DiscardStreamFuture,
    MAX_DEPARTED_SCHEMAS, NativeDeferredCapability, NextOutcomeFuture, OutputSpillStore,
    PlanCacheKey, ToolBatchOutcome, ToolModelProfile, ToolResultStatus, ToolRuntime,
    ToolSessionState, TurnBatchTail, TurnExecContext, TurnToolExecutor, TurnToolExecutorExt,
    TurnToolPlan,
};
pub use schema::{
    DEFAULT_MAX_SCHEMA_BYTES, EXTERNAL_MAX_SCHEMA_BYTES, MAX_COMPACT_SCHEMA_DEPTH,
    MAX_INLINE_SCHEMA_ERROR_BYTES, PreparedSchema, SchemaPrepareConfig, build_typed_schema,
    compile_schema_validator, prepare_raw_schema, sanitize_json_schema,
};
pub use tool::{
    DynTool, JsonSchemaDynTool, PreparedExecution, PreparedToolCall, RawToolHandler, TypedTool,
    TypedToolAdapter, format_validation_error_with_hint,
};
