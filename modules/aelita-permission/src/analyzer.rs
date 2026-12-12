//! 从目录规范名、受信任的工具配置和本次结构化输入中提取权限事实。

use std::borrow::Cow;
use std::collections::HashMap;
use std::slice;
use std::sync::Arc;

use aelita_tools::{ToolDescriptor, ToolSource};
use aelita_types::basic_types::ToolInput;
use aelita_types::id::ToolName;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use smallvec::SmallVec;

use crate::{GrantOffer, ToolPermissionError};

/// 本次操作的权限类别。其他操作需要显式授权，不能享受只读或编辑豁免。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    ReadOnly,
    Edit,
    Destructive,
    Other,
}

/// 复合调用逐目标匹配。普通字段直接借用输入，分析器负责其工具的语义和规范化。
#[derive(Debug, Serialize)]
pub struct MatchTarget<'a> {
    pub kind: &'a str,
    pub value: Cow<'a, str>,
}

#[derive(Debug)]
pub struct ToolAnalysis<'a> {
    pub access: Access,
    pub targets: SmallVec<[MatchTarget<'a>; 2]>,
    pub hard_deny: Option<Arc<str>>,
    pub human_only: Option<Arc<str>>,
    pub purpose: Option<Arc<str>>,
    pub preview: Option<Arc<str>>,
    /// None 由内核按本次目标生成范围，显式空列表只允许本次确认。
    pub offers: Option<Vec<GrantOffer>>,
}

impl ToolAnalysis<'_> {
    #[must_use]
    pub fn new(access: Access) -> Self {
        Self {
            access,
            targets: SmallVec::new(),
            hard_deny: None,
            human_only: None,
            purpose: None,
            preview: None,
            offers: None,
        }
    }
}

/// 有专用语法的工具可在装配时注册解析器。权限检查只传递最终有效输入。
pub trait ToolAnalyzer: Send + Sync {
    fn analyze<'a>(
        &'a self,
        tool: &'a ToolDescriptor,
        input: &'a ToolInput,
    ) -> Result<ToolAnalysis<'a>, ToolPermissionError>;
}

/// 字段指向单个字符串或字符串数组，使用 JSON Pointer 定位嵌套参数。
#[derive(Debug)]
pub struct TargetField {
    pub kind: Arc<str>,
    pub pointer: Arc<str>,
}

/// 操作类型固定的工具由配置声明参数位置，权限库逐次提取实际目标。
#[derive(Debug)]
pub struct InputAnalyzer {
    pub access: Access,
    pub fields: Box<[TargetField]>,
}

impl ToolAnalyzer for InputAnalyzer {
    fn analyze<'a>(
        &'a self,
        tool: &'a ToolDescriptor,
        input: &'a ToolInput,
    ) -> Result<ToolAnalysis<'a>, ToolPermissionError> {
        let mut analysis = ToolAnalysis::new(self.access);
        for field in &self.fields {
            let invalid = || {
                ToolPermissionError::InvalidTarget(
                    tool.spec().name.clone(),
                    Arc::clone(&field.pointer),
                )
            };
            // 普通顶层字段借用键名，嵌套路径、数组和转义键交给 JSON Pointer 解码。
            let json = input.as_value();
            let value = match field.pointer.strip_prefix('/') {
                Some(key) if json.is_object() && !key.contains(['/', '~']) => json.get(key),
                Some(_) | None => json.pointer(&field.pointer),
            }
            .ok_or_else(invalid)?;
            let targets = match value {
                Value::Array(items) if !items.is_empty() => items.as_slice(),
                Value::String(_) => slice::from_ref(value),
                Value::Array(_)
                | Value::Object(_)
                | Value::Bool(_)
                | Value::Null
                | Value::Number(_) => {
                    return Err(invalid());
                }
            };
            for target in targets {
                let value = target
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(invalid)?;
                analysis.targets.push(MatchTarget {
                    kind: &field.kind,
                    value: Cow::Borrowed(value),
                });
            }
        }
        Ok(analysis)
    }
}

/// 工具名只在同一来源内生效。目录刷新后，同名的另一提供方不会继承原工具的只读权限。
#[derive(Default, Clone)]
pub struct AnalyzerRegistry {
    named: HashMap<ToolSource, HashMap<ToolName, Arc<dyn ToolAnalyzer>>>,
    sources: HashMap<ToolSource, Arc<dyn ToolAnalyzer>>,
}

impl AnalyzerRegistry {
    pub fn register(
        &mut self,
        source: ToolSource,
        name: ToolName,
        analyzer: Arc<dyn ToolAnalyzer>,
    ) {
        self.named.entry(source).or_default().insert(name, analyzer);
    }

    pub fn register_source(&mut self, source: ToolSource, analyzer: Arc<dyn ToolAnalyzer>) {
        self.sources.insert(source, analyzer);
    }

    pub(crate) fn analyze<'a>(
        &'a self,
        tool: &'a ToolDescriptor,
        input: &'a ToolInput,
    ) -> Result<ToolAnalysis<'a>, ToolPermissionError> {
        let source = &tool.metadata().source;
        let analyzer = self
            .named
            .get(source)
            .and_then(|tools| tools.get(&tool.spec().name))
            .or_else(|| self.sources.get(source));
        match analyzer {
            Some(analyzer) => analyzer.analyze(tool, input),
            None => {
                // 未声明语义时仍可按整工具规则裁决，单次确认不能扩展为任意参数授权。
                let mut analysis = ToolAnalysis::new(Access::Other);
                analysis.offers = Some(Vec::new());
                Ok(analysis)
            }
        }
    }
}
