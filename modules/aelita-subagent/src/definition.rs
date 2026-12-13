//! 类型由宿主选择可信来源。每次装配目录只解析一次，既有代理保留原定义。
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;

use aelita_compaction::ModelWindowSpec;
use aelita_permission::{
    PermissionMode, PermissionSession, SubagentInteraction, SubagentPermissionSpec, ToolSelector,
};
use aelita_tools::ToolRegistry;
use aelita_types::id::ToolName;
use serde::{Deserialize, Serialize};

use crate::{Error, ModelSource, Spawn, tools};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum History {
    Empty,
    Full,
    BeforePrompt,
    ThroughPrompt,
    LastTurns,
}

const DEFAULT_CONTEXTS: [History; 1] = [History::Empty];
fn default_contexts() -> BTreeSet<History> {
    DEFAULT_CONTEXTS.into()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDefinition {
    pub name: String,
    pub description: String,
    #[serde(skip)]
    pub instructions: Arc<str>,
    #[serde(default)]
    pub permission: SubagentPermissionSpec,
    #[serde(default)]
    pub allowed_children: BTreeSet<String>,
    #[serde(default = "default_contexts")]
    pub contexts: BTreeSet<History>,
    pub allowed_models: Option<BTreeSet<String>>,
    pub max_turns: Option<NonZeroU32>,
}

#[derive(Debug)]
pub enum Origin {
    Builtin,
    User(PathBuf),
    /// 仅在宿主确认当前工作区可信后传入。
    TrustedProject(PathBuf),
}

impl Origin {
    fn prefix(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User(_) => "user",
            Self::TrustedProject(_) => "project",
        }
    }
}

impl SubagentDefinition {
    /// 复用原生权限配置，serde_ignored 同时检查其未声明的嵌套字段。
    fn markdown(text: &str) -> Result<Self, Error> {
        let mut lines = text.split_inclusive('\n');
        if lines.next().map(str::trim_end) != Some("---") {
            return Err(Error::Config("缺少 YAML 起始标记 ---".into()));
        }
        let mut header = String::new();
        loop {
            let line = lines
                .next()
                .ok_or_else(|| Error::Config("缺少 YAML 结束标记 ---".into()))?;
            if line.trim_end() == "---" {
                break;
            }
            header.push_str(line);
        }
        let mut unknown = Vec::new();
        let mut definition: Self =
            serde_ignored::deserialize(serde_yaml::Deserializer::from_str(&header), |path| {
                unknown.push(path.to_string())
            })
            .map_err(|error| Error::Config(error.to_string()))?;
        if !unknown.is_empty() {
            return Err(Error::Config(format!(
                "不识别的字段 {}",
                unknown.join(", ")
            )));
        }
        definition.instructions = Arc::from(lines.collect::<String>().trim());
        Ok(definition)
    }

    /// 只读清单由宿主依照实际安装的工具提供。宿主挑选启用项，可收窄历史和下级范围。
    pub fn builtins(read_only: HashSet<ToolName>) -> [Self; 3] {
        let read = |name: &str, description: &str, instructions: &str| Self {
            name: name.into(),
            description: description.into(),
            instructions: Arc::from(instructions),
            permission: SubagentPermissionSpec {
                mode: Some(PermissionMode::ReadOnly),
                allowed_tools: Some(read_only.clone()),
                interaction: SubagentInteraction::NonInteractive,
                ..SubagentPermissionSpec::default()
            },
            contexts: default_contexts(),
            allowed_children: BTreeSet::new(),
            allowed_models: None,
            max_turns: None,
        };
        [
            Self {
                name: "general".into(),
                description: "执行指定任务并返回结果".into(),
                instructions: Arc::from("完成父代理委托的任务，返回结论、依据和未完成项。"),
                permission: SubagentPermissionSpec {
                    interaction: SubagentInteraction::BubbleAsk,
                    ..SubagentPermissionSpec::default()
                },
                contexts: default_contexts(),
                allowed_children: BTreeSet::new(),
                allowed_models: None,
                max_turns: None,
            },
            read(
                "explore",
                "只读检索文件、符号与调用点",
                "查找相关实现和调用点，列出文件位置与证据。",
            ),
            read(
                "plan",
                "只读核对约束并制定计划",
                "核对现有实现与约束，给出改动范围、顺序和验证步骤。",
            ),
        ]
    }
}

#[derive(Debug)]
pub struct Model {
    /// 宿主用键找到完整 RunConfig。模型 ID 相同但端点不同的配置可共存。
    pub window: ModelWindowSpec,
    pub description: Option<String>,
}

pub(crate) struct Role {
    pub origin: Origin,
    pub definition: SubagentDefinition,
}

pub struct Catalog {
    pub(crate) models: BTreeMap<String, Model>,
    pub(crate) roles: BTreeMap<Arc<str>, Role>,
}

impl Catalog {
    pub fn new(models: BTreeMap<String, Model>) -> Result<Self, Error> {
        if models.keys().any(|key| key.trim().is_empty()) {
            return Err(Error::Config("模型键不能为空".into()));
        }
        Ok(Self {
            models,
            roles: BTreeMap::new(),
        })
    }

    pub fn add_markdown(
        &mut self,
        origin: Origin,
        text: &str,
        tools: &ToolRegistry,
    ) -> Result<(), Error> {
        let def = SubagentDefinition::markdown(text)
            .map_err(|e| Error::Config(format!("{origin:?}，{e}")))?;
        self.insert(origin, def, tools)
    }

    pub fn insert(
        &mut self,
        origin: Origin,
        mut def: SubagentDefinition,
        tools: &ToolRegistry,
    ) -> Result<(), Error> {
        if def.name.trim().is_empty()
            || def.name.contains('/')
            || def.description.trim().is_empty()
            || def.instructions.trim().is_empty()
        {
            return Err(Error::Config(format!(
                "{origin:?}，请提供有效的类型名、用途和正文"
            )));
        }
        let key: Arc<str> = Arc::from(format!("{}/{}", origin.prefix(), def.name));
        match self.roles.get(&key) {
            Some(old) => {
                return Err(Error::Config(format!(
                    "{key} 重复，来源 {:?} 与 {origin:?}",
                    old.origin
                )));
            }
            None => { /* 本来源尚未注册该类型。 */ }
        }
        normalize(&mut def.permission, tools)
            .map_err(|e| Error::Config(format!("{origin:?}，{e}")))?;
        self.roles.insert(
            key,
            Role {
                origin,
                definition: def,
            },
        );
        Ok(())
    }
}

fn normalize(spec: &mut SubagentPermissionSpec, registry: &ToolRegistry) -> Result<(), Error> {
    let canonical = |name: &ToolName| match registry.get(name.as_str()) {
        Some(tool) => Ok(tool.spec().name.clone()),
        None if tools::NAMES.contains(&name.as_str()) => Ok(name.clone()),
        None => Err(Error::Config(format!("工具目录中没有 {name}"))),
    };
    for names in spec
        .allowed_tools
        .iter_mut()
        .chain([&mut spec.disallowed_tools])
    {
        *names = names.iter().map(canonical).collect::<Result<_, _>>()?;
    }
    for rule in &mut spec.extra_rules {
        match &mut rule.tool {
            ToolSelector::Exact(name) | ToolSelector::Grant(_, name, _) => *name = canonical(name)?,
            ToolSelector::Any
            | ToolSelector::Source(_)
            | ToolSelector::Glob(_)
            | ToolSelector::Access(_) => {
                // 这些匹配器没有单一的工具名。
            }
        }
    }
    Ok(())
}

/// 根会话移交前保留的受限依据。每个运行实例从同一上限取得独立的权限会话。
pub struct Authority {
    pub(crate) permission: PermissionSession,
    pub(crate) mode: PermissionMode,
    pub(crate) interactive: bool,
}

impl Authority {
    pub fn new(
        parent: &PermissionSession,
        mode: PermissionMode,
        mut scope: SubagentPermissionSpec,
        registry: &ToolRegistry,
    ) -> Result<Self, Error> {
        normalize(&mut scope, registry)?;
        Self::derive(parent, mode, true, &scope)
    }

    pub(crate) fn child(&self, spec: &SubagentPermissionSpec) -> Result<Self, Error> {
        Self::derive(&self.permission, self.mode, self.interactive, spec)
    }

    fn derive(
        parent: &PermissionSession,
        mode: PermissionMode,
        interactive: bool,
        spec: &SubagentPermissionSpec,
    ) -> Result<Self, Error> {
        // 权限库不公开会话内部配置。沿用其偏序决定 Session 启动模式，并由派生策略锁复核。
        let interactive = interactive && spec.interaction == SubagentInteraction::BubbleAsk;
        let requested = spec.mode.map_or(mode, |role| mode.meet(role));
        let mode = if interactive {
            requested
        } else {
            requested.meet(PermissionMode::DontAsk)
        };
        let mut permission = parent.fork_for_subagent(spec)?;
        permission.set_mode(mode)?;
        Ok(Self {
            permission,
            mode,
            interactive,
        })
    }
}

/// 每层只保留该调用者能选的键。新派发和模型看见的目录共用这份选择范围。
pub(crate) struct Scope {
    pub catalog: Arc<Catalog>,
    pub roles: BTreeSet<Arc<str>>,
    pub models: BTreeSet<String>,
    /// 根目录重载时仍有子会话或已存结论，保留查询和收尾入口。
    pub retain_controls: bool,
}

impl Scope {
    pub fn root(catalog: Arc<Catalog>, depth: usize, retain_controls: bool) -> Self {
        let models = catalog.models.keys().cloned().collect();
        let roles = catalog
            .roles
            .keys()
            .filter(|_| depth > 0)
            .map(Arc::clone)
            .collect();
        Self {
            catalog,
            roles,
            models,
            retain_controls,
        }
    }

    pub fn child(&self, catalog: &Arc<Catalog>, def: &SubagentDefinition, can_spawn: bool) -> Self {
        let roles = self
            .roles
            .iter()
            .filter(|key| {
                can_spawn
                    && catalog.roles.contains_key(*key)
                    && def.allowed_children.contains(key.as_ref())
            })
            .map(Arc::clone)
            .collect();
        let models = self
            .models
            .iter()
            .filter(|key| self.same_model(catalog, key) && Self::allowed(def, key))
            .cloned()
            .collect();
        Self {
            catalog: Arc::clone(catalog),
            roles,
            models,
            retain_controls: false,
        }
    }

    /// 存量代理只持有派发时授予的模型。换端点或换窗口后，同名键不能沿用原授权。
    pub fn same_model(&self, current: &Arc<Catalog>, key: &str) -> bool {
        Arc::ptr_eq(current, &self.catalog)
            || current
                .models
                .get(key)
                .zip(self.catalog.models.get(key))
                .is_some_and(|(new, old)| new.window == old.window)
    }

    pub(crate) fn allowed(def: &SubagentDefinition, key: &str) -> bool {
        def.allowed_models
            .as_ref()
            .is_none_or(|names| names.contains(key))
    }

    pub fn choices(&self) -> impl Iterator<Item = (&Arc<str>, &SubagentDefinition, Vec<&String>)> {
        self.catalog.roles.iter().filter_map(|(key, role)| {
            let def = &role.definition;
            if !self.roles.contains(key) || def.contexts.is_empty() {
                return None;
            }
            let models: Vec<_> = self
                .models
                .iter()
                .filter(|k| Self::allowed(def, k))
                .collect();
            (!models.is_empty()).then_some((key, def, models))
        })
    }

    pub fn select_role<'a>(
        &self,
        catalog: &'a Catalog,
        input: &Spawn,
    ) -> Result<(Arc<str>, &'a SubagentDefinition), Error> {
        let (role, entry) = catalog
            .roles
            .get_key_value(input.role.as_str())
            .filter(|(key, _)| self.roles.contains(*key))
            .ok_or_else(|| {
                let choices: Vec<_> = self
                    .choices()
                    .filter(|(key, _, _)| catalog.roles.contains_key(*key))
                    .map(|(key, _, _)| key.as_ref())
                    .collect();
                Error::Denied(format!("类型 {} 不可用，role 可选 {choices:?}", input.role))
            })?;
        let def = &entry.definition;
        if !def.contexts.contains(&input.context.range().0) {
            return Err(Error::Denied(format!("{role} 未开放该历史范围")));
        }
        Ok((Arc::clone(role), def))
    }

    /// 子范围已完成权限筛选，指定和继承模型都只从这里选取。
    pub fn select_model(
        &self,
        requested: Option<String>,
        current: &ModelWindowSpec,
    ) -> Result<(String, ModelSource), Error> {
        let keys = &self.models;
        let (selected, source) = match requested {
            Some(key) => (keys.contains(&key).then_some(key), ModelSource::Explicit),
            None => {
                let mut candidates = keys.iter().filter(|key| {
                    self.catalog
                        .models
                        .get(*key)
                        .is_some_and(|m| m.window == *current)
                });
                let selected = candidates.next();
                if candidates.next().is_some() {
                    return Err(Error::Denied(format!(
                        "同一窗口有多份配置，请明确选择模型 {keys:?}"
                    )));
                }
                (selected.cloned(), ModelSource::Inherited)
            }
        };
        let key = selected
            .ok_or_else(|| Error::Denied(format!("指定或继承的模型不可用，可选 {keys:?}")))?;
        Ok((key, source))
    }
}
