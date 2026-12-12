//! 工具提供方声明输入、输出与来源。搜索方和请求构建方共享同一份只读目录。

mod definition;
mod error;
mod registry;
mod schema;

pub use definition::{
    ToolContract, ToolDescriptor, ToolExposure, ToolMetadata, ToolNamespace, ToolSource,
};
pub use error::{
    DefinitionError, NameConflict, RegistryError, SchemaError, SourceMismatch, ToolIdentity,
};
pub use registry::ToolRegistry;
