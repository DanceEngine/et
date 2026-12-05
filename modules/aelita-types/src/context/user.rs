//! 用户消息与运行时合成注入条目。

use crate::macros::{impl_with_opt, wire_struct};
use crate::prompt::{Prompt, PromptContent, PromptSource};

use super::origin::{InputSource, PriorTurnInterrupt, SyntheticReason};

wire_struct! {
    pub struct UserItem {
        pub prompt: Prompt,
        #[serde(default, skip_serializing_if = "SyntheticReason::is_human")] pub synthetic_reason: SyntheticReason,
        #[serde(default, skip_serializing_if = "InputSource::is_legacy")] pub input_source: InputSource,
        pub cwd_generation?: u64,
        pub prior_turn_interrupt?: PriorTurnInterrupt,
        pub prompt_index?: usize,
    }
}

impl UserItem {
    #[must_use]
    pub fn from_prompt(prompt: Prompt) -> Self {
        let (reason, source) = match prompt.source {
            PromptSource::User => (SyntheticReason::Human, InputSource::User),
            PromptSource::SystemInjection => (SyntheticReason::SystemReminder, InputSource::Engine),
        };
        Self::synthetic(prompt, reason, source)
    }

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

    #[must_use]
    pub fn working_directory_switch(prompt: Prompt, cwd_generation: u64) -> Self {
        Self {
            cwd_generation: Some(cwd_generation),
            ..Self::synthetic(
                prompt,
                SyntheticReason::WorkingDirectorySwitch,
                InputSource::Engine,
            )
        }
    }

    impl_with_opt! {
        with_input_source = input_source: InputSource;
        with_prior_turn_interrupt => prior_turn_interrupt: PriorTurnInterrupt;
        with_prompt_index => prompt_index: usize;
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
