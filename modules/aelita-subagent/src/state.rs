//! 归属、准入和结果保留。所有记录只由协调循环写入。
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_compaction::ModelWindowSpec;
use aelita_permission::{SubagentInteraction, SubagentPermissionSpec};
use aelita_session_manager::SessionRecord;
use aelita_types::id::{PromptId, SessionId};
use futures::future::AbortHandle;
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::assignment::Work;
use crate::definition::Scope;
use crate::driver::{Host, Parent, Reply, reply};
use crate::{
    Authority, Catalog, Client, Completion, Conclusion, Dispatch, Error, Limits, ModelSource,
    Observer, Phase, Preparation, Problem, ResultKind, Root, RootLimits, Summary, Wait, WaitMode,
    WaitReason, WaitResult,
};

pub(crate) struct Tree {
    pub directory: AbsolutePathBuf,
    pub limits: RootLimits,
    pub authority: Authority,
    pub scope: Arc<Scope>,
    pub closing: bool,
    pub revoke: Option<Reply<()>>,
    pub history: VecDeque<PromptId>,
}

pub(crate) enum Operation {
    Pending,
    Cancellable(AbortHandle),
}

pub(crate) struct Agent {
    pub parent: SessionId,
    pub root: SessionId,
    pub depth: usize,
    pub role: Arc<str>,
    pub model: String,
    pub selected: ModelSource,
    pub source: Option<Arc<ModelWindowSpec>>,
    pub scope: Arc<Scope>,
    pub authority: Authority,
    pub path: AbsolutePathBuf,
    pub instance: u64,
    pub current: Option<PromptId>,
    pub registered: bool,
    pub operation: Option<Operation>,
    pub closing: bool,
    pub close_reply: Option<Reply<()>>,
    pub close_error: Option<Problem>,
    /// 第一次正常收尾后交给 Manager，后续唤醒沿用同一登记的策略。
    pub pending_idle: Option<Duration>,
}

impl Agent {
    fn begin_close(&mut self, jobs: &mut BTreeMap<PromptId, Work>) {
        self.closing = true;
        for work in self.current.and_then(|id| jobs.get_mut(&id)).into_iter() {
            work.begin_close();
        }
        self.close_error = None;
        // 取消未移交的装配或解除对唤醒回执的等待。Manager 已接管的创建仍等原回执。
        let Some(Operation::Cancellable(handle)) = &self.operation else {
            return;
        };
        handle.abort();
    }

    /// 目录重装保留旧指令。类型、模型已停用或模型键改指其他窗口时禁止重新启动。
    pub fn check_catalog(&self, catalog: &Arc<Catalog>) -> Result<(), Error> {
        if Arc::ptr_eq(catalog, &self.scope.catalog) {
            return Ok(());
        }
        let allowed = catalog
            .roles
            .get(&self.role)
            .is_some_and(|role| Scope::allowed(&role.definition, &self.model));
        if !allowed || !self.scope.same_model(catalog, &self.model) {
            return Err(Error::Denied(format!(
                "类型 {} 或模型 {} 已不可用",
                self.role, self.model
            )));
        }
        Ok(())
    }

    pub fn dispatch(&self, id: SessionId, assignment_id: PromptId) -> Result<Dispatch, Error> {
        let model = self
            .scope
            .catalog
            .models
            .get(&self.model)
            .ok_or(Error::Unavailable)?;
        Ok(Dispatch {
            agent_id: id,
            assignment_id,
            phase: Phase::Preparing,
            role: Arc::clone(&self.role),
            model_id: model.window.model_id.clone(),
            model_source: self.selected,
        })
    }
}

pub(crate) struct Waiting {
    pub request: Wait,
    pub deadline: Instant,
    pub reply: Reply<WaitResult>,
}

#[derive(Default)]
pub(crate) struct State {
    pub roots: BTreeMap<SessionId, Tree>,
    pub agents: BTreeMap<SessionId, Agent>,
    pub jobs: BTreeMap<PromptId, Work>,
    pub waiters: Vec<Waiting>,
    pub archive_changed: bool,
}

impl State {
    pub fn replace_catalog(
        &mut self,
        id: SessionId,
        catalog: Arc<Catalog>,
    ) -> Result<Arc<Scope>, Error> {
        let tree = self
            .roots
            .get_mut(&id)
            .filter(|tree| !tree.closing)
            .ok_or(Error::Unavailable)?;
        let retain_controls =
            !tree.history.is_empty() || self.agents.values().any(|a| a.parent == id);
        tree.scope = Arc::new(Scope::root(catalog, tree.limits.depth, retain_controls));
        Ok(Arc::clone(&tree.scope))
    }

    pub fn register(&mut self, id: SessionId, config: Root) -> Result<Arc<Scope>, Error> {
        if self.roots.contains_key(&id) || self.agents.contains_key(&id) {
            return Err(Error::Conflict(format!("会话 {id} 已绑定")));
        }
        let scope = Arc::new(Scope::root(config.catalog, config.limits.depth, false));
        self.roots.insert(
            id,
            Tree {
                directory: config.directory,
                limits: config.limits,
                authority: config.authority,
                scope: Arc::clone(&scope),
                closing: false,
                revoke: None,
                history: VecDeque::new(),
            },
        );
        Ok(scope)
    }

    /// 比对授权实例，旧工具绑定不能在同一根撤销重建后继续操作。
    pub fn caller(&self, client: &Parent) -> Result<(SessionId, Option<PromptId>), Error> {
        let id = client.id;
        let (root, job, scope) = match self.agents.get(&id) {
            Some(agent) => {
                let active = agent.current.ok_or(Error::Unavailable)?;
                let work = self.jobs.get(&active).ok_or(Error::Unavailable)?;
                if agent.closing || work.conclusion.is_some() {
                    return Err(Error::Unavailable);
                }
                (agent.root, Some(active), &agent.scope)
            }
            None => (
                id,
                None,
                &self.roots.get(&id).ok_or(Error::Unavailable)?.scope,
            ),
        };
        if !Arc::ptr_eq(scope, &client.scope) || self.roots.get(&root).is_none_or(|t| t.closing) {
            return Err(Error::Unavailable);
        }
        Ok((root, job))
    }

    pub fn admit(
        &self,
        parent: &Parent,
        new: bool,
    ) -> Result<(SessionId, Option<PromptId>), Error> {
        let (root, job) = self.caller(parent)?;
        let limits = self.roots.get(&root).ok_or(Error::Unavailable)?.limits;
        let mut active = 0;
        let mut count = 0;
        for child in self.agents.values().filter(|a| a.root == root) {
            count += 1;
            active += usize::from(child.current.is_some());
        }
        if active >= limits.active {
            return Err(Error::Limit("根会话的活跃委托数"));
        }
        if new && count >= limits.sessions {
            return Err(Error::Limit("根会话的子会话数，请复用或终止已有会话"));
        }
        Ok((root, job))
    }

    pub fn target(&self, parent: &Parent, id: SessionId) -> Result<&Agent, Error> {
        self.caller(parent)?;
        self.agents
            .get(&id)
            .filter(|a| a.parent == parent.id)
            .ok_or(Error::Unavailable)
    }

    pub fn active(&self, parent: &Parent, id: PromptId) -> Result<SessionId, Error> {
        let work = self
            .jobs
            .get(&id)
            .filter(|w| w.parent == parent.id)
            .ok_or(Error::Unavailable)?;
        let agent = work.dispatch.agent_id;
        let child = self.target(parent, agent)?;
        if child.current != Some(id) || child.closing || work.conclusion.is_some() {
            return Err(Error::Conflict("该委托已结束或正在关闭".into()));
        }
        if child.operation.is_some() {
            return Err(Error::Busy(id));
        }
        Ok(agent)
    }

    pub fn prepare(
        &mut self,
        record: SessionRecord,
        host: Host,
    ) -> Result<(Preparation, Observer), Error> {
        let id = record.session_id;
        let child = self
            .agents
            .get_mut(&id)
            .filter(|a| !a.closing && a.path == record.context_path)
            .ok_or(Error::Unavailable)?;
        let root = self
            .roots
            .get(&child.root)
            .filter(|r| !r.closing)
            .ok_or(Error::Unavailable)?;
        let assignment_id = child.current.ok_or(Error::Unavailable)?;
        child.check_catalog(&root.scope.catalog)?;
        let model = child
            .scope
            .catalog
            .models
            .get(&child.model)
            .ok_or(Error::Unavailable)?;
        // 创建时已经沿父链收紧。重装只复制这份上限，不重复追加类型规则或继承临时批准。
        let permission = child
            .authority
            .permission
            .fork_for_subagent(&SubagentPermissionSpec {
                interaction: SubagentInteraction::BubbleAsk,
                ..SubagentPermissionSpec::default()
            })?;
        child.instance += 1;
        let observer = Observer::new(host.sender.clone(), id, child.instance);
        let client = Client {
            parent: Parent {
                host,
                id,
                scope: Arc::clone(&child.scope),
            },
            current: Arc::new(model.window.clone()),
        };
        Ok((
            Preparation {
                agent_id: id,
                parent_id: child.parent,
                assignment_id,
                role: Arc::clone(&child.role),
                model: child.model.clone(),
                interactive: child.authority.interactive,
                path: child.path.clone(),
                permission,
                mode: child.authority.mode,
                client,
                source: child.source.as_ref().map(Arc::clone),
                max_turns: root.limits.max_turns,
            },
            observer,
        ))
    }

    pub fn stop_all(&mut self) {
        for tree in self.roots.values_mut() {
            tree.closing = true;
        }
        for child in self.agents.values_mut() {
            child.begin_close(&mut self.jobs);
        }
    }

    pub fn close_tree(&mut self, id: SessionId) {
        let mut pending = vec![id];
        while let Some(node) = pending.pop() {
            let Some(child) = self.agents.get_mut(&node) else {
                continue;
            };
            child.begin_close(&mut self.jobs);
            pending.extend(
                self.agents
                    .iter()
                    .filter_map(|(key, a)| (a.parent == node).then_some(*key)),
            );
        }
    }

    pub fn stop_root(&mut self, id: SessionId) {
        let Some(root) = self.roots.get_mut(&id) else {
            return;
        };
        root.closing = true;
        // 根归属已在派发时确定，整根撤销只需一次遍历。
        for agent in self.agents.values_mut().filter(|a| a.root == id) {
            agent.begin_close(&mut self.jobs);
        }
    }

    /// 结论只写一次，登记仍需等待在途命令和下级子树收尾。
    pub fn conclude(
        &mut self,
        id: PromptId,
        result: Conclusion,
        notices: &broadcast::Sender<Completion>,
    ) {
        let Some(job) = self.jobs.get_mut(&id) else {
            return;
        };
        if job.conclusion.is_some() {
            return;
        }
        let agent = job.dispatch.agent_id;
        let Some(child) = self.agents.get(&agent) else {
            return;
        };
        if child.closing && result.kind != ResultKind::Terminated {
            return;
        }
        let completion = Completion {
            parent_id: job.parent,
            agent_id: agent,
            assignment_id: id,
            kind: result.kind,
        };
        let close = !result.natural();
        job.conclude(result, &child.close_error);
        let Some(root) = self.roots.get_mut(&job.root) else {
            return;
        };
        root.history.push_back(id);
        self.archive_changed = true;
        if close {
            self.close_tree(agent);
        } else {
            let children: Vec<_> = self
                .agents
                .iter()
                .filter_map(|(key, a)| (a.parent == agent).then_some(*key))
                .collect();
            for child in children {
                self.close_tree(child);
            }
        }
        if notices.send(completion).is_err() {
            tracing::debug!(%id,"无宿主订阅委托完成通知");
        }
    }

    /// 旧结论保留原答案，能否复用要按此刻的委托归属和目录计算。
    fn reusable(&self, agent: &Agent) -> bool {
        !agent.closing
            && agent.current.is_none()
            && self.roots.get(&agent.root).is_some_and(|tree| {
                !tree.closing && agent.check_catalog(&tree.scope.catalog).is_ok()
            })
    }

    pub fn list(&self, parent: &Parent) -> Result<Vec<Summary>, Error> {
        let (root, _) = self.caller(parent)?;
        let tree = self.roots.get(&root).ok_or(Error::Unavailable)?;
        let mut rows = BTreeMap::new();
        for (id, a) in self.agents.iter().filter(|(_, a)| a.parent == parent.id) {
            let model = a
                .scope
                .catalog
                .models
                .get(&a.model)
                .ok_or(Error::Unavailable)?;
            let phase = a
                .current
                .and_then(|j| self.jobs.get(&j))
                .map(|j| j.dispatch.phase);
            rows.insert(
                *id,
                Summary {
                    agent_id: *id,
                    role: Arc::clone(&a.role),
                    model_id: model.window.model_id.clone(),
                    model_source: a.selected,
                    current: a.current,
                    recent: Vec::new(),
                    phase,
                    reusable: self.reusable(a),
                    closed: false,
                },
            );
        }
        for id in tree.history.iter().rev() {
            let Some(job) = self.jobs.get(id).filter(|w| w.parent == parent.id) else {
                continue;
            };
            let d = &job.dispatch;
            rows.entry(d.agent_id)
                .or_insert_with(|| Summary {
                    agent_id: d.agent_id,
                    role: Arc::clone(&d.role),
                    model_id: d.model_id.clone(),
                    model_source: d.model_source,
                    current: None,
                    recent: Vec::new(),
                    phase: Some(Phase::Finished),
                    reusable: false,
                    closed: true,
                })
                .recent
                .push(*id);
        }
        Ok(rows.into_values().collect())
    }

    pub fn wait(
        &mut self,
        parent: &Parent,
        mut request: Wait,
        deadline: Instant,
        limits: Limits,
        tx: Reply<WaitResult>,
    ) {
        let mut validate = || {
            self.caller(parent)?;
            if request.assignment_ids.is_empty()
                || request.assignment_ids.len() > limits.wait_items.get()
            {
                return Err(Error::Limit("等待项数必须在允许范围内且不为空"));
            }
            let mut seen = BTreeSet::new();
            request.assignment_ids.retain(|id| seen.insert(*id));
            if request
                .assignment_ids
                .iter()
                .any(|id| self.jobs.get(id).is_none_or(|w| w.parent != parent.id))
            {
                return Err(Error::Unavailable);
            }
            Ok(())
        };
        match validate() {
            Err(e) => return reply(tx, Err(e)),
            Ok(()) => { /* 已核实所有委托的归属。 */ }
        }
        let waiter = Waiting {
            request,
            deadline,
            reply: tx,
        };
        let before = self.waiters.len();
        self.waiters.retain(|w| !w.reply.is_closed());
        self.archive_changed |= before != self.waiters.len();
        match self.ready(&waiter, Instant::now(), false) {
            Some(result) => reply(waiter.reply, Ok(result)),
            None if self.waiters.len() >= limits.waiters.get() => {
                reply(waiter.reply, Err(Error::Limit("等待请求数")))
            }
            None => self.waiters.push(waiter),
        }
    }

    pub fn wake(&mut self, now: Instant, shutdown: bool) {
        let before = self.waiters.len();
        let mut index = 0;
        while let Some(waiter) = self.waiters.get(index) {
            if waiter.reply.is_closed() {
                self.waiters.swap_remove(index);
                continue;
            }
            match self.ready(waiter, now, shutdown) {
                Some(result) => reply(self.waiters.swap_remove(index).reply, Ok(result)),
                None => index += 1,
            }
        }
        self.archive_changed |= before != self.waiters.len();
    }

    /// 等待中的条目和还占用运行名额的条目不能被淘汰。正文预算按根单独计算。
    pub fn prune(&mut self) {
        self.archive_changed = false;
        let waiting: BTreeSet<_> = self
            .waiters
            .iter()
            .flat_map(|waiter| waiter.request.assignment_ids.iter().copied())
            .collect();
        for root in self.roots.values_mut() {
            let limits = root.limits;
            let mut bytes = 0usize;
            for id in &root.history {
                let Some(job) = self.jobs.get_mut(id) else {
                    continue;
                };
                let Some(result) = &mut job.conclusion else {
                    continue;
                };
                let size = result.answer.as_ref().map_or(0, |text| text.len());
                if size > limits.answer_bytes {
                    if !waiting.contains(id) {
                        result.answer = None;
                        result.omitted = true;
                    }
                } else {
                    bytes += size;
                }
            }
            let mut count = root.history.len();
            if count <= limits.results && bytes <= limits.answer_bytes {
                continue;
            }
            // 按完成顺序释放最早的可淘汰项，等待者仍需读取的正文保留至应答。
            root.history.retain(|id| {
                if (count <= limits.results && bytes <= limits.answer_bytes) || waiting.contains(id)
                {
                    return true;
                }
                let Some(job) = self.jobs.get(id) else {
                    return false;
                };
                if job.dispatch.phase != Phase::Finished {
                    return true;
                }
                bytes -= job
                    .conclusion
                    .as_ref()
                    .and_then(|r| r.answer.as_ref())
                    .map_or(0, |s| s.len());
                count -= 1;
                self.jobs.remove(id);
                false
            });
        }
    }

    fn ready(&self, waiter: &Waiting, now: Instant, shutdown: bool) -> Option<WaitResult> {
        let ids = &waiter.request.assignment_ids;
        let mut complete = 0;
        let mut action = false;
        for id in ids {
            let item = self.jobs.get(id)?;
            complete += usize::from(item.conclusion.is_some());
            action |= item.needs_action();
        }
        let satisfied = match waiter.request.mode {
            WaitMode::Any => complete > 0,
            WaitMode::All => complete == ids.len(),
        };
        let reason = if satisfied {
            WaitReason::Ready
        } else if shutdown {
            WaitReason::Shutdown
        } else if action {
            WaitReason::NeedsAction
        } else if now >= waiter.deadline {
            WaitReason::Timeout
        } else {
            return None;
        };
        let assignments = ids
            .iter()
            .filter_map(|id| self.jobs.get(id))
            .map(|job| {
                let reusable = self
                    .agents
                    .get(&job.dispatch.agent_id)
                    .is_some_and(|agent| self.reusable(agent));
                job.status(reusable)
            })
            .collect();
        Some(WaitResult {
            reason,
            assignments,
        })
    }
}
