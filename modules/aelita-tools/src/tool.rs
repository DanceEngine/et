//! 双层工具 Trait（`TypedTool` + `DynTool`）与单遍直解 `PreparedToolCall`。

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use aelita_types::basic_types::ToolInput;
use futures::future::BoxFuture;
use jsonschema::Validator;
use schemars::JsonSchema;
use serde::Deserialize as _;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::context::{ServiceMap, ToolCallContext, ToolOutput};
use crate::descriptor::ToolDescriptor;
use crate::error::{SchemaBuildError, ToolExecError, ToolValidationError};
use crate::schema::{
    MAX_INLINE_SCHEMA_ERROR_BYTES, PreparedSchema, SchemaPrepareConfig, build_typed_schema,
    compile_schema_validator, prepare_raw_schema,
};

/// 已完成单遍反序列化与语义校验的可执行闭包句柄。
pub trait PreparedExecution: Send {
    fn execute(
        self: Box<Self>,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>>;
}

/// 单遍解析后产出的待执行载荷（避免校验、并发判定、执行重复反序列化）。
pub struct PreparedToolCall {
    pub concurrency_safe: bool,
    pub inner: Box<dyn PreparedExecution>,
}

impl Debug for PreparedToolCall {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedToolCall")
            .field("concurrency_safe", &self.concurrency_safe)
            .finish()
    }
}

/// Layer 1：面向 Rust 工具开发者的强类型契约。
pub trait TypedTool: Send + Sync + Debug + 'static {
    type Input: DeserializeOwned + JsonSchema + Send + 'static;

    fn descriptor(&self) -> ToolDescriptor;

    /// 参数感知并发安全判定：保守默认 `false`（串行独占屏障）。
    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        false
    }

    /// 语义级参数校验（复用单遍解析出的 `&Self::Input`，零重复反序列化）。
    fn validate(
        &self,
        _input: &Self::Input,
        _services: &ServiceMap,
    ) -> Result<(), ToolValidationError> {
        Ok(())
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>>;
}

/// Layer 2：对象安全擦除契约（MCP / 插件 / 动态工具直连；`TypedTool` 由适配器封装）。
pub trait DynTool: Send + Sync + Debug {
    fn descriptor(&self) -> &ToolDescriptor;

    /// 构建期预编码的紧凑合法 UTF-8 JSON Schema 切片（供 `RAW_VALUE_TOKEN` 单次 memcpy）。
    fn raw_schema_json(&self) -> &str;

    /// 构建期清洗/压缩后的只读 Schema `Value`。
    fn schema_value(&self) -> &Value;

    /// 单遍解析、校验并判定并发安全，产出可直接 move 执行的 [`PreparedToolCall`]。
    fn prepare(
        self: Arc<Self>,
        raw_arguments: Option<&str>,
        input: &ToolInput,
        services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError>;
}

/// 强类型 [`TypedTool`] 到 [`DynTool`] 的零重复解析适配器。
pub struct TypedToolAdapter<T: TypedTool> {
    tool: Arc<T>,
    descriptor: ToolDescriptor,
    schema: PreparedSchema,
}

impl<T: TypedTool> Debug for TypedToolAdapter<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedToolAdapter")
            .field("name", &self.descriptor.name)
            .field("schema_bytes", &self.schema.raw_json.len())
            .finish()
    }
}

impl<T: TypedTool> TypedToolAdapter<T> {
    /// 构造适配器并在注册期一次性完成 Schema 生成、清洗、压缩与紧凑 JSON 预编码。
    pub fn try_new(tool: T, cfg: SchemaPrepareConfig) -> Result<Self, SchemaBuildError> {
        let descriptor = tool.descriptor();
        let schema = build_typed_schema::<T::Input>(cfg)?;
        Ok(Self {
            tool: Arc::new(tool),
            descriptor,
            schema,
        })
    }
}

struct TypedPrepared<T: TypedTool> {
    tool: Arc<T>,
    input: T::Input,
}

impl<T: TypedTool> PreparedExecution for TypedPrepared<T> {
    fn execute(
        self: Box<Self>,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        let Self { tool, input } = *self;
        tool.execute(input, ctx)
    }
}

impl<T: TypedTool> DynTool for TypedToolAdapter<T> {
    #[inline]
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    #[inline]
    fn raw_schema_json(&self) -> &str {
        &self.schema.raw_json
    }

    #[inline]
    fn schema_value(&self) -> &Value {
        &self.schema.value
    }

    fn prepare(
        self: Arc<Self>,
        raw_arguments: Option<&str>,
        input: &ToolInput,
        services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError> {
        // 热路径：直接从 `raw_arguments` 单遍反序列化，回退路径借用 `&Value` 零克隆反序列化。
        let parsed: T::Input = if let Some(raw) = raw_arguments {
            let trimmed = raw.trim();
            let slice = if trimmed.is_empty() { "{}" } else { trimmed };
            serde_json::from_str(slice)
                .map_err(|err| ToolValidationError::schema(err.to_string()))?
        } else {
            T::Input::deserialize(&input.0)
                .map_err(|err| ToolValidationError::schema(err.to_string()))?
        };

        self.tool.validate(&parsed, services)?;
        let concurrency_safe =
            !self.descriptor.exposure.is_hidden() && self.tool.concurrency_safe(&parsed);

        Ok(PreparedToolCall {
            concurrency_safe,
            inner: Box::new(TypedPrepared {
                tool: Arc::clone(&self.tool),
                input: parsed,
            }),
        })
    }
}

/// 面向 MCP / 外部动态工具的原始 JSON Schema 通用执行回调。
pub type RawToolHandler =
    Arc<dyn Fn(Value, ToolCallContext) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> + Send + Sync>;

/// 面向 MCP / 插件 / 宿主动态工具的 `DynTool` 通用实现（使用预编译 `jsonschema::Validator`）。
pub struct JsonSchemaDynTool {
    descriptor: ToolDescriptor,
    schema: PreparedSchema,
    validator: Validator,
    concurrency_safe: bool,
    handler: RawToolHandler,
}

impl Debug for JsonSchemaDynTool {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsonSchemaDynTool")
            .field("name", &self.descriptor.name)
            .field("concurrency_safe", &self.concurrency_safe)
            .finish()
    }
}

impl JsonSchemaDynTool {
    pub fn try_new(
        descriptor: ToolDescriptor,
        raw_schema: Value,
        cfg: SchemaPrepareConfig,
        concurrency_safe: bool,
        handler: RawToolHandler,
    ) -> Result<Self, SchemaBuildError> {
        let name_arc = Arc::<str>::from(descriptor.name.as_str());
        let schema = prepare_raw_schema(raw_schema, cfg)?;
        let validator = compile_schema_validator(&name_arc, &schema.value)?;
        Ok(Self {
            descriptor,
            schema,
            validator,
            concurrency_safe,
            handler,
        })
    }
}

struct RawPrepared {
    handler: RawToolHandler,
    input: Value,
}

impl PreparedExecution for RawPrepared {
    fn execute(
        self: Box<Self>,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        let Self { handler, input } = *self;
        (handler)(input, ctx)
    }
}

impl DynTool for JsonSchemaDynTool {
    #[inline]
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    #[inline]
    fn raw_schema_json(&self) -> &str {
        &self.schema.raw_json
    }

    #[inline]
    fn schema_value(&self) -> &Value {
        &self.schema.value
    }

    fn prepare(
        self: Arc<Self>,
        raw_arguments: Option<&str>,
        input: &ToolInput,
        _services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError> {
        let value = if let Some(raw) = raw_arguments {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Value::Object(Map::new())
            } else {
                serde_json::from_str::<Value>(trimmed)
                    .map_err(|err| ToolValidationError::invalid_json(err.to_string()))?
            }
        } else {
            input.0.clone()
        };

        if let Err(err) = self.validator.validate(&value) {
            return Err(ToolValidationError::schema(err.to_string()));
        }

        let concurrency_safe = !self.descriptor.exposure.is_hidden() && self.concurrency_safe;
        Ok(PreparedToolCall {
            concurrency_safe,
            inner: Box::new(RawPrepared {
                handler: Arc::clone(&self.handler),
                input: value,
            }),
        })
    }
}

/// 统一构造参数校验失败提示：延迟工具在 Schema <= `MAX_INLINE_SCHEMA_ERROR_BYTES` 时直接内联预期 Schema，否则提示调用检索元工具。
#[must_use]
pub fn format_validation_error_with_hint(
    tool: &dyn DynTool,
    err: &str,
    search_tool_name: &str,
) -> String {
    let desc = tool.descriptor();
    if desc.exposure.is_deferred() {
        let raw_schema = tool.raw_schema_json();
        if raw_schema.len() <= MAX_INLINE_SCHEMA_ERROR_BYTES {
            return format!(
                "Invalid arguments for deferred tool '{}': {err}. Expected schema: {raw_schema}",
                desc.name
            );
        }
        return format!(
            "Invalid arguments for deferred tool '{}': {err}. Use {search_tool_name} with query \"select:{}\".",
            desc.name, desc.name
        );
    }
    format!("Invalid arguments for tool '{}': {err}", desc.name)
}
