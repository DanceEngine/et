//! Anthropic Messages 思考配置映射（零拷贝借用）。

use aelita_types::id::MaxOutputTokens;
use aelita_types::protocol::ReasoningSummary;
use serde::{Serialize, ser::Error as SerializeError};

use crate::config::ReasoningConfig;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ThinkLevel {
    Enabled {
        budget_tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        display: Option<&'static str>,
    },
    Disabled,
    Adaptive {
        #[serde(skip_serializing_if = "Option::is_none")]
        display: Option<&'static str>,
    },
}

pub(crate) struct ThinkingPlan {
    pub(crate) thinking: Option<ThinkLevel>,
    pub(crate) effort: Option<&'static str>,
}

const fn summary_to_display(summary: Option<ReasoningSummary>) -> Option<&'static str> {
    match summary {
        None => None,
        Some(ReasoningSummary::None) => Some("omitted"),
        Some(ReasoningSummary::Auto | ReasoningSummary::Concise | ReasoningSummary::Detailed) => {
            Some("summarized")
        }
    }
}

pub(crate) fn plan_thinking<E: SerializeError>(
    reasoning: Option<ReasoningConfig>,
    max_tokens: MaxOutputTokens,
) -> Result<ThinkingPlan, E> {
    match reasoning {
        None => Ok(ThinkingPlan {
            thinking: None,
            effort: None,
        }),
        Some(ReasoningConfig::Disabled) => Ok(ThinkingPlan {
            thinking: Some(ThinkLevel::Disabled),
            effort: None,
        }),
        Some(ReasoningConfig::Effort { effort, summary }) => Ok(ThinkingPlan {
            thinking: Some(ThinkLevel::Adaptive {
                display: summary_to_display(summary),
            }),
            effort: effort.to_anthropic_effort(),
        }),
        Some(ReasoningConfig::Budget {
            budget_tokens,
            summary,
        }) => {
            let budget = budget_tokens.into_inner();
            let max = max_tokens.into_inner();
            if budget >= max {
                return Err(E::custom(format!(
                    "Anthropic thinking budget {budget} must be < max_tokens {max}"
                )));
            }
            Ok(ThinkingPlan {
                thinking: Some(ThinkLevel::Enabled {
                    budget_tokens: budget,
                    display: summary_to_display(summary),
                }),
                effort: None,
            })
        }
    }
}
