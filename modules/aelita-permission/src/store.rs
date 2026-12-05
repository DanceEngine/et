//! 外部持久化存储契约与落盘安全红线校验。

use crate::analyzer::GrantOffer;
use crate::error::StoreError;
use crate::mode::{PermissionMode, PolicyLock};
use crate::rule::{PermissionRule, RuleAction, TargetMatcher, ToolSelector};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedGrant {
    pub id: Arc<str>,
    pub rule: PermissionRule,
    pub created_at_unix_ms: u64,
}

pub trait PermissionStore: Send + Sync {
    fn load_rules<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<PermissionRule>, StoreError>>;
    fn save_grant<'a>(
        &'a self,
        grant: &'a PersistedGrant,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    fn revoke_grant<'a>(
        &'a self,
        grant_id: &'a str,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}

#[must_use]
pub fn is_offer_persistable(
    offer: &GrantOffer,
    mode: PermissionMode,
    lock: &PolicyLock,
    has_store: bool,
) -> bool {
    if !has_store
        || lock.forbid_persistence
        || mode == PermissionMode::Bypass
        || !offer.suggest_persistable
    {
        return false;
    }
    !(offer.rule.action == RuleAction::Allow && is_overly_broad_rule(&offer.rule))
        && !contains_secret_in_offer(offer)
}

fn is_overly_broad_rule(rule: &PermissionRule) -> bool {
    let broad_tool = match &rule.tool {
        ToolSelector::Any => true,
        ToolSelector::Glob { pattern } => is_degenerate_wildcard(pattern),
        ToolSelector::Kind { .. } | ToolSelector::SourceKind { .. } => rule.target.is_none(),
        ToolSelector::Exact { .. } | ToolSelector::McpServer { .. } => false,
    };
    broad_tool
        || rule.target.as_ref().is_some_and(|t| match t {
            TargetMatcher::Glob { pattern, .. } => is_degenerate_wildcard(pattern),
            TargetMatcher::Exact { .. } | TargetMatcher::BoundaryPrefix { .. } => {
                t.raw_value().trim().is_empty()
            }
        })
}

fn is_degenerate_wildcard(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    trimmed.is_empty()
        || trimmed
            .bytes()
            .all(|b| matches!(b, b'*' | b'?' | b'/' | b'\\' | b' '))
}

fn contains_secret_in_offer(offer: &GrantOffer) -> bool {
    contains_secret_material(&offer.label)
        || offer
            .rule
            .reason
            .as_deref()
            .is_some_and(contains_secret_material)
        || offer
            .rule
            .target
            .as_ref()
            .is_some_and(|t| contains_secret_material(t.raw_value()))
}

#[must_use]
pub fn contains_secret_material(text: &str) -> bool {
    const LITERAL_MARKERS: &[&str] = &[
        "-----BEGIN ",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "AIza",
    ];
    LITERAL_MARKERS.iter().any(|m| text.contains(m))
        || has_prefixed_token(text, "sk-", 16)
        || has_prefixed_token(text, "bearer ", 16)
        || has_sensitive_assignment(text)
}

fn has_prefixed_token(text: &str, ascii_prefix: &str, min_token_len: usize) -> bool {
    let needle = ascii_prefix.as_bytes();
    if needle.is_empty() {
        return false;
    }
    let (bytes, mut pos) = (text.as_bytes(), 0);
    while let Some(slice) = bytes.get(pos..) {
        let Some(rel) = slice
            .windows(needle.len())
            .position(|w| w.eq_ignore_ascii_case(needle))
        else {
            return false;
        };
        let after_start = pos + rel + needle.len();
        let Some(after) = bytes.get(after_start..) else {
            return false;
        };
        let token_len = after
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        if token_len >= min_token_len {
            return true;
        }
        pos = after_start;
    }
    false
}

fn has_sensitive_assignment(text: &str) -> bool {
    const KEY_SUFFIXES: &[&str] = &["password", "passwd", "api_key", "apikey", "secret", "token"];
    text.split_whitespace().any(|token| {
        let Some((lhs, rhs)) = token.split_once('=') else {
            return false;
        };
        let key = lhs.trim_start_matches('-');
        let sensitive = KEY_SUFFIXES
            .iter()
            .any(|s| ends_with_ascii_ignore_case(key, s));
        let val = rhs.trim_matches(|ch: char| matches!(ch, '"' | '\'' | ';' | ','));
        sensitive && !val.is_empty() && !val.starts_with('$')
    })
}

fn ends_with_ascii_ignore_case(input: &str, ascii_suffix: &str) -> bool {
    input
        .len()
        .checked_sub(ascii_suffix.len())
        .and_then(|start| input.split_at_checked(start))
        .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(ascii_suffix))
}
