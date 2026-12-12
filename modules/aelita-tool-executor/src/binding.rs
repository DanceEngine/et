//! 装配时由同一个契约生成工具定义和执行入口。目录负责别名，执行表只按规范名定位。

use std::collections::HashMap;
use std::sync::Arc;

use aelita_tools::{
    DefinitionError, RegistryError, ToolContract, ToolDescriptor, ToolMetadata, ToolRegistry,
};
use aelita_types::basic_types::ToolInput;
use aelita_types::id::ToolName;
use jsonschema::{ValidationError, Validator};
use thiserror::Error;

use crate::run::{Invocation, Job, ToolError};

#[derive(Debug, Error)]
#[error("工具 {name} 的参数校验器构建失败，{source}")]
pub struct BindingError {
    pub name: ToolName,
    #[source]
    pub source: Box<ValidationError<'static>>,
}

type Prepare<C> = Box<dyn Fn(&ToolInput) -> Result<Job<C>, ToolError> + Send + Sync>;

/// 定义与实现只能成对装配。C 是本批独占工具可借用的资源类型。
pub struct ToolBinding<C> {
    definition: ToolDescriptor,
    prepare: Prepare<C>,
}

impl<C> ToolBinding<C> {
    /// 解析后的输入移交给提供方，由它根据实际参数选择并行或独占函数。
    pub fn typed<D: ToolContract>(
        name: ToolName,
        description: Option<Arc<str>>,
        metadata: ToolMetadata,
        prepare: impl Fn(D::Input) -> Result<Invocation<C, D::Output>, ToolError>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, DefinitionError> {
        let definition = ToolDescriptor::from_contract::<D>(name, description, metadata)?;
        Ok(Self {
            definition,
            prepare: Box::new(move |input| {
                let args = serde_path_to_error::deserialize(input.as_value())?;
                Ok(prepare(args)?.job)
            }),
        })
    }

    /// 动态定义只编译一次校验器。传给提供方的句柄与完成记录共享同一份 JSON。
    pub fn dynamic<O>(
        definition: ToolDescriptor,
        prepare: impl Fn(ToolInput) -> Result<Invocation<C, O>, ToolError> + Send + Sync + 'static,
    ) -> Result<Self, BindingError> {
        let validator =
            Validator::new(&definition.spec().parameters).map_err(|source| BindingError {
                name: definition.spec().name.clone(),
                source: Box::new(source),
            })?;
        Ok(Self {
            definition,
            prepare: Box::new(move |input| {
                validator.validate(input.as_value()).map_err(|error| {
                    ToolError::InvalidInput(format!("{}，{error}", error.instance_path))
                })?;
                Ok(prepare(ToolInput::from_arc(Arc::clone(input.as_arc())))?.job)
            }),
        })
    }
}

/// 多个工具库可以在构建时合并。目录与执行绑定随同一份只读快照共享。
pub struct ToolSet<C> {
    registry: Arc<ToolRegistry>,
    handlers: HashMap<ToolName, Prepare<C>>,
}

impl<C> ToolSet<C> {
    pub fn build(
        bindings: impl IntoIterator<Item = ToolBinding<C>>,
    ) -> Result<Arc<Self>, RegistryError> {
        let bindings = bindings.into_iter();
        let mut handlers = HashMap::with_capacity(bindings.size_hint().0);
        let definitions = bindings.map(|binding| {
            // 重名及别名冲突由目录统一报告，构建失败时整批绑定一同丢弃。
            handlers.insert(binding.definition.spec().name.clone(), binding.prepare);
            binding.definition
        });
        let registry = ToolRegistry::build(definitions)?;
        Ok(Arc::new(Self { registry, handlers }))
    }

    /// 给请求构建方借用同一目录，避免把可替换的目录句柄暴露为公开字段。
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub(crate) fn prepare(&self, name: &ToolName, input: &ToolInput) -> Result<Job<C>, ToolError> {
        // 规范名直接命中执行表；只有别名需要经过目录解析。
        let handler = self
            .handlers
            .get(name)
            .or_else(|| {
                let tool = self.registry.get(name.as_str())?;
                self.handlers.get(&tool.spec().name)
            })
            .ok_or_else(|| ToolError::UnknownTool(name.clone()))?;
        handler(input)
    }
}
