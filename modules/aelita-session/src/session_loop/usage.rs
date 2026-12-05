//! 会话级受检用量账本（溢出时原子拒绝写入）。

use aelita_types::protocol::Usage;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("session lifetime usage exceeded u64 counter range")]
pub struct UsageOverflowError;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UsageTracker {
    pub total: Usage,
}

impl UsageTracker {
    #[must_use]
    pub const fn from_initial(total: Usage) -> Self {
        Self { total }
    }

    pub fn merge(&mut self, d: &Usage) -> Result<(), UsageOverflowError> {
        let add = |a: u64, b: u64| a.checked_add(b).ok_or(UsageOverflowError);
        self.total = Usage {
            prompt_tokens: add(self.total.prompt_tokens, d.prompt_tokens)?,
            completion_tokens: add(self.total.completion_tokens, d.completion_tokens)?,
            total_tokens: add(self.total.total_tokens, d.total_tokens)?,
            reasoning_tokens: add(self.total.reasoning_tokens, d.reasoning_tokens)?,
            cached_prompt_tokens: add(self.total.cached_prompt_tokens, d.cached_prompt_tokens)?,
            cache_creation_prompt_tokens: add(
                self.total.cache_creation_prompt_tokens,
                d.cache_creation_prompt_tokens,
            )?,
            server_tool_calls: add(self.total.server_tool_calls, d.server_tool_calls)?,
        };
        Ok(())
    }
}
