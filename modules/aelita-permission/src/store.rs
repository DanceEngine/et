//! 外部持久化存储契约与通用落盘安全红线校验（零磁盘 I/O）。

use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::analyzer::GrantOffer;
use crate::error::StoreError;
use crate::mode::{PermissionMode, PolicyLock};
use crate::rule::{PermissionRule, RuleAction, TargetMatcher, ToolSelector};

/// 单条已持久化的用户授权记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedGrant {
    pub id: Arc<str>,
    pub rule: PermissionRule,
    pub created_at_unix_ms: u64,
}

/// 外部持久化存储异步契约（由宿主实现 TOML / SQLite / 远端策略服务）。
pub trait PermissionStore: Send + Sync {
    /// 启动或 Turn 边界加载持久化规则集。
    fn load_rules<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<PermissionRule>, StoreError>>;

    /// 持久化写入单条用户确认的授权规则。
    fn save_grant<'a>(
        &'a self,
        grant: &'a PersistedGrant,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>>;

    /// 撤销指定 ID 的持久化授权规则。
    fn revoke_grant<'a>(
        &'a self,
        grant_id: &'a str,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}

/// 通用落盘红线校验：决定一条 `GrantOffer` 是否允许经 `AllowAlways` 持久化。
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

    if offer.rule.action == RuleAction::Allow && is_overly_broad_rule(&offer.rule) {
        return false;
    }

    if contains_secret_in_offer(offer) {
        return false;
    }

    true
}

fn is_overly_broad_rule(rule: &PermissionRule) -> bool {
    match &rule.tool {
        ToolSelector::Any => return true,
        ToolSelector::Glob { pattern } if is_degenerate_wildcard(pattern) => return true,
        ToolSelector::Kind { .. } | ToolSelector::SourceKind { .. } if rule.target.is_none() => {
            return true;
        }
        ToolSelector::Exact { .. }
        | ToolSelector::Glob { .. }
        | ToolSelector::Kind { .. }
        | ToolSelector::McpServer { .. }
        | ToolSelector::SourceKind { .. } => {}
    }

    match &rule.target {
        None => false,
        Some(TargetMatcher::Exact { value, .. }) => value.trim().is_empty(),
        Some(TargetMatcher::BoundaryPrefix { prefix, .. }) => prefix.trim().is_empty(),
        Some(TargetMatcher::Glob { pattern, .. }) => is_degenerate_wildcard(pattern),
    }
}

/// 判断通配模式是否退化为纯通配符（如 `*`、`**`、`*/*`、纯空白）。
fn is_degenerate_wildcard(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed
        .bytes()
        .all(|b| matches!(b, b'*' | b'?' | b'/' | b'\\' | b' '))
}

fn contains_secret_in_offer(offer: &GrantOffer) -> bool {
    if contains_secret_material(&offer.label) {
        return true;
    }
    if let Some(reason) = offer.rule.reason.as_deref()
        && contains_secret_material(reason)
    {
        return true;
    }
    match &offer.rule.target {
        None => false,
        Some(TargetMatcher::Exact { value, .. }) => contains_secret_material(value),
        Some(TargetMatcher::BoundaryPrefix { prefix, .. }) => contains_secret_material(prefix),
        Some(TargetMatcher::Glob { pattern, .. }) => contains_secret_material(pattern),
    }
}

/// 零分配常见明文凭据特征扫描，防止将临时密钥固化进持久化规则文件。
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
    if LITERAL_MARKERS.iter().any(|marker| text.contains(marker)) {
        return true;
    }

    if has_prefixed_token(text, "sk-", 16) || has_prefixed_token(text, "Bearer ", 16) {
        return true;
    }

    has_sensitive_assignment(text)
}

fn has_prefixed_token(text: &str, prefix: &str, min_token_len: usize) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find(prefix) {
        let Some((_, after_prefix)) = rest.split_at_checked(pos + prefix.len()) else {
            break;
        };
        let token_len = after_prefix
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        if token_len >= min_token_len {
            return true;
        }
        rest = after_prefix;
    }
    false
}

fn has_sensitive_assignment(text: &str) -> bool {
    const KEY_SUFFIXES: &[&str] = &["password", "passwd", "api_key", "apikey", "secret", "token"];
    for token in text.split_whitespace() {
        let Some((lhs, rhs)) = token.split_once('=') else {
            continue;
        };
        let key_part = lhs.trim_start_matches('-');
        let is_sensitive_key = KEY_SUFFIXES
            .iter()
            .any(|suffix| ends_with_ascii_ignore_case(key_part, suffix));
        if is_sensitive_key {
            let cleaned = rhs.trim_matches(|ch: char| matches!(ch, '"' | '\'' | ';' | ','));
            if !cleaned.is_empty() && !cleaned.starts_with('$') {
                return true;
            }
        }
    }
    false
}

fn ends_with_ascii_ignore_case(input: &str, ascii_suffix: &str) -> bool {
    let Some(start) = input.len().checked_sub(ascii_suffix.len()) else {
        return false;
    };
    let Some((_, tail)) = input.split_at_checked(start) else {
        return false;
    };
    tail.eq_ignore_ascii_case(ascii_suffix)
}
