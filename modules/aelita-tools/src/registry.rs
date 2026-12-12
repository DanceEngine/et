//! 目录持有不可变条目，按规范名稳定遍历，名称表仅保存指向同一条目的位置。

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::iter::once;
use std::sync::Arc;

use crate::{
    NameConflict, RegistryError, SourceMismatch, ToolDescriptor, ToolExposure, ToolIdentity,
    ToolSource,
};

#[derive(Debug)]
pub struct ToolRegistry {
    entries: Box<[Arc<ToolDescriptor>]>,
    names: HashMap<Arc<str>, usize>,
}

impl ToolRegistry {
    /// 一次性接管所有工具。只有整批名称和别名都没有冲突时才交付快照。
    pub fn build(
        tools: impl IntoIterator<Item = ToolDescriptor>,
    ) -> Result<Arc<Self>, RegistryError> {
        let mut entries: Vec<_> = tools.into_iter().map(Arc::new).collect();
        entries.sort_unstable_by(|left, right| left.spec().name.cmp(&right.spec().name));
        Self::index(entries)
    }

    /// 按规范名或别名精确查找，包含内部工具。返回值不代表会话授权。
    pub fn get(&self, name: &str) -> Option<&ToolDescriptor> {
        self.names
            .get(name)
            .map(|&index| self.entries[index].as_ref())
    }

    /// 按规范名遍历全部定义，别名不占用额外条目。
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &ToolDescriptor> {
        self.entries.iter().map(Arc::as_ref)
    }

    /// 供请求构建方选取常驻候选。
    pub fn direct(&self) -> impl Iterator<Item = &ToolDescriptor> {
        self.iter()
            .filter(|tool| tool.metadata().exposure == ToolExposure::Direct)
    }

    /// 供搜索方建立延迟工具索引。
    pub fn deferred(&self) -> impl Iterator<Item = &ToolDescriptor> {
        self.iter()
            .filter(|tool| tool.metadata().exposure == ToolExposure::Deferred)
    }

    /// 用该来源的完整清单替换旧定义。空清单明确撤回该来源，失败不改变旧快照。
    pub fn replace_source(
        self: &Arc<Self>,
        source: &ToolSource,
        tools: impl IntoIterator<Item = ToolDescriptor>,
    ) -> Result<Arc<Self>, RegistryError> {
        let tools = tools.into_iter();
        let mut incoming = Vec::with_capacity(tools.size_hint().0);
        for tool in tools {
            if &tool.metadata().source != source {
                return Err(SourceMismatch {
                    expected: source.clone(),
                    received: identity(&tool),
                }
                .into());
            }
            // 只有规范名和完整定义都一致时才允许复用，避免沿用同名工具的旧契约。
            let existing = self
                .names
                .get(tool.spec().name.as_str())
                .map(|&index| &self.entries[index])
                .filter(|entry| entry.as_ref() == &tool);
            let entry = match existing {
                Some(entry) => Arc::clone(entry),
                None => Arc::new(tool),
            };
            incoming.push(entry);
        }
        incoming.sort_unstable_by(|left, right| left.spec().name.cmp(&right.spec().name));
        let previous = self
            .entries
            .iter()
            .filter(|entry| &entry.metadata().source == source);
        if previous
            .map(Arc::as_ptr)
            .eq(incoming.iter().map(Arc::as_ptr))
        {
            return Ok(Arc::clone(self));
        }

        // 两侧已按规范名排序，线性归并时保留所有同名条目交给统一冲突检查。
        let retained = self
            .entries
            .iter()
            .filter(|entry| &entry.metadata().source != source);
        let mut entries = Vec::with_capacity(retained.clone().count() + incoming.len());
        let mut incoming = incoming.into_iter().peekable();
        for entry in retained {
            while let Some(next) = incoming.next_if(|next| next.spec().name < entry.spec().name) {
                entries.push(next);
            }
            entries.push(Arc::clone(entry));
        }
        entries.extend(incoming);
        Self::index(entries)
    }

    /// 对已排序的条目建立同一张名称表，检查所有主名与别名组合。
    fn index(entries: Vec<Arc<ToolDescriptor>>) -> Result<Arc<Self>, RegistryError> {
        let capacity = entries
            .iter()
            .map(|tool| 1 + tool.metadata().aliases.len())
            .sum();
        let mut names: HashMap<Arc<str>, usize> = HashMap::with_capacity(capacity);
        for (index, tool) in entries.iter().enumerate() {
            let aliases = tool.metadata().aliases.iter().map(AsRef::as_ref);
            for key in once(tool.spec().name.as_ref()).chain(aliases) {
                match names.entry(Arc::clone(key)) {
                    Entry::Vacant(slot) => {
                        slot.insert(index);
                    }
                    Entry::Occupied(slot) => {
                        return Err(NameConflict {
                            key: Arc::clone(key),
                            first: identity(&entries[*slot.get()]),
                            second: identity(tool),
                        }
                        .into());
                    }
                }
            }
        }
        Ok(Arc::new(Self {
            entries: entries.into_boxed_slice(),
            names,
        }))
    }
}

fn identity(tool: &ToolDescriptor) -> ToolIdentity {
    ToolIdentity {
        origin: tool.metadata().source.clone(),
        name: tool.spec().name.clone(),
    }
}
