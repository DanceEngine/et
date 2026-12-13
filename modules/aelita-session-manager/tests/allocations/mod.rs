//! 单线程运行真实管理器与会话。只计当前线程的分配请求，文件工作线程单独运行。
//! 录制解析、资源装配和读盘核对放在测量区间外。

#[path = "../../../aelita-tools/tests/support/allocation.rs"]
mod counter;

use std::pin::pin;

use aelita_session::SessionMail;
use aelita_session_manager::{CreateSession, SessionInfo};
use counter::Measurement;

use super::*;

#[tokio::test]
async fn session_lifecycle_allocations() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let mut created = Vec::with_capacity(128);
    let mut inputs = Vec::with_capacity(128);
    for _ in 0..128 {
        let id = SessionId::now_v7();
        let (create, events) = host.create(id, Sampling::Limited);
        created.push((id, create, events));
        inputs.push(question(FIRST));
    }
    let target = created.first().unwrap().0;
    let (create, _probe_events) = host.create(target, Sampling::Limited);
    let create_size = size_of_val(&manager.create(create));
    assert!(
        create_size < size_of::<CreateSession<()>>(),
        "创建请求在等待入队时保留了整份运行资源"
    );
    println!(
        "CreateSession={} SessionRecord={} SessionInfo={} QueuedPrompt={} SessionMail={} SendPromptError={} create={} resume={} send_prompt={}",
        size_of::<CreateSession<()>>(),
        size_of::<SessionRecord>(),
        size_of::<SessionInfo>(),
        size_of::<QueuedPrompt>(),
        size_of::<SessionMail>(),
        size_of::<SendPromptError>(),
        create_size,
        size_of_val(&manager.resume(target)),
        size_of_val(&router.send_prompt(target, question(FIRST))),
    );
    let mut online = Vec::with_capacity(created.len());
    let measured = Measurement::start();
    for (id, create, mut events) in created {
        let addr = manager.create(create).await.unwrap();
        let Some(Event::SessionInitialized(init)) = events.recv().await else {
            panic!("创建后缺少初始化事件")
        };
        assert_eq!(init.session_id, id);
        online.push((id, addr, events));
    }
    measured.report("创建 128 个独立窗口并上线");

    let (_, first, _) = online.first().unwrap();
    let measured = Measurement::start();
    for _ in 0..256 {
        let current = manager.resume(target).await.unwrap();
        assert!(current.input.same_channel(&first.input));
    }
    measured.report("256 次取得驻留邮箱");
    let snapshot = manager.list().await.unwrap();
    let measured = Measurement::start();
    for _ in 0..16 {
        let list = manager.list().await.unwrap();
        assert_eq!(list.len(), online.len());
        assert!(list.is_sorted_by_key(|session| session.record.session_id));
        for (old, current) in snapshot.iter().zip(&list) {
            assert!(Arc::ptr_eq(&old.record, &current.record));
        }
    }
    let allocations = measured.report("16 次列出 128 个会话");
    assert!(allocations < online.len(), "列出会话时出现逐条分配");

    // 真实邮箱满时，等待者可以在获得槽位之前取消，不应为未投递的输入建立回执。
    // 逐一占用对应输入邮箱，同时覆盖多个会话共享同一分片时的寻址。
    let measured = Measurement::start();
    for ((id, addr, _), input) in online.iter().zip(inputs) {
        let _occupied = addr.input.try_reserve().unwrap();
        let mut post = pin!(router.send_prompt(*id, input));
        assert!(poll!(&mut post).is_pending());
    }
    let allocations = measured.report("128 次等待邮箱容量后取消");
    assert_eq!(allocations, 0, "等待容量时不应提前分配受理回执");

    let measured = Measurement::start();
    for (id, addr, _) in online {
        let exit = manager.unload(id).await.unwrap();
        assert_eq!(exit.session_id, id);
        assert!(addr.input.is_closed() && addr.control.is_closed());
    }
    measured.report("卸载 128 个驻留会话");
    let list = manager.list().await.unwrap();
    assert_eq!(list.len(), 128);
    for (old, current) in snapshot.iter().zip(&list) {
        assert!(
            Arc::ptr_eq(&old.record, &current.record),
            "未执行任务的会话不应复制登记"
        );
    }

    // 通过同一个发件方唤醒原窗口。计量包括真实 Session 加载和首条输入完成。
    let mut prepared = Vec::with_capacity(16);
    for info in list.iter().take(16) {
        let id = info.record.session_id;
        let (session, events) = host.create(id, Sampling::Limited);
        let resources = PreparedSession {
            config: session.config,
            runtime: session.runtime,
            answers: Vec::new(),
        };
        prepared.push((id, resources, events, question(FIRST), question(SECOND)));
    }
    let mut resumed = Vec::with_capacity(prepared.len());
    let measured = Measurement::start();
    for (id, resources, mut events, first, next) in prepared {
        let mut post = pin!(router.send_prompt(id, first));
        assert!(poll!(&mut post).is_pending());
        let boot = host.activation(id).await;
        assert!(boot.resources.send(resources).is_ok());
        assert_eq!(post.await.unwrap(), Receipt::Queued);
        let Some(Event::SessionResumed(start)) = events.recv().await else {
            panic!("没有收到冷恢复事件")
        };
        assert_eq!(start.session.session_id, id);
        finished(&mut events, WAIT).await;
        resumed.push((id, events, next));
    }
    measured.report("16 次按 ID 唤醒并完成首条输入");
    let measured = Measurement::start();
    for (id, mut events, input) in resumed {
        assert_eq!(
            router.send_prompt(id, input).await.unwrap(),
            Receipt::Queued
        );
        finished(&mut events, WAIT).await;
        manager.close(id).await.unwrap();
    }
    measured.report("16 次在线投递、完成输入并终止");
    for info in list.iter().take(16) {
        assert_eq!(host.window(info.record.session_id).conversations().len(), 2);
    }
    let closed = list.first().unwrap().record.session_id;
    let mut input = question(FIRST);
    let measured = Measurement::start();
    for _ in 0..128 {
        let (error, original) = returned(router.send_prompt(closed, input).await.unwrap_err());
        let ManagerError::UnknownSession(id) = error else {
            panic!("未按已终止目标退信")
        };
        assert_eq!(id, closed);
        input = original;
    }
    measured.report("128 次向已终止会话投递并取回原信");
    let measured = Measurement::start();
    assert!(manager.shutdown().await.unwrap().is_empty());
    measured.report("释放其余休眠登记");
    host.stop().await;
}
