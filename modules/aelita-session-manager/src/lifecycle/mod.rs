//! 管理循环独占登记、路径绑定及待投队列。异步任务只返回结果，不能改表。

mod fork;
mod jobs;
mod stop;

use std::collections::hash_map::Entry as MapEntry;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_session::{
    ActorHandle, IdleState, MailAddr, ResumeOptions, Session, SessionExit, SessionMail,
};
use aelita_types::id::SessionId;
use futures::StreamExt;
use smallvec::SmallVec;
use tokio::sync::broadcast;
use tokio::sync::mpsc::{OwnedPermit, Receiver, error::TrySendError};

use crate::manager::{Command, Reply, ShutdownLimit};
use crate::router::{Routes, WakeRequest};
use crate::{
    CreateSession, LifecycleEvent, ManagerError, ManagerLimits, SessionFactory, SessionInfo,
    SessionRecord, SessionRouter, SessionState, ShutdownPhase, ShutdownReport,
};
use jobs::{Completion, Jobs};
use stop::Stop;

struct Instance {
    addr: MailAddr,
    handle: ActorHandle,
    published: bool,
}

enum Stage {
    Dormant,
    Forking,
    Creating,
    Resuming,
    Active(Instance),
    Unloading,
    Closing(ShutdownPhase),
    Failed(ManagerError),
}

struct Entry {
    record: Arc<SessionRecord>,
    stage: Stage,
    idle_timeout: Option<Duration>,
    idle: Option<Box<IdleState>>,
    // 首个打开请求随登记保存，只有并发打开同一目标才需要额外空间。
    opens: SmallVec<[Reply<MailAddr>; 1]>,
    pending: VecDeque<WakeRequest>,
    unload: Option<Reply<Arc<SessionExit>>>,
    close: Option<Reply<Option<Arc<SessionExit>>>>,
}

impl Entry {
    fn state(&self) -> SessionState {
        match &self.stage {
            Stage::Dormant => SessionState::Dormant,
            Stage::Forking => SessionState::Forking,
            Stage::Creating | Stage::Resuming => SessionState::Starting,
            Stage::Active(instance) if instance.published => SessionState::Online,
            Stage::Active(..) => SessionState::Draining,
            Stage::Unloading => SessionState::Unloading,
            Stage::Closing(..) => SessionState::Closing,
            Stage::Failed(error) => SessionState::Failed(error.clone()),
        }
    }

    fn info(&self) -> SessionInfo {
        SessionInfo {
            record: Arc::clone(&self.record),
            state: self.state(),
            pending: self.pending.len(),
        }
    }

    fn published(&self) -> Option<&Instance> {
        let Stage::Active(instance) = &self.stage else {
            return None;
        };
        instance.published.then_some(instance)
    }

    fn online(&self) -> Option<MailAddr> {
        let addr = &self.published()?.addr;
        (!addr.input.is_closed() && !addr.control.is_closed()).then(|| addr.clone())
    }

    fn announce(&self, events: &broadcast::Sender<LifecycleEvent>) {
        notify(
            events,
            LifecycleEvent::StateChanged(self.record.session_id, self.state()),
        );
    }

    /// 未交接的输入仍在本条目中，每封信只在交接或退回时释放一次额度。
    fn reject(&mut self, error: &ManagerError, total: &mut usize) {
        *total -= self.pending.len();
        for mail in self.pending.drain(..) {
            mail.reject(error.clone());
        }
        for waiter in self.opens.drain(..) {
            reply(waiter, Err(error.clone()));
        }
    }
}

struct Registry<F> {
    factory: Arc<F>,
    router: SessionRouter,
    events: broadcast::Sender<LifecycleEvent>,
    entries: HashMap<SessionId, Entry>,
    paths: HashMap<AbsolutePathBuf, SessionId>,
    limits: ManagerLimits,
    pending: usize,
    jobs: Jobs,
    shutting_down: bool,
    report: ShutdownReport,
}

enum Request {
    Open(Reply<MailAddr>),
    Send(WakeRequest),
}

impl Request {
    fn reject(self, error: ManagerError) {
        match self {
            Self::Open(tx) => reply(tx, Err(error)),
            Self::Send(mail) => mail.reject(error),
        }
    }
}

fn reply<T>(tx: Reply<T>, result: Result<T, ManagerError>) {
    if tx.send(result).is_err() {
        tracing::debug!("宿主已停止等待管理命令的回执");
    }
}

/// 广播仅供观测。接收端积压时由接收端报告缺口，管理循环不等待消费者。
fn notify(events: &broadcast::Sender<LifecycleEvent>, event: LifecycleEvent) {
    if events.send(event).is_err() {
        tracing::trace!("当前没有生命周期订阅者");
    }
}

pub(crate) async fn run<F: SessionFactory>(
    limits: ManagerLimits,
    factory: F,
    router: SessionRouter,
    mut commands: Receiver<Command<F::Context>>,
    mut incoming: Receiver<WakeRequest>,
    events: broadcast::Sender<LifecycleEvent>,
) -> ShutdownReport {
    let mut registry = Registry {
        factory: Arc::new(factory),
        router,
        events,
        entries: HashMap::new(),
        paths: HashMap::new(),
        limits,
        pending: 0,
        jobs: Jobs::new(),
        shutting_down: false,
        report: ShutdownReport::new(),
    };
    let limit = loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(command) => {
                    let Some(limit) = registry.manage(command) else { continue };
                    break Some(limit);
                }
                None => break None,
            },
            Some(mail) = incoming.recv() => registry.request(mail.target, Request::Send(mail)),
            Some(done) = registry.jobs.next(), if !registry.jobs.is_empty() => registry.complete(done),
        }
    };
    registry.shutdown(incoming, limit).await
}

impl<F: SessionFactory> Registry<F> {
    fn manage(&mut self, command: Command<F::Context>) -> Option<ShutdownLimit> {
        match command {
            Command::Create(request, tx) => self.create(request, tx),
            Command::Fork(request, tx) => self.fork(*request, tx),
            Command::Register(record, tx) => reply(tx, self.register(record)),
            Command::Resume(id, tx) => self.request(id, Request::Open(tx)),
            Command::Get(id, tx) => reply(tx, Ok(self.entries.get(&id).map(Entry::info))),
            Command::GetOnline(id, tx) => {
                reply(tx, Ok(self.entries.get(&id).and_then(Entry::online)))
            }
            Command::List(tx) => {
                let mut list: Vec<_> = self.entries.values().map(Entry::info).collect();
                list.sort_unstable_by_key(|info| info.record.session_id);
                reply(tx, Ok(list));
            }
            Command::IdleTimeout(id, timeout, tx) => reply(tx, self.set_idle_timeout(id, timeout)),
            Command::Unload(id, tx) => self.stop(id, Stop::Unload(tx)),
            Command::Close(id, tx) => self.stop(id, Stop::Close(tx)),
            Command::Shutdown(limit) => return Some(limit),
        }
        None
    }

    fn set_idle_timeout(
        &mut self,
        id: SessionId,
        timeout: Option<Duration>,
    ) -> Result<(), ManagerError> {
        let Some(mut entry) = self.entries.get_mut(&id) else {
            return Err(ManagerError::UnknownSession(id));
        };
        if entry.close.is_some() {
            return Err(ManagerError::Closing(id));
        }
        // 未发布的实例只记策略，首次交接完成时再启用。
        let closed = match entry.published() {
            Some(instance) => {
                instance.handle.set_idle_timeout(timeout);
                instance.addr.input.is_closed()
            }
            None => false,
        };
        if closed {
            // 重新接入晚于邮箱关闭，先按旧策略处理未交接的邮件。
            self.stop(id, Stop::Natural);
            entry = self
                .entries
                .get_mut(&id)
                .ok_or(ManagerError::UnknownSession(id))?;
        }
        entry.idle_timeout = timeout;
        Ok(())
    }

    fn register(&mut self, record: Arc<SessionRecord>) -> Result<(), ManagerError> {
        let Some(entry) = self.entries.get_mut(&record.session_id) else {
            self.bind(record, Stage::Dormant)?;
            return Ok(());
        };
        let Stage::Failed(..) = entry.stage else {
            return Err(ManagerError::AlreadyRegistered(record.session_id));
        };
        if entry.record.context_path != record.context_path {
            return Err(ManagerError::PathMismatch(
                entry.record.context_path.clone(),
                Arc::unwrap_or_clone(record).context_path,
            ));
        }
        entry.record = record;
        entry.stage = Stage::Dormant;
        entry.announce(&self.events);
        Ok(())
    }

    /// 路径与 ID 在调用任何异步启动逻辑之前一并占用。
    fn bind(
        &mut self,
        record: Arc<SessionRecord>,
        stage: Stage,
    ) -> Result<&mut Entry, ManagerError> {
        let id = record.session_id;
        let slot = self.entries.entry(id);
        let MapEntry::Vacant(slot) = slot else {
            return Err(ManagerError::AlreadyRegistered(id));
        };
        match self.paths.get(&record.context_path) {
            Some(owner) => {
                return Err(ManagerError::PathInUse(
                    *owner,
                    Arc::unwrap_or_clone(record).context_path,
                ));
            }
            None => self.paths.insert(record.context_path.clone(), id),
        };
        let entry = slot.insert(Entry {
            record,
            stage,
            idle_timeout: None,
            idle: None,
            opens: SmallVec::new(),
            pending: VecDeque::new(),
            unload: None,
            close: None,
        });
        entry.announce(&self.events);
        Ok(entry)
    }

    /// 调用方已经取走条目，释放同一次绑定持有的路径并通知宿主。
    fn release(&mut self, record: &SessionRecord) {
        self.paths.remove(&record.context_path);
        notify(&self.events, LifecycleEvent::Removed(record.session_id));
    }

    fn create(&mut self, request: Box<CreateSession<F::Context>>, tx: Reply<MailAddr>) {
        let id = request.id;
        let start = ResumeOptions::new(id);
        let record = SessionRecord {
            session_id: id,
            context_path: request.config.context_path.clone(),
            origin: start.origin,
            next_turn: start.next_turn,
            total_usage: start.total_usage,
        };
        match self.bind(Arc::new(record), Stage::Creating) {
            Ok(entry) => entry.opens.push(tx),
            Err(error) => return reply(tx, Err(error)),
        }
        let launch = jobs::start(async move {
            // 启动任务取得整份资源，管理循环只读取登记所需的身份与窗口路径。
            let CreateSession {
                id,
                config,
                runtime,
            } = *request;
            Session::new(id, config, runtime)
                .await
                .map_err(|error| ManagerError::StartFailed(Arc::new(error)))
        });
        self.jobs.push(Box::pin(async move {
            Completion::Started(id, launch.await.map_err(|error| (error, None)))
        }));
    }

    /// 显式打开与按 ID 投递共享启动占位。先保存首封信，再调度恢复。
    fn request(&mut self, id: SessionId, request: Request) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return request.reject(ManagerError::UnknownSession(id));
        };
        let active = match &entry.stage {
            Stage::Closing(..) => return request.reject(ManagerError::Closing(id)),
            Stage::Failed(error) => return request.reject(error.clone()),
            Stage::Active(instance) if instance.addr.input.is_closed() => {
                // 退出通知可能仍在任务集合中，先回收旧实例。
                self.stop(id, Stop::Natural);
                return self.request(id, request);
            }
            Stage::Active(..) => true,
            Stage::Dormant
            | Stage::Forking
            | Stage::Creating
            | Stage::Resuming
            | Stage::Unloading => false,
        };
        match request {
            Request::Open(tx) => match entry.published() {
                Some(instance) => return reply(tx, Ok(instance.addr.clone())),
                None => entry.opens.push(tx),
            },
            Request::Send(mail) => {
                if self.pending >= self.limits.pending_total.into_inner()
                    || entry.pending.len() >= self.limits.pending_per_session.into_inner()
                {
                    return mail.reject(ManagerError::WakeQueueFull);
                }
                self.pending += 1;
                // 冷启动通常只有一封待投输入，后续突发才按 VecDeque 的策略扩容。
                if entry.pending.is_empty() {
                    entry.pending.reserve_exact(1);
                }
                entry.pending.push_back(mail);
                if active && entry.pending.len() == 1 {
                    return Self::advance(
                        &self.jobs,
                        &self.router.online,
                        &self.events,
                        entry,
                        &mut self.pending,
                    );
                }
            }
        }
        let Stage::Dormant = entry.stage else { return };
        Self::resume(&self.jobs, &self.factory, &self.router, &self.events, entry);
    }

    fn resume(
        jobs: &Jobs,
        factory: &Arc<F>,
        router: &SessionRouter,
        events: &broadcast::Sender<LifecycleEvent>,
        entry: &mut Entry,
    ) {
        entry.stage = Stage::Resuming;
        entry.announce(events);
        let id = entry.record.session_id;
        let launch = jobs::start(jobs::restore(
            Arc::clone(factory),
            Arc::clone(&entry.record),
            router.clone(),
        ));
        // 原队列留在启动任务之外，装配或启动 Hook 失败时随错误归还登记。
        let idle = entry.idle.take();
        jobs.push(Box::pin(async move {
            let result = match launch.await {
                Ok(session) => Ok(session.start(idle)),
                Err(error) => Err((error, idle)),
            };
            Completion::Started(id, result)
        }));
    }

    /// 卸载或复制完成后，只有已经收到打开请求或待投输入才需要启动下一实例。
    fn ready(&mut self, mut entry: Entry) {
        if entry.pending.is_empty() && entry.opens.is_empty() {
            entry.stage = Stage::Dormant;
            entry.announce(&self.events);
        } else {
            Self::resume(
                &self.jobs,
                &self.factory,
                &self.router,
                &self.events,
                &mut entry,
            );
        }
        self.entries.insert(entry.record.session_id, entry);
    }

    fn complete(&mut self, done: Completion) {
        match done {
            Completion::Started(id, result) => self.started(id, result),
            Completion::Forked(id, tx, result) => self.forked(id, tx, result),
            Completion::Capacity(id, permit) => self.deliver(id, permit),
            Completion::Closed(id, input) => {
                let Some(Entry {
                    stage: Stage::Active(instance),
                    ..
                }) = self.entries.get(&id)
                else {
                    return;
                };
                if instance.addr.input.same_channel(&input) {
                    self.stop(id, Stop::Natural);
                }
            }
            Completion::Exited(id, result) => self.exited(id, result),
        }
    }

    fn started(&mut self, id: SessionId, result: jobs::Started) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        match entry.stage {
            Stage::Closing(..) => {
                // 启动期间收到关闭命令。迟到的实例仍需关闭并等待结束。
                return match result {
                    Ok((_addr, handle)) => {
                        entry.stage = Stage::Closing(ShutdownPhase::Exiting);
                        jobs::wait_exit(&self.jobs, id, handle.close());
                    }
                    Err((error, _idle)) => self.exited(id, Err(error)),
                };
            }
            Stage::Creating | Stage::Resuming => {
                // 保留原始启动类型，失败时仅释放新建占位。
            }
            Stage::Active(..)
            | Stage::Failed(..)
            | Stage::Forking
            | Stage::Dormant
            | Stage::Unloading => return,
        }
        match result {
            Err((error, idle)) => {
                entry.reject(&error, &mut self.pending);
                notify(&self.events, LifecycleEvent::OperationFailed(id, error));
                let Stage::Creating = entry.stage else {
                    entry.idle = idle;
                    entry.stage = Stage::Dormant;
                    entry.announce(&self.events);
                    return;
                };
                let Some(removed) = self.entries.remove(&id) else {
                    return;
                };
                self.release(&removed.record);
            }
            Ok((addr, handle)) => {
                jobs::watch(&self.jobs, id, addr.input.clone());
                entry.stage = Stage::Active(Instance {
                    addr,
                    handle,
                    published: false,
                });
                if !entry.pending.is_empty() {
                    entry.announce(&self.events);
                }
                Self::advance(
                    &self.jobs,
                    &self.router.online,
                    &self.events,
                    entry,
                    &mut self.pending,
                );
            }
        }
    }

    /// 有空位就按顺序直接交接，只有遇到背压才为队首创建异步预约。
    fn advance(
        jobs: &Jobs,
        routes: &Routes,
        events: &broadcast::Sender<LifecycleEvent>,
        entry: &mut Entry,
        pending: &mut usize,
    ) {
        let Stage::Active(instance) = &mut entry.stage else {
            return;
        };
        let id = entry.record.session_id;
        while let Some(mail) = entry.pending.pop_front() {
            match instance.addr.input.clone().try_reserve_owned() {
                Ok(slot) => {
                    *pending -= 1;
                    mail.deliver(slot);
                }
                Err(TrySendError::Full(input)) => {
                    entry.pending.push_front(mail);
                    return jobs::reserve(jobs, id, input);
                }
                Err(TrySendError::Closed(_)) => {
                    // 输入尚未交接，等关闭监听收回实例后再决定唤醒或退信。
                    entry.pending.push_front(mail);
                    return;
                }
            }
        }
        // 已发布时，打开请求直接取得在线地址，只有首次交接需要通知等待者。
        if instance.published {
            return;
        }
        routes.publish(id, &instance.addr.input);
        instance.published = true;
        if entry.idle_timeout.is_some() {
            instance.handle.set_idle_timeout(entry.idle_timeout);
        }
        for tx in entry.opens.drain(..) {
            reply(tx, Ok(instance.addr.clone()));
        }
        entry.announce(events);
    }

    fn deliver(&mut self, id: SessionId, permit: OwnedPermit<SessionMail>) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let Stage::Active(instance) = &entry.stage else {
            return;
        };
        if !permit.same_channel_as_sender(&instance.addr.input) {
            return;
        }
        if instance.addr.input.is_closed() {
            return self.stop(id, Stop::Natural);
        }
        let Some(mail) = entry.pending.pop_front() else {
            return;
        };
        self.pending -= 1;
        mail.deliver(permit);
        Self::advance(
            &self.jobs,
            &self.router.online,
            &self.events,
            entry,
            &mut self.pending,
        );
    }
}
