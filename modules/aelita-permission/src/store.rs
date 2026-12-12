//! 持久化由宿主实现，库内生成授权范围并决定何时发布到会话。

use std::path::Path;
use std::sync::Arc;

use aelita_absolute_path::lexical_normalize_path;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::rule::boundary_prefix;
use crate::{
    GrantOffer, MatchTarget, PermissionRule, RuleAction, StoreError, TargetMatcher, TargetPattern,
    ToolAnalysis,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedGrant {
    pub id: Uuid,
    pub rule: PermissionRule,
}

impl PersistedGrant {
    pub(crate) fn new(rule: PermissionRule) -> Self {
        // UUID v7 自带生成时间，存储可用同一个标识定位或撤销授权。
        Self {
            id: Uuid::now_v7(),
            rule,
        }
    }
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
        grant_id: Uuid,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}

/// 只保留与本次真实目标相符的精确或边界前缀建议。整工具授权限于无目标的操作。
pub(crate) fn grant_offers(analysis: &mut ToolAnalysis<'_>, persistence: bool) -> Vec<GrantOffer> {
    let mut offers = match analysis.offers.take() {
        Some(suggested) => suggested,
        None => match analysis.targets.as_slice() {
            [target] => vec![GrantOffer {
                target: Some(TargetMatcher {
                    kind: Some(Arc::from(target.kind)),
                    pattern: TargetPattern::Exact(Arc::from(target.value.as_ref())),
                }),
                persistable: true,
            }],
            [] => vec![GrantOffer {
                target: None,
                persistable: true,
            }],
            // 不自动扩大为能覆盖多个无关目标的整工具授权。
            [_, _, ..] => return Vec::new(),
        },
    };
    offers.retain_mut(|offer| {
        offer.persistable &= persistence;
        let Some(scope) = &offer.target else {
            return analysis.targets.is_empty();
        };
        let text = scope.pattern.value();
        if text.trim().is_empty() || scope.kind.is_none() || analysis.targets.is_empty() {
            return false;
        }
        offer.persistable &= !contains_secret_material(text);
        analysis
            .targets
            .iter()
            .all(|target| covers_target(scope, target))
    });
    offers
}

fn covers_target(scope: &TargetMatcher, target: &MatchTarget<'_>) -> bool {
    if scope.kind.as_deref() != Some(target.kind) {
        return false;
    }
    match &scope.pattern {
        TargetPattern::Exact(value) => value.as_ref() == target.value,
        TargetPattern::BoundaryPrefix(prefix) => {
            !prefix.trim_matches(['/', '\\', '*', '?', ' ']).is_empty()
                && (target.kind != "path"
                    || lexical_normalize_path(Path::new(prefix.as_ref()))
                        .file_name()
                        .is_some())
                && boundary_prefix(target, prefix, RuleAction::Allow)
        }
        TargetPattern::Glob(_) => false,
    }
}

#[must_use]
pub(crate) fn contains_secret_material(text: &str) -> bool {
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
    // 只需检查前缀和最短令牌长度，不分配或复制可能含有凭据的字符串。
    text.as_bytes()
        .windows(ascii_prefix.len() + min_token_len)
        .any(|window| {
            let (prefix, token) = window.split_at(ascii_prefix.len());
            prefix.eq_ignore_ascii_case(ascii_prefix.as_bytes())
                && token
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
        })
}

pub(crate) fn sensitive_key(key: &str) -> bool {
    const KEY_SUFFIXES: &[&str] = &[
        "password",
        "passwd",
        "api_key",
        "api-key",
        "apikey",
        "secret",
        "token",
        "authorization",
    ];
    KEY_SUFFIXES
        .iter()
        .any(|suffix| ends_with_ascii_ignore_case(key, suffix))
}

fn has_sensitive_assignment(text: &str) -> bool {
    let sensitive =
        |key: &str, value: &str| sensitive_key(key) && !value.is_empty() && !value.starts_with('$');
    text.split_whitespace().any(|token| {
        let token = token.trim_matches(['"', '\'', ';', ',']);
        if token.contains("://")
            && Url::parse(token).is_ok_and(|url| {
                url.password().is_some()
                    || url
                        .query_pairs()
                        .any(|(key, value)| sensitive(&key, &value))
            })
        {
            return true;
        }
        token.split(['?', '&', ';']).any(|pair| {
            pair.split_once('=')
                .is_some_and(|(key, value)| sensitive(key, value.trim_matches(['"', '\''])))
        })
    })
}

fn ends_with_ascii_ignore_case(input: &str, ascii_suffix: &str) -> bool {
    input
        .len()
        .checked_sub(ascii_suffix.len())
        .and_then(|start| input.split_at_checked(start))
        .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(ascii_suffix))
}
