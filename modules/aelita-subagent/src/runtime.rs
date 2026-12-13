//! 驱动只收信和归并。所有 Manager、Router 及控制回执都在有界在途集合中等待。
use std::collections::BTreeSet;
use std::sync::Arc;

use aelita_agent_loop::{FollowUpMode, QueuedPrompt};
use aelita_events::SessionOrigin;
use aelita_session::{ForkRequest, MailError, Receipt, SessionCommand, SessionError};
use aelita_session_manager::{
    CreateSession, ForkSession, LifecycleEvent, ManagerError, SendFailure, SessionFactory,
    SessionManager, SessionRecord, SessionState,
};
use aelita_types::id::{PromptId, SessionId, Timestamp, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt, TrustLevel};
use aelita_types::protocol::Usage;
use futures::{
    StreamExt,
    future::{AbortHandle, AbortRegistration, Abortable, BoxFuture, abortable},
    stream::FuturesUnordered,
};
use tokio::sync::{broadcast::error::RecvError, oneshot};
use tokio::time::{Instant, sleep_until};

use crate::assembly::PORTABLE_REQUIRED;
use crate::assignment::Work;
use crate::driver::{Command, Control, Reply, reply};
use crate::observe::Fact;
use crate::state::{Agent, Operation, State};
use crate::{
    Client, Conclusion, Controlled, DeliveryStatus, Dispatch, Driver, Error, Followup, Message,
    Parent, Phase, Problem, ResultKind, Sent, Spawn, Stage, Terminate,
};

enum Posted {
    First(Reply<Dispatch>),
    Supplement(Reply<Sent>),
}

enum Launch {
    Create(AbortRegistration),
    Fork(ForkSession),
}

struct First {
    record: SessionRecord,
    input: QueuedPrompt,
    reply: Reply<Dispatch>,
    stage: Stage,
}

enum Done {
    Created(First, Result<(), ManagerError>),
    Posted(
        SessionId,
        PromptId,
        PromptId,
        Posted,
        Result<Receipt, SendFailure>,
    ),
    Control(
        SessionId,
        PromptId,
        Control,
        Reply<Controlled>,
        Result<Receipt, Error>,
    ),
    Closed(SessionId, Result<(), ManagerError>),
    Idle(SessionId, Result<(), ManagerError>),
    Reconciled(Result<Vec<(SessionId, Option<ManagerError>)>, ManagerError>),
}

pub(crate) struct Runtime<'a, C, F> {
    manager: &'a SessionManager<C>,
    factory: &'a F,
    driver: Driver,
    state: State,
    operations: FuturesUnordered<BoxFuture<'a, Done>>,
    shutting_down: bool,
    shutdown: Option<Reply<()>>,
    reconcile: bool,
    fault: Option<ManagerError>,
}

impl<'a, C: Send + 'static, F: SessionFactory<Context = C>> Runtime<'a, C, F> {
    pub async fn run(
        driver: Driver,
        manager: &'a SessionManager<C>,
        factory: &'a F,
    ) -> Result<(), Error> {
        let mut events = manager.subscribe();
        let mut runtime = Self {
            manager,
            factory,
            driver,
            state: State::default(),
            operations: FuturesUnordered::new(),
            shutting_down: false,
            shutdown: None,
            reconcile: false,
            fault: None,
        };
        loop {
            let deadline = runtime.state.waiters.iter().map(|w| w.deadline).min();
            tokio::select! {
                // Manager 先广播 Removed 再交付 close 回执。先归并已就绪的操作，
                // 让随后入队的派发看到已经释放的名额。每轮仍会检查全部等待期限。
                biased;
                Some(done) = runtime.operations.next(), if !runtime.operations.is_empty() => {
                    runtime.done(done);
                    runtime.settle();
                },
                message = runtime.driver.inbox.recv() => match message {
                    Some(command) => runtime.command(command),
                    None => runtime.stop(None),
                },
                event = events.recv(), if !runtime.shutting_down => match event {
                    Ok(event) => runtime.lifecycle(event),
                    Err(RecvError::Lagged(_)) => {
                        runtime.reconcile = true;
                        runtime.settle();
                    }
                    Err(RecvError::Closed) => runtime.stop(None),
                },
                () = async { let Some(at)=deadline else {return}; sleep_until(at).await }, if deadline.is_some() => {
                    // 下方统一在截止时刻重读结果。
                }
            }
            // 持续查询也不能饿死已有等待者。只读命令无须重新遍历代理树。
            let now = Instant::now();
            if deadline.is_some_and(|at| now >= at) {
                runtime.state.wake(now, false);
            }
            if runtime.state.archive_changed {
                runtime.state.prune();
            }
            if runtime.shutting_down
                && runtime.operations.is_empty()
                && runtime.state.agents.is_empty()
            {
                let outcome = runtime.fault.map_or(Ok(()), Err);
                for tx in runtime.shutdown.into_iter() {
                    reply(tx, outcome.clone().map_err(Error::from));
                }
                return outcome.map_err(Error::from);
            }
        }
    }

    fn capacity(&self) -> Result<(), Error> {
        if self.operations.len() >= self.driver.limits.operations.get() {
            return Err(Error::Limit("在途操作数"));
        }
        Ok(())
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Register(id, root, tx) => {
                reply(
                    tx,
                    if self.shutting_down {
                        Err(Error::Stopped)
                    } else {
                        self.state.register(id, *root)
                    },
                );
            }
            Command::ReplaceCatalog(id, catalog, tx) => {
                reply(tx, self.state.replace_catalog(id, catalog))
            }
            Command::PendingFork(id, tx) => {
                let pending = self
                    .state
                    .jobs
                    .get(&id)
                    .and_then(|job| job.pending_fork.as_deref())
                    .map(|(record, _)| record.clone())
                    .ok_or(Error::Unavailable);
                reply(tx, pending);
            }
            Command::ResumeFork(id, tx) => match self.resume_fork(id) {
                Ok((record, input)) => {
                    let manager = self.manager;
                    self.operations.push(Box::pin(async move {
                        let result = manager.register(record.clone()).await;
                        Done::Created(
                            First {
                                record,
                                input,
                                reply: tx,
                                stage: Stage::Fork,
                            },
                            result,
                        )
                    }));
                }
                Err(error) => reply(tx, Err(error)),
            },
            Command::Prepare(record, host, tx) => reply(tx, self.state.prepare(record, host)),
            Command::Observe(id, instance, fact) => self.observe(id, instance, fact),
            Command::Spawn(client, input, tx) => match self.spawn(&client, input) {
                Ok((record, launch, prompt)) => {
                    let first = First {
                        record,
                        input: prompt,
                        reply: tx,
                        stage: match &launch {
                            Launch::Fork(_) => Stage::Fork,
                            Launch::Create(_) => Stage::Prepare,
                        },
                    };
                    let manager = self.manager;
                    let factory = self.factory;
                    self.operations.push(Box::pin(async move {
                        let result = match launch {
                            Launch::Fork(request) => manager.fork(request).await.map(drop),
                            Launch::Create(cancel) => match Abortable::new(
                                factory.prepare(&first.record, manager.router()),
                                cancel,
                            )
                            .await
                            {
                                Err(_) => Err(ManagerError::Closing(first.record.session_id)),
                                Ok(Err(e)) => Err(ManagerError::PrepareFailed(Arc::new(e))),
                                Ok(Ok(ready)) => manager
                                    .create(CreateSession {
                                        id: first.record.session_id,
                                        config: ready.config,
                                        runtime: ready.runtime,
                                    })
                                    .await
                                    .map(drop),
                            },
                        };
                        Done::Created(first, result)
                    }));
                }
                Err(e) => reply(tx, Err(e)),
            },
            Command::Follow(parent, input, tx) => {
                let agent = input.agent_id;
                match self.follow(&parent, input) {
                    Ok(prompt) => self.post(agent, prompt.prompt.id, prompt, Posted::First(tx)),
                    Err(e) => reply(tx, Err(e)),
                }
            }
            Command::Message(parent, input, tx) => {
                let id = input.assignment_id;
                match self.supplement(&parent, input) {
                    Ok((agent, prompt)) => self.post(agent, id, prompt, Posted::Supplement(tx)),
                    Err(e) => reply(tx, Err(e)),
                }
            }
            Command::Wait(parent, request, duration, tx) => {
                let limits = self.driver.limits;
                match Instant::now().checked_add(duration) {
                    Some(deadline) if duration <= limits.max_wait => {
                        self.state.wait(&parent, request, deadline, limits, tx)
                    }
                    Some(_) | None => reply(tx, Err(Error::Limit("等待期限"))),
                }
            }
            Command::List(parent, tx) => reply(tx, self.state.list(&parent)),
            Command::Control(parent, id, control, tx) => match self.control(&parent, id, control) {
                Ok(agent) => {
                    let manager = self.manager;
                    self.operations.push(Box::pin(async move {
                        Done::Control(
                            agent,
                            id,
                            control,
                            tx,
                            control_session(manager, agent, control).await,
                        )
                    }));
                }
                Err(e) => reply(tx, Err(e)),
            },
            Command::Terminate(parent, request, tx) => match self.terminate(&parent, request) {
                Ok(agent) => {
                    agent.close_reply = Some(tx);
                    self.settle();
                }
                Err(e) => reply(tx, Err(e)),
            },
            Command::Revoke(root, tx) => {
                let Some(tree) = self.state.roots.get_mut(&root) else {
                    return reply(tx, Err(Error::Unavailable));
                };
                if tree.revoke.is_some() {
                    return reply(tx, Err(Error::Conflict("正在撤销根授权".into())));
                }
                tree.revoke = Some(tx);
                self.state.stop_root(root);
                self.settle();
            }
            Command::Shutdown(tx) => self.stop(Some(tx)),
        }
    }

    fn spawn(
        &mut self,
        client: &Client,
        input: Spawn,
    ) -> Result<(SessionRecord, Launch, QueuedPrompt), Error> {
        self.capacity()?;
        let parent = &client.parent;
        let (root, parent_job) = self.state.admit(parent, true)?;
        let tree = self.state.roots.get(&root).ok_or(Error::Unavailable)?;
        let (depth, authority) = match self.state.agents.get(&parent.id) {
            Some(agent) => (agent.depth + 1, &agent.authority),
            None => (1, &tree.authority),
        };
        if depth > tree.limits.depth {
            return Err(Error::Limit("子代理深度"));
        }
        let catalog = &tree.scope.catalog;
        let (role, def) = parent.scope.select_role(catalog, &input)?;
        let scope = Arc::new(parent.scope.child(catalog, def, depth < tree.limits.depth));
        let (model, selected) = scope.select_model(input.model, &client.current)?;
        let authority = authority.child(&def.permission)?;
        let window = &scope
            .catalog
            .models
            .get(&model)
            .ok_or(Error::Unavailable)?
            .window;
        let prompt = external(input.task, self.driver.now)?;
        let job = prompt.prompt.id;
        let next_turn = TurnIndex::new(0);
        let total_usage = Usage::default();
        let (id, path, origin, launch, operation, source) = match input.context.range().1 {
            None => {
                let id = SessionId::now_v7();
                let (handle, cancel) = AbortHandle::new_pair();
                (
                    id,
                    tree.directory.join(format!("{id}.json")),
                    SessionOrigin::Created,
                    Launch::Create(cancel),
                    Operation::Cancellable(handle),
                    None,
                )
            }
            Some(range) => {
                let target = tree.directory.join(format!("{job}.json"));
                let request = ForkRequest::new(target.clone(), range);
                let source = (*client.current != *window).then(|| Arc::clone(&client.current));
                (
                    request.child_id,
                    target,
                    SessionOrigin::Forked(parent.id),
                    Launch::Fork(ForkSession {
                        source: parent.id,
                        request,
                        next_turn,
                        total_usage,
                    }),
                    Operation::Pending,
                    source,
                )
            }
        };
        let child = Agent {
            parent: parent.id,
            root,
            depth,
            role,
            model,
            selected,
            source,
            scope,
            authority,
            path: path.clone(),
            instance: 0,
            current: Some(job),
            registered: false,
            operation: Some(operation),
            closing: false,
            close_reply: None,
            close_error: None,
            pending_idle: tree.limits.idle_timeout,
        };
        let work = Work::new(root, parent.id, parent_job, child.dispatch(id, job)?);
        self.state.agents.insert(id, child);
        self.state.jobs.insert(job, work);
        Ok((
            SessionRecord {
                session_id: id,
                context_path: path,
                origin,
                next_turn,
                total_usage,
            },
            launch,
            prompt,
        ))
    }

    fn resume_fork(&mut self, id: PromptId) -> Result<(SessionRecord, QueuedPrompt), Error> {
        self.capacity()?;
        let job = self.state.jobs.get_mut(&id).ok_or(Error::Unavailable)?;
        let child = self
            .state
            .agents
            .get_mut(&job.dispatch.agent_id)
            .filter(|agent| {
                !agent.closing && agent.operation.is_none() && agent.current == Some(id)
            })
            .ok_or(Error::Unavailable)?;
        let tree = self
            .state
            .roots
            .get(&child.root)
            .ok_or(Error::Unavailable)?;
        child.check_catalog(&tree.scope.catalog)?;
        let pending = job.pending_fork.take().ok_or(Error::Unavailable)?;
        job.dispatch.phase = Phase::Preparing;
        job.issue = None;
        child.operation = Some(Operation::Pending);
        Ok(*pending)
    }

    fn follow(&mut self, parent: &Parent, input: Followup) -> Result<QueuedPrompt, Error> {
        let id = input.agent_id;
        let child = self.state.target(parent, id)?;
        match child.current {
            Some(job) => return Err(Error::Busy(job)),
            None => { /* 已结束的委托可另行查询。 */ }
        }
        if child.closing || child.operation.is_some() {
            return Err(Error::Conflict("代理正在收尾".into()));
        }
        let tree = self
            .state
            .roots
            .get(&child.root)
            .ok_or(Error::Unavailable)?;
        child.check_catalog(&tree.scope.catalog)?;
        self.capacity()?;
        let (root, parent_job) = self.state.admit(parent, false)?;
        let prompt = external(input.task, self.driver.now)?;
        let job = prompt.prompt.id;
        let child = self.state.agents.get_mut(&id).ok_or(Error::Unavailable)?;
        let dispatch = child.dispatch(id, job)?;
        child.current = Some(job);
        self.state
            .jobs
            .insert(job, Work::new(root, parent.id, parent_job, dispatch));
        Ok(prompt)
    }

    fn supplement(
        &mut self,
        parent: &Parent,
        input: Message,
    ) -> Result<(SessionId, QueuedPrompt), Error> {
        let id = input.assignment_id;
        let agent = self.state.active(parent, id)?;
        self.capacity()?;
        let work = self.state.jobs.get_mut(&id).ok_or(Error::Unavailable)?;
        if work.dispatch.phase != Phase::Running || work.pending_message.is_some() {
            return Err(Error::Conflict(
                "只能给运行中且无待确认补充的委托发信".into(),
            ));
        }
        let prompt = external(input.message, self.driver.now)?;
        work.pending_message = Some(prompt.prompt.id);
        Ok((agent, prompt))
    }

    fn post(&mut self, agent: SessionId, job: PromptId, input: QueuedPrompt, receipt: Posted) {
        let router = self.manager.router();
        let prompt = input.prompt.id;
        let (deliver, abort) = abortable(async move { router.send_prompt(agent, input).await });
        let Some(child) = self.state.agents.get_mut(&agent) else {
            return match receipt {
                Posted::First(tx) => reply(tx, Err(Error::Unavailable)),
                Posted::Supplement(tx) => reply(tx, Err(Error::Unavailable)),
            };
        };
        child.operation = Some(Operation::Cancellable(abort));
        self.operations.push(Box::pin(async move {
            let result = match deliver.await {
                Ok(result) => result.map_err(|error| error.reason),
                Err(_) => Err(SendFailure::OutcomeUnknown),
            };
            Done::Posted(agent, job, prompt, receipt, result)
        }));
    }

    fn control(
        &mut self,
        parent: &Parent,
        id: PromptId,
        control: Control,
    ) -> Result<SessionId, Error> {
        let agent = self.state.active(parent, id)?;
        self.capacity()?;
        let job = self.state.jobs.get_mut(&id).ok_or(Error::Unavailable)?;
        let phase = job.dispatch.phase;
        let valid = match control {
            Control::Interrupt => phase == Phase::Running || phase == Phase::Queued,
            Control::Continue => phase == Phase::Interrupted && job.can_continue,
        };
        if !valid {
            return Err(Error::Conflict(format!("当前进度 {phase:?}")));
        }
        // 继续请求占用本次中断。若续跑又中断，新的事件会重新打开继续入口。
        if control == Control::Continue {
            job.can_continue = false;
        }
        self.state
            .agents
            .get_mut(&agent)
            .ok_or(Error::Unavailable)?
            .operation = Some(Operation::Pending);
        Ok(agent)
    }

    fn terminate(&mut self, parent: &Parent, request: Terminate) -> Result<&mut Agent, Error> {
        let id = request.agent_id;
        let agent = self.state.target(parent, id)?;
        if request.expected_assignment_id != agent.current {
            return Err(Error::Conflict("目标委托已变化".into()));
        }
        if agent.close_reply.is_some() {
            return Err(Error::Conflict("正在关闭".into()));
        }
        self.state.close_tree(id);
        self.state.agents.get_mut(&id).ok_or(Error::Unavailable)
    }

    fn observe(&mut self, id: SessionId, instance: u64, fact: Fact) {
        let Some(agent) = self
            .state
            .agents
            .get_mut(&id)
            .filter(|a| a.instance == instance)
        else {
            return;
        };
        let Some(job) = agent.current else {
            let Fact::Disconnected = fact else { return };
            self.state.close_tree(id);
            self.settle();
            return;
        };
        let Some(work) = self.state.jobs.get_mut(&job) else {
            return;
        };
        // 注册失败由 create 或首次唤醒的回执给出准确原因。空闲恢复不会借用旧流的退出。
        match &fact {
            Fact::Added(prompt) if *prompt == job => agent.source = None,
            Fact::Closed(_) | Fact::Disconnected
                if agent.operation.is_some() && !work.running && !work.written =>
            {
                if !agent.closing {
                    work.pause(
                        Phase::Uncertain,
                        Problem {
                            stage: Stage::Observation,
                            reason: "装配期间观测结束".into(),
                        },
                    );
                    self.state.wake(Instant::now(), false);
                }
                return;
            }
            Fact::Started
            | Fact::Added(_)
            | Fact::Rejected(..)
            | Fact::Finished(_)
            | Fact::Evicted
            | Fact::Closed(_)
            | Fact::Disconnected => {
                // 其余事件按本次驻留的输入顺序归并。
            }
        }
        match work.observe(fact, agent.closing) {
            Some(result) => {
                self.state.conclude(job, result, &self.driver.notices);
                self.settle();
            }
            None if work.needs_action() => {
                self.state.wake(Instant::now(), false);
            }
            None => { /* 运行进度不改变等待条件。 */ }
        }
    }

    fn done(&mut self, done: Done) {
        match done {
            Done::Created(first, result) => self.created(first, result),
            Done::Posted(id, job, prompt, receipt, result) => {
                self.posted(id, job, prompt, receipt, result)
            }
            Done::Control(id, job, control, tx, result) => {
                let Some(agent) = self.state.agents.get_mut(&id) else {
                    return reply(tx, Err(Error::Unavailable));
                };
                agent.operation = None;
                let Some(work) = self.state.jobs.get_mut(&job) else {
                    return reply(tx, Err(Error::Unavailable));
                };
                if control == Control::Continue
                    && work.dispatch.phase == Phase::Interrupted
                    && !work.can_continue
                {
                    match &result {
                        Ok(Receipt::Queued) => {
                            work.dispatch.phase = Phase::Queued;
                            work.issue = None;
                        }
                        Err(Error::Control(MailError::NoPendingHistory)) => {
                            work.issue = Some(Problem {
                                stage: Stage::Control,
                                reason: MailError::NoPendingHistory.to_string(),
                            });
                        }
                        Ok(Receipt::Idle | Receipt::Applied) | Err(_) => work.can_continue = true,
                    }
                }
                let result = result.map(|receipt| Controlled {
                    assignment_id: job,
                    phase: work.dispatch.phase,
                    receipt,
                });
                reply(tx, result);
            }
            Done::Idle(id, result) => {
                match result {
                    Ok(()) => { /* 策略随登记保留，唤醒后无须重设。 */ }
                    Err(error) => {
                        tracing::warn!(%id,%error,"未能设置子会话空闲策略");
                        self.reconcile = true;
                    }
                }
            }
            Done::Closed(id, result) => self.closed(id, result),
            Done::Reconciled(result) => match result {
                Ok(facts) => {
                    for (id, fault) in facts {
                        match fault {
                            Some(error) => self.failed(id, error),
                            None => self.removed(id),
                        }
                    }
                }
                Err(error) => {
                    self.fault = Some(error);
                    self.stop(None);
                }
            },
        }
    }

    fn created(&mut self, first: First, result: Result<(), ManagerError>) {
        let id = first.record.session_id;
        let job = first.input.prompt.id;
        let Some(agent) = self.state.agents.get_mut(&id) else {
            return reply(first.reply, Err(Error::Unavailable));
        };
        agent.operation = None;
        match result {
            Ok(()) => {
                agent.registered = true;
                if !agent.closing {
                    self.post(id, job, first.input, Posted::First(first.reply));
                    return;
                }
            }
            Err(ManagerError::ForkOutcomeUnknown(_)) => {
                if !agent.closing {
                    let Some(work) = self.state.jobs.get_mut(&job) else {
                        return reply(first.reply, Err(Error::Unavailable));
                    };
                    work.pending_fork = Some(Box::new((first.record, first.input)));
                    work.pause(
                        Phase::Uncertain,
                        Problem {
                            stage: Stage::Fork,
                            reason: "分支提交结果未知，请核对目标窗口".into(),
                        },
                    );
                    tracing::warn!(%id, path=%agent.path.display(),"分支回执丢失");
                }
            }
            Err(error) => {
                tracing::warn!(%id,%error,"创建子会话失败");
                self.state.conclude(
                    job,
                    Conclusion::failure(first.stage, manager_reason(&error)),
                    &self.driver.notices,
                );
            }
        }
        reply(first.reply, self.dispatch(job));
    }

    /// Router 的回执可能晚于写入或中断事件，只有未确认的输入才能改变委托进度。
    fn posted(
        &mut self,
        id: SessionId,
        job: PromptId,
        prompt: PromptId,
        receipt: Posted,
        result: Result<Receipt, SendFailure>,
    ) {
        let Some(agent) = self.state.agents.get_mut(&id) else {
            return;
        };
        agent.operation = None;
        let Some(work) = self.state.jobs.get_mut(&job) else {
            return;
        };
        let first = prompt == job;
        let pending = !agent.closing
            && work.conclusion.is_none()
            && if first {
                !work.written
            } else {
                work.pending_message == Some(prompt)
            };
        let (status, reason) = match result {
            Ok(_) => {
                if pending && first && work.dispatch.phase == Phase::Preparing {
                    work.dispatch.phase = Phase::Queued;
                }
                (DeliveryStatus::Queued, None)
            }
            Err(error) => {
                tracing::warn!(%error,"子会话投递回执");
                let (status, reason) = match error {
                    SendFailure::OutcomeUnknown => (
                        DeliveryStatus::Unknown,
                        "投递结果未知，禁止自动重发".to_owned(),
                    ),
                    SendFailure::Undelivered(error, _) => {
                        (DeliveryStatus::Rejected, manager_reason(&error))
                    }
                    SendFailure::Rejected(error) => (DeliveryStatus::Rejected, error.to_string()),
                };
                if pending && status == DeliveryStatus::Rejected {
                    let conclusion = if first {
                        Some(Conclusion::failure(Stage::Delivery, reason.clone()))
                    } else {
                        work.reject_message(prompt, reason.clone())
                    };
                    for result in conclusion.into_iter() {
                        self.state.conclude(job, result, &self.driver.notices);
                    }
                } else if pending && work.dispatch.phase != Phase::Interrupted {
                    work.pause(
                        Phase::Uncertain,
                        Problem {
                            stage: Stage::Delivery,
                            reason: reason.clone(),
                        },
                    );
                }
                (status, Some(reason))
            }
        };
        match receipt {
            Posted::First(tx) => reply(tx, self.dispatch(job)),
            Posted::Supplement(tx) => reply(
                tx,
                Ok(Sent {
                    prompt_id: prompt,
                    status,
                    reason,
                }),
            ),
        }
    }

    fn dispatch(&self, id: PromptId) -> Result<Dispatch, Error> {
        self.state
            .jobs
            .get(&id)
            .map(|j| j.dispatch.clone())
            .ok_or(Error::Unavailable)
    }

    fn lifecycle(&mut self, event: LifecycleEvent) {
        match event {
            LifecycleEvent::Removed(id) => self.removed(id),
            LifecycleEvent::StateChanged(id, SessionState::Failed(error)) => self.failed(id, error),
            LifecycleEvent::StateChanged(_, _) | LifecycleEvent::OperationFailed(_, _) => {
                // 在途操作使用原回执，在线和休眠由 Manager 独占管理。
                return;
            }
        }
        self.settle();
    }

    fn removed(&mut self, id: SessionId) {
        if self.state.roots.contains_key(&id) {
            return self.state.stop_root(id);
        }
        let Some(agent) = self.state.agents.get_mut(&id).filter(|a| a.registered) else {
            return;
        };
        agent.registered = false;
        if agent.closing {
            // 其他调用者已完成关闭，解除此前 Closing 回执留下的阻塞。
            agent.close_error = None;
            return;
        }
        self.failed(id, ManagerError::UnknownSession(id));
    }

    fn failed(&mut self, id: SessionId, error: ManagerError) {
        let Some(agent) = self
            .state
            .agents
            .get(&id)
            .filter(|a| a.registered || a.operation.is_none())
        else {
            return;
        };
        if agent.closing {
            return;
        }
        tracing::warn!(%id,%error,"子会话登记退出");
        match agent.current {
            Some(job) => self.state.conclude(
                job,
                Conclusion::failure(Stage::Session, manager_reason(&error)),
                &self.driver.notices,
            ),
            None => self.state.close_tree(id),
        }
    }

    fn stop(&mut self, tx: Option<Reply<()>>) {
        if self.shutting_down {
            for tx in tx.into_iter() {
                reply(tx, Err(Error::Stopped));
            }
            return;
        }
        self.shutting_down = true;
        self.shutdown = tx;
        self.reconcile = false;
        self.state.stop_all();
        self.state.wake(Instant::now(), true);
        self.settle();
    }

    fn closed(&mut self, id: SessionId, result: Result<(), ManagerError>) {
        let Some(agent) = self.state.agents.get_mut(&id) else {
            return;
        };
        agent.operation = None;
        let failure = match result {
            Ok(()) | Err(ManagerError::UnknownSession(_)) => None,
            Err(error) => {
                tracing::error!(%id,%error,"子会话关闭失败");
                let problem = Problem {
                    stage: Stage::Close,
                    reason: manager_reason(&error),
                };
                agent.close_error = Some(problem.clone());
                for work in agent
                    .current
                    .and_then(|job| self.state.jobs.get_mut(&job))
                    .into_iter()
                {
                    work.issue = Some(problem.clone());
                }
                Some(error)
            }
        };
        // Manager 关闭时即使保存报错也会释放登记。保留原运行结论并独立上报清理错误。
        let removed = match &failure {
            None
            | Some(
                ManagerError::ExitFailed(_)
                | ManagerError::StartFailed(_)
                | ManagerError::PrepareFailed(_),
            ) => true,
            Some(_) => self.shutting_down || !agent.registered,
        };
        let current = agent.current;
        let tx = agent.close_reply.take();
        let mut parent = agent.parent;
        for error in failure.iter() {
            if self.shutting_down {
                self.fault = Some(error.clone());
            }
            // 叶节点关闭失败时，正在等整棵树的调用方也应收到原错误。
            while let Some(ancestor) = self.state.agents.get_mut(&parent) {
                for waiting in ancestor.close_reply.take().into_iter() {
                    reply(waiting, Err(Error::Manager(error.clone())));
                }
                parent = ancestor.parent;
            }
            for waiting in self
                .state
                .roots
                .get_mut(&parent)
                .and_then(|root| root.revoke.take())
                .into_iter()
            {
                reply(waiting, Err(Error::Manager(error.clone())));
            }
        }
        if removed {
            for job in current.into_iter() {
                self.state.conclude(
                    job,
                    Conclusion::new(ResultKind::Terminated, None),
                    &self.driver.notices,
                );
                for work in self.state.jobs.get_mut(&job).into_iter() {
                    work.dispatch.phase = Phase::Finished;
                    self.state.archive_changed = true;
                }
            }
            self.state.agents.remove(&id);
        }
        for tx in tx.into_iter() {
            reply(
                tx,
                failure
                    .clone()
                    .map_or(Ok(()), |error| Err(Error::Manager(error))),
            );
        }
    }

    /// 每次有事实变化才推进树的收尾。任一子节点在场时，其父节点不能接下一份委托。
    fn settle(&mut self) {
        let manager = self.manager;
        let limit = self.driver.limits.operations.get();
        let parents: BTreeSet<_> = self.state.agents.values().map(|a| a.parent).collect();
        for (id, agent) in &mut self.state.agents {
            if agent.operation.is_some() || parents.contains(id) {
                continue;
            }
            if agent.closing {
                if agent.close_error.is_some() || self.operations.len() >= limit {
                    continue;
                }
                agent.operation = Some(Operation::Pending);
                let id = *id;
                let owned = agent.registered;
                self.operations.push(Box::pin(async move {
                    let result = if owned {
                        manager.close(id).await.map(drop)
                    } else {
                        Ok(())
                    };
                    Done::Closed(id, result)
                }));
                continue;
            }
            for job in agent
                .current
                .and_then(|key| self.state.jobs.get_mut(&key))
                .into_iter()
            {
                if job.conclusion.is_some() {
                    job.dispatch.phase = Phase::Finished;
                    self.state.archive_changed = true;
                    agent.current = None;
                }
            }
            if agent.current.is_some() || self.operations.len() >= limit {
                continue;
            }
            let Some(timeout) = agent.pending_idle.take() else {
                continue;
            };
            let id = *id;
            self.operations.push(Box::pin(async move {
                Done::Idle(id, manager.set_idle_timeout(id, Some(timeout)).await)
            }));
        }

        self.state.wake(Instant::now(), false);
        let stopped: Vec<_> = self
            .state
            .roots
            .iter()
            .filter_map(|(id, r)| (r.closing && !parents.contains(id)).then_some(*id))
            .collect();
        for id in stopped {
            let Some(root) = self.state.roots.remove(&id) else {
                continue;
            };
            for key in root.history {
                self.state.jobs.remove(&key);
            }
            for tx in root.revoke.into_iter() {
                reply(tx, Ok(()));
            }
        }
        if self.reconcile && self.operations.len() < limit {
            self.reconcile = false;
            let ids: BTreeSet<_> = self
                .state
                .agents
                .iter()
                .filter_map(|(id, a)| a.registered.then_some(*id))
                .chain(self.state.roots.keys().copied())
                .collect();
            self.operations.push(Box::pin(async move {
                let result = manager.list().await.map(|list| {
                    let mut missing = ids;
                    let mut faults = Vec::new();
                    for info in list {
                        let id = info.record.session_id;
                        if !missing.remove(&id) {
                            continue;
                        }
                        let SessionState::Failed(error) = info.state else {
                            continue;
                        };
                        faults.push((id, Some(error)));
                    }
                    faults.extend(missing.into_iter().map(|id| (id, None)));
                    faults
                });
                Done::Reconciled(result)
            }));
        }
    }
}

fn external(text: String, now: fn() -> Timestamp) -> Result<QueuedPrompt, Error> {
    if text.trim().is_empty() {
        return Err(Error::Conflict("任务或补充信息不能为空".into()));
    }
    let mut prompt =
        Prompt::system_injection_text(PromptId::now_v7(), now(), Delivery::Steering, text);
    prompt.trust = TrustLevel::External;
    Ok(QueuedPrompt {
        prompt,
        follow_up: FollowUpMode::Single,
    })
}

async fn control_session<C: Send + 'static>(
    manager: &SessionManager<C>,
    agent: SessionId,
    control: Control,
) -> Result<Receipt, Error> {
    let addr = manager
        .get_online(agent)
        .await?
        .ok_or_else(|| Error::Conflict("原会话已不在线".into()))?;
    let (tx, rx) = oneshot::channel();
    let command = match control {
        Control::Interrupt => SessionCommand::Interrupt(tx),
        Control::Continue => SessionCommand::Continue(tx),
    };
    addr.control.send(command).await.map_err(|error| {
        tracing::warn!(%error,"控制通道已关闭");
        Error::Conflict("原会话已退出".into())
    })?;
    rx.await
        .map_err(|error| Error::Conflict(format!("未收到控制回执，{error}")))?
        .map_err(Error::Control)
}

fn manager_reason(error: &ManagerError) -> String {
    match error {
        ManagerError::PrepareFailed(_) => "宿主装配失败，请检查所选类型、工具与模型配置".into(),
        ManagerError::PathInUse(..) | ManagerError::PathMismatch(..) => "子会话窗口路径冲突".into(),
        ManagerError::StartFailed(error) => match error.as_ref() {
            SessionError::StartAborted(message) if message == PORTABLE_REQUIRED => message.clone(),
            _ => "会话启动失败，请检查模型与历史兼容性".into(),
        },
        ManagerError::ExitFailed(error) => match error.as_ref() {
            SessionError::ObserverClosed => error.to_string(),
            _ => "会话退出失败，请核对已保存的窗口".into(),
        },
        ManagerError::ForkFailed(reason) => format!("分支创建失败，{reason}"),
        ManagerError::UnknownSession(_)
        | ManagerError::AlreadyRegistered(_)
        | ManagerError::CannotUnload(_)
        | ManagerError::Closing(_)
        | ManagerError::ShuttingDown
        | ManagerError::ManagerStopped
        | ManagerError::WakeQueueFull
        | ManagerError::Undelivered
        | ManagerError::ForkOutcomeUnknown(_) => error.to_string(),
    }
}
