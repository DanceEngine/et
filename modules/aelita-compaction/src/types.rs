//! 跨版本共享的核心数据结构：模型窗口画像、水位评估、状态追踪、请求与结果契约。

use std::borrow::Cow;
use std::sync::Arc;

use aelita_events::{CompactionKind, CompactionTrigger};
use aelita_protocol_serialization::ToolDefSource;
use aelita_sampler::Endpoint;
use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::context::ConversationItem;
use aelita_types::id::{
    CompactionSummaryText, ContextWindow, DurationMs, EndpointUrl, MaxOutputTokens, ModelId,
    Timestamp, ToolCallId, ToolName,
};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::{ApiProtocol, Usage};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::reconstruct::ReconstructionSnapshot;
use crate::util::guard::{CompactionGuard, RapidRefillTracker};
use crate::util::token::{reseed_tokens_after_compaction, usage_anchor_tokens};
use crate::version::CompactionVersion;

/// OpenAI Responses / Chat Completions 默认最大请求体字节上限（50 MiB）。
pub const DEFAULT_OPENAI_MAX_REQUEST_BYTES: u64 = 50 * 1024 * 1024;

/// Anthropic Messages 默认最大请求体字节上限（30 MB）。
pub const DEFAULT_ANTHROPIC_MAX_REQUEST_BYTES: u64 = 30_000_000;

/// 上游端点支持的服务端原生压缩能力。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeCompactionCapability {
    /// 不支持服务端原生压缩，走本地摘要压缩。
    #[default]
    None,
    /// OpenAI Responses V2：同端点追加 `compaction_trigger` 复用前缀缓存。
    ResponsesTrigger,
    /// OpenAI Responses V1：独立 `/v1/responses/compact` 端点。
    ResponsesEndpoint,
    /// Anthropic Messages 原生 `compaction` 摘要指令。
    AnthropicMessages,
}

/// 驱动水位判定与压缩路由的模型窗口及能力画像。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelWindowSpec {
    pub model_id: ModelId,
    pub protocol: ApiProtocol,
    pub endpoint_url: EndpointUrl,
    pub context_window: ContextWindow,
    pub max_output_tokens: MaxOutputTokens,
    /// 启发式估算的字节/token 比；默认 `4`，高密度 BPE 模型可设为 `3`。
    pub bytes_per_token: u64,
    pub native_compaction: NativeCompactionCapability,
    /// 模型是否支持图像输入。
    pub supports_vision: bool,
    /// 可选显式请求体字节上限；为 `None` 时按协议默认值兜底。
    pub max_request_bytes: Option<u64>,
    /// 模型压缩格式指纹（切换变化时触发预压缩）。
    pub compaction_hash: Option<Arc<str>>,
}

impl ModelWindowSpec {
    /// 构造带协议默认值的模型窗口画像。
    #[must_use]
    pub fn new(
        model_id: ModelId,
        protocol: ApiProtocol,
        endpoint_url: EndpointUrl,
        context_window: ContextWindow,
        max_output_tokens: MaxOutputTokens,
    ) -> Self {
        Self {
            model_id,
            protocol,
            endpoint_url,
            context_window,
            max_output_tokens,
            bytes_per_token: BYTES_PER_TOKEN,
            native_compaction: NativeCompactionCapability::None,
            supports_vision: true,
            max_request_bytes: None,
            compaction_hash: None,
        }
    }

    /// 返回生效的请求体最大字节数上限。
    #[must_use]
    pub fn effective_max_request_bytes(&self) -> u64 {
        self.max_request_bytes.unwrap_or(match self.protocol {
            ApiProtocol::AnthropicMessages => DEFAULT_ANTHROPIC_MAX_REQUEST_BYTES,
            ApiProtocol::OpenAiResponses | ApiProtocol::OpenAiChatCompletions => {
                DEFAULT_OPENAI_MAX_REQUEST_BYTES
            }
        })
    }

    /// 返回生效的正整数估算字节比（配置为 0 时回落到 `BYTES_PER_TOKEN`）。
    #[must_use]
    pub fn effective_bytes_per_token(&self) -> u64 {
        if self.bytes_per_token == 0 {
            BYTES_PER_TOKEN
        } else {
            self.bytes_per_token
        }
    }
}

/// 自动压缩阈值统计作用域。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThresholdScope {
    /// 统计完整活跃上下文（默认）。
    #[default]
    Total,
    /// 仅统计扣除初始前缀 prefill 后的增量正文。
    BodyAfterPrefix,
}

/// 五级上下文窗口水位状态（按严峻度由低到高有序：`Ok < Prefire < Warn < Compact < Blocked`）。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WindowLevel {
    #[default]
    Ok,
    /// 达到后台预压缩水位（默认 70%），可异步起飞预压缩。
    Prefire,
    /// 逼近主动压缩阈值（默认距压缩线 20K tokens），用于告警或预刷写记忆。
    Warn,
    /// 达到主动压缩阈值（默认 92% 且留 13K 缓冲）。
    Compact,
    /// 达到硬阻塞水位（距硬有效窗口 3K tokens），禁止直接发包。
    Blocked,
}

/// 单次水位评估结果快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowStatus {
    pub level: WindowLevel,
    pub active_tokens: u64,
    pub scope_tokens: u64,
    pub effective_window: u64,
    pub hard_effective_window: u64,
    pub compact_threshold: u64,
    pub prefire_threshold: u64,
    pub warn_threshold: u64,
    pub blocking_threshold: u64,
    pub free_tokens: u64,
    pub usage_percent: u8,
}

/// 最近一次成功模型响应建立的实测 Token 锚点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageAnchor {
    pub reported_tokens: u64,
    pub covered_item_count: usize,
    pub estimate_at_anchor: u64,
    pub includes_reasoning: bool,
}

/// 会话级 Token 占用追踪器（无锁单所有权）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTracker {
    pub anchor: Option<UsageAnchor>,
    pub prefill_tokens: Option<u64>,
    /// 已被常规模型推理采样过的历史条目长度（压缩与重放绝不推进）。
    pub sampled_through_len: usize,
}

impl TokenTracker {
    /// 记录一次成功模型响应的实测用量并推进锚点。
    pub fn record_response_usage(
        &mut self,
        usage: &Usage,
        covered_item_count: usize,
        estimate_at_anchor: u64,
        includes_reasoning: bool,
    ) {
        let reported_tokens = usage_anchor_tokens(usage);
        if self.prefill_tokens.is_none() && usage.prompt_tokens > 0 {
            self.prefill_tokens = Some(usage.prompt_tokens);
        }
        self.anchor = Some(UsageAnchor {
            reported_tokens,
            covered_item_count,
            estimate_at_anchor,
            includes_reasoning,
        });
    }

    /// 常规推理发包后推进已采样游标。
    pub fn mark_sampled(&mut self, item_count: usize) {
        if item_count > self.sampled_through_len {
            self.sampled_through_len = item_count;
        }
    }

    /// 压缩替换上下文后，以服务端比率重播公式重建初始估算锚点。
    ///
    /// `preserved_unsampled_items` 为压缩后尾部保留的未采样条目数：
    /// `sampled_through_len` 绝不推进越过未采样条目，确保二次压缩时未消费跨 Agent 邮件不丢失。
    pub fn reseed_after_compaction(
        &mut self,
        new_item_count: usize,
        preserved_unsampled_items: usize,
        new_base_estimate: u64,
        pre_compaction_total: u64,
    ) {
        let estimate_at_last = self.anchor.map_or(0, |a| a.estimate_at_anchor);
        let reseeded = reseed_tokens_after_compaction(
            new_base_estimate,
            pre_compaction_total,
            estimate_at_last,
        );
        self.anchor = Some(UsageAnchor {
            reported_tokens: reseeded,
            covered_item_count: new_item_count,
            estimate_at_anchor: new_base_estimate,
            includes_reasoning: true,
        });
        self.prefill_tokens = Some(reseeded);
        let max_sampled = new_item_count.saturating_sub(preserved_unsampled_items);
        self.sampled_through_len = self.sampled_through_len.min(max_sampled);
    }

    /// 收到服务端溢出错误时将占用置满至 `context_window`，确保下一轮触发主动压缩。
    pub fn mark_context_full(&mut self, context_window: u64, current_item_count: usize) {
        let estimate_at_anchor = self.anchor.map_or(context_window, |a| a.estimate_at_anchor);
        self.anchor = Some(UsageAnchor {
            reported_tokens: context_window,
            covered_item_count: current_item_count,
            estimate_at_anchor,
            includes_reasoning: false,
        });
    }
}

/// 模型切换预检触发压缩的具体原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSwitchReason {
    /// 上下文含异构端点/协议且无便携摘要的原生压缩状态。
    IncompatibleNativeState,
    /// 目标模型窗口更小且当前占用已超出目标模型阈值或窗口。
    WindowDownshift,
    /// 模型压缩格式指纹变化。
    CompactionHashChanged,
}

/// 跨模型 / 跨厂商切换预检动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ModelSwitchAction {
    /// 无需预压缩，可直接切换。
    None,
    /// 需先以原模型生成便携摘要压缩，再切换至目标模型。
    PreCompactPortable { reason: ModelSwitchReason },
}

/// 单会话压缩运行期可变状态（归属调用方单任务独占，零锁，按 C4 故意不派生 `Clone`）。
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionState {
    /// 上下文版本号（压缩替换或回滚时递增，用于后台预压缩一致性校验）。
    pub context_version: u64,
    /// 本会话累计完成的压缩次数。
    pub compaction_count: u32,
    /// 当前连续被动溢出压缩 Pass 计数（正常响应、回滚或手动压缩后清零）。
    pub overflow_pass: u8,
    pub tracker: TokenTracker,
    pub guard: CompactionGuard,
    pub rapid_refill: RapidRefillTracker,
    pub last_compacted_at: Option<Timestamp>,
    pub last_compaction_hash: Option<Arc<str>>,
}

impl CompactionState {
    /// 回合开始时清除仅本回合有效的瞬态抑制。
    pub fn on_turn_start(&mut self) {
        self.guard.on_turn_start();
    }

    /// 普通回合正常结束后递增压缩间隔回合计数。
    pub fn on_turn_completed(&mut self) {
        self.rapid_refill.on_turn_completed();
    }

    /// 主推理请求返回 HTTP 200 成功时，解除欠费与鉴权类抑制、清零溢出 Pass 计数并更新用量锚点。
    pub fn on_model_response_ok(
        &mut self,
        usage: Option<&Usage>,
        covered_item_count: usize,
        estimate_at_anchor: u64,
        includes_reasoning: bool,
    ) {
        self.guard.on_model_http_200();
        self.overflow_pass = 0;
        if let Some(u) = usage {
            self.tracker.record_response_usage(
                u,
                covered_item_count,
                estimate_at_anchor,
                includes_reasoning,
            );
        }
    }

    /// 切换模型时按窗口变化刷新抑制态。
    pub fn on_model_switched(&mut self, prev_window: u64, new_window: u64) {
        if new_window > prev_window {
            self.guard.on_context_budget_improved();
            self.overflow_pass = 0;
        }
    }

    /// 历史回滚缩容时递增版本号、清除粘性抑制与溢出计数并重置锚点。
    pub fn on_context_rewound(&mut self, new_item_count: usize) {
        self.context_version = self.context_version.saturating_add(1);
        self.overflow_pass = 0;
        self.guard.on_context_budget_improved();
        self.tracker.anchor = None;
        self.tracker.sampled_through_len = self.tracker.sampled_through_len.min(new_item_count);
    }

    /// 凭据刷新后解除鉴权抑制（不解除欠费阻断）。
    pub fn on_auth_refreshed(&mut self) {
        self.guard.on_auth_refreshed();
    }

    /// 压缩成功提交后原子更新版本号、计数、重播锚点与守卫状态。
    pub fn record_compaction_committed(
        &mut self,
        new_item_count: usize,
        preserved_unsampled_items: usize,
        new_base_estimate: u64,
        pre_compaction_total: u64,
        compacted_at: Timestamp,
        compaction_hash: Option<Arc<str>>,
    ) {
        self.context_version = self.context_version.saturating_add(1);
        self.compaction_count = self.compaction_count.saturating_add(1);
        self.tracker.reseed_after_compaction(
            new_item_count,
            preserved_unsampled_items,
            new_base_estimate,
            pre_compaction_total,
        );
        self.guard.record_success();
        self.last_compacted_at = Some(compacted_at);
        self.last_compaction_hash = compaction_hash;
    }
}

/// 压缩后必须由 Core 内圈保留不丢失的运行态元数据（按 C4 故意不派生 `Clone`，全链路只读借用）。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CompactionCarryover {
    pub active_dynamic_tools: Vec<ToolName>,
    pub pending_deferred_calls: Vec<ToolCallId>,
    pub cwd_generation: Option<u64>,
}

impl CompactionCarryover {
    /// 是否不包含任何需跨压缩延续的运行态元数据。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.active_dynamic_tools.is_empty()
            && self.pending_deferred_calls.is_empty()
            && self.cwd_generation.is_none()
    }
}

/// 冻结系统提示词视图与预计算字节规模（启动期一次性统计，压缩热路径 O(1) 换算 token）。
#[derive(Debug, Clone, Copy)]
pub struct CompactionSystemPrompt<'a> {
    pub prompt: &'a SystemPrompt,
    pub precomputed_wire_bytes: u64,
}

impl<'a> CompactionSystemPrompt<'a> {
    #[must_use]
    pub fn from_frozen(prompt: &'a SystemPrompt) -> Self {
        let bytes = prompt
            .segments
            .iter()
            .fold(0_u64, |acc, seg| acc.saturating_add(seg.content.len() as u64));
        Self {
            prompt,
            precomputed_wire_bytes: bytes,
        }
    }

    #[inline]
    #[must_use]
    pub const fn with_precomputed_bytes(
        prompt: &'a SystemPrompt,
        precomputed_wire_bytes: u64,
    ) -> Self {
        Self {
            prompt,
            precomputed_wire_bytes,
        }
    }

    #[inline]
    #[must_use]
    pub const fn estimated_tokens(&self, bytes_per_token: u64) -> u64 {
        let bpt = if bytes_per_token == 0 {
            BYTES_PER_TOKEN
        } else {
            bytes_per_token
        };
        self.precomputed_wire_bytes / bpt
    }
}

/// 供后台预压缩异步任务持有的冻结系统提示词与预计算字节规模（`Clone` 仅 O(1) `Arc` 引用计数递增）。
#[derive(Debug, Clone)]
pub struct OwnedCompactionSystemPrompt {
    pub prompt: Arc<SystemPrompt>,
    pub precomputed_wire_bytes: u64,
}

impl OwnedCompactionSystemPrompt {
    #[must_use]
    pub fn from_frozen(prompt: Arc<SystemPrompt>) -> Self {
        let bytes = prompt
            .segments
            .iter()
            .fold(0_u64, |acc, seg| acc.saturating_add(seg.content.len() as u64));
        Self {
            prompt,
            precomputed_wire_bytes: bytes,
        }
    }

    #[inline]
    #[must_use]
    pub fn as_borrowed(&self) -> CompactionSystemPrompt<'_> {
        CompactionSystemPrompt {
            prompt: self.prompt.as_ref(),
            precomputed_wire_bytes: self.precomputed_wire_bytes,
        }
    }
}

/// 压缩请求携带的冻结工具定义视图与预计算字节规模（仅含静态 + 已激活动态工具，热路径 O(1) 换算 token，绝不重复扫描）。
#[derive(Debug, Clone, Copy)]
pub struct CompactionTools<'a> {
    pub defs: &'a dyn ToolDefSource,
    pub precomputed_wire_bytes: u64,
}

impl<'a> CompactionTools<'a> {
    #[inline]
    #[must_use]
    pub const fn with_precomputed_bytes(
        defs: &'a dyn ToolDefSource,
        precomputed_wire_bytes: u64,
    ) -> Self {
        Self {
            defs,
            precomputed_wire_bytes,
        }
    }

    #[inline]
    #[must_use]
    pub const fn estimated_tokens(&self, bytes_per_token: u64) -> u64 {
        let bpt = if bytes_per_token == 0 {
            BYTES_PER_TOKEN
        } else {
            bytes_per_token
        };
        self.precomputed_wire_bytes / bpt
    }
}

/// 供后台预压缩异步任务持有的冻结工具集与预计算字节规模。
#[derive(Debug, Clone)]
pub struct OwnedCompactionTools {
    pub defs: Arc<dyn ToolDefSource>,
    pub precomputed_wire_bytes: u64,
}

impl OwnedCompactionTools {
    #[inline]
    #[must_use]
    pub fn as_borrowed(&self) -> CompactionTools<'_> {
        CompactionTools {
            defs: self.defs.as_ref(),
            precomputed_wire_bytes: self.precomputed_wire_bytes,
        }
    }
}

/// 投机后台预压缩起飞入参（直通零拷贝 `ToolDefSource` 与冻结预计算字节账本）。
#[derive(Debug)]
pub struct PrefireRequest<'a> {
    pub model: &'a ModelWindowSpec,
    /// 本次后台预压缩的目标网络端点（随当前激活模型动态传入）。
    pub endpoint: Arc<Endpoint>,
    pub system_prompt: Option<OwnedCompactionSystemPrompt>,
    pub tools: Option<OwnedCompactionTools>,
    pub now: Timestamp,
}

/// 单次压缩执行入参。
#[derive(Debug)]
pub struct CompactionRequest<'a> {
    pub trigger: CompactionTrigger,
    pub model: &'a ModelWindowSpec,
    /// 本次压缩请求的目标网络端点（随当前激活模型动态传入，避免切模后打往旧端点）。
    pub endpoint: &'a Arc<Endpoint>,
    /// 冻结系统提示词与启动期预计算字节规模（压缩预算 O(1) 读取）。
    pub system_prompt: Option<CompactionSystemPrompt<'a>>,
    /// 冻结活跃工具定义视图（静态 + 已激活动态工具）与预计算字节规模（压缩预算 O(1) 读取）。
    pub tools: Option<CompactionTools<'a>>,
    pub custom_instructions: Option<&'a str>,
    pub carryover: Option<&'a CompactionCarryover>,
    /// 可选的压缩后上下文重建状态快照（近期文件、Skills、Plan、后台任务、Handback 等）。
    pub reconstruction: Option<&'a ReconstructionSnapshot>,
    pub now: Timestamp,
    pub cancel: CancellationToken,
    /// 是否强制要求产出跨协议便携文本摘要（跨厂商/跨端点切换前应置 `true`）。
    pub require_portable_summary: bool,
}

/// 单次压缩成功结果（持有被替换的大规模历史 `replaced_items`，按 C4 故意不派生 `Clone`）。
#[derive(Debug, PartialEq)]
pub struct CompactionOutcome {
    pub version: CompactionVersion,
    pub kind: CompactionKind,
    pub before_tokens: u64,
    pub after_tokens: u64,
    /// 本次压缩采样实际消耗的 Token 用量（供上层计入独立压缩账本，不污染主采样锚点）。
    pub usage: Usage,
    /// 被替换的压缩前条目（由原 `Context` 零拷贝移出，交由外圈持久层按需归档）。
    pub replaced_items: Vec<ConversationItem>,
    pub retained_tail_items: usize,
    /// 压缩后确定性重建注入的上下文条目数。
    pub reconstructed_items: usize,
    /// 完整上下文重建是否降级触发了兜底重建。
    pub used_reconstruction_fallback: bool,
    pub duration_ms: DurationMs,
    pub summary: Option<CompactionSummaryText>,
}

/// 发包前只读投影产物（无改写时零拷贝借用原 `Context` 切片，按 C4 故意不派生 `Clone`）。
#[derive(Debug, PartialEq)]
pub struct ProjectedContext<'a> {
    pub items: Cow<'a, [ConversationItem]>,
    pub repaired_tool_pairs: usize,
    pub stripped_images: usize,
    pub pruned_tool_results: usize,
    pub estimated_bytes: u64,
}
