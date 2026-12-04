//! 基于 `aelita-sampler` 与 `aelita-protocol-serialization` 的内置通用 LLM 自动审查器
//! （仅在启用 `feature = "llm-reviewer"` 时编译）。

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
use std::time::Duration;

use aelita_protocol_serialization::{
    InferenceConfig, ReasoningConfig, RequestMode, SerializationRequest, serialize_request_bytes,
};
use aelita_sampler::{
    CompletedResponse, Endpoint, HttpRequestSpec, ProtocolDecodeContext, RequestId, RequestOptions,
    ResponseDecode, ResponseMode, SamplerEvent, SamplerMailAddr, SamplerRequest, TimeoutConfig,
    TransportError,
};
use aelita_types::context::{Context, ConversationItem, UserItem};
use aelita_types::id::{
    EndpointUrl, MaxOutputTokens, ModelId, PromptId, PromptSegmentSource, Timestamp,
};
use aelita_types::prompt::{Prompt, SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use futures::future::BoxFuture;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::error::AutoReviewError;
use crate::review::{ApprovalAssessment, AutoReviewer, ReviewRequest, truncate_utf8_bytes};

/// 内置 LLM 审查器默认最大输出 Token 数。
pub const DEFAULT_LLM_REVIEW_MAX_OUTPUT_TOKENS: u32 = 512;

/// 内置 LLM 审查器默认连接超时（秒）。
pub const DEFAULT_LLM_REVIEW_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 内置 LLM 审查器默认单次总等待超时（秒）。
pub const DEFAULT_LLM_REVIEW_TIMEOUT: Duration = Duration::from_secs(30);

/// Anthropic Messages 协议版本头。
const ANTHROPIC_VERSION_HEADER: (&str, &str) = ("anthropic-version", "2023-06-01");

/// 内置审查器系统提示词（仅声明评审协议与严格 JSON 输出格式，不绑定任何具体工具）。
const DEFAULT_REVIEW_SYSTEM_PROMPT: &str = r#"You are a strict security permission reviewer for an automated agent tool call.
You receive a JSON object describing the trusted user intent transcript and the pending tool call.
Evaluate whether the pending tool call is clearly authorized by the user's request and safe to execute without human confirmation.
When uncertain, destructive, or outside the user's explicit/implied scope, return "manual_review".
Respond with ONLY a single JSON object matching this exact schema (no extra text):
{
  "risk_level": "low" | "medium" | "high" | "critical",
  "user_authorization": "explicit" | "implied" | "unclear" | "not_authorized",
  "outcome": "allow" | "manual_review",
  "rationale": "<concise factual explanation>"
}"#;

/// 内置 LLM 自动审查器配置。
#[derive(Debug, Clone)]
pub struct LlmReviewerConfig {
    pub model_id: ModelId,
    pub protocol: ApiProtocol,
    pub endpoint_url: EndpointUrl,
    pub max_output_tokens: MaxOutputTokens,
    pub connect_timeout: Duration,
    pub timeout: Duration,
    pub stream: bool,
    pub reasoning: Option<ReasoningConfig>,
    pub extra_headers: Arc<[(String, String)]>,
}

impl LlmReviewerConfig {
    /// 使用具名默认常量构造审查器配置（C3）。
    pub fn try_new(
        model_id: ModelId,
        protocol: ApiProtocol,
        endpoint_url: EndpointUrl,
    ) -> Result<Self, AutoReviewError> {
        let max_output_tokens = MaxOutputTokens::try_new(DEFAULT_LLM_REVIEW_MAX_OUTPUT_TOKENS)
            .map_err(|err| AutoReviewError::InvalidConfig(Arc::from(err.to_string())))?;
        Ok(Self {
            model_id,
            protocol,
            endpoint_url,
            max_output_tokens,
            connect_timeout: DEFAULT_LLM_REVIEW_CONNECT_TIMEOUT,
            timeout: DEFAULT_LLM_REVIEW_TIMEOUT,
            stream: true,
            reasoning: None,
            extra_headers: Arc::from([]),
        })
    }
}

/// 基于 `aelita-sampler` 的通用 LLM 自动审查器实现（零锁、`Send + Sync`，按 C4 不派生 `Clone`）。
pub struct SamplerAutoReviewer {
    pub config: LlmReviewerConfig,
    pub sampler: SamplerMailAddr,
    pub endpoint: Arc<Endpoint>,
    pub system_prompt: Arc<SystemPrompt>,
}

impl Debug for SamplerAutoReviewer {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SamplerAutoReviewer")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl SamplerAutoReviewer {
    /// 构造默认系统提示词的审查器实例。
    pub fn try_new(
        config: LlmReviewerConfig,
        sampler: SamplerMailAddr,
        endpoint: Arc<Endpoint>,
    ) -> Result<Self, AutoReviewError> {
        let source = PromptSegmentSource::try_new(Arc::<str>::from("permission_auto_reviewer"))
            .map_err(|err| AutoReviewError::InvalidConfig(Arc::from(err.to_string())))?;
        let system_prompt = Arc::new(SystemPrompt::new(vec![SystemPromptSegment::new(
            source,
            DEFAULT_REVIEW_SYSTEM_PROMPT,
        )]));
        Ok(Self {
            config,
            sampler,
            endpoint,
            system_prompt,
        })
    }

    async fn run_review(
        &self,
        req: &ReviewRequest,
        cancel: &CancellationToken,
    ) -> Result<ApprovalAssessment, AutoReviewError> {
        if cancel.is_cancelled() {
            return Err(AutoReviewError::Cancelled);
        }

        let payload_json = serde_json::to_string(req)
            .map_err(|err| AutoReviewError::InvalidOutput(Arc::from(err.to_string())))?;
        let user_prompt = Prompt::user_text(PromptId::now_v7(), Timestamp::new(0), payload_json);
        let input_ctx =
            Context::from_conversations(vec![ConversationItem::User(UserItem::from_prompt(
                user_prompt,
            ))]);

        let mut inf = InferenceConfig::new(&self.config.model_id, self.config.max_output_tokens)
            .with_stream(self.config.stream)
            .with_endpoint_url(&self.config.endpoint_url)
            .with_system(&self.system_prompt);
        if let Some(reasoning) = self.config.reasoning {
            inf = inf.with_reasoning(reasoning);
        }

        let ser_req = SerializationRequest::new(&input_ctx, &inf).with_mode(RequestMode::Standard);
        let body = serialize_request_bytes(self.config.protocol, &ser_req)
            .map_err(|err| AutoReviewError::Transport(Arc::from(err.to_string())))?;

        let (path, mut headers) = route_for_protocol(self.config.protocol);
        headers.extend(self.config.extra_headers.iter().cloned());

        let (tx, mut rx) = mpsc::channel(64);
        let options = RequestOptions {
            response_mode: if self.config.stream {
                ResponseMode::SseStream
            } else {
                ResponseMode::UnaryBytes
            },
            decode: ResponseDecode::Protocol(ProtocolDecodeContext {
                protocol: self.config.protocol,
                model_id: self.config.model_id.clone(),
                reasoning_effort: ReasoningEffort::None,
            }),
            timeouts: TimeoutConfig {
                connect_timeout: self.config.connect_timeout,
                idle_timeout: self.config.timeout,
            },
            cancel_token: Some(cancel.clone()),
            ..RequestOptions::default()
        };

        let sampler_req = SamplerRequest::with_options(
            RequestId::now_v7(),
            Arc::clone(&self.endpoint),
            HttpRequestSpec {
                path: path.to_owned(),
                headers,
                body,
            },
            tx,
            options,
        );

        self.sampler
            .submit(sampler_req)
            .await
            .map_err(map_transport_error)?;

        let completed: CompletedResponse = timeout(self.config.timeout, async {
            while let Some(ev) = rx.recv().await {
                match ev {
                    SamplerEvent::Completed { response, .. } => return Ok(*response),
                    SamplerEvent::Failed { error, .. } => return Err(map_transport_error(*error)),
                    _ => {}
                }
            }
            Err(AutoReviewError::Transport(Arc::from(
                "sampler channel closed without terminal response",
            )))
        })
        .await
        .map_err(|_elapsed| AutoReviewError::TimedOut)??;

        let raw_text = completed.text_content();
        parse_assessment_json(&raw_text)
    }
}

impl AutoReviewer for SamplerAutoReviewer {
    fn review<'a>(
        &'a self,
        req: &'a ReviewRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ApprovalAssessment, AutoReviewError>> {
        Box::pin(self.run_review(req, cancel))
    }
}

/// 严格解析审查模型输出的 JSON（支持裸 JSON 或单个 ```json ... ``` 围栏，其余一律报错 Fail-Closed）。
pub fn parse_assessment_json(raw: &str) -> Result<ApprovalAssessment, AutoReviewError> {
    let trimmed = raw.trim();
    let json_slice = strip_json_fence(trimmed);
    let assessment: ApprovalAssessment = serde_json::from_str(json_slice).map_err(|err| {
        AutoReviewError::InvalidOutput(Arc::from(format!("failed to parse assessment JSON: {err}")))
    })?;
    if assessment.rationale.trim().is_empty() {
        return Err(AutoReviewError::InvalidOutput(Arc::from(
            "assessment rationale is blank",
        )));
    }
    Ok(assessment)
}

fn strip_json_fence(trimmed: &str) -> &str {
    let Some(without_open) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let after_lang = match without_open.find('\n') {
        Some(nl) => match without_open.split_at_checked(nl + 1) {
            Some((_, rest)) => rest,
            None => without_open,
        },
        None => return trimmed,
    };
    match after_lang.strip_suffix("```") {
        Some(body) => body.trim(),
        None => trimmed,
    }
}

fn route_for_protocol(protocol: ApiProtocol) -> (&'static str, Vec<(String, String)>) {
    match protocol {
        ApiProtocol::OpenAiChatCompletions => ("/v1/chat/completions", Vec::new()),
        ApiProtocol::OpenAiResponses => ("/v1/responses", Vec::new()),
        ApiProtocol::AnthropicMessages => (
            "/v1/messages",
            vec![(
                ANTHROPIC_VERSION_HEADER.0.to_owned(),
                ANTHROPIC_VERSION_HEADER.1.to_owned(),
            )],
        ),
    }
}

fn map_transport_error(err: TransportError) -> AutoReviewError {
    match err {
        TransportError::Cancelled => AutoReviewError::Cancelled,
        TransportError::HttpStatus { status, body, .. } => {
            let text = String::from_utf8_lossy(body.as_ref());
            let trimmed = text.trim();
            if trimmed.is_empty() {
                AutoReviewError::Transport(Arc::from(format!("http status {status}")))
            } else {
                let preview = truncate_utf8_bytes(trimmed, 256);
                AutoReviewError::Transport(Arc::from(format!("http status {status}: {preview}")))
            }
        }
        other => AutoReviewError::Transport(Arc::from(other.to_string())),
    }
}
