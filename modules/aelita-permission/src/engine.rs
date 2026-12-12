//! 单所有权会话持有权限状态。每次检查在本库内完成分析、裁决、交互与回写。

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;

use aelita_tools::{ToolDescriptor, ToolRegistry};
use aelita_types::basic_types::{ToolDenialSource, ToolUse};
use aelita_types::context::Context;
use aelita_types::id::ToolName;
use aelita_types::truncate_bytes;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::review::{ReviewState, transcript};
use crate::rule::{CompiledRule, Rules, evaluate};
use crate::store::{contains_secret_material, grant_offers};
use crate::subagent::narrow_tool_sets;
use crate::{
    Access, AnalyzerRegistry, ApprovedBy, AutoReviewError, AutoReviewer, Decision, Denial,
    GrantOffer, PermissionAnswer, PermissionMode, PermissionRequest, PermissionRule,
    PermissionStore, PersistedGrant, PolicyLock, ReviewRequest, RuleAction, RuleLayer,
    SubagentPermissionSpec, ToolAnalysis, ToolPermissionError, ToolSelector,
};

const DEFAULT_AUTO_ALLOW_READ_ONLY: bool = true;
const DEFAULT_LIVE_STORE_QUERY: bool = false;
const DEFAULT_CONSECUTIVE_DENIALS: u32 = 3;
const DEFAULT_TOTAL_DENIALS: u32 = 20;
const DEFAULT_REVIEW_CONTEXT_CHARS: usize = 16_000;
const DEFAULT_USER_DENIAL: &str = "用户拒绝了本次调用";
const DEFAULT_RULE_DENIAL: &str = "权限规则禁止本次操作";
const DEFAULT_RULE_CONFIRMATION: &str = "策略要求人工确认";
const MAX_DENIAL_MESSAGE_BYTES: usize = 1_024;

#[derive(Debug)]
pub struct PermissionConfig {
    pub mode: PermissionMode,
    pub policy_lock: PolicyLock,
    pub auto_allow_read_only: bool,
    pub live_store_query: bool,
    /// 阈值为零时不按该项熔断。
    pub max_consecutive_auto_denials: u32,
    pub max_total_auto_denials: u32,
    pub review_context_max_chars: usize,
    pub allowed_tools: Option<HashSet<ToolName>>,
    pub disallowed_tools: HashSet<ToolName>,
}

impl Default for PermissionConfig {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Default,
            policy_lock: PolicyLock::default(),
            auto_allow_read_only: DEFAULT_AUTO_ALLOW_READ_ONLY,
            live_store_query: DEFAULT_LIVE_STORE_QUERY,
            max_consecutive_auto_denials: DEFAULT_CONSECUTIVE_DENIALS,
            max_total_auto_denials: DEFAULT_TOTAL_DENIALS,
            review_context_max_chars: DEFAULT_REVIEW_CONTEXT_CHARS,
            allowed_tools: None,
            disallowed_tools: HashSet::new(),
        }
    }
}

/// 分开保存规则的来源，重载存储不能删除调用方显式配置的 User 规则。
pub struct PermissionSession {
    config: PermissionConfig,
    analyzers: AnalyzerRegistry,
    policy: Rules,
    stored: Rules,
    local: Rules,
    store: Option<Arc<dyn PermissionStore>>,
    store_synced: bool,
    inherited: bool,
    review: ReviewState,
}

impl PermissionSession {
    pub fn try_new(
        config: PermissionConfig,
        rules: impl IntoIterator<Item = PermissionRule>,
        analyzers: AnalyzerRegistry,
        store: Option<Arc<dyn PermissionStore>>,
    ) -> Result<Self, ToolPermissionError> {
        config.policy_lock.check_mode(config.mode)?;
        Ok(Self {
            config,
            analyzers,
            policy: Rules::compile(rules)?,
            stored: Rules::default(),
            local: Rules::default(),
            store_synced: store.is_none(),
            store,
            inherited: false,
            review: ReviewState::default(),
        })
    }

    pub fn set_mode(&mut self, mode: PermissionMode) -> Result<(), ToolPermissionError> {
        self.config.policy_lock.check_mode(mode)?;
        self.config.mode = mode;
        Ok(())
    }

    pub fn replace_static_rules(
        &mut self,
        rules: impl IntoIterator<Item = PermissionRule>,
    ) -> Result<(), ToolPermissionError> {
        if self.inherited {
            return Err(ToolPermissionError::PolicyLocked(
                "子会话不能替换继承的策略",
            ));
        }
        self.policy = Rules::compile(rules)?;
        Ok(())
    }

    /// 供工具目录筛选候选。参数级限制要等工具调用到达才可判断。
    pub fn allows_tool(&self, tool: &ToolDescriptor) -> bool {
        self.in_scope(&tool.spec().name)
            && !self.policy.excludes(tool)
            && !self.stored.excludes(tool)
            && !self.local.excludes(tool)
    }

    fn in_scope(&self, name: &ToolName) -> bool {
        !self.config.disallowed_tools.contains(name)
            && self
                .config
                .allowed_tools
                .as_ref()
                .is_none_or(|set| set.contains(name))
    }

    pub fn fork_for_subagent(
        &self,
        spec: &SubagentPermissionSpec,
    ) -> Result<Self, ToolPermissionError> {
        let mode = self
            .config
            .policy_lock
            .clamp_mode(spec.effective_mode(self.config.mode));
        let (allowed_tools, disallowed_tools) = narrow_tool_sets(
            self.config.allowed_tools.as_ref(),
            &self.config.disallowed_tools,
            spec,
        );
        let config = PermissionConfig {
            mode,
            allowed_tools,
            disallowed_tools,
            policy_lock: PolicyLock {
                max_mode: Some(mode),
                forbid_persistence: true,
                ..self.config.policy_lock
            },
            ..self.config
        };
        let mut policy = self.policy.clone();
        for rule in &spec.extra_rules {
            if rule.action == RuleAction::Allow {
                continue;
            }
            let mut extra = rule.clone();
            extra.layer = RuleLayer::Project;
            policy.insert(CompiledRule::compile(extra)?);
        }
        Ok(Self {
            config,
            policy,
            analyzers: self.analyzers.clone(),
            stored: self.stored.clone(),
            local: self.local.clone(),
            store: self.store.as_ref().map(Arc::clone),
            store_synced: self.store_synced,
            inherited: true,
            review: self.review.clone(),
        })
    }

    pub async fn reload_from_store(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<usize, ToolPermissionError> {
        let store = self.store.as_ref().ok_or(ToolPermissionError::NoStore)?;
        self.store_synced = false;
        let mut rules = store
            .load_rules(cancel)
            .await
            .map_err(ToolPermissionError::StoreQuery)?;
        for rule in &mut rules {
            rule.layer = RuleLayer::User;
        }
        let count = rules.len();
        self.stored = Rules::compile(rules)?;
        self.store_synced = true;
        Ok(count)
    }

    /// 拒绝先在当前会话生效。写入失败或 future 被取消时保留限制。
    pub async fn add_persistent_deny_rule(
        &mut self,
        mut rule: PermissionRule,
        cancel: &CancellationToken,
    ) -> Result<PersistedGrant, ToolPermissionError> {
        if self.config.policy_lock.forbid_persistence || self.config.mode == PermissionMode::Bypass
        {
            return Err(ToolPermissionError::PolicyLocked("禁止持久化"));
        }
        let store = self.store.as_ref().ok_or(ToolPermissionError::NoStore)?;
        rule.action = RuleAction::Deny;
        rule.layer = RuleLayer::User;
        if rule.reason.as_deref().is_some_and(contains_secret_material)
            || rule
                .target
                .as_ref()
                .is_some_and(|t| contains_secret_material(t.pattern.value()))
        {
            return Err(ToolPermissionError::PolicyLocked("规则含凭据，不能持久化"));
        }
        let grant = PersistedGrant::new(rule);
        let entry = CompiledRule::compile(grant.rule.clone())?;
        self.local.insert(entry.clone());
        store
            .save_grant(&grant, cancel)
            .await
            .map_err(ToolPermissionError::StoreWrite)?;
        self.stored.insert(entry);
        self.local.remove_denial(&grant.rule);
        Ok(grant)
    }
}

/// 一轮内借用同一工具目录、会话历史和审批服务。调用方逐次只传最终的 ToolUse。
pub struct PermissionEngine<'a> {
    pub session: &'a mut PermissionSession,
    pub tools: &'a ToolRegistry,
    pub history: &'a Context,
    pub cancel: &'a CancellationToken,
    pub approvals: Option<&'a mpsc::Sender<PermissionRequest>>,
    pub reviewer: Option<&'a dyn AutoReviewer>,
}

impl PermissionEngine<'_> {
    /// 唯一的执行前检查入口。取消覆盖存储查询、自动审查、审批排队和等待答复。
    pub async fn check(&mut self, call: &ToolUse) -> Result<Decision, ToolPermissionError> {
        if self.cancel.is_cancelled() {
            return Ok(cancelled());
        }
        let Some(tool) = self.tools.get(call.name.as_str()) else {
            return Ok(denied("工具未在本轮目录中注册"));
        };
        let session = &mut *self.session;
        if !session.in_scope(&tool.spec().name) {
            return Ok(denied("当前策略禁止使用该工具"));
        }
        if !session.store_synced || (session.config.live_store_query && session.store.is_some()) {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Ok(cancelled()),
                loaded = session.reload_from_store(self.cancel) => { loaded?; }
            }
        }

        let mut analysis = session.analyzers.analyze(tool, &call.input)?;
        let rule = evaluate(
            [&session.policy, &session.stored, &session.local],
            tool,
            analysis.access,
            &analysis.targets,
        );
        let config = &session.config;
        let (reason, reusable) = match (adjudicate(config, rule, &analysis), self.reviewer) {
            (Gate::Final(decision), _) => return Ok(decision),
            (Gate::Confirm(reason), _) => (reason, false),
            (Gate::Ask, _) => (Arc::from("需要确认本次工具调用"), true),
            (Gate::Review, None) => (Arc::from("未配置自动审查器"), false),
            (Gate::Review, Some(_)) if session.review.tripped(config) => {
                (Arc::from("自动审查已达到拒绝次数上限"), false)
            }
            (Gate::Review, Some(reviewer)) => {
                let review = ReviewRequest {
                    tool_name: &tool.spec().name,
                    source: &tool.metadata().source,
                    access: analysis.access,
                    input: &call.input,
                    targets: &analysis.targets,
                    purpose: analysis.purpose.as_deref(),
                    preview: analysis.preview.as_deref(),
                    transcript: transcript(self.history, config.review_context_max_chars),
                };
                let outcome = tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return Ok(cancelled()),
                    result = auto_review(reviewer, &mut session.review, &review, self.cancel) => result,
                };
                match outcome {
                    ControlFlow::Break(decision) => return Ok(decision),
                    ControlFlow::Continue(reason) => (reason, false),
                }
            }
        };

        let Some(sender) = self.approvals else {
            return Ok(denied(&reason));
        };
        let offers: Arc<[GrantOffer]> = if reusable {
            grant_offers(
                &mut analysis,
                session.store.is_some()
                    && !config.policy_lock.forbid_persistence
                    && config.mode != PermissionMode::Bypass,
            )
        } else {
            Vec::new()
        }
        .into();
        let (request, answer) = prepare_approval(tool, call, analysis, reason, offers);
        let access = request.access;
        let offers = Arc::clone(&request.offers);
        let reply = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Ok(cancelled()),
            result = async {
                sender.send(request).await.map_err(|_closed| ToolPermissionError::ApprovalClosed)?;
                Ok::<_, ToolPermissionError>(answer.await?)
            } => result?,
        };
        if self.cancel.is_cancelled() {
            return Ok(cancelled());
        }
        session
            .apply_answer(tool, access, &offers, reply, self.cancel)
            .await
    }
}

/// 将本次分析转换为审批界面可以持有的数据，等待期间不保留对工具参数的借用。
fn prepare_approval(
    tool: &ToolDescriptor,
    call: &ToolUse,
    analysis: ToolAnalysis<'_>,
    reason: Arc<str>,
    offers: Arc<[GrantOffer]>,
) -> (PermissionRequest, oneshot::Receiver<PermissionAnswer>) {
    let (respond_to, answer) = oneshot::channel();
    let request = PermissionRequest {
        call: ToolUse::new(
            call.id.clone(),
            tool.spec().name.clone(),
            call.input.clone(),
        ),
        source: tool.metadata().source.clone(),
        access: analysis.access,
        reason,
        purpose: analysis.purpose,
        preview: analysis.preview,
        offers,
        respond_to,
    };
    (request, answer)
}

impl PermissionSession {
    /// 只按本次签发的选项生成规则，审批端没有写入任意规则的入口。
    async fn apply_answer(
        &mut self,
        tool: &ToolDescriptor,
        access: Access,
        offers: &[GrantOffer],
        reply: PermissionAnswer,
        cancel: &CancellationToken,
    ) -> Result<Decision, ToolPermissionError> {
        let (index, persistent) = match reply {
            PermissionAnswer::AllowOnce => return Ok(Decision::Execute(ApprovedBy::UserOnce)),
            PermissionAnswer::Cancel => return Ok(cancelled()),
            PermissionAnswer::Deny(denial) => {
                let reason = denial
                    .feedback
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_USER_DENIAL);
                return Ok(Decision::DoNotExecute(Denial {
                    source: ToolDenialSource::User,
                    reason: truncate_bytes(reason, MAX_DENIAL_MESSAGE_BYTES).to_owned(),
                    ends_turn: denial.ends_turn,
                }));
            }
            PermissionAnswer::AllowSession(index) => (index, false),
            PermissionAnswer::AllowAlways(index) => (index, true),
        };
        let Some(GrantOffer {
            target,
            persistable,
        }) = offers.get(index)
        else {
            return Err(ToolPermissionError::InvalidGrantOffer(index, offers.len()));
        };
        if persistent && !persistable {
            return Err(ToolPermissionError::GrantNotPersistable(index));
        }
        let rule = PermissionRule {
            action: RuleAction::Allow,
            layer: if persistent {
                RuleLayer::User
            } else {
                RuleLayer::Session
            },
            tool: ToolSelector::Grant(
                tool.metadata().source.clone(),
                tool.spec().name.clone(),
                access,
            ),
            target: target.clone(),
            reason: None,
        };
        if !persistent {
            self.local.insert(CompiledRule::compile(rule)?);
            return Ok(Decision::Execute(ApprovedBy::UserSession));
        }
        // 永久允许先写存储，成功后再加入当前快照。
        let store = self.store.as_ref().ok_or(ToolPermissionError::NoStore)?;
        let entry = CompiledRule::compile(rule.clone())?;
        let grant = PersistedGrant::new(rule);
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(cancelled()),
            result = store.save_grant(&grant, cancel) => result.map_err(ToolPermissionError::StoreWrite)?,
        }
        if cancel.is_cancelled() {
            return Ok(cancelled());
        }
        self.stored.insert(entry);
        Ok(Decision::Execute(ApprovedBy::UserAlways))
    }
}

enum Gate {
    Final(Decision),
    Confirm(Arc<str>),
    Ask,
    Review,
}

/// 先处理不可绕过的限制，再判断显式允许和模式豁免。强制确认不签发可复用授权。
fn adjudicate(
    config: &PermissionConfig,
    rule: Option<&PermissionRule>,
    analysis: &ToolAnalysis<'_>,
) -> Gate {
    let mode = config.mode;
    let interactive = ![PermissionMode::ReadOnly, PermissionMode::DontAsk].contains(&mode);
    let confirm = |reason: &str| {
        if interactive {
            Gate::Confirm(Arc::from(reason))
        } else {
            Gate::Final(denied(reason))
        }
    };
    match (
        analysis.hard_deny.as_deref(),
        rule,
        analysis.human_only.as_deref(),
    ) {
        (Some(reason), _, _) => Gate::Final(denied(reason)),
        (
            None,
            Some(PermissionRule {
                action: RuleAction::Deny,
                reason,
                ..
            }),
            _,
        ) => Gate::Final(denied(reason.as_deref().unwrap_or(DEFAULT_RULE_DENIAL))),
        (None, _, _) if mode == PermissionMode::ReadOnly && analysis.access != Access::ReadOnly => {
            Gate::Final(denied("只读模式禁止该操作"))
        }
        (None, _, Some(reason)) => confirm(reason),
        (
            None,
            Some(PermissionRule {
                action: RuleAction::HumanOnly | RuleAction::Ask,
                reason,
                ..
            }),
            None,
        ) => confirm(reason.as_deref().unwrap_or(DEFAULT_RULE_CONFIRMATION)),
        (
            None,
            Some(PermissionRule {
                action: RuleAction::Allow,
                layer,
                ..
            }),
            None,
        ) => Gate::Final(Decision::Execute(ApprovedBy::Rule(*layer))),
        (None, None, None) => mode_decision(config, analysis.access, interactive),
    }
}

fn mode_decision(config: &PermissionConfig, access: Access, interactive: bool) -> Gate {
    let mode = config.mode;
    if mode == PermissionMode::Bypass
        || (mode == PermissionMode::AcceptEdits && access == Access::Edit)
        || (config.auto_allow_read_only && access == Access::ReadOnly)
    {
        return Gate::Final(Decision::Execute(ApprovedBy::Mode(mode)));
    }
    if !interactive {
        return Gate::Final(denied("当前模式不允许交互审批，且没有匹配的授权"));
    }
    if mode == PermissionMode::Auto {
        if access == Access::Destructive {
            return Gate::Confirm(Arc::from("破坏性操作需要人工确认"));
        }
        return Gate::Review;
    }
    Gate::Ask
}

async fn auto_review(
    reviewer: &dyn AutoReviewer,
    state: &mut ReviewState,
    request: &ReviewRequest<'_>,
    cancel: &CancellationToken,
) -> ControlFlow<Decision, Arc<str>> {
    if request.transcript.is_empty() {
        return ControlFlow::Continue(Arc::from("缺少完整的用户授权上下文"));
    }
    if request.contains_credentials() {
        return ControlFlow::Continue(Arc::from("审查内容含凭据，需要人工确认"));
    }
    match reviewer.review(request, cancel).await {
        Ok(assessment) => {
            let approved = assessment.permits();
            state.record(approved);
            if approved {
                ControlFlow::Break(Decision::Execute(ApprovedBy::Reviewer(assessment)))
            } else {
                ControlFlow::Continue(assessment.rationale)
            }
        }
        Err(AutoReviewError::Cancelled) => ControlFlow::Break(cancelled()),
        Err(error) => ControlFlow::Continue(Arc::from(format!("自动审查未完成，{error}"))),
    }
}

fn denied(reason: &str) -> Decision {
    Decision::DoNotExecute(Denial {
        source: ToolDenialSource::PermissionCheck,
        reason: truncate_bytes(reason, MAX_DENIAL_MESSAGE_BYTES).to_owned(),
        ends_turn: false,
    })
}

fn cancelled() -> Decision {
    Decision::DoNotExecute(Denial {
        source: ToolDenialSource::Cancelled,
        reason: "本次工具调用已取消".to_owned(),
        ends_turn: false,
    })
}
