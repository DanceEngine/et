//! 只在测试宿主中维护父子关系。模型和直接调用者共用真实工具、邮箱与上下文文件。

mod live;
mod tools;

use std::collections::HashMap;
use std::future::ready;
use std::num::NonZeroU32;
use std::sync::Arc;

use aelita_compaction::CompactionTools;
use aelita_events::{Event, LoopOutcome, ObservationReceiver, TurnFailure};
use aelita_permission::{PermissionRule, RuleAction, RuleLayer, ToolSelector};
use aelita_sampler::CanonicalErrorKind;
use aelita_session::{MailAddr, SessionCommand};
use aelita_session_manager::{
    CreateSession, ManagerError, PreparedSession, SessionInfo, SessionManager, SessionState,
};
use aelita_tool_executor::{ToolError, ToolExecutor, ToolSet};
use aelita_types::basic_types::{ToolInput, ToolUse};
use aelita_types::context::{Context, ConversationItem, ToolResultItem};
use aelita_types::id::{PromptId, PromptSegmentSource, RequestId, SessionId, ToolCallId, ToolName};
use aelita_types::prompt::{SystemPrompt, SystemPromptSegment, TrustLevel};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::host::{
    FIRST, Host, SECOND, Sampling, WAIT, config, execution, finished, limits, question, recorded,
};
use tools::{
    Action, Message, Posted, REPLY, Reply, Request, SEND, SPAWN, Spawn, TERMINATE, Target, UNLOAD,
    child_tools, parent_tools,
};

const PARENT: &str = "只执行用户当前指定的一次工具操作。收到子会话的回信时简短确认，不调用工具。";
const CHILD: &str =
    "你是子会话。每次收到问题都用 reply_parent 将答案发给父会话一次，工具成功后简短结束本轮。";

struct Family {
    host: Host,
    manager: SessionManager<()>,
    sampling: Sampling,
    parent: SessionId,
    parent_tools: Arc<ToolSet<()>>,
    child_tools: Arc<ToolSet<()>>,
    requests: mpsc::Receiver<Request>,
    children: HashMap<SessionId, ObservationReceiver>,
}

impl Family {
    async fn start(sampling: Sampling) -> (Self, ObservationReceiver) {
        let (host, manager) = Host::start(limits());
        let parent = SessionId::now_v7();
        let (tx, requests) = mpsc::channel(4);
        let family = Self {
            parent_tools: parent_tools(manager.router(), tx),
            child_tools: child_tools(manager.router(), parent),
            host,
            manager,
            sampling,
            parent,
            requests,
            children: HashMap::new(),
        };
        let (create, events) = family.session(parent, &family.parent_tools, PARENT);
        family.manager.create(create).await.unwrap();
        (family, events)
    }

    /// 只授权当前角色实际注册的工具。冷恢复时重新接上子会话的回信能力。
    fn session(
        &self,
        id: SessionId,
        tools: &Arc<ToolSet<()>>,
        instruction: &str,
    ) -> (CreateSession<()>, ObservationReceiver) {
        let mut specs = Vec::new();
        let mut rules = Vec::new();
        for tool in tools.registry().direct() {
            specs.push(tool.spec().clone());
            rules.push(PermissionRule {
                layer: RuleLayer::Project,
                action: RuleAction::Allow,
                tool: ToolSelector::Exact(tool.spec().name.clone()),
                target: None,
                reason: None,
            });
        }
        let mut config = config(self.host.path(id), self.sampling);
        config.run.limits.max_turns = NonZeroU32::new(4);
        config.run.tools = Some(CompactionTools {
            defs: Arc::new(specs),
            precomputed_wire_bytes: 0,
        });
        let source = PromptSegmentSource::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap();
        config.run.system = Some(Arc::new(SystemPrompt::new([SystemPromptSegment::new(
            source,
            instruction,
        )])));
        let (runtime, events) = self.host.runtime_with_tools(Arc::clone(tools), rules);
        (
            CreateSession {
                id,
                config,
                runtime,
            },
            events,
        )
    }

    async fn manage(&mut self, action: Action) -> Result<Target, ManagerError> {
        match action {
            Action::Spawn => {
                let id = SessionId::now_v7();
                let (create, events) = self.session(id, &self.child_tools, CHILD);
                self.manager.create(create).await?;
                self.children.insert(id, events);
                Ok(Target { session_id: id })
            }
            Action::Unload(target) | Action::Terminate(target)
                if !self.children.contains_key(&target.session_id) =>
            {
                Err(ManagerError::UnknownSession(target.session_id))
            }
            Action::Unload(target) => {
                self.manager.unload(target.session_id).await?;
                Ok(target)
            }
            Action::Terminate(target) => {
                self.manager.close(target.session_id).await?;
                // 退出事件仍归观测方消费，待核对终止结果时再释放接收端。
                Ok(target)
            }
        }
    }

    /// 工具等待管理结果期间，宿主持续响应资源装配。发信工具无需预查在线状态。
    async fn drive<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                result = &mut work => return result,
                Some(request) = self.requests.recv() => {
                    let result = self.manage(request.action).await
                        .map_err(|error| ToolError::Execution(error.to_string()));
                    request.reply.send(result).unwrap();
                }
                Some(boot) = self.host.activations.recv() => {
                    let id = boot.record.session_id;
                    let previous = self.children.get(&id).expect("唤醒了未登记的子会话");
                    assert!(previous.is_closed(), "旧实例还没有退出");
                    let (request, events) = self.session(id, &self.child_tools, CHILD);
                    self.children.insert(id, events);
                    let prepared = PreparedSession {
                        config: request.config,
                        runtime: request.runtime,
                        answers: Vec::new(),
                    };
                    assert!(boot.resources.send(prepared).is_ok());
                }
            }
        }
    }

    async fn info(&self, id: SessionId) -> SessionInfo {
        self.manager
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.record.session_id == id)
            .unwrap()
    }

    async fn assert_online(&self, id: SessionId) {
        let info = self.info(id).await;
        let SessionState::Online = info.state else {
            panic!("完成一轮后应保持驻留")
        };
        assert_eq!(info.pending, 0);
    }

    /// 先查驻留状态，再取在线邮箱，避免一次显式 resume 掩盖意外卸载。
    async fn idle(&self, id: SessionId) -> MailAddr {
        self.assert_online(id).await;
        let addr = self.manager.resume(id).await.unwrap();
        assert!(!busy(&addr, id).await);
        addr
    }

    async fn shutdown(self) {
        assert!(self.children.is_empty());
        let report = self.manager.shutdown().await.unwrap();
        assert_eq!(report.len(), 1);
        assert!(report.get(&self.parent).unwrap().is_ok());
        self.host.stop().await;
    }
}

/// 在已经拿到的原邮箱上询问忙闲，不触发任何管理操作。
async fn busy(addr: &MailAddr, id: SessionId) -> bool {
    let (send, receive) = oneshot::channel();
    assert!(
        addr.control
            .send(SessionCommand::Status(send))
            .await
            .is_ok()
    );
    let status = timeout(WAIT, receive).await.unwrap().unwrap().unwrap();
    assert_eq!(status.session_id, id);
    status.busy
}

/// 调用方按公开工具契约提交真实会话 ID 和录制问题，通过执行器取得配对结果。
async fn invoke(tools: Arc<ToolSet<()>>, name: &str, input: impl Serialize) -> ToolResultItem {
    let executor = ToolExecutor::new(execution(tools, CancellationToken::new()), |_| ready(()));
    let call_id = ToolCallId::try_new(Arc::from(RequestId::now_v7().to_string())).unwrap();
    let call = ToolUse::new(
        call_id.clone(),
        ToolName::try_new(Arc::from(name)).unwrap(),
        ToolInput::new(serde_json::to_value(input).unwrap()),
    );
    executor.add(0, call).await.unwrap();
    let mut results = executor.wait_all().await.unwrap();
    assert_eq!(results.len(), 1);
    let item = results.pop().unwrap().tool_result;
    assert_eq!(item.tool_call_id, call_id);
    item
}

fn decode<T: DeserializeOwned>(item: &ToolResultItem) -> T {
    assert!(!item.is_error, "工具失败，{}", item.text_content());
    serde_json::from_str(&item.text_content()).unwrap()
}

fn received(window: &Context, prompt_id: PromptId) -> String {
    let mut inputs = window.conversations().iter().filter_map(|entry| {
        let ConversationItem::User(user) = entry else {
            return None;
        };
        (user.prompt.id == prompt_id).then_some(&user.prompt)
    });
    let prompt = inputs.next().expect("工作窗口中缺少已受理的来信");
    assert!(inputs.next().is_none(), "同一条来信被写入多次");
    assert_eq!(prompt.trust, TrustLevel::External);
    prompt.text_content()
}

impl Family {
    async fn call(&mut self, name: &str, input: impl Serialize) -> ToolResultItem {
        let work = invoke(Arc::clone(&self.parent_tools), name, input);
        timeout(WAIT, self.drive(work)).await.unwrap()
    }

    async fn removed(&mut self, target: Target) {
        let id = target.session_id;
        let before = self.host.window(id);
        let ended: Target = decode(&self.call(TERMINATE, target).await);
        assert_eq!(ended.session_id, id);
        self.check_returned(id, &before).await;
    }

    async fn check_returned(&mut self, id: SessionId, before: &Context) {
        assert!(self.children.remove(&id).unwrap().is_closed());
        assert!(
            !self
                .manager
                .list()
                .await
                .unwrap()
                .iter()
                .any(|item| item.record.session_id == id)
        );
        let post = Message {
            session_id: id,
            message: question(SECOND).prompt.text_content(),
        };
        let error = self.call(SEND, post).await;
        assert!(error.is_error);
        assert!(
            error
                .text_content()
                .contains(&ManagerError::UnknownSession(id).to_string())
        );
        assert_eq!(&self.host.window(id), before);
    }

    /// 本地用例只检验路由、归约与落盘，采样器会明确报告请求大小超限。
    async fn local_post(&mut self, id: SessionId, sample: &str) -> Vec<Event> {
        let message = question(sample).prompt.text_content();
        let sent: Posted = decode(
            &self
                .call(
                    SEND,
                    Message {
                        session_id: id,
                        message: message.clone(),
                    },
                )
                .await,
        );
        let (log, end) = finished(self.children.get_mut(&id).unwrap(), WAIT).await;
        let LoopOutcome::Failed(failure) = end.outcome else {
            panic!("未观察到真实采样器的请求限制")
        };
        let TurnFailure::Model(error) = failure.as_ref() else {
            panic!("采样器未返回模型错误")
        };
        assert_eq!(error.kind, CanonicalErrorKind::ContextLength);
        assert_eq!(received(&self.host.window(id), sent.prompt_id), message);
        log
    }
}

#[tokio::test]
async fn tools_deliver_both_ways_and_reopen_only_the_unloaded_child() {
    let (mut family, mut parent_events) = Family::start(Sampling::Limited).await;
    let target: Target = decode(&family.call(SPAWN, Spawn {}).await);
    let other: Target = decode(&family.call(SPAWN, Spawn {}).await);
    let id = target.session_id;
    assert_ne!(id, other.session_id);
    let old = family.idle(id).await;
    let sibling = family.idle(other.session_id).await;
    family.local_post(id, FIRST).await;
    assert!(family.host.window(other.session_id).is_empty());

    // 调用子会话实际注册的回信工具，正文直接取自同一对公开录制的问答。
    let recorded = recorded(FIRST);
    let answer = recorded
        .pointer("/response/choices/0/message/content")
        .unwrap()
        .as_str()
        .unwrap();
    let reply = invoke(
        Arc::clone(&family.child_tools),
        REPLY,
        Reply {
            message: answer.to_owned(),
        },
    );
    let sent: Posted = decode(&timeout(WAIT, reply).await.unwrap());
    finished(&mut parent_events, WAIT).await;
    assert_eq!(
        received(&family.host.window(family.parent), sent.prompt_id),
        answer
    );

    let unloaded: Target = decode(&family.call(UNLOAD, target).await);
    assert_eq!(unloaded.session_id, id);
    assert!(old.input.is_closed() && old.control.is_closed());
    let SessionState::Dormant = family.info(id).await.state else {
        panic!("卸载未保留休眠登记")
    };
    let saved = family.host.window(id);
    let log = family.local_post(id, SECOND).await;
    let Some(Event::SessionResumed(resumed)) = log.first() else {
        panic!("没有恢复子会话")
    };
    assert_eq!(resumed.session.session_id, id);
    let reopened = family.idle(id).await;
    assert!(!reopened.input.same_channel(&old.input));
    assert!(!reopened.control.same_channel(&old.control));
    assert!(
        family
            .host
            .window(id)
            .conversations()
            .starts_with(saved.conversations())
    );
    family.removed(target).await;
    assert!(reopened.input.is_closed());

    // 终止一个子会话不能撤下另一个的地址。已卸载的目标也可以直接撤销登记。
    family.local_post(other.session_id, SECOND).await;
    assert!(
        family
            .idle(other.session_id)
            .await
            .input
            .same_channel(&sibling.input)
    );
    let stopped: Target = decode(&family.call(UNLOAD, other).await);
    family.removed(stopped).await;
    family.shutdown().await;
}
