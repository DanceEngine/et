//! 单所有权零锁权限裁决引擎、审批写回与子 Agent 派生。

use crate::analyzer::{AnalyzerRegistry, GrantOffer, ToolAnalysis, build_default_tool_offer};
use crate::error::ToolPermissionError;
use crate::mode::{PermissionMode, PolicyLock};
use crate::review::{
    AutoReviewBreaker, AutoReviewer, DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS,
    DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS, DEFAULT_REVIEW_CONTEXT_MAX_CHARS, ReviewOutcome,
    ReviewRequest, neutralize_boundary_tags, project_review_context, truncate_utf8_bytes,
};
use crate::rule::{
    CompiledPolicy, PermissionRule, RuleAction, RuleLayer, hash_rule, validate_rule,
};
use crate::store::{PermissionStore, PersistedGrant, is_offer_persistable};
use crate::subagent::{
    SubagentPermissionSpec, narrow_tool_sets, resolve_subagent_mode, sanitize_subagent_rule,
};
use crate::{
    AdmissionDecision, AnswerResolution, GrantOfferView, MAX_DENIAL_MESSAGE_BYTES, PendingAsk,
    PermissionAnswer, PermissionCheckRequest, PermissionPrompt, ToolPermission,
};
use aelita_events::{ApprovalStage, Event, Observation, PermissionActor, PermissionDecision};
use aelita_tools::{ToolFilterPolicy, ToolKind};
use aelita_types::id::{ToolCallId, ToolName, TurnIndex};
use ahash::AHashSet;
use blake3::Hasher;
use smallvec::{SmallVec, smallvec};
use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_AUTO_ALLOW_READ_ONLY: bool = true;
pub const DEFAULT_USER_DENY_FEEDBACK: &str = "No feedback was provided";
pub const DEFAULT_CANCEL_REASON: &str = "The permission request did not complete";
const DEFAULT_MANAGED_DENY_DETAIL: &str = "blocked by managed policy rule";
const DEFAULT_POLICY_DENY_DETAIL: &str = "blocked by permission policy rule";
const DEFAULT_NON_INTERACTIVE_ASK_DETAIL: &str =
    "requires confirmation, unavailable in non-interactive mode";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionConfig {
    pub initial_mode: PermissionMode,
    pub policy_lock: PolicyLock,
    pub auto_allow_read_only: bool,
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

    pub fn set_mode(&mut self, next: PermissionMode) -> Result<(), ToolPermissionError> {
        self.config.policy_lock.check_mode(next)?;
        self.mode = next;
        Ok(())
    }

    pub fn replace_static_rules(
        &mut self,
        static_rules: impl IntoIterator<Item = PermissionRule>,
    ) -> Result<(), ToolPermissionError> {
        let mut combined: Vec<PermissionRule> = static_rules
            .into_iter()
            .filter(|r| r.layer != RuleLayer::Session)
            .collect();
        combined.extend(
            self.policy
                .rules()
                .filter(|r| r.layer == RuleLayer::Session)
                .cloned(),
        );
        self.policy = CompiledPolicy::compile(combined, &self.config.policy_lock)?;
        if self.store.is_some() {
            self.store_synced = false;
        }
        Ok(())
    }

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
            .filter(|r| r.layer != RuleLayer::User)
            .cloned()
            .collect();
        merged.extend(loaded.into_iter().map(|mut r| {
            r.layer = RuleLayer::User;
            r
        }));
        self.policy = CompiledPolicy::compile(merged, &self.config.policy_lock)?;
        self.store_synced = true;
        Ok(loaded_count)
    }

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
        let mut guard = rule.clone();
        guard.layer = RuleLayer::Session;
        self.policy.push_rule(guard, &self.config.policy_lock)?;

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

    #[must_use]
    pub fn export_tool_filter(&self) -> ToolFilterPolicy {
        self.policy
            .export_tool_filter(self.allowed_tools.as_ref(), &self.disallowed_tools)
    }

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
        let (child_allowed, child_disallowed) =
            narrow_tool_sets(self.allowed_tools.as_ref(), &self.disallowed_tools, spec);
        let mut child_config = self.config.clone();
        child_config.initial_mode = child_mode;
        child_config.policy_lock.forbid_persistence = true;

        let (mut child_policy, mut saw_static) = (self.policy.clone(), false);
        child_policy.extend_rules(
            spec.extra_rules
                .iter()
                .filter(|r| r.action != RuleAction::Allow)
                .map(|r| {
                    let s = sanitize_subagent_rule(r);
                    saw_static |= s.layer != RuleLayer::Session;
                    s
                }),
            &child_config.policy_lock,
        )?;
        if !self.config.policy_lock.forbid_persistence && !saw_static {
            child_policy.refresh_fingerprint(&child_config.policy_lock);
        }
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
        if let Some(obs) = self.observation.as_ref()
            && let Err(err) = obs.try_send(build())
        {
            tracing::warn!(error = %err, "failed to emit permission observation event");
        }
    }
    fn emit_requested(
        &self,
        req: &PermissionCheckRequest<'_>,
        stage: ApprovalStage,
        summary: impl FnOnce() -> Option<Arc<str>>,
    ) {
        self.emit_obs(|| Event::ToolPermissionRequested {
            turn: req.turn,
            tool_call_id: req.tool_use.id.clone(),
            tool_name: req.tool_use.name.clone(),
            ordinal: req.ordinal,
            input: req.tool_use.input.clone(),
            stage,
            summary: summary(),
        });
    }
    #[allow(clippy::too_many_arguments)]
    fn emit_decided(
        &self,
        turn: TurnIndex,
        ordinal: u32,
        tool_call_id: &ToolCallId,
        tool_name: &ToolName,
        actor: PermissionActor,
        decision: PermissionDecision,
        reason: impl FnOnce() -> Option<Arc<str>>,
    ) {
        self.emit_obs(|| Event::ToolPermissionDecided {
            turn,
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            ordinal,
            actor,
            decision,
            reason: reason(),
        });
    }
    fn emit_req_decided(
        &self,
        req: &PermissionCheckRequest<'_>,
        actor: PermissionActor,
        decision: PermissionDecision,
        reason: impl FnOnce() -> Option<Arc<str>>,
    ) {
        self.emit_decided(
            req.turn,
            req.ordinal,
            &req.tool_use.id,
            &req.tool_use.name,
            actor,
            decision,
            reason,
        );
    }
    fn deny_by_policy(
        &self,
        req: &PermissionCheckRequest<'_>,
        source: &str,
        detail: &str,
    ) -> AdmissionDecision {
        let why = format_factual_denial(req.tool_use.name.as_str(), source, detail);
        self.emit_req_decided(
            req,
            PermissionActor::Policy,
            PermissionDecision::Deny,
            || Some(Arc::from(why.as_str())),
        );
        AdmissionDecision::Deny {
            why,
            ends_turn: false,
        }
    }
    fn allow_by_policy(
        &self,
        req: &PermissionCheckRequest<'_>,
        decision: PermissionDecision,
        reason: impl FnOnce() -> Option<Arc<str>>,
    ) -> AdmissionDecision {
        self.emit_req_decided(req, PermissionActor::Policy, decision, reason);
        AdmissionDecision::Allow {
            actor: PermissionActor::Policy,
        }
    }
    fn check_subagent_tool_gate(&self, tool_name: &ToolName) -> Option<&'static str> {
        if self.disallowed_tools.contains(tool_name) {
            return Some("tool is explicitly disallowed for this agent");
        }
        self.allowed_tools
            .as_ref()
            .is_some_and(|a| !a.contains(tool_name))
            .then_some("tool is outside this agent's allowed tool list")
    }

    fn build_ask_decision(
        &self,
        req: &PermissionCheckRequest<'_>,
        mut analysis: ToolAnalysis,
        extra_reasons: Vec<(Arc<str>, Arc<str>)>,
        hook_allow_forbidden: bool,
    ) -> AdmissionDecision {
        if let Some(hook_reason) = req.hook_ask {
            analysis
                .reasons
                .push((Arc::from("PreToolUse Hook"), Arc::from(hook_reason)));
        }
        analysis.reasons.extend(extra_reasons);

        let hook_allow_forbidden = hook_allow_forbidden
            || analysis.force_human_only
            || req.hook_ask.is_some()
            || req.descriptor.is_some_and(|d| d.requires_user_interaction);

        let offers: SmallVec<[GrantOffer; 2]> = match analysis.grant_offers {
            Some(offers) => offers,
            None => smallvec![build_default_tool_offer(
                &req.tool_use.name,
                analysis.force_human_only
                    || req.descriptor.is_some_and(|d| d.requires_user_interaction),
            )],
        };
        let has_store = self.store.is_some();
        let (mut offer_views, mut signed_offers) = (
            Vec::with_capacity(offers.len()),
            Vec::with_capacity(offers.len()),
        );
        for (index, offer) in offers.into_iter().enumerate() {
            let persistable =
                is_offer_persistable(&offer, self.mode, &self.config.policy_lock, has_store);
            offer_views.push(GrantOfferView {
                index,
                label: Arc::clone(&offer.label),
                scope: offer.scope,
                persistable,
            });
            signed_offers.push((offer, persistable));
        }

        let title = Arc::<str>::from(format!("Approve `{}` tool call", req.tool_use.name));
        let detail = build_flat_detail(
            analysis.purpose.as_deref(),
            &analysis.reasons,
            analysis.command_preview.as_deref(),
        );
        self.emit_requested(req, ApprovalStage::HumanApproval, || {
            Some(Arc::clone(&title))
        });

        AdmissionDecision::Ask {
            pending: PendingAsk {
                turn: req.turn,
                ordinal: req.ordinal,
                tool_call_id: req.tool_use.id.clone(),
                tool_name: req.tool_use.name.clone(),
                grant_offers: signed_offers,
                hook_allow_forbidden,
            },
            prompt: Box::new(PermissionPrompt {
                title,
                detail,
                purpose: analysis.purpose,
                reasons: analysis.reasons,
                command: analysis.command_preview,
                grant_offers: offer_views,
            }),
        }
    }

    fn escalate_auto(
        &self,
        req: &PermissionCheckRequest<'_>,
        analysis: ToolAnalysis,
        title: &'static str,
        detail: impl Into<Arc<str>>,
    ) -> AdmissionDecision {
        self.build_ask_decision(req, analysis, vec![(Arc::from(title), detail.into())], true)
    }

    async fn run_auto_review(
        &mut self,
        req: &PermissionCheckRequest<'_>,
        analysis: ToolAnalysis,
    ) -> AdmissionDecision {
        if self.breaker.tripped {
            return self.escalate_auto(
                req,
                analysis,
                "Auto Review",
                "Circuit breaker tripped; escalating to manual approval",
            );
        }
        let Some(reviewer) = self.reviewer.as_ref() else {
            return self.escalate_auto(
                req,
                analysis,
                "Auto Review",
                "No auto reviewer configured; escalating to manual approval",
            );
        };
        self.emit_requested(req, ApprovalStage::AutomatedReview, || {
            analysis.purpose.as_ref().map(Arc::clone)
        });

        let review_req = ReviewRequest {
            turn: req.turn,
            tool_name: req.tool_use.name.clone(),
            tool_kind: req.descriptor.map(|d| d.kind),
            is_destructive: analysis.is_destructive,
            purpose: analysis.purpose.as_ref().map(neutralize_arc),
            command_preview: analysis.command_preview.as_ref().map(neutralize_arc),
            analyzer_reasons: analysis
                .reasons
                .iter()
                .map(|(k, v)| (neutralize_arc(k), neutralize_arc(v)))
                .collect(),
            trusted_transcript: project_review_context(
                req.context,
                self.config.review_context_max_chars,
            ),
        };
        match reviewer.review(&review_req, req.cancel).await {
            Ok(assessment) => match assessment.outcome {
                ReviewOutcome::Allow => {
                    self.breaker.record_allow();
                    self.emit_req_decided(
                        req,
                        PermissionActor::Reviewer,
                        PermissionDecision::AllowOnce,
                        || Some(assessment.rationale),
                    );
                    AdmissionDecision::Allow {
                        actor: PermissionActor::Reviewer,
                    }
                }
                ReviewOutcome::ManualReview => {
                    let tripped = self.breaker.record_denial();
                    self.emit_req_decided(
                        req,
                        PermissionActor::Reviewer,
                        PermissionDecision::Deny,
                        || Some(Arc::clone(&assessment.rationale)),
                    );
                    let mut extra = vec![(Arc::from("Auto Review"), assessment.rationale)];
                    if tripped {
                        extra.push((
                            Arc::from("Auto Review"),
                            Arc::from("Denial threshold reached; circuit breaker tripped"),
                        ));
                    }
                    self.build_ask_decision(req, analysis, extra, true)
                }
            },
            Err(err) => {
                tracing::warn!(error = %err, tool_name = %req.tool_use.name, "auto reviewer technical failure; failing closed to manual approval");
                self.escalate_auto(
                    req,
                    analysis,
                    "Auto Review Error",
                    format!("{err}; escalating to manual approval"),
                )
            }
        }
    }
}

impl ToolPermission for PermissionEngine {
    async fn request_tool_call(&mut self, req: PermissionCheckRequest<'_>) -> AdmissionDecision {
        if let Some(detail) = self.check_subagent_tool_gate(&req.tool_use.name) {
            return self.deny_by_policy(&req, "subagent policy", detail);
        }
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
        if summary.managed_action == Some(RuleAction::Deny) {
            return self.deny_by_policy(
                &req,
                "managed policy",
                summary
                    .managed_reason
                    .as_deref()
                    .unwrap_or(DEFAULT_MANAGED_DENY_DETAIL),
            );
        }
        if summary.action == Some(RuleAction::Deny) {
            return self.deny_by_policy(
                &req,
                "policy",
                summary
                    .reason
                    .as_deref()
                    .unwrap_or(DEFAULT_POLICY_DENY_DETAIL),
            );
        }

        let requires_user = req.descriptor.is_some_and(|d| d.requires_user_interaction);
        let locked_human_only = summary.managed_action == Some(RuleAction::HumanOnly);
        if locked_human_only
            || req.hook_ask.is_some()
            || analysis.force_human_only
            || requires_user
            || summary.action == Some(RuleAction::HumanOnly)
        {
            if matches!(
                self.mode,
                PermissionMode::ReadOnly | PermissionMode::DontAsk
            ) {
                return self.deny_by_policy(
                    &req,
                    "policy",
                    "human confirmation is required, which is unavailable in non-interactive mode",
                );
            }
            let extra = if let Some(reason) = summary.reason {
                vec![(Arc::from("Policy"), reason)]
            } else if locked_human_only || summary.action == Some(RuleAction::HumanOnly) {
                vec![(
                    Arc::from("Policy"),
                    Arc::from("Matched a human-only approval rule"),
                )]
            } else if requires_user || analysis.force_human_only {
                vec![(
                    Arc::from("Tool"),
                    Arc::from("Tool requires explicit human confirmation"),
                )]
            } else {
                Vec::new()
            };
            return self.build_ask_decision(&req, analysis, extra, true);
        }

        let is_read_only = analysis.effective_is_read_only(req.descriptor);
        if self.mode == PermissionMode::ReadOnly && !is_read_only {
            return self.deny_by_policy(
                &req,
                "read_only mode",
                "non-read-only tool call is blocked in read_only mode",
            );
        }
        match summary.action {
            Some(RuleAction::Ask) => {
                if matches!(
                    self.mode,
                    PermissionMode::ReadOnly | PermissionMode::DontAsk
                ) {
                    return self.deny_by_policy(
                        &req,
                        "policy",
                        summary
                            .reason
                            .as_deref()
                            .unwrap_or(DEFAULT_NON_INTERACTIVE_ASK_DETAIL),
                    );
                }
                let extra = match summary.reason {
                    Some(r) => vec![(Arc::from("Policy"), r)],
                    None => Vec::new(),
                };
                return self.build_ask_decision(&req, analysis, extra, false);
            }
            Some(RuleAction::Allow) => {
                let decision = match summary.layer {
                    Some(RuleLayer::Session) => PermissionDecision::AllowSession,
                    Some(RuleLayer::Managed | RuleLayer::Project | RuleLayer::User) => {
                        PermissionDecision::AllowAlways
                    }
                    None => PermissionDecision::AllowOnce,
                };
                return self.allow_by_policy(&req, decision, || summary.reason);
            }
            Some(RuleAction::Deny | RuleAction::HumanOnly) | None => {}
        }

        if self.mode == PermissionMode::Bypass {
            return self.allow_by_policy(&req, PermissionDecision::AllowOnce, || {
                Some(Arc::from("allowed by bypass mode"))
            });
        }
        if self.mode == PermissionMode::AcceptEdits
            && !analysis.is_destructive
            && req
                .descriptor
                .is_some_and(|d| matches!(d.kind, ToolKind::Edit | ToolKind::Write))
        {
            return self.allow_by_policy(&req, PermissionDecision::AllowOnce, || {
                Some(Arc::from("allowed by accept_edits mode"))
            });
        }
        if is_read_only && self.config.auto_allow_read_only {
            let reason = if self.mode == PermissionMode::ReadOnly {
                "read-only tool allowed in read_only mode"
            } else {
                "read-only tool auto-allowed"
            };
            return self.allow_by_policy(&req, PermissionDecision::AllowOnce, || {
                Some(Arc::from(reason))
            });
        }
        match self.mode {
            PermissionMode::ReadOnly => self.deny_by_policy(
                &req,
                "read_only mode",
                "no allow rule matched and auto_allow_read_only is disabled",
            ),
            PermissionMode::DontAsk => self.deny_by_policy(
                &req,
                "dont_ask mode",
                "no allow rule matched and interactive prompts are disabled",
            ),
            PermissionMode::Auto => self.run_auto_review(&req, analysis).await,
            PermissionMode::Default | PermissionMode::AcceptEdits | PermissionMode::Bypass => {
                self.build_ask_decision(&req, analysis, Vec::new(), false)
            }
        }
    }

    async fn record_answer(
        &mut self,
        pending: PendingAsk,
        answer: PermissionAnswer,
        cancel: &CancellationToken,
    ) -> Result<AnswerResolution, ToolPermissionError> {
        let (decision, res) = match answer {
            PermissionAnswer::AllowOnce => {
                (PermissionDecision::AllowOnce, AnswerResolution::Allowed)
            }
            PermissionAnswer::AllowSession { offer_index } => {
                if let Some(idx) = offer_index {
                    let (offer, _) = take_offer(pending.grant_offers, idx)?;
                    let mut rule = offer.rule;
                    rule.layer = RuleLayer::Session;
                    self.policy.push_rule(rule, &self.config.policy_lock)?;
                }
                (PermissionDecision::AllowSession, AnswerResolution::Allowed)
            }
            PermissionAnswer::AllowAlways { offer_index } => {
                let (offer, signed) = take_offer(pending.grant_offers, offer_index)?;
                let Some(store) = self.store.as_ref() else {
                    return Err(ToolPermissionError::GrantNotPersistable { index: offer_index });
                };
                if !(signed
                    && is_offer_persistable(&offer, self.mode, &self.config.policy_lock, true))
                {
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
                store
                    .save_grant(&grant, cancel)
                    .await
                    .map_err(ToolPermissionError::StoreWrite)?;
                self.policy
                    .push_rule(grant.rule, &self.config.policy_lock)?;
                (PermissionDecision::AllowAlways, AnswerResolution::Allowed)
            }
            PermissionAnswer::Deny {
                feedback,
                ends_turn,
            } => {
                let raw = match feedback.as_deref() {
                    Some(t) if !t.trim().is_empty() => t.trim(),
                    _ => DEFAULT_USER_DENY_FEEDBACK,
                };
                let why = format_factual_denial(pending.tool_name.as_str(), "user", raw);
                (
                    PermissionDecision::Deny,
                    AnswerResolution::Denied { why, ends_turn },
                )
            }
            PermissionAnswer::Cancel => {
                return Ok(AnswerResolution::Cancelled {
                    why: DEFAULT_CANCEL_REASON.to_owned(),
                });
            }
        };
        self.emit_decided(
            pending.turn,
            pending.ordinal,
            &pending.tool_call_id,
            &pending.tool_name,
            PermissionActor::User,
            decision,
            || match &res {
                AnswerResolution::Denied { why, .. } => Some(Arc::from(why.as_str())),
                _ => None,
            },
        );
        Ok(res)
    }

    fn emits_observation_to(&self, obs: &Observation) -> bool {
        self.observation
            .as_ref()
            .is_some_and(|own| own.same_channel(obs))
    }
}

#[must_use]
pub fn format_factual_denial(tool_name: &str, source: &str, detail: &str) -> String {
    let mut raw = format!("Tool call `{tool_name}` was denied ({source}): {detail}");
    if raw.len() > MAX_DENIAL_MESSAGE_BYTES {
        let cut = truncate_utf8_bytes(&raw, MAX_DENIAL_MESSAGE_BYTES).len();
        raw.truncate(cut);
    }
    raw
}

fn take_offer(
    offers: Vec<(GrantOffer, bool)>,
    index: usize,
) -> Result<(GrantOffer, bool), ToolPermissionError> {
    let available = offers.len();
    offers
        .into_iter()
        .nth(index)
        .ok_or(ToolPermissionError::InvalidGrantOffer { index, available })
}

fn neutralize_arc(input: &Arc<str>) -> Arc<str> {
    match neutralize_boundary_tags(input) {
        Cow::Borrowed(_) => Arc::clone(input),
        Cow::Owned(owned) => Arc::from(owned),
    }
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
    let short = hex
        .as_str()
        .split_at_checked(16)
        .map_or(hex.as_str(), |(head, _)| head);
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
