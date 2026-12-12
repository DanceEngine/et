//! 两个本地工具库。文件集合由枚举限定，业务函数的签名直接使用声明的关联类型。

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aelita_tools::{
    ToolContract, ToolDescriptor, ToolExposure, ToolMetadata, ToolNamespace, ToolRegistry,
    ToolSource,
};
use aelita_types::id::{Namespace, ToolAlias, ToolName};
use schemars::JsonSchema;
use serde::Deserialize;

pub fn path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

pub fn builtin(group: &str, alias: &str, hint: &str) -> ToolMetadata {
    ToolMetadata {
        source: ToolSource::Builtin,
        exposure: ToolExposure::Direct,
        aliases: Box::new([ToolAlias::try_new(Arc::from(alias)).unwrap()]),
        namespace: Some(ToolNamespace {
            name: Namespace::try_new(Arc::from(group)).unwrap(),
            description: None,
        }),
        search_hint: Some(Arc::from(hint)),
    }
}

pub mod files {
    use super::*;

    pub struct FileBytes;

    #[derive(Debug, Deserialize, JsonSchema, PartialEq, Eq)]
    #[schemars(rename = "Crate file")]
    pub enum CrateFile {
        #[serde(rename = "README.md")]
        Readme,
        #[serde(rename = "src/lib.rs")]
        Library,
    }

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct Input {
        /// 相对于当前 crate 根目录的文件名。
        pub path: CrateFile,
    }

    impl ToolContract for FileBytes {
        type Input = Input;
        type Output = usize;
    }

    pub fn definition() -> ToolDescriptor {
        ToolDescriptor::from_contract::<FileBytes>(
            ToolName::try_new(Arc::from("file_bytes")).unwrap(),
            Some(Arc::from("读取指定文件，返回实际字节数。")),
            builtin("files", "size", "文件大小 字节数"),
        )
        .unwrap()
    }

    pub fn read(
        input: <FileBytes as ToolContract>::Input,
    ) -> io::Result<<FileBytes as ToolContract>::Output> {
        let file = match input.path {
            CrateFile::Readme => "README.md",
            CrateFile::Library => "src/lib.rs",
        };
        Ok(fs::read(path(file))?.len())
    }
}

pub mod rust {
    use super::*;

    pub struct SourceLines;

    #[derive(Debug, Deserialize, JsonSchema, PartialEq, Eq)]
    pub enum SourceFile {
        #[serde(rename = "src/lib.rs")]
        Library,
        #[serde(rename = "src/registry.rs")]
        Registry,
    }

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct Input {
        /// 需要统计行数的 Rust 源文件。
        pub path: SourceFile,
    }

    impl ToolContract for SourceLines {
        type Input = Input;
        type Output = usize;
    }

    pub fn definition() -> ToolDescriptor {
        with_metadata(builtin("rust", "lines", "源码 行数"))
    }

    pub fn with_metadata(metadata: ToolMetadata) -> ToolDescriptor {
        ToolDescriptor::from_contract::<SourceLines>(
            ToolName::try_new(Arc::from("rust_lines")).unwrap(),
            Some(Arc::from("统计指定 Rust 源文件的总行数，包括空行。")),
            metadata,
        )
        .unwrap()
    }

    pub fn count(
        input: <SourceLines as ToolContract>::Input,
    ) -> io::Result<<SourceLines as ToolContract>::Output> {
        let file = match input.path {
            SourceFile::Library => "src/lib.rs",
            SourceFile::Registry => "src/registry.rs",
        };
        BufReader::new(fs::File::open(path(file))?)
            .lines()
            .try_fold(0, |count, line| line.map(|_| count + 1))
    }
}

pub fn local_tools() -> Arc<ToolRegistry> {
    ToolRegistry::build([rust::definition(), files::definition()]).unwrap()
}
