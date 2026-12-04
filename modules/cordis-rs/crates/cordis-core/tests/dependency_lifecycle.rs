#![allow(clippy::unwrap_used)]

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use cordis_core::{Context, InjectSpec, Plugin, PreparedPlugin, Service};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

struct Upstream(u8);

impl Service for Upstream {
    const NAME: &'static str = "committed-upstream";
}

struct Intermediate(u8);

impl Service for Intermediate {
    const NAME: &'static str = "committed-middle";
}

struct Provider(mpsc::UnboundedSender<(&'static str, u8)>);

impl Plugin for Provider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let _service = ctx.provide(Arc::new(Upstream(1))).unwrap();
        let events = self.0.clone();
        let _cleanup = ctx
            .effect_sync(move || events.send(("provider", 1)).unwrap())
            .unwrap();
        Ok(())
    }
}

struct ProviderDependent(mpsc::UnboundedSender<(&'static str, u8)>);

impl Plugin for ProviderDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(Upstream::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let value = ctx.try_service::<Upstream>().unwrap().0;
        let _service = ctx.provide(Arc::new(Intermediate(value))).unwrap();
        let events = self.0.clone();
        let cleanup_ctx = ctx.clone();
        let _cleanup = ctx
            .effect_sync(move || {
                let observed = cleanup_ctx.try_service::<Upstream>().unwrap().0;
                events.send(("middle", observed)).unwrap();
            })
            .unwrap();
        Ok(())
    }
}

struct TerminalDependent {
    events: mpsc::UnboundedSender<(&'static str, u8)>,
    release: Arc<Notify>,
}

impl Plugin for TerminalDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(Intermediate::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let events = self.events.clone();
        let release = Arc::clone(&self.release);
        let cleanup_ctx = ctx.clone();
        let _cleanup = ctx
            .effect(move || async move {
                let before = cleanup_ctx.try_service::<Intermediate>().unwrap().0;
                events.send(("leaf", before)).unwrap();
                release.notified().await;
                let after = cleanup_ctx.try_service::<Intermediate>().unwrap().0;
                events.send(("leaf", after)).unwrap();
            })
            .unwrap();
        Ok(())
    }
}

/// 作用：卸载三层依赖链的上游，暂停末端清理，检查清理顺序与中间层和末端读到的旧服务。
/// 目的：验证 AC-04 的受保护卸载验收，上游清理等待依赖方完成并释放旧绑定。
/// 依据：`Doc/design/Cordis生命周期对齐与AgentLoop重写方案_2026-11-19_未完成.md` §5 阶段 1：“中间层和末端清理仍能读取旧绑定，上游资源在它们释放绑定之后才开始清理。”
/// 覆盖：`FiberHandle::dispose`、`Context::try_service` 在三级依赖卸载时的顺序和绑定。
/// 未覆盖：显式撤回、重启及替换。
/// 数据来源：无外部数据。三层链来自生命周期设计 §5 阶段 1。
/// 有效性：`cargo mutants --re '(drain_disposables|wait_downstream)'` 对应变异被捕获。跳过等待时上游先清理。见 `Doc/logs/Agent Cordis审查修复验证_2026-11-21_已完成.md` AC-04。
#[tokio::test]
async fn disposing_provider_preserves_old_bindings_until_dependents_clean_up() {
    timeout(Duration::from_secs(2), async {
        let root = Context::new();
        let (send, mut events) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let provider = root
            .spawn(PreparedPlugin::from_input(Provider(send.clone()), ()))
            .await
            .unwrap();
        let middle = root
            .spawn(PreparedPlugin::from_input(
                ProviderDependent(send.clone()),
                (),
            ))
            .await
            .unwrap();
        let leaf = root
            .spawn(PreparedPlugin::from_input(
                TerminalDependent {
                    events: send,
                    release: Arc::clone(&release),
                },
                (),
            ))
            .await
            .unwrap();

        let disposal = tokio::spawn(async move { provider.dispose().await.unwrap() });
        assert_eq!(events.recv().await, Some(("leaf", 1)));
        assert_eq!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        release.notify_one();
        assert_eq!(events.recv().await, Some(("leaf", 1)));
        assert_eq!(events.recv().await, Some(("middle", 1)));
        assert_eq!(events.recv().await, Some(("provider", 1)));
        disposal.await.unwrap();
        leaf.dispose().await.unwrap();
        middle.dispose().await.unwrap();
    })
    .await
    .unwrap();
}

struct LoadingDependent {
    contexts: mpsc::UnboundedSender<Context>,
    rolled_back: mpsc::UnboundedSender<(u8, u8)>,
    release: Arc<Notify>,
}

impl Plugin for LoadingDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(Upstream::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let value = ctx.try_service::<Upstream>().unwrap().0;
        let _service = ctx.provide(Arc::new(Intermediate(value))).unwrap();
        if value == 1 {
            for order in [1, 2] {
                let events = self.rolled_back.clone();
                let cleanup_ctx = ctx.clone();
                let _cleanup = ctx
                    .effect_sync(move || {
                        events
                            .send((order, cleanup_ctx.try_service::<Upstream>().unwrap().0))
                            .unwrap();
                    })
                    .unwrap();
            }
            self.contexts.send(ctx).unwrap();
            self.release.notified().await;
        }
        Ok(())
    }
}

/// 作用：暂停依赖者的加载，撤回其绑定的服务并发布新值，检查旧世代关闭、逆序回滚及新依赖视图。
/// 目的：验证 AC-04 的过期激活验收，旧加载阶段不能提交激活。
/// 依据：`Doc/design/Cordis生命周期对齐与AgentLoop重写方案_2026-11-19_未完成.md` §5 阶段 2：“已过期的世代不得进入 `Active`，已登记的副作用按后进先出顺序回收，依赖恢复后以新视图启动。”
/// 覆盖：`ServicePublication::withdraw`、老世代 `Context::on_active`、新世代提交。
/// 未覆盖：三层清理依赖见 `disposing_provider_preserves_old_bindings_until_dependents_clean_up`。
/// 数据来源：无外部数据。撤回旧发布并提供替换值来自生命周期设计 §2.1。
/// 有效性：`cargo mutants` 将 `commit_activation` 的发布实例相等比较取反，测试捕获。隔离副本反转回滚顺序，先读到 `(1, 1)`，期望 `(2, 1)`。见 `Doc/logs/Agent Cordis审查修复验证_2026-11-21_已完成.md` AC-04。
#[tokio::test]
async fn replacing_a_loading_dependency_rolls_back_the_stale_generation() {
    timeout(Duration::from_secs(2), async {
        let root = Context::new();
        let publication = root.provide(Arc::new(Upstream(1))).unwrap();
        let (contexts, mut loading) = mpsc::unbounded_channel();
        let (rolled_back, mut effects) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let dependent = LoadingDependent {
            contexts,
            rolled_back,
            release: Arc::clone(&release),
        };
        let spawning = root.clone();
        let spawn = tokio::spawn(async move {
            spawning
                .spawn(PreparedPlugin::from_input(dependent, ()))
                .await
                .unwrap()
        });
        let stale = loading.recv().await.unwrap();
        let withdrawal = publication.withdraw().unwrap();
        assert!(!stale.on_active().await);
        let _replacement = root.provide(Arc::new(Upstream(2))).unwrap();
        release.notify_one();
        withdrawal.wait().await.unwrap();
        assert_eq!(effects.recv().await, Some((2, 1)));
        assert_eq!(effects.recv().await, Some((1, 1)));
        let active = spawn.await.unwrap();
        assert_eq!(
            active.ready().await.unwrap(),
            cordis_core::FiberState::Active
        );
        assert_eq!(root.try_service::<Intermediate>().unwrap().0, 2);
        active.dispose().await.unwrap();
    })
    .await
    .unwrap();
}
