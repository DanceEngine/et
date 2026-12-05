//! 基于 `aelita-sampler` 与 `aelita-protocol-serialization` 的内置通用 LLM 自动审查器。

use crate::error::AutoReviewError;
use crate::review::{ApprovalAssessment, AutoReviewer, ReviewRequest, truncate_utf8_bytes};
use aelita_protocol_serialization::{
    InferenceConfig, ReasoningConfig, RequestMode, SerializationRequest, serialize_request_bytes,
};
use aelita_sampler::{
    CompletedResponse, Endpoint, HttpRequestSpec, ProtocolDecodeContext, RequestId, RequestOptions,
    ResponseDecode, ResponseMode, SamplerEvent, SamplerMailAddr, SamplerRequest, TimeoutConfig,
    TransportError,
};
use aelita_types::{
    context::{Context, ConversationItem, UserItem},
    id::{EndpointUrl, MaxOutputTokens, ModelId, PromptId, PromptSegmentSource, Timestamp},
    prompt::{Prompt, SystemPrompt, SystemPromptSegment},
    protocol::{ApiProtocol, ReasoningEffort},
};
use futures::future::BoxFuture;
use std::{
    fmt::{self, Debug, Formatter},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_LLM_REVIEW_MAX_OUTPUT_TOKENS: u32 = 512;
pub const DEFAULT_LLM_REVIEW_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_LLM_REVIEW_TIMEOUT: Duration = Duration::from_secs(30);
const ANTHROPIC_VERSION_HEADER: (&str, &str) = ("anthropic-version", "2023-06-01");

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
        let input_ctx =
            Context::from_conversations(vec![ConversationItem::User(UserItem::from_prompt(
                Prompt::user_text(PromptId::now_v7(), Timestamp::new(0), payload_json),
            ))]);
        let mut inf = InferenceConfig::new(&self.config.model_id, self.config.max_output_tokens)
            .with_stream(self.config.stream)
            .with_endpoint_url(&self.config.endpoint_url)
            .with_system(&self.system_prompt);
        if let Some(reasoning) = self.config.reasoning {
            inf = inf.with_reasoning(reasoning);
        }
        let body = serialize_request_bytes(
            self.config.protocol,
            &SerializationRequest::new(&input_ctx, &inf).with_mode(RequestMode::Standard),
        )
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
        parse_assessment_json(&completed.text_content())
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

pub fn parse_assessment_json(raw: &str) -> Result<ApprovalAssessment, AutoReviewError> {
    let assessment: ApprovalAssessment = serde_json::from_str(strip_json_fence(raw.trim()))
        .map_err(|err| {
            AutoReviewError::InvalidOutput(Arc::from(format!(
                "failed to parse assessment JSON: {err}"
            )))
        })?;
    if assessment.rationale.trim().is_empty() {
        return Err(AutoReviewError::InvalidOutput(Arc::from(
            "assessment rationale is blank",
        )));
    }
    Ok(assessment)
}

fn strip_json_fence(trimmed: &str) -> &str {
    trimmed
        .strip_prefix("```")
        .and_then(|r| r.split_once('\n'))
        .and_then(|(_, body)| body.strip_suffix("```"))
        .map_or(trimmed, str::trim)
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
            let msg = if trimmed.is_empty() {
                format!("http status {status}")
            } else {
                let preview = truncate_utf8_bytes(trimmed, 256);
                format!("http status {status}: {preview}")
            };
            AutoReviewError::Transport(Arc::from(msg))
        }
        other => AutoReviewError::Transport(Arc::from(other.to_string())),
    }
}
