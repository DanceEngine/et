//! 会话级受检用量账本（任一计数溢出时拒绝写入并停止推进）。

use aelita_types::protocol::Usage;
use thiserror::Error;

/// 会话累计用量超出 `u64` 表示范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("session lifetime usage exceeded u64 counter range")]
pub struct UsageOverflowError;

/// 单会话累计用量账本（仅通过受检加法更新，防止半更新脏状态）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UsageTracker {
    pub total: Usage,
}

impl UsageTracker {
    #[must_use]
    pub const fn from_initial(total: Usage) -> Self {
        Self { total }
    }

    pub fn merge(&mut self, delta: &Usage) -> Result<(), UsageOverflowError> {
        let add = |a: u64, b: u64| a.checked_add(b).ok_or(UsageOverflowError);
        let next = Usage {
            prompt_tokens: add(self.total.prompt_tokens, delta.prompt_tokens)?,
            completion_tokens: add(self.total.completion_tokens, delta.completion_tokens)?,
            total_tokens: add(self.total.total_tokens, delta.total_tokens)?,
            reasoning_tokens: add(self.total.reasoning_tokens, delta.reasoning_tokens)?,
            cached_prompt_tokens: add(self.total.cached_prompt_tokens, delta.cached_prompt_tokens)?,
            cache_creation_prompt_tokens: add(
                self.total.cache_creation_prompt_tokens,
                delta.cache_creation_prompt_tokens,
            )?,
            server_tool_calls: add(self.total.server_tool_calls, delta.server_tool_calls)?,
        };
        self.total = next;
        Ok(())
    }
}
