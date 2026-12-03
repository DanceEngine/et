//! 用户消息与运行时合成注入条目。

use serde::{Deserialize, Serialize};

use crate::prompt::{Prompt, PromptContent, PromptSource};

use super::origin::{InputSource, PriorTurnInterrupt, SyntheticReason};

/// 用户消息或系统注入块，融合强类型 `Prompt`、细粒度 `SyntheticReason` 与协作溯源 `InputSource`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserItem {
    /// 原始 Prompt 载荷。
    pub prompt: Prompt,
    /// 运行时来源分类（`Human` 为默认值，序列化省略）。
    #[serde(default, skip_serializing_if = "SyntheticReason::is_human")]
    pub synthetic_reason: SyntheticReason,
    /// 协作身份溯源（旧记录缺失时为 `Legacy`）。
    #[serde(default, skip_serializing_if = "InputSource::is_legacy")]
    pub input_source: InputSource,
    /// 工作目录切换提醒的代次标记（用于恢复去重）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_generation: Option<u64>,
    /// 若本条真实用户消息紧跟一次用户主动中断的轮次，记录中断原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_turn_interrupt: Option<PriorTurnInterrupt>,
    /// 本条消息开启的 Prompt 轮次坐标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_index: Option<usize>,
}

impl UserItem {
    /// 由真实用户或系统注入 `Prompt` 构造条目。
    #[must_use]
    pub fn from_prompt(prompt: Prompt) -> Self {
        let (synthetic_reason, input_source) = match prompt.source {
            PromptSource::User => (SyntheticReason::Human, InputSource::User),
            PromptSource::SystemInjection => (SyntheticReason::SystemReminder, InputSource::Engine),
        };
        Self {
            prompt,
            synthetic_reason,
            input_source,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        }
    }

    /// 构造带指定运行时合成原因与身份溯源的注入条目。
    #[must_use]
    pub fn synthetic(
        prompt: Prompt,
        synthetic_reason: SyntheticReason,
        input_source: InputSource,
    ) -> Self {
        Self {
            prompt,
            synthetic_reason,
            input_source,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        }
    }

    /// 构造带工作目录代次标记的目录切换提醒条目。
    #[must_use]
    pub fn working_directory_switch(prompt: Prompt, cwd_generation: u64) -> Self {
        Self {
            prompt,
            synthetic_reason: SyntheticReason::WorkingDirectorySwitch,
            input_source: InputSource::Engine,
            cwd_generation: Some(cwd_generation),
            prior_turn_interrupt: None,
            prompt_index: None,
        }
    }

    #[must_use]
    pub fn with_input_source(mut self, input_source: InputSource) -> Self {
        self.input_source = input_source;
        self
    }

    #[must_use]
    pub fn with_prior_turn_interrupt(mut self, interrupt: PriorTurnInterrupt) -> Self {
        self.prior_turn_interrupt = Some(interrupt);
        self
    }

    #[must_use]
    pub fn with_prompt_index(mut self, prompt_index: usize) -> Self {
        self.prompt_index = Some(prompt_index);
        self
    }

    #[must_use]
    pub fn content(&self) -> &[PromptContent] {
        &self.prompt.content
    }

    #[must_use]
    pub fn content_mut(&mut self) -> &mut Vec<PromptContent> {
        &mut self.prompt.content
    }

    #[must_use]
    pub fn text_content(&self) -> String {
        self.prompt.text_content()
    }
}
