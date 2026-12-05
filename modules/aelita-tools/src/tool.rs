//! 双层工具 Trait（`TypedTool` + `DynTool`）与单遍直解 `PreparedToolCall`。

use aelita_types::basic_types::ToolInput;
use futures::future::BoxFuture;
use jsonschema::Validator;
use schemars::JsonSchema;
use serde::Deserialize as _;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use crate::context::{ServiceMap, ToolCallContext, ToolOutput};
use crate::descriptor::ToolDescriptor;
use crate::error::{SchemaBuildError, ToolExecError, ToolValidationError};
use crate::schema::{
    MAX_INLINE_SCHEMA_ERROR_BYTES, PreparedSchema, SchemaPrepareConfig, build_typed_schema,
    compile_schema_validator, prepare_raw_schema,
};

pub trait PreparedExecution: Send {
    fn execute(
        self: Box<Self>,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>>;
}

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

struct FnExec<F>(F);
impl<F: FnOnce(ToolCallContext) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> + Send>
    PreparedExecution for FnExec<F>
{
    fn execute(
        self: Box<Self>,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        (self.0)(ctx)
    }
}

fn trimmed_raw_json(raw: &str) -> Option<&str> {
    let t = raw.trim();
    (!t.is_empty()).then_some(t)
}

pub trait TypedTool: Send + Sync + Debug + 'static {
    type Input: DeserializeOwned + JsonSchema + Send + 'static;
    fn descriptor(&self) -> ToolDescriptor;
    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        false
    }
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

pub trait DynTool: Send + Sync + Debug {
    fn descriptor(&self) -> &ToolDescriptor;
    fn raw_schema_json(&self) -> &str;
    fn schema_value(&self) -> &Value;
    fn is_concurrency_safe(&self, _raw_arguments: Option<&str>, _input: &ToolInput) -> bool {
        false
    }
    fn prepare(
        self: Arc<Self>,
        raw_arguments: Option<&str>,
        input: &ToolInput,
        services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError>;
}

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
    pub fn try_new(tool: T, cfg: SchemaPrepareConfig) -> Result<Self, SchemaBuildError> {
        let descriptor = tool.descriptor();
        Ok(Self {
            tool: Arc::new(tool),
            descriptor,
            schema: build_typed_schema::<T::Input>(cfg)?,
        })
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
    fn is_concurrency_safe(&self, raw_arguments: Option<&str>, input: &ToolInput) -> bool {
        if self.descriptor.exposure.is_hidden() {
            return false;
        }
        let parsed: Result<T::Input, _> = match raw_arguments {
            Some(raw) => serde_json::from_str(trimmed_raw_json(raw).unwrap_or("{}")),
            None => T::Input::deserialize(&input.0),
        };
        parsed.is_ok_and(|p| self.tool.concurrency_safe(&p))
    }

    fn prepare(
        self: Arc<Self>,
        raw_arguments: Option<&str>,
        input: &ToolInput,
        services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError> {
        let parsed: T::Input = match raw_arguments {
            Some(raw) => serde_json::from_str(match trimmed_raw_json(raw) {
                Some(s) => s,
                None => "{}",
            }),
            None => T::Input::deserialize(&input.0),
        }
        .map_err(|err| ToolValidationError::schema(err.to_string()))?;
        self.tool.validate(&parsed, services)?;
        let concurrency_safe =
            !self.descriptor.exposure.is_hidden() && self.tool.concurrency_safe(&parsed);
        let tool = Arc::clone(&self.tool);
        Ok(PreparedToolCall {
            concurrency_safe,
            inner: Box::new(FnExec(move |ctx| tool.execute(parsed, ctx))),
        })
    }
}

pub type RawToolHandler = Arc<
    dyn Fn(Value, ToolCallContext) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>>
        + Send
        + Sync,
>;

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
        let schema = prepare_raw_schema(raw_schema, cfg)?;
        let validator = compile_schema_validator(descriptor.name.as_ref(), &schema.value)?;
        Ok(Self {
            descriptor,
            schema,
            validator,
            concurrency_safe,
            handler,
        })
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
    #[inline]
    fn is_concurrency_safe(&self, _raw_arguments: Option<&str>, _input: &ToolInput) -> bool {
        !self.descriptor.exposure.is_hidden() && self.concurrency_safe
    }

    fn prepare(
        self: Arc<Self>,
        raw_arguments: Option<&str>,
        input: &ToolInput,
        _services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError> {
        let value = match raw_arguments {
            Some(raw) => match trimmed_raw_json(raw) {
                Some(s) => serde_json::from_str::<Value>(s)
                    .map_err(|err| ToolValidationError::invalid_json(err.to_string()))?,
                None => Value::Object(Map::new()),
            },
            None => input.0.clone(),
        };
        if let Err(err) = self.validator.validate(&value) {
            return Err(ToolValidationError::schema(err.to_string()));
        }
        let concurrency_safe = !self.descriptor.exposure.is_hidden() && self.concurrency_safe;
        let handler = Arc::clone(&self.handler);
        Ok(PreparedToolCall {
            concurrency_safe,
            inner: Box::new(FnExec(move |ctx| (handler)(value, ctx))),
        })
    }
}

#[must_use]
pub fn format_validation_error_with_hint(
    tool: &dyn DynTool,
    err: &str,
    search_tool_name: &str,
) -> String {
    let desc = tool.descriptor();
    if !desc.exposure.is_deferred() {
        return format!("Invalid arguments for tool '{}': {err}", desc.name);
    }
    let raw_schema = tool.raw_schema_json();
    if raw_schema.len() <= MAX_INLINE_SCHEMA_ERROR_BYTES {
        format!(
            "Invalid arguments for deferred tool '{}': {err}. Expected schema: {raw_schema}",
            desc.name
        )
    } else {
        format!(
            "Invalid arguments for deferred tool '{}': {err}. Use {search_tool_name} with query \"select:{}\".",
            desc.name, desc.name
        )
    }
}
