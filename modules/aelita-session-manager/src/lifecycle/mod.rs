//! 管理循环独占登记、路径绑定及待投队列。异步任务只返回结果，不能改表。

mod jobs;
mod stop;

use std::collections::hash_map::Entry as MapEntry;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_session::{ActorHandle, MailAddr, ResumeOptions, Session, SessionExit, SessionMail};
use aelita_types::id::SessionId;
use futures::StreamExt;
use smallvec::SmallVec;
use tokio::sync::mpsc::{OwnedPermit, Receiver, error::TrySendError};

use crate::manager::{Command, Reply};
use crate::router::{Routes, WakeRequest};
use crate::{
    CreateSession, ManagerError, ManagerLimits, SessionFactory, SessionInfo, SessionRecord,
    SessionRouter, SessionState, ShutdownReport,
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
    Creating,
    Resuming,
    Active(Instance),
    Unloading,
    Closing,
    Failed(ManagerError),
}

struct Entry {
    record: Arc<SessionRecord>,
    stage: Stage,
    // 首个打开请求随登记保存，只有并发打开同一目标才需要额外空间。
    opens: SmallVec<[Reply<MailAddr>; 1]>,
    pending: VecDeque<WakeRequest>,
    unload: Option<Reply<Arc<SessionExit>>>,
    close: Option<Reply<Option<Arc<SessionExit>>>>,
}

impl Entry {
    fn info(&self) -> SessionInfo {
        let state = match &self.stage {
            Stage::Dormant => SessionState::Dormant,
            Stage::Creating | Stage::Resuming => SessionState::Starting,
            Stage::Active(instance) if instance.published => SessionState::Online,
            Stage::Active(..) => SessionState::Draining,
            Stage::Unloading => SessionState::Unloading,
            Stage::Closing => SessionState::Closing,
            Stage::Failed(error) => SessionState::Failed(error.clone()),
        };
        SessionInfo {
            record: Arc::clone(&self.record),
            state,
            pending: self.pending.len(),
        }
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

pub(crate) async fn run<F: SessionFactory>(
    limits: ManagerLimits,
    factory: F,
    router: SessionRouter,
    mut commands: Receiver<Command<F::Context>>,
    mut incoming: Receiver<WakeRequest>,
) -> ShutdownReport {
    let mut registry = Registry {
        factory: Arc::new(factory),
        router,
        entries: HashMap::new(),
        paths: HashMap::new(),
        limits,
        pending: 0,
        jobs: Jobs::new(),
        shutting_down: false,
        report: ShutdownReport::new(),
    };
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(command) => registry.manage(command),
                None => break,
            },
            Some(mail) = incoming.recv() => registry.request(mail.target, Request::Send(mail)),
            Some(done) = registry.jobs.next(), if !registry.jobs.is_empty() => registry.complete(done),
        }
    }
    registry.shutdown(incoming).await
}

impl<F: SessionFactory> Registry<F> {
    fn manage(&mut self, command: Command<F::Context>) {
        match command {
            Command::Create(request, tx) => self.create(request, tx),
            Command::Register(record, tx) => reply(tx, self.register(record)),
            Command::Resume(id, tx) => self.request(id, Request::Open(tx)),
            Command::List(tx) => {
                let mut list: Vec<_> = self.entries.values().map(Entry::info).collect();
                list.sort_unstable_by_key(|info| info.record.session_id);
                reply(tx, Ok(list));
            }
            Command::Unload(id, tx) => self.stop(id, Stop::Unload(tx)),
            Command::Close(id, tx) => self.stop(id, Stop::Close(tx)),
        }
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
        Ok(slot.insert(Entry {
            record,
            stage,
            opens: SmallVec::new(),
            pending: VecDeque::new(),
            unload: None,
            close: None,
        }))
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
        jobs::start(&self.jobs, id, async move {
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
    }

    /// 显式打开与按 ID 投递共享启动占位。先保存首封信，再调度恢复。
    fn request(&mut self, id: SessionId, request: Request) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return request.reject(ManagerError::UnknownSession(id));
        };
        let active = match &entry.stage {
            Stage::Closing => return request.reject(ManagerError::Closing(id)),
            Stage::Failed(error) => return request.reject(error.clone()),
            Stage::Active(instance) if instance.addr.input.is_closed() => {
                // 退出通知可能仍在任务集合中，先回收旧实例。
                self.stop(id, Stop::Natural);
                return self.request(id, request);
            }
            Stage::Active(instance) => Some(instance),
            Stage::Dormant | Stage::Creating | Stage::Resuming | Stage::Unloading => None,
        };
        match request {
            Request::Open(tx) => match active {
                Some(instance) if instance.published => {
                    return reply(tx, Ok(instance.addr.clone()));
                }
                Some(..) => return entry.opens.push(tx),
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
                if active.is_some() {
                    if entry.pending.len() == 1 {
                        Self::advance(&self.jobs, &self.router.online, entry, &mut self.pending);
                    }
                    return;
                }
            }
        }
        let Stage::Dormant = entry.stage else { return };
        Self::resume(&self.jobs, &self.factory, &self.router, entry);
    }

    fn resume(jobs: &Jobs, factory: &Arc<F>, router: &SessionRouter, entry: &mut Entry) {
        entry.stage = Stage::Resuming;
        let launch = jobs::restore(
            Arc::clone(factory),
            Arc::clone(&entry.record),
            router.clone(),
        );
        jobs::start(jobs, entry.record.session_id, launch);
    }

    fn complete(&mut self, done: Completion) {
        match done {
            Completion::Started(id, result) => self.started(id, result),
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

    fn started(&mut self, id: SessionId, result: Result<(MailAddr, ActorHandle), ManagerError>) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        match entry.stage {
            Stage::Closing => {
                // 启动期间收到关闭命令。迟到的实例仍需关闭并等待结束。
                return match result {
                    Ok((_addr, handle)) => jobs::wait_exit(&self.jobs, id, handle.close()),
                    Err(error) => self.exited(id, Err(error)),
                };
            }
            Stage::Creating | Stage::Resuming => {
                // 保留原始启动类型，失败时仅释放新建占位。
            }
            Stage::Active(..) | Stage::Failed(..) | Stage::Dormant | Stage::Unloading => return,
        }
        match result {
            Err(error) => {
                entry.reject(&error, &mut self.pending);
                let Stage::Creating = entry.stage else {
                    entry.stage = Stage::Dormant;
                    return;
                };
                self.paths.remove(&entry.record.context_path);
                self.entries.remove(&id);
            }
            Ok((addr, handle)) => {
                jobs::watch(&self.jobs, id, addr.input.clone());
                entry.stage = Stage::Active(Instance {
                    addr,
                    handle,
                    published: false,
                });
                Self::advance(&self.jobs, &self.router.online, entry, &mut self.pending);
            }
        }
    }

    /// 有空位就按顺序直接交接，只有遇到背压才为队首创建异步预约。
    fn advance(jobs: &Jobs, routes: &Routes, entry: &mut Entry, pending: &mut usize) {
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
                    // 关闭监听负责收回实例，并将尚未交接的输入退给原发件方。
                    entry.pending.push_front(mail);
                    return;
                }
            }
        }
        if !instance.published {
            routes.publish(id, &instance.addr.input);
            instance.published = true;
        }
        for tx in entry.opens.drain(..) {
            reply(tx, Ok(instance.addr.clone()));
        }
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
        Self::advance(&self.jobs, &self.router.online, entry, &mut self.pending);
    }
}
