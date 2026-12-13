//! 父会话通过工具申请生命周期操作。两侧发信都直接使用路由器，回信目的地由宿主绑定。

use std::marker::PhantomData;
use std::sync::Arc;

use aelita_agent_loop::{FollowUpMode, QueuedPrompt};
use aelita_session::Receipt;
use aelita_session_manager::SessionRouter;
use aelita_tool_executor::{Invocation, ToolBinding, ToolError, ToolSet};
use aelita_tools::{ToolContract, ToolExposure, ToolMetadata, ToolSource};
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::id::{PromptId, SessionId, ToolName};
use aelita_types::prompt::{Delivery, Prompt, TrustLevel};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::host::now;

pub const SPAWN: &str = "spawn_agent";
pub const SEND: &str = "send_message";
pub const REPLY: &str = "reply_parent";
pub const UNLOAD: &str = "unload_agent";
pub const TERMINATE: &str = "terminate_agent";

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Spawn {}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// spawn_agent 返回的子会话 ID。
    #[schemars(with = "String")]
    pub session_id: SessionId,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Message {
    #[schemars(with = "String")]
    pub session_id: SessionId,
    pub message: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub message: String,
}

#[derive(Deserialize, Serialize)]
pub struct Posted {
    pub prompt_id: PromptId,
}

pub enum Action {
    Spawn,
    Unload(Target),
    Terminate(Target),
}

pub struct Request {
    pub action: Action,
    pub reply: oneshot::Sender<Result<Target, ToolError>>,
}

struct Contract<I, O>(PhantomData<(I, O)>);

impl<I: DeserializeOwned + JsonSchema, O> ToolContract for Contract<I, O> {
    type Input = I;
    type Output = O;
}

/// 从同一份 Rust 契约生成模型可见的参数和执行器实际校验的输入。
fn binding<I, O, F>(
    name: &'static str,
    description: &'static str,
    run: impl Fn(I) -> F + Send + Sync + 'static,
) -> ToolBinding<()>
where
    I: DeserializeOwned + JsonSchema + 'static,
    O: Serialize + 'static,
    F: Future<Output = Result<O, ToolError>> + Send + 'static,
{
    ToolBinding::typed::<Contract<I, O>>(
        ToolName::try_new(Arc::from(name)).unwrap(),
        Some(Arc::from(description)),
        ToolMetadata {
            source: ToolSource::Builtin,
            exposure: ToolExposure::Direct,
            aliases: Box::new([]),
            namespace: None,
            search_hint: None,
        },
        move |input| {
            Ok(Invocation::concurrent(run(input), |output| {
                let text = serde_json::to_string(&output)
                    .map_err(|error| ToolError::Conversion(error.to_string()))?;
                Ok([ToolExecOutput::text(text, None)])
            }))
        },
    )
    .unwrap()
}

async fn manage(tx: mpsc::Sender<Request>, action: Action) -> Result<Target, ToolError> {
    let (reply, result) = oneshot::channel();
    tx.send(Request { action, reply })
        .await
        .map_err(|error| ToolError::Execution(error.to_string()))?;
    result
        .await
        .map_err(|error| ToolError::Execution(error.to_string()))?
}

/// 代理转发的正文来自外部，保留独立输入 ID，按追加消息投递。
async fn post(router: SessionRouter, target: SessionId, text: String) -> Result<Posted, ToolError> {
    let prompt_id = PromptId::now_v7();
    let mut prompt = Prompt::system_injection_text(prompt_id, now(), Delivery::FollowUp, text);
    prompt.trust = TrustLevel::External;
    let input = QueuedPrompt {
        prompt,
        follow_up: FollowUpMode::Single,
    };
    let receipt = router
        .send_prompt(target, input)
        .await
        .map_err(|error| ToolError::Execution(error.to_string()))?;
    assert_eq!(receipt, Receipt::Queued);
    Ok(Posted { prompt_id })
}

pub fn parent_tools(router: SessionRouter, tx: mpsc::Sender<Request>) -> Arc<ToolSet<()>> {
    let create = tx.clone();
    let unload = tx.clone();
    ToolSet::build([
        binding(
            SPAWN,
            "创建空闲子会话，返回 session_id。",
            move |_: Spawn| manage(create.clone(), Action::Spawn),
        ),
        binding(
            SEND,
            "向指定子会话发送消息。已卸载时自动恢复，返回受理的 prompt_id。",
            move |input: Message| post(router.clone(), input.session_id, input.message),
        ),
        binding(
            UNLOAD,
            "卸载已完成工作的子会话，保留 ID 和历史以供下次发信。",
            move |target| manage(unload.clone(), Action::Unload(target)),
        ),
        binding(
            TERMINATE,
            "终止子会话并撤销登记，后续发信将失败。",
            move |target| manage(tx.clone(), Action::Terminate(target)),
        ),
    ])
    .unwrap()
}

pub fn child_tools(router: SessionRouter, parent: SessionId) -> Arc<ToolSet<()>> {
    ToolSet::build([binding(
        REPLY,
        "将答案发送给父会话，返回受理的 prompt_id。",
        move |input: Reply| post(router.clone(), parent, input.message),
    )])
    .unwrap()
}
