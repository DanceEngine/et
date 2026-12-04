//! 采样器流式事件与终态结果定义。

use std::slice;
use std::sync::Arc;

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{ContentBlock, ToolUse};
use aelita_types::context::{AssistantItem, ConversationItem, ReasoningItem};
use aelita_types::id::{ModelId, ProviderMessageId, Timestamp, ToolCallId, ToolName};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::doom_loop::DoomLoopSignal;
pub use crate::error::ResponseModelMetadata;
use crate::error::{RetryReason, TransportError};
use crate::metrics::InferenceLatencyStats;
use crate::types::{AttemptNumber, DurationMs, HttpStatusCode, MaxAttempts, RequestId};

/// 跨三协议归一化的单次模型调用 token 与服务端工具用量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// 输入总 token 数（含缓存命中与缓存写入）。
    pub prompt_tokens: u64,
    /// 输出总 token 数。
    pub completion_tokens: u64,
    /// 本轮总 token 数（Responses 若上报 `context_details` 则取实时上下文总量）。
    pub total_tokens: u64,
    /// 推理/思考消耗 token 数。
    pub reasoning_tokens: u64,
    /// 命中提示词缓存读取的输入 token 数。
    pub cached_prompt_tokens: u64,
    /// 写入提示词缓存的输入 token 数。
    pub cache_creation_prompt_tokens: u64,
    /// 服务端托管工具调用次数。
    pub server_tool_calls: u64,
}

/// 跨三协议统一的模型回复正常/受限终止原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionReason {
    /// 模型自然结束本轮回复或命中停止序列。
    EndTurn,
    /// 达到输出长度或上下文窗口上限。
    MaxTokens,
    /// 模型安全拒答。
    Refusal,
    /// 触发内容审核过滤。
    ContentFilter,
}

/// 面向观测层转发的协议无关流式增量投影。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelStreamDelta {
    /// 可见正文增量。
    Text(Arc<str>),
    /// 推理/思考增量。
    Reasoning(Arc<str>),
    /// 本地工具调用分片增量。
    ToolCall {
        /// 本轮工具调用序号。
        index: u32,
        /// 工具调用 ID（首次出现时有值）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<ToolCallId>,
        /// 工具名称（首次出现时有值）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<ToolName>,
        /// 参数 JSON 增量片段。
        arguments_delta: Arc<str>,
    },
    /// 服务端托管工具调用状态/载荷更新。
    HostedTool {
        /// 托管工具调用 ID。
        call_id: ToolCallId,
        /// 托管工具名称。
        name: ToolName,
        /// 结构化结果序列化文本（开始事件为空串）。
        payload: Arc<str>,
    },
}

/// 流式文本内容增量所属通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingChannel {
    /// 可见正文输出。
    Text,
    /// 推理/思考过程输出。
    Reasoning,
    /// 模型在工具调用间输出的进度叙述。
    Narration,
}

/// `ResponseDecode::Protocol` 模式下成功终态载荷。
#[derive(Debug)]
pub struct CompletedResponse {
    /// 可直接无拷贝移入 `aelita_types::context::Context` 的统一会话条目列表。
    pub items: Vec<ConversationItem>,
    /// 本轮跨协议归一化真实用量。
    pub usage: Option<Usage>,
    /// 统一停止原因（需执行本地工具或 Anthropic `pause_turn` 续传时为 `None`）。
    pub stop_reason: Option<CompletionReason>,
    /// 可选停止补充说明（如拒答说明或中断原因）。
    pub stop_message: Option<String>,
    /// 命中的停止序列（如有）。
    pub stop_sequence: Option<String>,
    /// 服务端上报的费用刻数（`cost_in_usd_ticks`，如有）。
    pub cost_usd_ticks: Option<u64>,
    /// 本轮已发出的可见正文增量块计数。
    pub message_chunks_emitted: u64,
    /// 本轮完整推理延迟统计。
    pub metrics: InferenceLatencyStats,
    /// 本轮累计观测到的去重 Doom-Loop 信号。
    pub doom_loop_signals: Vec<DoomLoopSignal>,
}

impl CompletedResponse {
    /// 消费响应并零拷贝取出可直接写入 `Context` 的条目列表。
    #[must_use]
    pub fn into_items(self) -> Vec<ConversationItem> {
        self.items
    }

    /// 借用遍历全部助手回复条目（自动展开 `ResponsesOutput` 投影，零拷贝）。
    pub fn assistants(&self) -> impl Iterator<Item = &AssistantItem> {
        self.items.iter().flat_map(|item| {
            let slice: &[ConversationItem] = match item {
                ConversationItem::ResponsesOutput(history) => &history.items,
                other => slice::from_ref(other),
            };
            slice.iter().filter_map(|inner| match inner {
                ConversationItem::Assistant(assistant) => Some(assistant),
                _ => None,
            })
        })
    }

    /// 返回首个助手回复条目引用（如有）。
    #[must_use]
    pub fn assistant(&self) -> Option<&AssistantItem> {
        self.assistants().next()
    }

    /// 提取全部可见正文文本（不含推理块）。
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for item in &self.items {
            match item {
                ConversationItem::Assistant(assistant) => {
                    let text = assistant.text_content();
                    if !text.is_empty() {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(&text);
                    }
                }
                ConversationItem::MessagesPause(pause) => {
                    let text = pause.text_content();
                    if !text.is_empty() {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(&text);
                    }
                }
                ConversationItem::ResponsesOutput(history) => {
                    for projected in &history.items {
                        if let ConversationItem::Assistant(assistant) = projected {
                            let text = assistant.text_content();
                            if !text.is_empty() {
                                if !out.is_empty() {
                                    out.push('\n');
                                }
                                out.push_str(&text);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// 提取全部可读推理/思考文本（统一覆盖 `Reasoning` 与 `ContentBlock::Thinking`）。
    #[must_use]
    pub fn thinking_content(&self) -> String {
        let mut out = String::new();
        let push_part = |dst: &mut String, part: &str| {
            if !part.is_empty() {
                if !dst.is_empty() {
                    dst.push('\n');
                }
                dst.push_str(part);
            }
        };
        for item in &self.items {
            let slice: &[ConversationItem] = match item {
                ConversationItem::ResponsesOutput(history) => &history.items,
                other => slice::from_ref(other),
            };
            for inner in slice {
                match inner {
                    ConversationItem::Reasoning(reasoning) => {
                        let text = reasoning.text_content();
                        push_part(&mut out, &text);
                    }
                    ConversationItem::Assistant(assistant) => {
                        for block in &assistant.content {
                            if let ContentBlock::Thinking(thinking) = block {
                                push_part(&mut out, thinking.as_str());
                            }
                        }
                    }
                    ConversationItem::MessagesPause(pause) => {
                        for block in pause.content.iter() {
                            if let MessagesContentBlock::Thinking(tb) = block {
                                push_part(&mut out, &tb.thinking);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// 借用遍历全部客户端工具调用（零拷贝）。
    pub fn tool_uses(&self) -> impl Iterator<Item = &ToolUse> {
        self.assistants().flat_map(AssistantItem::tool_uses)
    }

    /// 是否包含客户端工具调用。
    #[must_use]
    pub fn has_tool_uses(&self) -> bool {
        self.tool_uses().next().is_some()
    }

    /// 借用遍历全部安全拒答文本（零拷贝）。
    pub fn refusals(&self) -> impl Iterator<Item = &str> {
        self.assistants().flat_map(AssistantItem::refusals)
    }
}

/// `SamplerActor` 回传给单个请求调用方的统一事件枚举。
#[derive(Debug)]
pub enum SamplerEvent {
    /// 收到 HTTP 2xx 响应头，流式通道建立完成，早于任何正文数据到达。
    StreamStarted {
        /// 关联请求 ID。
        request_id: RequestId,
        /// HTTP 2xx 状态码。
        status: HttpStatusCode,
        /// 原始响应头列表。
        headers: Vec<(String, String)>,
        /// 在 Actor 环形缓冲队列中的等待时长（ms）。
        queue_wait_ms: DurationMs,
        /// 发送请求至收到 2xx 响应头的耗时（ms）。
        response_headers_ms: DurationMs,
        /// 当前成功建流的 1-based 尝试序号。
        attempt: AttemptNumber,
        /// 建立流时的 UTC 毫秒时间戳。
        timestamp_ms: Timestamp,
    },
    /// 响应头携带的模型元数据（任一字段非空时紧随 `StreamStarted` 发出）。
    ModelMetadata {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 提取自响应头的模型元数据。
        metadata: ResponseModelMetadata,
    },
    /// 响应开场元数据（跨三协议统一：首帧携带响应 ID、实际模型名与初始输入用量）。
    ResponseStarted {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 服务端消息/响应 ID。
        message_id: Option<ProviderMessageId>,
        /// 实际响应模型 ID。
        model: ModelId,
        /// 未缓存输入 token 数。
        input_tokens: u64,
        /// 缓存读取输入 token 数。
        cache_read_input_tokens: u64,
        /// 缓存写入输入 token 数。
        cache_creation_input_tokens: u64,
    },
    /// 收到首个实质内容或推理 token（每轮至多触发一次）。
    FirstToken {
        /// 关联请求 ID。
        request_id: RequestId,
    },
    /// 命名通道内容增量（正文 / 推理 / 进度叙述）。
    ChannelToken {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 内容通道。
        channel: SamplingChannel,
        /// 增量文本。
        text: String,
        /// 本轮单调递增内容块序号。
        chunk_index: u64,
    },
    /// 本地工具调用流式增量分片（单个 `arguments_delta` 未必为完整 JSON）。
    ToolCallDelta {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 本轮工具调用序号（独立于内容块序号）。
        tool_index: u32,
        /// 调用 ID（仅首次出现时有值）。
        id: Option<ToolCallId>,
        /// 工具名称（仅首次出现时有值）。
        name: Option<ToolName>,
        /// 参数 JSON 增量片段。
        arguments_delta: Option<String>,
    },
    /// 服务端托管/后端工具调用条目进入响应流。
    BackendToolCallStarted {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 后端工具条目 ID。
        call_id: ToolCallId,
        /// 工具名称（如 `web_search`、`code_interpreter`）。
        name: ToolName,
    },
    /// 服务端托管/后端工具调用条目输出已完整送达。
    BackendToolCallCompleted {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 后端工具条目 ID。
        call_id: ToolCallId,
        /// 工具名称。
        name: ToolName,
        /// 工具条目的结构化载荷。
        result: Option<Value>,
    },
    /// 单个完整推理块就绪（统一使用 `aelita_types::context::ReasoningItem` 表示）。
    ReasoningCompleted {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 协议无关统一推理条目（无损保留签名/加密态或纯文本）。
        reasoning: ReasoningItem,
    },
    /// 流式响应中途或终态上报的累计归一化 token 用量。
    UsageReported {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 跨协议归一化用量。
        usage: Usage,
    },
    /// 响应体开始前的传输层重试通知。
    Retrying {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 刚刚失败的 1-based 尝试序号。
        attempt: AttemptNumber,
        /// 本请求允许的最大尝试总次数。
        max_attempts: MaxAttempts,
        /// 本次重试前计划休眠的退避时长（ms）。
        delay_ms: DurationMs,
        /// 触发重试的结构化原因。
        reason: RetryReason,
    },
    /// 在响应流中检出新的去重服务端 Doom-Loop 信号。
    DoomLoopSignals {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 本帧新增的去重信号列表。
        signals: Vec<DoomLoopSignal>,
    },
    /// `ResponseDecode::Protocol` 模式下的唯一成功终态：携带可直接零拷贝写入 `Context` 的 `ConversationItem` 列表、用量与延迟指标。
    Completed {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 完整统一响应载荷。
        response: Box<CompletedResponse>,
    },
    /// `ResponseDecode::Raw` 模式下的单条原始 SSE 帧（零拷贝 `Bytes`，已过滤注释行与被吞掉的 check 帧）。
    RawSse {
        /// 关联请求 ID。
        request_id: RequestId,
        /// SSE `event:` 字段；缺省或 `"message"` 时为 `None`。
        event: Option<String>,
        /// 零拷贝或拼接后的原始 `data:` 字节载荷。
        data: Bytes,
        /// 本次尝试单调递增的 1-based 帧序号。
        frame_index: u64,
    },
    /// `ResponseDecode::Raw` + `UnaryBytes` 模式下的完整响应体原始字节。
    RawBody {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 完整响应体字节。
        data: Bytes,
    },
    /// `ResponseDecode::Raw` 模式下的唯一成功终态。
    RawEnded {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 本次请求的完整推理延迟统计。
        metrics: Box<InferenceLatencyStats>,
        /// 本次请求累计观测到的去重 Doom-Loop 信号。
        doom_loop_signals: Vec<DoomLoopSignal>,
    },
    /// 唯一失败终态：涵盖传输失败、协议解码/流内错误、缓冲超限、取消与高置信 Doom-Loop 提前中止。
    Failed {
        /// 关联请求 ID。
        request_id: RequestId,
        /// 传输或响应解码层结构化错误。
        error: Box<TransportError>,
        /// 失败或中止前已观测到的最后一份部分 token 用量（供调用方照常记账）。
        received_usage: Option<Usage>,
        /// 若已进入网络尝试则携带已采集的部分延迟统计。
        metrics: Option<Box<InferenceLatencyStats>>,
        /// 本次请求中止或失败前已累计观测到的去重 Doom-Loop 信号。
        doom_loop_signals: Vec<DoomLoopSignal>,
    },
}

impl SamplerEvent {
    /// 获取本事件归属的请求 ID。
    #[must_use]
    pub fn request_id(&self) -> RequestId {
        match self {
            Self::StreamStarted { request_id, .. }
            | Self::ModelMetadata { request_id, .. }
            | Self::ResponseStarted { request_id, .. }
            | Self::FirstToken { request_id }
            | Self::ChannelToken { request_id, .. }
            | Self::ToolCallDelta { request_id, .. }
            | Self::BackendToolCallStarted { request_id, .. }
            | Self::BackendToolCallCompleted { request_id, .. }
            | Self::ReasoningCompleted { request_id, .. }
            | Self::UsageReported { request_id, .. }
            | Self::Retrying { request_id, .. }
            | Self::DoomLoopSignals { request_id, .. }
            | Self::Completed { request_id, .. }
            | Self::RawSse { request_id, .. }
            | Self::RawBody { request_id, .. }
            | Self::RawEnded { request_id, .. }
            | Self::Failed { request_id, .. } => *request_id,
        }
    }

    /// 将流式内容、工具增量与托管工具事件投影为 [`ModelStreamDelta`]，供上层转发观测事件。
    #[must_use]
    pub fn to_model_stream_delta(&self) -> Option<ModelStreamDelta> {
        match self {
            Self::ChannelToken { channel, text, .. } => match channel {
                SamplingChannel::Text | SamplingChannel::Narration => {
                    Some(ModelStreamDelta::Text(Arc::<str>::from(text.as_str())))
                }
                SamplingChannel::Reasoning => {
                    Some(ModelStreamDelta::Reasoning(Arc::<str>::from(text.as_str())))
                }
            },
            Self::ToolCallDelta {
                tool_index,
                id,
                name,
                arguments_delta,
                ..
            } => Some(ModelStreamDelta::ToolCall {
                index: *tool_index,
                id: id.clone(),
                name: name.clone(),
                arguments_delta: Arc::<str>::from(arguments_delta.as_deref().unwrap_or("")),
            }),
            Self::BackendToolCallStarted { call_id, name, .. } => {
                Some(ModelStreamDelta::HostedTool {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    payload: Arc::<str>::from(""),
                })
            }
            Self::BackendToolCallCompleted {
                call_id,
                name,
                result,
                ..
            } => Some(ModelStreamDelta::HostedTool {
                call_id: call_id.clone(),
                name: name.clone(),
                payload: Arc::<str>::from(
                    result
                        .as_ref()
                        .map(Value::to_string)
                        .unwrap_or_default()
                        .as_str(),
                ),
            }),
            _ => None,
        }
    }
}
