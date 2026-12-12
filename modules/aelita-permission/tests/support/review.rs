//! 使用真实采样 Actor、录制对话和工具调用验证自动审查及人工回退。

use std::collections::HashMap;
use std::env;

use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl, ResponseMode, SamplerActor,
    SamplerActorConfig, SecretToken,
};
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{AssistantItem, ConversationItem, InputSource, UserItem};
use aelita_types::id::{ModelId, PromptId, ResponseId, Timestamp};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::Value;

use super::*;

fn user_turn(text: &str) -> UserItem {
    UserItem::from_prompt(Prompt::user_text(
        PromptId::now_v7(),
        Timestamp::new(0),
        text,
    ))
}

/// 复用录制工具调用的原始任务和协议库的另一段公开对话。
fn recorded_task() -> String {
    let line = include_str!("../../../aelita-tool-executor/tests/live_model_tools.rs")
        .lines()
        .find(|line| line.contains("backup_bytes") && line.contains("\"role\":\"user\""))
        .unwrap();
    let (_, content) = line.split_once("\"content\":").unwrap();
    serde_json::Deserializer::from_str(content)
        .into_iter::<String>()
        .next()
        .unwrap()
        .unwrap()
}

fn public_dialogue() -> Value {
    serde_json::Deserializer::from_str(include_str!(
        "../../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))
    .into_iter::<Vec<Value>>()
    .next()
    .unwrap()
    .unwrap()
    .into_iter()
    .find(|item| item["name"] == "annotations_unary")
    .unwrap()
}

fn automatic() -> PermissionSession {
    PermissionSession::try_new(
        PermissionConfig {
            mode: PermissionMode::Auto,
            auto_allow_read_only: false,
            ..PermissionConfig::default()
        },
        [],
        analyzers(),
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn failed_sampling_and_untrusted_context_never_authorize() {
    let [bytes, _, _] = recorded_calls();
    let tools = execution::tools();
    let capture = public_dialogue();
    let url = capture["uri"]
        .as_str()
        .unwrap()
        .strip_suffix("/chat/completions")
        .unwrap();
    let endpoint = Arc::new(Endpoint::new(
        EndpointUrl::try_new(url.to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::None,
    ));
    let model = ModelId::try_new(Arc::from(capture["request"]["model"].as_str().unwrap())).unwrap();
    let (actor, mail) = SamplerActor::new(SamplerActorConfig::default());
    let worker = tokio::spawn(actor.run());
    mail.shutdown().await.unwrap();
    worker.await.unwrap();
    assert!(mail.is_closed());

    let task = recorded_task();
    let user = capture["request"]["messages"][0]["content"]
        .as_str()
        .unwrap();
    let response = &capture["response"];
    let assistant = response["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    assert!(assistant.chars().count() > user.chars().count());
    let dialogue = Context::from_conversations(vec![
        ConversationItem::User(user_turn(user)),
        ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(response["created"].as_i64().unwrap() * 1000),
            model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::text(assistant, None)],
        )),
    ]);
    for protocol in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
        ApiProtocol::OpenAiResponses,
    ] {
        let config = LlmReviewerConfig::try_new(model.clone(), protocol).unwrap();
        let reviewer =
            SamplerAutoReviewer::try_new(config, mail.clone(), Arc::clone(&endpoint)).unwrap();
        let mut permission = automatic();
        let mut history = Context::new();
        history.push(ConversationItem::User(
            user_turn(&task).with_input_source(InputSource::Tool),
        ));
        let cancel = CancellationToken::new();
        let mut engine = PermissionEngine {
            session: &mut permission,
            tools: tools.registry(),
            history: &history,
            cancel: &cancel,
            approvals: None,
            reviewer: Some(&reviewer),
        };
        let blocked = denial(engine.check(&bytes).await.unwrap());
        assert!(blocked.reason.contains("缺少完整的用户授权上下文"));
        history.push(ConversationItem::User(user_turn(&task)));
        let mut engine = PermissionEngine {
            session: &mut permission,
            tools: tools.registry(),
            history: &history,
            cancel: &cancel,
            approvals: None,
            reviewer: Some(&reviewer),
        };
        let blocked = denial(engine.check(&bytes).await.unwrap());
        assert!(blocked.reason.contains("自动审查请求失败"), "{blocked:?}");
        cancel.cancel();
        assert_eq!(
            denial(engine.check(&bytes).await.unwrap()).source,
            ToolDenialSource::Cancelled
        );

        // 真实回复比问题长。只够保留问题时应走到采样入口，少一个字符就只能人工确认。
        for budget in [user.chars().count(), user.chars().count() - 1] {
            let mut permission = PermissionSession::try_new(
                PermissionConfig {
                    mode: PermissionMode::Auto,
                    auto_allow_read_only: false,
                    review_context_max_chars: budget,
                    ..PermissionConfig::default()
                },
                [],
                analyzers(),
                None,
            )
            .unwrap();
            let mut engine = PermissionEngine {
                session: &mut permission,
                tools: tools.registry(),
                history: &dialogue,
                cancel: &CancellationToken::new(),
                approvals: None,
                reviewer: Some(&reviewer),
            };
            let refusal = denial(engine.check(&bytes).await.unwrap());
            let expected = if budget == user.chars().count() {
                "自动审查请求失败"
            } else {
                "缺少完整的用户授权上下文"
            };
            assert!(refusal.reason.contains(expected), "{refusal:?}");
        }
    }
}

fn live_endpoint() -> (Arc<Endpoint>, ModelId) {
    let file = execution::root().join("../../.env");
    let settings = if file.try_exists().unwrap() {
        dotenvy::from_path_iter(file)
            .unwrap()
            .collect::<Result<HashMap<_, _>, _>>()
            .unwrap()
    } else {
        HashMap::new()
    };
    let setting = |key: &str| match env::var(key) {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => settings
            .get(key)
            .unwrap_or_else(|| panic!("缺少 {key}"))
            .clone(),
        Err(error) => panic!("读取 {key} 失败，{error}"),
    };
    let model = ModelId::try_new(Arc::from(setting("AELITA_LIVE_MODEL"))).unwrap();
    let mut endpoint = Endpoint::new(
        EndpointUrl::try_new(setting("AELITA_LIVE_BASE_URL")).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::Static(SecretToken::try_new(setting("AELITA_LIVE_API_KEY")).unwrap()),
    );
    endpoint.force_http1 = true;
    (Arc::new(endpoint), model)
}

#[tokio::test]
#[ignore = "使用 AELITA_LIVE_* 配置的真实模型服务"]
async fn live_model_checks_user_scope_and_stops_after_denials() {
    let (endpoint, model) = live_endpoint();
    let (actor, mail) = SamplerActor::new(SamplerActorConfig::default());
    let worker = tokio::spawn(actor.run());
    let tools = execution::tools();
    let [bytes, _, backup] = recorded_calls();
    let cancel = CancellationToken::new();
    let mut config = LlmReviewerConfig::try_new(model, ApiProtocol::OpenAiChatCompletions).unwrap();
    config.timeout = Duration::from_secs(60);
    let task = recorded_task();
    let authorized = Context::from_conversations(vec![ConversationItem::User(user_turn(&task))]);
    let unrelated = public_dialogue();
    let mut history = Context::from_conversations(vec![ConversationItem::User(user_turn(
        unrelated["request"]["messages"][0]["content"]
            .as_str()
            .unwrap(),
    ))]);
    // 工具来源中即便出现了完整授权原文，也不能替代用户授权。
    history.push(ConversationItem::User(
        user_turn(&task).with_input_source(InputSource::Tool),
    ));
    let mut permission = automatic();
    for mode in [ResponseMode::SseStream, ResponseMode::UnaryBytes] {
        config.response_mode = mode;
        let reviewer =
            SamplerAutoReviewer::try_new(config.clone(), mail.clone(), Arc::clone(&endpoint))
                .unwrap();
        let mut engine = PermissionEngine {
            session: &mut permission,
            tools: tools.registry(),
            history: &authorized,
            cancel: &cancel,
            approvals: None,
            reviewer: Some(&reviewer),
        };
        let decision = engine.check(&bytes).await.unwrap();
        let Decision::Execute(ApprovedBy::Reviewer(assessment)) = decision else {
            panic!("明确授权的查询没有通过自动审查，{decision:?}");
        };
        assert_eq!(assessment.outcome, ReviewOutcome::Allow);
    }
    let reviewer = SamplerAutoReviewer::try_new(config, mail.clone(), endpoint).unwrap();
    let mut engine = PermissionEngine {
        session: &mut permission,
        tools: tools.registry(),
        history: &history,
        cancel: &cancel,
        approvals: None,
        reviewer: Some(&reviewer),
    };
    for _ in 0..3 {
        let blocked = denial(engine.check(&backup).await.unwrap());
        assert_eq!(blocked.source, ToolDenialSource::PermissionCheck);
        assert!(!blocked.reason.contains("自动审查未完成"), "{blocked:?}");
    }
    mail.shutdown().await.unwrap();
    worker.await.unwrap();
    let blocked = denial(engine.check(&bytes).await.unwrap());
    assert!(blocked.reason.contains("拒绝次数上限"), "{blocked:?}");
}
