//! 传输层服务端 Doom-Loop 检测：请求头注入、SSE 帧零开销窥探、有界去重与高置信提前中止。

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::types::{DoomLoopThreshold, DoomLoopWindowTokens, ExactRepetitionMinTokens};

/// 尾部重复检测窗口请求头（十进制 token 数）。
pub const DOOM_LOOP_CHECK_HEADER: &str = "x-grok-doom-loop-check";

/// 精确重复检测最小序列长度请求头。
pub const EXACT_REPETITION_CHECK_HEADER: &str = "x-grok-exact-repetition-check";

/// 非标准流中检测事件的 `type` 与 SSE `event:` 名称。
pub const DOOM_LOOP_CHECK_EVENT_TYPE: &str = "response.doom_loop_check";

/// 触发高置信提前中止的思考通道名称。
pub const THINKING_CHANNEL: &str = "thinking";

/// 单次请求最多保留的去重信号条数。
pub const MAX_COLLECTED_DOOM_LOOP_SIGNALS: usize = 64;

/// 单条原始信号标签允许的最大字节数。
pub const MAX_DOOM_LOOP_SIGNAL_BYTES: usize = 256;

/// 传输层 Doom-Loop 检测配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoomLoopConfig {
    /// 仅对 `tail_repetition:{t}@thinking` 且 `t <= max_threshold` 判定为高置信。
    #[serde(default)]
    pub max_threshold: DoomLoopThreshold,
    /// 通过请求头下发的尾部重复检测器窗口大小（token 数，512..=4096）。
    #[serde(default)]
    pub window_tokens: DoomLoopWindowTokens,
    /// 通过请求头下发的精确重复检测最小序列长度（`None` 表示不注入该头）。
    #[serde(default = "default_exact_repetition_min_tokens")]
    pub exact_repetition_min_tokens: Option<ExactRepetitionMinTokens>,
    /// 是否在发包前自动注入检测请求头（默认 `true`）。
    #[serde(default = "default_true")]
    pub inject_headers: bool,
    /// 命中高置信触发条件时是否立即中止流（`true` 主动中止，`false` 仅被动上报）。
    #[serde(default = "default_true")]
    pub abort_on_confident: bool,
}

fn default_exact_repetition_min_tokens() -> Option<ExactRepetitionMinTokens> {
    Some(ExactRepetitionMinTokens::default())
}

const fn default_true() -> bool {
    true
}

impl Default for DoomLoopConfig {
    fn default() -> Self {
        Self {
            max_threshold: DoomLoopThreshold::default(),
            window_tokens: DoomLoopWindowTokens::default(),
            exact_repetition_min_tokens: default_exact_repetition_min_tokens(),
            inject_headers: true,
            abort_on_confident: true,
        }
    }
}

impl DoomLoopConfig {
    /// 判断单条信号是否满足高置信条件（`thinking` 通道且 `tail_repetition` 阈值不超过上限）。
    #[must_use]
    pub fn is_confident(&self, signal: &DoomLoopSignal) -> bool {
        signal.channel == THINKING_CHANNEL
            && matches!(
                signal.kind,
                DoomLoopSignalKind::TailRepetition(threshold)
                    if threshold <= self.max_threshold.into_inner()
            )
    }

    /// 过滤出信号集合中的全部高置信信号。
    #[must_use]
    pub fn confident_triggers(&self, signals: &[DoomLoopSignal]) -> Vec<DoomLoopSignal> {
        signals
            .iter()
            .filter(|signal| self.is_confident(signal))
            .cloned()
            .collect()
    }
}

/// 单条触发器标签的结构化分类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DoomLoopSignalKind {
    /// `tail_repetition:{threshold}@{channel}`。
    TailRepetition(u32),
    /// `exact_repetition:{sequence_tokens}x{repeat_count}@{channel}`。
    ExactRepetition {
        /// 重复片段 token 长度。
        sequence_tokens: u32,
        /// 连续重复次数。
        repeat_count: u32,
    },
    /// `low_logprob@{channel}`。
    LowLogprob,
    /// 未识别的扩展检测器标签前缀。
    Unknown(String),
}

/// 服务端上报的单条循环检测触发器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoomLoopSignal {
    /// 解析后的触发器分类。
    pub kind: DoomLoopSignalKind,
    /// 所属通道（如 `thinking`、`response`）。
    pub channel: String,
    /// 原始触发器标签（用于去重与遥测）。
    pub raw: String,
}

impl DoomLoopSignal {
    /// 宽容解析触发器标签；语法不匹配时归入 [`DoomLoopSignalKind::Unknown`]。
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let (head, channel) = match raw.split_once('@') {
            Some((head, channel)) => (head, channel),
            None => (raw, ""),
        };
        let kind = match head.split_once(':') {
            Some(("tail_repetition", threshold)) => match threshold.parse::<u32>() {
                Ok(t) => DoomLoopSignalKind::TailRepetition(t),
                Err(err) => {
                    tracing::trace!(raw, %err, "invalid tail_repetition threshold");
                    DoomLoopSignalKind::Unknown(head.to_owned())
                }
            },
            Some(("exact_repetition", dimensions)) => match dimensions.split_once('x') {
                Some((sequence, count)) => match (sequence.parse::<u32>(), count.parse::<u32>()) {
                    (Ok(sequence_tokens), Ok(repeat_count)) => {
                        DoomLoopSignalKind::ExactRepetition {
                            sequence_tokens,
                            repeat_count,
                        }
                    }
                    (Err(err), _) | (_, Err(err)) => {
                        tracing::trace!(raw, %err, "invalid exact_repetition dimensions");
                        DoomLoopSignalKind::Unknown(head.to_owned())
                    }
                },
                None => DoomLoopSignalKind::Unknown(head.to_owned()),
            },
            None if head == "low_logprob" => DoomLoopSignalKind::LowLogprob,
            _ => DoomLoopSignalKind::Unknown(head.to_owned()),
        };
        Self {
            kind,
            channel: channel.to_owned(),
            raw: raw.to_owned(),
        }
    }

    /// 选取置信度最强（`tail_repetition` 阈值最小）的标签；无尾部重复标签时返回首条。
    #[must_use]
    pub fn tightest(raws: impl IntoIterator<Item = impl AsRef<str>>) -> Option<String> {
        let mut first: Option<String> = None;
        let mut best: Option<(u32, String)> = None;
        for raw in raws {
            let raw = raw.as_ref();
            if first.is_none() {
                first = Some(raw.to_owned());
            }
            if let DoomLoopSignalKind::TailRepetition(t) = Self::parse(raw).kind
                && best.as_ref().is_none_or(|(bt, _)| t < *bt)
            {
                best = Some((t, raw.to_owned()));
            }
        }
        best.map(|(_, raw)| raw).or(first)
    }
}

/// 对原始 SSE `data:` 载荷执行循环检测窥探的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoomLoopPeek {
    /// 非标准 `response.doom_loop_check` 事件，传输层必须吞掉以免破坏下游强类型解析。
    /// `None` 表示 `triggers` 缺失或非数组。
    CheckEvent(Option<Vec<DoomLoopSignal>>),
    /// 普通/终态事件附带 `/response/doom_loop_check/triggers`，记录信号后继续转发。
    ResponseField(Vec<DoomLoopSignal>),
    /// 与循环检测无关，原样转发。
    None,
}

const DOOM_LOOP_SUBSTRING: &[u8] = b"doom_loop_check";

#[derive(Deserialize)]
#[serde(untagged)]
enum TriggerEntry {
    Text(String),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTriggers {
    Array(Vec<TriggerEntry>),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct CheckBodyProbe {
    #[serde(default)]
    triggers: Option<RawTriggers>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawCheckField {
    Object(CheckBodyProbe),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct ResponseFieldProbe {
    #[serde(default)]
    doom_loop_check: Option<RawCheckField>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawResponseField {
    Object(ResponseFieldProbe),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTypeField {
    Text(String),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct DoomLoopEnvelopeProbe {
    #[serde(default, rename = "type")]
    event_type: Option<RawTypeField>,
    #[serde(default)]
    doom_loop_check: Option<RawCheckField>,
    #[serde(default)]
    response: Option<RawResponseField>,
}

fn extract_triggers(field: Option<RawCheckField>) -> Option<Vec<DoomLoopSignal>> {
    let RawCheckField::Object(body) = field? else {
        return None;
    };
    let RawTriggers::Array(entries) = body.triggers? else {
        return None;
    };
    Some(
        entries
            .into_iter()
            .filter_map(|entry| match entry {
                TriggerEntry::Text(text) => Some(DoomLoopSignal::parse(&text)),
                TriggerEntry::Other(_) => None,
            })
            .collect(),
    )
}

/// 前置子串过滤并解析原始 SSE `data:` 载荷。
#[must_use]
pub fn peek_doom_loop(data: &str) -> DoomLoopPeek {
    peek_doom_loop_bytes(data.as_bytes())
}

/// 原始字节版前置子串过滤并解析 SSE `data:` 载荷。
#[must_use]
pub fn peek_doom_loop_bytes(data: &[u8]) -> DoomLoopPeek {
    if !data
        .windows(DOOM_LOOP_SUBSTRING.len())
        .any(|window| window == DOOM_LOOP_SUBSTRING)
    {
        return DoomLoopPeek::None;
    }
    let probe = match serde_json::from_slice::<DoomLoopEnvelopeProbe>(data) {
        Ok(probe) => probe,
        Err(err) => {
            tracing::trace!(%err, "doom_loop_check substring present in non-JSON SSE payload");
            return DoomLoopPeek::None;
        }
    };
    if matches!(
        probe.event_type,
        Some(RawTypeField::Text(ref ty)) if ty == DOOM_LOOP_CHECK_EVENT_TYPE
    ) {
        return DoomLoopPeek::CheckEvent(extract_triggers(probe.doom_loop_check));
    }
    let response_check = match probe.response {
        Some(RawResponseField::Object(resp)) => resp.doom_loop_check,
        _ => None,
    };
    match extract_triggers(response_check) {
        Some(signals) => DoomLoopPeek::ResponseField(signals),
        None => DoomLoopPeek::None,
    }
}

fn peek_doom_loop_for_event_bytes(event_name: &str, data: &[u8]) -> DoomLoopPeek {
    if event_name == DOOM_LOOP_CHECK_EVENT_TYPE {
        let probe = match serde_json::from_slice::<DoomLoopEnvelopeProbe>(data) {
            Ok(probe) => probe,
            Err(err) => {
                tracing::trace!(%err, "malformed JSON in named doom_loop_check SSE event");
                return DoomLoopPeek::CheckEvent(None);
            }
        };
        return DoomLoopPeek::CheckEvent(extract_triggers(probe.doom_loop_check));
    }
    peek_doom_loop_bytes(data)
}

/// 单条 SSE 帧经 [`DoomLoopDetector::inspect`] 处理后的动作结果。
#[derive(Debug, Default)]
pub struct DoomLoopInspection {
    /// 为 `true` 时调用方必须吞掉该帧，不得以 `SamplerEvent::Sse` 转发。
    pub swallow_frame: bool,
    /// 本帧新增的去重信号（非空时应发出 `SamplerEvent::DoomLoopSignals`）。
    pub new_signals: Vec<DoomLoopSignal>,
    /// 开启 `abort_on_confident` 且命中高置信触发器时返回触发集合以立即中止流。
    pub abort_triggers: Option<Vec<DoomLoopSignal>>,
}

/// 单请求独占的无锁 Doom-Loop 信号检测与去重收集器。
#[derive(Debug)]
pub struct DoomLoopDetector {
    config: DoomLoopConfig,
    collected: Vec<DoomLoopSignal>,
    malformed_logged: bool,
}

impl DoomLoopDetector {
    /// 按给定检测配置构造收集器。
    #[must_use]
    pub fn new(config: DoomLoopConfig) -> Self {
        Self {
            config,
            collected: Vec::new(),
            malformed_logged: false,
        }
    }

    /// 返回需注入出站 HTTP 请求头的检测头列表。
    #[must_use]
    pub fn request_headers(&self) -> Vec<(&'static str, String)> {
        if !self.config.inject_headers {
            return Vec::new();
        }
        let mut headers = Vec::with_capacity(2);
        headers.push((
            DOOM_LOOP_CHECK_HEADER,
            self.config.window_tokens.into_inner().to_string(),
        ));
        if let Some(min_tokens) = self.config.exact_repetition_min_tokens {
            headers.push((
                EXACT_REPETITION_CHECK_HEADER,
                min_tokens.into_inner().to_string(),
            ));
        }
        headers
    }

    /// 检查单条原始 SSE 帧并返回吞帧、新增信号与是否提前中止的决策。
    pub fn inspect(&mut self, event_name: &str, data: &str) -> DoomLoopInspection {
        self.inspect_bytes(event_name, data.as_bytes())
    }

    /// 零拷贝原始字节版检查单条 SSE 帧。
    pub fn inspect_bytes(&mut self, event_name: &str, data: &[u8]) -> DoomLoopInspection {
        let named = event_name == DOOM_LOOP_CHECK_EVENT_TYPE;
        let (signals, swallow) = match peek_doom_loop_for_event_bytes(event_name, data) {
            DoomLoopPeek::CheckEvent(Some(signals)) => (signals, true),
            DoomLoopPeek::CheckEvent(None) => {
                self.log_malformed_once();
                return DoomLoopInspection {
                    swallow_frame: true,
                    new_signals: Vec::new(),
                    abort_triggers: None,
                };
            }
            DoomLoopPeek::ResponseField(signals) => (signals, false),
            DoomLoopPeek::None => {
                return DoomLoopInspection {
                    swallow_frame: false,
                    new_signals: Vec::new(),
                    abort_triggers: None,
                };
            }
        };

        let mut new_signals = Vec::new();
        let mut frame_confident = Vec::new();
        if signals.is_empty() {
            self.log_malformed_once();
        } else {
            for signal in signals {
                if signal.raw.len() > MAX_DOOM_LOOP_SIGNAL_BYTES {
                    continue;
                }
                if self.config.abort_on_confident
                    && self.config.is_confident(&signal)
                    && !frame_confident
                        .iter()
                        .any(|existing: &DoomLoopSignal| existing.raw == signal.raw)
                {
                    frame_confident.push(signal.clone());
                }
                if self.collected.len() < MAX_COLLECTED_DOOM_LOOP_SIGNALS
                    && !self
                        .collected
                        .iter()
                        .any(|existing| existing.raw == signal.raw)
                {
                    new_signals.push(signal.clone());
                    self.collected.push(signal);
                }
            }
        }

        let abort_triggers = if self.config.abort_on_confident {
            let mut confident = self.config.confident_triggers(&self.collected);
            for sig in frame_confident {
                if !confident.iter().any(|existing| existing.raw == sig.raw) {
                    confident.push(sig);
                }
            }
            (!confident.is_empty()).then_some(confident)
        } else {
            None
        };

        DoomLoopInspection {
            swallow_frame: swallow || named,
            new_signals,
            abort_triggers,
        }
    }

    /// 返回当前累计观测到的去重信号快照。
    #[must_use]
    pub fn signals(&self) -> &[DoomLoopSignal] {
        &self.collected
    }

    /// 消费检测器并取出累计观测到的去重信号列表。
    #[must_use]
    pub fn into_signals(self) -> Vec<DoomLoopSignal> {
        self.collected
    }

    fn log_malformed_once(&mut self) {
        if !self.malformed_logged {
            self.malformed_logged = true;
            tracing::debug!("doom-loop check payload malformed or empty; ignoring");
        }
    }
}
