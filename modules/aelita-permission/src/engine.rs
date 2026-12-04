//! 单所有权零锁权限裁决引擎（9 步确定性裁决管线、`record_answer` 写回与子 Agent 派生）。

use std::fmt::{self, Debug, Formatter};
use std::iter;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aelita_events::{ApprovalStage, Event, Observation, PermissionActor, PermissionDecision};
use aelita_tools::{ToolFilterPolicy, ToolKind};
use aelita_types::id::ToolName;
use ahash::AHashSet;
use blake3::Hasher;
use tokio_util::sync::CancellationToken;

use crate::analyzer::{AnalyzerRegistry, GrantOffer, ToolAnalysis, build_default_tool_offer};
use crate::error::ToolPermissionError;
use crate::mode::{PermissionMode, PolicyLock};
use crate::review::{
    AutoReviewBreaker, AutoReviewer, DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS,
    DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS, DEFAULT_REVIEW_CONTEXT_MAX_CHARS, ReviewOutcome,
    ReviewRequest, project_review_context, truncate_utf8_bytes,
};
use crate::rule::{
    CompiledPolicy, PermissionRule, RuleAction, RuleLayer, hash_rule, validate_rule,
};
use crate::store::{PersistedGrant, PermissionStore, is_offer_persistable};
use crate::subagent::{
    SubagentPermissionSpec, narrow_tool_sets, resolve_subagent_mode, sanitize_subagent_rule,
};
use crate::{
    AdmissionDecision, AnswerResolution, GrantOfferView, MAX_DENIAL_MESSAGE_BYTES, PendingAsk,
    PermissionAnswer, PermissionCheckRequest, PermissionPrompt, ToolPermission,
};

/// `Default` / `DontAsk` 等模式下默认自动放行只读工具。
pub const DEFAULT_AUTO_ALLOW_READ_ONLY: bool = true;

/// 用户未提供具体拒绝理由时的事实性默认文案。
pub const DEFAULT_USER_DENY_FEEDBACK: &str = "No feedback was provided";

/// 权限请求取消时的事实性默认文案。
pub const DEFAULT_CANCEL_REASON: &str = "The permission request did not complete";

const DEFAULT_MANAGED_DENY_DETAIL: &str = "blocked by managed policy rule";
const DEFAULT_POLICY_DENY_DETAIL: &str = "blocked by permission policy rule";
const DEFAULT_NON_INTERACTIVE_ASK_DETAIL: &str =
    "requires confirmation, unavailable in non-interactive mode";

/// 权限引擎配置（公开字段，无冗余 getter/setter；入口统一使用具名默认常量，遵守 C3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionConfig {
    pub initial_mode: PermissionMode,
    pub policy_lock: PolicyLock,
    /// 在 `Default` / `AcceptEdits` / `DontAsk` / `Auto` 下是否自动放行只读调用（默认 `true`）。
    pub auto_allow_read_only: bool,
    /// 若注入了 `PermissionStore`，是否在每次裁决时都实时查询存储（默认 `false`，仅在未同步时懒加载一次）。
    pub live_store_query: bool,
    pub max_consecutive_auto_denials: u32,
    pub max_total_auto_denials: u32,
    pub review_context_max_chars: usize,
}

impl Default for PermissionConfig {
    fn default() -> Self {
        Self {
            initial_mode: PermissionMode::Default,
            policy_lock: PolicyLock::default(),
            auto_allow_read_only: DEFAULT_AUTO_ALLOW_READ_ONLY,
            live_store_query: false,
            max_consecutive_auto_denials: DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS,
            max_total_auto_denials: DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS,
            review_context_max_chars: DEFAULT_REVIEW_CONTEXT_MAX_CHARS,
        }
    }
}

/// 纯单所有权、零锁、零后台任务的权限裁决引擎（按 C4 故意不派生 `Clone`；子 Agent 通过 `fork_for_subagent` 派生）。
pub struct PermissionEngine {
    pub config: PermissionConfig,
    pub mode: PermissionMode,
    pub policy: CompiledPolicy,
    pub analyzers: AnalyzerRegistry,
    pub breaker: AutoReviewBreaker,
    pub allowed_tools: Option<AHashSet<ToolName>>,
    pub disallowed_tools: AHashSet<ToolName>,
    store: Option<Arc<dyn PermissionStore>>,
    store_synced: bool,
    reviewer: Option<Arc<dyn AutoReviewer>>,
    observation: Option<Observation>,
}

impl Debug for PermissionEngine {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("PermissionEngine")
            .field("mode", &self.mode)
            .field("policy_lock", &self.config.policy_lock)
            .field("rule_count", &self.policy.len())
            .field("analyzers", &self.analyzers)
            .field("breaker", &self.breaker)
            .field("has_store", &self.store.is_some())
            .field("store_synced", &self.store_synced)
            .field("has_reviewer", &self.reviewer.is_some())
            .finish()
    }
}

impl PermissionEngine {
    /// 构造权限引擎：在入口一次性校验初始模式与 `PolicyLock` 并预编译全部规则。
    pub fn try_new(
        config: PermissionConfig,
        initial_rules: impl IntoIterator<Item = PermissionRule>,
        analyzers: AnalyzerRegistry,
        store: Option<Arc<dyn PermissionStore>>,
        reviewer: Option<Arc<dyn AutoReviewer>>,
        observation: Option<Observation>,
    ) -> Result<Self, ToolPermissionError> {
        config.policy_lock.check_mode(config.initial_mode)?;
        let policy = CompiledPolicy::compile(initial_rules, &config.policy_lock)?;
        let breaker = AutoReviewBreaker::new(
            config.max_consecutive_auto_denials,
            config.max_total_auto_denials,
        );
        let mode = config.initial_mode;

        Ok(Self {
            config,
            mode,
            policy,
            analyzers,
            breaker,
            allowed_tools: None,
            disallowed_tools: AHashSet::new(),
            store,
            store_synced: false,
            reviewer,
            observation,
        })
    }

    /// Turn 边界切换权限模式（受 `PolicyLock` 约束，不修改 `SystemPrompt`）。
    pub fn set_mode(&mut self, next: PermissionMode) -> Result<(), ToolPermissionError> {
        self.config.policy_lock.check_mode(next)?;
        self.mode = next;
        Ok(())
    }

    /// Turn 边界替换全部静态规则（保留当前 `Session` 层临时授权与策略锁）。
    pub fn replace_static_rules(
        &mut self,
        static_rules: impl IntoIterator<Item = PermissionRule>,
    ) -> Result<(), ToolPermissionError> {
        let mut combined: Vec<PermissionRule> = static_rules
            .into_iter()
            .filter(|rule| rule.layer != RuleLayer::Session)
            .collect();
        for existing in self.policy.rules() {
            if existing.layer == RuleLayer::Session {
                combined.push(existing.clone());
            }
        }
        self.policy = CompiledPolicy::compile(combined, &self.config.policy_lock)?;
        if self.store.is_some() {
            self.store_synced = false;
        }
        Ok(())
    }

    /// 启动或 Turn 边界从外部 `PermissionStore` 同步持久化规则（保留 `Managed`/`Project`/`Session` 层）。
    pub async fn reload_from_store(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<usize, ToolPermissionError> {
        let Some(store) = self.store.as_ref() else {
            self.store_synced = true;
            return Ok(0);
        };
        let loaded = store
            .load_rules(cancel)
            .await
            .map_err(ToolPermissionError::StoreQuery)?;
        let loaded_count = loaded.len();

        let mut merged: Vec<PermissionRule> = self
            .policy
            .rules()
            .filter(|rule| rule.layer != RuleLayer::User)
            .cloned()
            .collect();
        for mut rule in loaded {
            // 外部存储加载的规则归入 User 层，不允许伪造 Managed 强制层。
            if rule.layer == RuleLayer::Managed {
                rule.layer = RuleLayer::User;
            }
            merged.push(rule);
        }
        self.policy = CompiledPolicy::compile(merged, &self.config.policy_lock)?;
        self.store_synced = true;
        Ok(loaded_count)
    }

    /// 持久化新增一条 `Deny` 规则：**严格先更新内存生效，再写 `PermissionStore`**，
    /// 写盘失败或中途取消时保留 `Session` 层拒绝保护，写盘成功后原地提升至目标静态层（零重复规则）。
    pub async fn add_persistent_deny_rule(
        &mut self,
        mut rule: PermissionRule,
        cancel: &CancellationToken,
    ) -> Result<PersistedGrant, ToolPermissionError> {
        rule.action = RuleAction::Deny;
        let target_layer = match rule.layer {
            RuleLayer::Session => RuleLayer::User,
            other => other,
        };
        rule.layer = target_layer;

        let inserted_idx = self.policy.len();
        let mut session_guard = rule.clone();
        session_guard.layer = RuleLayer::Session;
        self.policy
            .push_rule(session_guard, &self.config.policy_lock)?;

        let grant = PersistedGrant {
            id: deterministic_grant_id("deny", 0, 0, 0, &rule),
            rule,
            created_at_unix_ms: current_unix_ms(),
        };
        if let Some(store) = self.store.as_ref() {
            store
                .save_grant(&grant, cancel)
                .await
                .map_err(ToolPermissionError::StoreWrite)?;
        }
        self.policy
            .promote_rule_layer(inserted_idx, target_layer, &self.config.policy_lock);
        Ok(grant)
    }

    /// 导出 `aelita_tools::ToolFilterPolicy`，在发包前剔除整工具 `Deny` 及子 Agent 白/黑名单外工具。
    #[must_use]
    pub fn export_tool_filter(&self) -> ToolFilterPolicy {
        self.policy
            .export_tool_filter(self.allowed_tools.as_ref(), &self.disallowed_tools)
    }

    /// 按预定义 `SubagentPermissionSpec` 派生独立、单调收紧的子 Agent 权限引擎快照。
    pub fn fork_for_subagent(
        &self,
        spec: &SubagentPermissionSpec,
    ) -> Result<Self, ToolPermissionError> {
        let child_mode = resolve_subagent_mode(
            self.mode,
            spec.mode,
            spec.interaction,
            &self.config.policy_lock,
        );
        let (child_allowed, child_disallowed) = narrow_tool_sets(
            self.allowed_tools.as_ref(),
            &self.disallowed_tools,
            spec,
        );

        let mut child_policy = self.policy.clone();
        child_policy.extend_rules(
            spec.extra_rules.iter().map(sanitize_subagent_rule),
            &self.config.policy_lock,
        )?;

        let mut child_config = self.config.clone();
        child_config.initial_mode = child_mode;

        Ok(Self {
            config: child_config,
            mode: child_mode,
            policy: child_policy,
            analyzers: self.analyzers.clone(),
            breaker: self.breaker.clone(),
            allowed_tools: child_allowed,
            disallowed_tools: child_disallowed,
            store: self.store.as_ref().map(Arc::clone),
            store_synced: self.store_synced,
            reviewer: self.reviewer.as_ref().map(Arc::clone),
            observation: self.observation.clone(),
        })
    }

    fn emit_obs(&self, build: impl FnOnce() -> Event) {
        let Some(obs) = self.observation.as_ref() else {
            return;
        };
        if let Err(err) = obs.try_send(build()) {
            tracing::warn!(error = %err, "failed to emit permission observation event");
        }
    }

    fn deny_by_policy(
        &self,
        req: &PermissionCheckRequest<'_>,
        source: &str,
        detail: &str,
    ) -> AdmissionDecision {
        let why = format_factual_denial(req.tool_use.name.as_str(), source, detail);
        self.emit_obs(|| Event::ToolPermissionDecided {
            turn: req.turn,
            tool_call_id: req.tool_use.id.clone(),
            tool_name: req.tool_use.name.clone(),
            ordinal: req.ordinal,
            actor: PermissionActor::Policy,
            decision: PermissionDecision::Deny,
            reason: Some(Arc::from(why.as_str())),
        });
        AdmissionDecision::Deny {
            why,
            ends_turn: false,
        }
    }

    fn allow_by_policy(
        &self,
        req: &PermissionCheckRequest<'_>,
        decision: PermissionDecision,
        reason: Option<Arc<str>>,
    ) -> AdmissionDecision {
        self.emit_obs(|| Event::ToolPermissionDecided {
            turn: req.turn,
            tool_call_id: req.tool_use.id.clone(),
            tool_name: req.tool_use.name.clone(),
            ordinal: req.ordinal,
            actor: PermissionActor::Policy,
            decision,
            reason,
        });
        AdmissionDecision::Allow {
            actor: PermissionActor::Policy,
        }
    }

    fn allow_by_policy_static(
        &self,
        req: &PermissionCheckRequest<'_>,
        reason: &'static str,
    ) -> AdmissionDecision {
        self.emit_obs(|| Event::ToolPermissionDecided {
            turn: req.turn,
            tool_call_id: req.tool_use.id.clone(),
            tool_name: req.tool_use.name.clone(),
            ordinal: req.ordinal,
            actor: PermissionActor::Policy,
            decision: PermissionDecision::AllowOnce,
            reason: Some(Arc::from(reason)),
        });
        AdmissionDecision::Allow {
            actor: PermissionActor::Policy,
        }
    }

    fn check_subagent_tool_gate(&self, tool_name: &ToolName) -> Option<&'static str> {
        if self.disallowed_tools.contains(tool_name) {
            return Some("tool is explicitly disallowed for this agent");
        }
        if let Some(allowed) = self.allowed_tools.as_ref()
            && !allowed.contains(tool_name)
        {
            return Some("tool is outside this agent's allowed tool list");
        }
        None
    }

    fn build_ask_decision(
        &self,
        req: &PermissionCheckRequest<'_>,
        mut analysis: ToolAnalysis,
        extra_reasons: Vec<(Arc<str>, Arc<str>)>,
    ) -> AdmissionDecision {
        if let Some(hook_reason) = req.hook_ask {
            analysis
                .reasons
                .push((Arc::from("PreToolUse Hook"), Arc::from(hook_reason)));
        }
        analysis.reasons.extend(extra_reasons);

        let has_store = self.store.is_some();
        let lock = &self.config.policy_lock;
        let offer_cap = analysis.grant_offers.as_ref().map_or(1, |v| v.len());
        let mut offer_views = Vec::with_capacity(offer_cap);
        let mut signed_offers: Vec<(GrantOffer, bool)> = Vec::with_capacity(offer_cap);

        let push_offer = |index: usize,
                          offer: GrantOffer,
                          views: &mut Vec<GrantOfferView>,
                          signed: &mut Vec<(GrantOffer, bool)>| {
            let persistable = is_offer_persistable(&offer, self.mode, lock, has_store);
            views.push(GrantOfferView {
                index,
                label: Arc::clone(&offer.label),
                scope: offer.scope,
                persistable,
            });
            signed.push((offer, persistable));
        };

        match analysis.grant_offers {
            Some(offers) => {
                for (index, offer) in offers.into_iter().enumerate() {
                    push_offer(index, offer, &mut offer_views, &mut signed_offers);
                }
            }
            None => {
                let default_offer = build_default_tool_offer(
                    &req.tool_use.name,
                    analysis.force_human_only
                        || req.descriptor.is_some_and(|d| d.requires_user_interaction),
                );
                for (index, offer) in iter::once(default_offer).enumerate() {
                    push_offer(index, offer, &mut offer_views, &mut signed_offers);
                }
            }
        }

        let title = Arc::<str>::from(format!("Approve `{}` tool call", req.tool_use.name));
        let detail = build_flat_detail(
            analysis.purpose.as_deref(),
            &analysis.reasons,
            analysis.command_preview.as_deref(),
        );

        self.emit_obs(|| Event::ToolPermissionRequested {
            turn: req.turn,
            tool_call_id: req.tool_use.id.clone(),
            tool_name: req.tool_use.name.clone(),
            ordinal: req.ordinal,
            input: req.tool_use.input.clone(),
            stage: ApprovalStage::HumanApproval,
            summary: Some(Arc::clone(&title)),
        });

        let pending = PendingAsk {
            turn: req.turn,
            ordinal: req.ordinal,
            tool_call_id: req.tool_use.id.clone(),
            tool_name: req.tool_use.name.clone(),
            grant_offers: signed_offers,
        };

        let prompt = Box::new(PermissionPrompt {
            title,
            detail,
            purpose: analysis.purpose,
            reasons: analysis.reasons,
            command: analysis.command_preview,
            grant_offers: offer_views,
        });

        AdmissionDecision::Ask { pending, prompt }
    }

    async fn run_request_tool_call(&mut self, req: PermissionCheckRequest<'_>) -> AdmissionDecision {
        // 1. 子 Agent 工具白/黑名单硬闸门
        if let Some(detail) = self.check_subagent_tool_gate(&req.tool_use.name) {
            return self.deny_by_policy(&req, "subagent policy", detail);
        }

        // 2. 运行可插拔 ToolAnalyzer（或默认 ToolDescriptor 兜底）
        let analysis = match self
            .analyzers
            .analyze(req.tool_use, req.descriptor, req.services)
        {
            Ok(report) => report,
            Err(source) => return AdmissionDecision::Failed { source },
        };

        if let Some(hard_deny) = analysis.hard_deny_reason.as_deref() {
            return self.deny_by_policy(&req, "analyzer", hard_deny);
        }

        // 3 & 4. 同步外部持久存储（若尚未同步或启用了实时查询），并对全层规则执行木桶折叠
        if self.store.is_some()
            && (!self.store_synced || self.config.live_store_query)
            && let Err(source) = self.reload_from_store(req.cancel).await
        {
            return AdmissionDecision::Failed { source };
        }

        let summary = self.policy.evaluate(
            req.tool_use.name.as_str(),
            req.descriptor,
            &analysis.targets,
        );

        // Managed 层硬拒绝优先短路
        if summary.managed_action == Some(RuleAction::Deny) {
            let detail = summary
                .managed_reason
                .as_deref()
                .unwrap_or(DEFAULT_MANAGED_DENY_DETAIL);
            return self.deny_by_policy(&req, "managed policy", detail);
        }

        // 任意层硬拒绝短路
        if summary.action == Some(RuleAction::Deny) {
            let detail = summary
                .reason
                .as_deref()
                .unwrap_or(DEFAULT_POLICY_DENY_DETAIL);
            return self.deny_by_policy(&req, "policy", detail);
        }

        // 5. 不可绕过人工门汇总（压过 Bypass / Auto / 缓存）
        let requires_user = req.descriptor.is_some_and(|d| d.requires_user_interaction);
        let locked_human_only = summary.managed_action == Some(RuleAction::HumanOnly);
        let must_ask_human = locked_human_only
            || req.hook_ask.is_some()
            || analysis.force_human_only
            || requires_user
            || summary.action == Some(RuleAction::HumanOnly);

        if must_ask_human {
            if matches!(self.mode, PermissionMode::ReadOnly | PermissionMode::DontAsk) {
                return self.deny_by_policy(
                    &req,
                    "policy",
                    "human confirmation is required, which is unavailable in non-interactive mode",
                );
            }
            let mut extra = Vec::new();
            if let Some(reason) = summary.reason {
                extra.push((Arc::from("Policy"), reason));
            } else if locked_human_only || summary.action == Some(RuleAction::HumanOnly) {
                extra.push((
                    Arc::from("Policy"),
                    Arc::from("Matched a human-only approval rule"),
                ));
            } else if requires_user || analysis.force_human_only {
                extra.push((
                    Arc::from("Tool"),
                    Arc::from("Tool requires explicit human confirmation"),
                ));
            }
            return self.build_ask_decision(&req, analysis, extra);
        }

        let is_read_only = analysis.effective_is_read_only(req.descriptor);

        // 5.5 ReadOnly 规划模式硬门禁：非只读调用绝不被低层 Allow 放行
        if self.mode == PermissionMode::ReadOnly && !is_read_only {
            return self.deny_by_policy(
                &req,
                "read_only mode",
                "non-read-only tool call is blocked in read_only mode",
            );
        }

        // 6. 显式 Ask / Allow 规则落点
        match summary.action {
            Some(RuleAction::Ask) => {
                if matches!(self.mode, PermissionMode::ReadOnly | PermissionMode::DontAsk) {
                    let detail = summary
                        .reason
                        .as_deref()
                        .unwrap_or(DEFAULT_NON_INTERACTIVE_ASK_DETAIL);
                    return self.deny_by_policy(&req, "policy", detail);
                }
                let mut extra = Vec::new();
                if let Some(reason) = summary.reason {
                    extra.push((Arc::from("Policy"), reason));
                }
                return self.build_ask_decision(&req, analysis, extra);
            }
            Some(RuleAction::Allow) => {
                let decision = match summary.layer {
                    Some(RuleLayer::Session) => PermissionDecision::AllowSession,
                    Some(RuleLayer::Managed | RuleLayer::Project | RuleLayer::User) => {
                        PermissionDecision::AllowAlways
                    }
                    None => PermissionDecision::AllowOnce,
                };
                return self.allow_by_policy(&req, decision, summary.reason);
            }
            Some(RuleAction::Deny | RuleAction::HumanOnly) | None => {}
        }

        // 7. 模式默认策略
        match self.mode {
            PermissionMode::Bypass => {
                self.allow_by_policy_static(&req, "allowed by bypass mode")
            }
            PermissionMode::ReadOnly => {
                self.allow_by_policy_static(&req, "read-only tool allowed in read_only mode")
            }
            PermissionMode::DontAsk => {
                if is_read_only && self.config.auto_allow_read_only {
                    self.allow_by_policy_static(&req, "read-only tool auto-allowed")
                } else {
                    self.deny_by_policy(
                        &req,
                        "dont_ask mode",
                        "no allow rule matched and interactive prompts are disabled",
                    )
                }
            }
            PermissionMode::Default => {
                if is_read_only && self.config.auto_allow_read_only {
                    self.allow_by_policy_static(&req, "read-only tool auto-allowed")
                } else {
                    self.build_ask_decision(&req, analysis, Vec::new())
                }
            }
            PermissionMode::AcceptEdits => {
                let is_edit_or_write = req
                    .descriptor
                    .is_some_and(|d| matches!(d.kind, ToolKind::Edit | ToolKind::Write));
                if is_edit_or_write && !analysis.is_destructive {
                    self.allow_by_policy_static(&req, "allowed by accept_edits mode")
                } else if is_read_only && self.config.auto_allow_read_only {
                    self.allow_by_policy_static(&req, "read-only tool auto-allowed")
                } else {
                    self.build_ask_decision(&req, analysis, Vec::new())
                }
            }
            PermissionMode::Auto => {
                if is_read_only && self.config.auto_allow_read_only {
                    return self.allow_by_policy_static(&req, "read-only tool auto-allowed");
                }
                // 8. Auto 模式自动审查 + 熔断
                self.run_auto_review(&req, analysis).await
            }
        }
    }

    async fn run_auto_review(
        &mut self,
        req: &PermissionCheckRequest<'_>,
        analysis: ToolAnalysis,
    ) -> AdmissionDecision {
        if self.breaker.tripped {
            let extra = vec![(
                Arc::from("Auto Review"),
                Arc::from("Circuit breaker tripped; escalating to manual approval"),
            )];
            return self.build_ask_decision(req, analysis, extra);
        }

        let Some(reviewer) = self.reviewer.as_ref() else {
            let extra = vec![(
                Arc::from("Auto Review"),
                Arc::from("No auto reviewer configured; escalating to manual approval"),
            )];
            return self.build_ask_decision(req, analysis, extra);
        };

        self.emit_obs(|| Event::ToolPermissionRequested {
            turn: req.turn,
            tool_call_id: req.tool_use.id.clone(),
            tool_name: req.tool_use.name.clone(),
            ordinal: req.ordinal,
            input: req.tool_use.input.clone(),
            stage: ApprovalStage::AutomatedReview,
            summary: analysis.purpose.as_ref().map(Arc::clone),
        });

        let review_req = ReviewRequest {
            turn: req.turn,
            tool_name: req.tool_use.name.clone(),
            tool_kind: req.descriptor.map(|d| d.kind),
            is_destructive: analysis.is_destructive,
            purpose: analysis.purpose.as_ref().map(Arc::clone),
            command_preview: analysis.command_preview.as_ref().map(Arc::clone),
            analyzer_reasons: analysis.reasons.clone(),
            trusted_transcript: project_review_context(
                req.context,
                self.config.review_context_max_chars,
            ),
        };

        let review_result = reviewer.review(&review_req, req.cancel).await;
        match review_result {
            Ok(assessment) => match assessment.outcome {
                ReviewOutcome::Allow => {
                    self.breaker.record_allow();
                    self.emit_obs(|| Event::ToolPermissionDecided {
                        turn: req.turn,
                        tool_call_id: req.tool_use.id.clone(),
                        tool_name: req.tool_use.name.clone(),
                        ordinal: req.ordinal,
                        actor: PermissionActor::Reviewer,
                        decision: PermissionDecision::AllowOnce,
                        reason: Some(assessment.rationale),
                    });
                    AdmissionDecision::Allow {
                        actor: PermissionActor::Reviewer,
                    }
                }
                ReviewOutcome::ManualReview => {
                    let tripped = self.breaker.record_denial();
                    self.emit_obs(|| Event::ToolPermissionDecided {
                        turn: req.turn,
                        tool_call_id: req.tool_use.id.clone(),
                        tool_name: req.tool_use.name.clone(),
                        ordinal: req.ordinal,
                        actor: PermissionActor::Reviewer,
                        decision: PermissionDecision::Deny,
                        reason: Some(Arc::clone(&assessment.rationale)),
                    });
                    let mut extra = vec![(Arc::from("Auto Review"), assessment.rationale)];
                    if tripped {
                        extra.push((
                            Arc::from("Auto Review"),
                            Arc::from("Denial threshold reached; circuit breaker tripped"),
                        ));
                    }
                    self.build_ask_decision(req, analysis, extra)
                }
            },
            Err(err) => {
                // 技术故障严格 Fail-Closed 退回人工审批，绝不放行，且不计入模型拒绝熔断次数
                tracing::warn!(
                    error = %err,
                    tool_name = %req.tool_use.name,
                    "auto reviewer technical failure; failing closed to manual approval"
                );
                let extra = vec![(
                    Arc::from("Auto Review Error"),
                    Arc::<str>::from(format!("{err}; escalating to manual approval")),
                )];
                self.build_ask_decision(req, analysis, extra)
            }
        }
    }

    async fn run_record_answer(
        &mut self,
        pending: PendingAsk,
        answer: PermissionAnswer,
        cancel: &CancellationToken,
    ) -> Result<AnswerResolution, ToolPermissionError> {
        match answer {
            PermissionAnswer::AllowOnce => {
                self.emit_obs(|| Event::ToolPermissionDecided {
                    turn: pending.turn,
                    tool_call_id: pending.tool_call_id,
                    tool_name: pending.tool_name,
                    ordinal: pending.ordinal,
                    actor: PermissionActor::User,
                    decision: PermissionDecision::AllowOnce,
                    reason: None,
                });
                Ok(AnswerResolution::Allowed)
            }
            PermissionAnswer::AllowSession { offer_index } => {
                if let Some(idx) = offer_index {
                    let available = pending.grant_offers.len();
                    let Some((offer, _)) = pending.grant_offers.into_iter().nth(idx) else {
                        return Err(ToolPermissionError::InvalidGrantOffer {
                            index: idx,
                            available,
                        });
                    };
                    let mut session_rule = offer.rule;
                    session_rule.layer = RuleLayer::Session;
                    self.policy
                        .push_rule(session_rule, &self.config.policy_lock)?;
                }
                self.emit_obs(|| Event::ToolPermissionDecided {
                    turn: pending.turn,
                    tool_call_id: pending.tool_call_id,
                    tool_name: pending.tool_name,
                    ordinal: pending.ordinal,
                    actor: PermissionActor::User,
                    decision: PermissionDecision::AllowSession,
                    reason: None,
                });
                Ok(AnswerResolution::Allowed)
            }
            PermissionAnswer::AllowAlways { offer_index } => {
                let available = pending.grant_offers.len();
                let Some((offer, signed_persistable)) =
                    pending.grant_offers.into_iter().nth(offer_index)
                else {
                    return Err(ToolPermissionError::InvalidGrantOffer {
                        index: offer_index,
                        available,
                    });
                };

                // 双重校验：签发期与落盘期均必须满足持久红线（防中间切模式或策略锁变更）
                let still_persistable = signed_persistable
                    && is_offer_persistable(
                        &offer,
                        self.mode,
                        &self.config.policy_lock,
                        self.store.is_some(),
                    );
                if !still_persistable {
                    return Err(ToolPermissionError::GrantNotPersistable { index: offer_index });
                }

                let mut user_rule = offer.rule;
                user_rule.layer = RuleLayer::User;
                validate_rule(&user_rule)?;

                let grant = PersistedGrant {
                    id: deterministic_grant_id(
                        pending.tool_call_id.as_str(),
                        pending.turn.into_inner(),
                        pending.ordinal,
                        offer_index,
                        &user_rule,
                    ),
                    rule: user_rule,
                    created_at_unix_ms: current_unix_ms(),
                };

                // 严格写盘顺序：AllowAlways 先落盘成功，再更新内存规则表
                let Some(store) = self.store.as_ref() else {
                    return Err(ToolPermissionError::GrantNotPersistable { index: offer_index });
                };
                store
                    .save_grant(&grant, cancel)
                    .await
                    .map_err(ToolPermissionError::StoreWrite)?;

                self.policy
                    .push_rule(grant.rule, &self.config.policy_lock)?;
                self.emit_obs(|| Event::ToolPermissionDecided {
                    turn: pending.turn,
                    tool_call_id: pending.tool_call_id,
                    tool_name: pending.tool_name,
                    ordinal: pending.ordinal,
                    actor: PermissionActor::User,
                    decision: PermissionDecision::AllowAlways,
                    reason: None,
                });
                Ok(AnswerResolution::Allowed)
            }
            PermissionAnswer::Deny {
                feedback,
                ends_turn,
            } => {
                let raw_feedback = match feedback.as_deref() {
                    Some(text) if !text.trim().is_empty() => text.trim(),
                    _ => DEFAULT_USER_DENY_FEEDBACK,
                };
                let why = format_factual_denial(pending.tool_name.as_str(), "user", raw_feedback);
                self.emit_obs(|| Event::ToolPermissionDecided {
                    turn: pending.turn,
                    tool_call_id: pending.tool_call_id,
                    tool_name: pending.tool_name,
                    ordinal: pending.ordinal,
                    actor: PermissionActor::User,
                    decision: PermissionDecision::Deny,
                    reason: Some(Arc::from(why.as_str())),
                });
                Ok(AnswerResolution::Denied { why, ends_turn })
            }
            PermissionAnswer::Cancel => Ok(AnswerResolution::Cancelled {
                why: DEFAULT_CANCEL_REASON.to_owned(),
            }),
        }
    }
}

impl ToolPermission for PermissionEngine {
    async fn request_tool_call(&mut self, req: PermissionCheckRequest<'_>) -> AdmissionDecision {
        self.run_request_tool_call(req).await
    }

    async fn record_answer(
        &mut self,
        pending: PendingAsk,
        answer: PermissionAnswer,
        cancel: &CancellationToken,
    ) -> Result<AnswerResolution, ToolPermissionError> {
        self.run_record_answer(pending, answer, cancel).await
    }
}

/// 构造面向模型的事实性拒绝文案（H4：仅陈述事实，原地 UTF-8 安全截断至 `MAX_DENIAL_MESSAGE_BYTES`）。
#[must_use]
pub fn format_factual_denial(tool_name: &str, source: &str, detail: &str) -> String {
    let mut raw = format!("Tool call `{tool_name}` was denied ({source}): {detail}");
    if raw.len() > MAX_DENIAL_MESSAGE_BYTES {
        let cut = truncate_utf8_bytes(&raw, MAX_DENIAL_MESSAGE_BYTES).len();
        raw.truncate(cut);
    }
    raw
}

fn build_flat_detail(
    purpose: Option<&str>,
    reasons: &[(Arc<str>, Arc<str>)],
    command: Option<&str>,
) -> Arc<str> {
    let mut out = String::new();
    if let Some(p) = purpose {
        out.push_str("Purpose: ");
        out.push_str(p);
    }
    for (title, body) in reasons {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(title);
        out.push_str(": ");
        out.push_str(body);
    }
    if let Some(cmd) = command {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("Preview:\n");
        out.push_str(cmd);
    }
    Arc::<str>::from(out)
}

fn deterministic_grant_id(
    tool_call_id: &str,
    turn: u32,
    ordinal: u32,
    offer_index: usize,
    rule: &PermissionRule,
) -> Arc<str> {
    let mut hasher = Hasher::new();
    hasher.update(b"aelita-grant-v1");
    hasher.update(tool_call_id.as_bytes());
    hasher.update(&turn.to_le_bytes());
    hasher.update(&ordinal.to_le_bytes());
    hasher.update(&(offer_index as u64).to_le_bytes());
    hash_rule(&mut hasher, rule);
    let hex = hasher.finalize().to_hex();
    let short = match hex.as_str().split_at_checked(16) {
        Some((head, _)) => head,
        None => hex.as_str(),
    };
    Arc::<str>::from(format!("grant_{short}"))
}

fn current_unix_ms() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => u64::try_from(dur.as_millis()).unwrap_or(u64::MAX),
        Err(err) => {
            tracing::warn!(error = %err, "system clock predates UNIX_EPOCH when stamping grant");
            0
        }
    }
}
