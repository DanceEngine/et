//! 内置工具从输入类型生成契约，动态来源直接移交提供方的原始定义。

use std::sync::Arc;

use aelita_types::basic_types::ToolSpec;
use aelita_types::id::{Namespace, ToolAlias, ToolName};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::de::DeserializeOwned;

use crate::DefinitionError;
use crate::schema::check_schema;

/// 同一声明约束工具作者在库外使用的业务类型。目录仅保存生成后的数据。
pub trait ToolContract {
    type Input: DeserializeOwned + JsonSchema;
    type Output;
}

/// 来源标识决定整批刷新的范围，与工具对模型的可见性无关。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolSource {
    Builtin,
    Mcp(Namespace),
    Plugin(Namespace),
    Dynamic(Namespace),
}

/// 声明模型候选的类别。会话权限和实际可用性由宿主判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExposure {
    Direct,
    Deferred,
    Hidden,
}

/// 搜索分组的展示信息，允许同一来源提供多个分组。
#[derive(Debug, PartialEq, Eq)]
pub struct ToolNamespace {
    pub name: Namespace,
    pub description: Option<Arc<str>>,
}

/// 注册方显式提供的目录信息，名称、描述和参数只在 ToolSpec 中保存。
#[derive(Debug, PartialEq, Eq)]
pub struct ToolMetadata {
    pub source: ToolSource,
    pub exposure: ToolExposure,
    pub aliases: Box<[ToolAlias]>,
    pub namespace: Option<ToolNamespace>,
    pub search_hint: Option<Arc<str>>,
}

/// 通过构造检查的完整定义。只读访问保证名称索引和参数契约始终对应。
#[derive(Debug, PartialEq, Eq)]
pub struct ToolDescriptor {
    spec: ToolSpec,
    metadata: ToolMetadata,
}

impl ToolDescriptor {
    /// 根据反序列化契约生成标准 Schema，保留嵌套类型的定义与引用。
    pub fn from_contract<D: ToolContract>(
        name: ToolName,
        description: Option<Arc<str>>,
        metadata: ToolMetadata,
    ) -> Result<Self, DefinitionError> {
        let schema = SchemaSettings::draft2020_12()
            .into_generator()
            .into_root_schema_for::<D::Input>();
        let spec = ToolSpec {
            name,
            description,
            parameters: schema.into(),
        };
        Self::from_spec(spec, metadata)
    }

    /// 接管完整定义。检查过程只读，保留提供方的字段说明及全部约束。
    pub fn from_spec(spec: ToolSpec, metadata: ToolMetadata) -> Result<Self, DefinitionError> {
        match check_schema(&spec.parameters) {
            Ok(()) => Ok(Self { spec, metadata }),
            Err((path, error)) => Err(DefinitionError {
                name: spec.name,
                origin: metadata.source,
                path,
                error,
            }),
        }
    }

    pub fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    pub fn metadata(&self) -> &ToolMetadata {
        &self.metadata
    }
}
