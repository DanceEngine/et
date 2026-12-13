# aelita-session-manager

宿主用 `SessionManager` 托管多个会话，发件方用 `SessionRouter` 和目标 `SessionId` 投递 `QueuedPrompt`。目标在线时直接写入输入邮箱。目标已卸载时，管理器先接收消息，恢复原会话，再交给新邮箱。

**Session 默认常驻。** 宿主可按 ID 开启空闲自动卸载。卸载后保留登记，下一封信仍使用同一个路由器。

## 职责与能力

| 所有者 | 持有的数据和能力 |
| --- | --- |
| 应用宿主 | 创建和恢复所需的配置、凭据、工具、权限与事件消费者，进程重启所需的持久登记，Subagent 父子关系和 Team 成员关系 |
| [SessionManager](src/manager.rs) | 独占会话 ID 与窗口路径的绑定、运行句柄、恢复起点和等待交接的消息，负责启动、卸载、关闭与关停 |
| [SessionRouter](src/router.rs) | 按 ID 追加输入，向调用方返回受理结果。可克隆并跨多次卸载保存 |
| [Session](../aelita-session/README.md) | 输入邮箱、控制邮箱、工作窗口、队列操作、执行和持久化。通过事件报告是否开始、是否完成和工具执行结果 |

| 调用 | 宿主得到什么 |
| --- | --- |
| `SessionManager::spawn(limits, factory)` | 在当前 Tokio 运行时启动管理循环。由宿主持有唯一的管理入口 |
| `create(CreateSession { id, config, runtime })` | 独占创建新窗口并返回在线 `MailAddr`。ID 或路径已被占用时拒绝创建 |
| `register(record)` | 登记已有工作窗口，等待首次投递或显式打开。也可用已确认的记录修复同 ID、同路径的故障登记 |
| `fork(ForkSession { source, request, next_turn, total_usage })` | 预占目标 ID 和路径，从源会话复制窗口，返回已登记的 `Arc<SessionRecord>` |
| `resume(id)` | 取得在线地址或等待恢复。适合需要发控制命令的调用方 |
| `get(id)` | 查询一条 `SessionInfo`，未登记返回 `None`。查询不启动实例 |
| `get_online(id)` | 仅取已发布且输入与控制通道都开放的 `MailAddr`，否则返回 `None`。查询不等候装配或退出 |
| `router().send_prompt(id, input)` | 等待目标 Session 的受理回执。普通发信只需这一步 |
| `list()` | 按 ID 排序的登记、运行状态和待交接数量。在线进度从事件流读取 |
| `subscribe()` | 接收自订阅起的 `LifecycleEvent`。多位订阅者分别读取同一批变化 |
| `set_idle_timeout(id, timeout)` | 设置连续空闲时长，传入 `None` 取消。策略在同一登记下跨卸载和恢复保留 |
| `unload(id)` | 协作关闭当前实例，保留登记，返回包含 `next_turn` 与 `total_usage` 的退出结果 |
| `close(id)` | 关闭并撤销登记。未运行的目标返回 `None`。窗口文件保留 |
| `shutdown()` | 停止接收新请求，退回未交接的消息，等待在途任务，按 ID 返回退出结果 |
| `shutdown_bounded(timeout)` | 在调用方给定的总时长内等待。到期返回各 ID 的已知结果、未完成阶段和继续等待的入口 |

### 读取登记快照

`SessionInfo.record` 是 `Arc<SessionRecord>`。多次查询共享未变化的记录，读取字段仍用 `info.record.context_path`。卸载提交新进度后，已持有的列表继续显示原来的轮次和用量。宿主需要保存独立可修改的记录时，使用 `Arc::unwrap_or_clone(info.record)` 取得所有权。`register` 同时接受 `SessionRecord` 与 `Arc<SessionRecord>`，可以直接使用确认过的共享记录重新登记。

### 跟踪生命周期

宿主先调用 `subscribe()`，再用 `list().await` 读取当前登记。首次 `StateChanged(id, state)` 表示 ID 已占用，`Removed(id)` 表示占位已释放。恢复失败先通知 `OperationFailed` 再回到 `Dormant`，创建或复制失败则撤销占位。实例异常退出后，`StateChanged(id, Failed(error))` 保留退出原因。

广播与管理命令各用独立通道，容量均取 `ManagerLimits.commands`。慢订阅者收到 `RecvError::Lagged(n)` 时，可用 `resubscribe()` 从当前时刻接收，再用 `list()` 刷新登记。需要确认某条通知是否仍有效时调用 `get(id)`。运行输出、审批和队列操作仍由宿主从会话的事件和交互通道获取。

### 从已有会话创建分支

把 [ForkRequest](../aelita-session/src/history.rs) 与源 ID、分支的轮次和用量起点交给 `fork`。冲突在唤醒源之前返回。目标为 `Forking` 时，打开请求和输入等待复制结果。复制成功后，无人等待的分支进入 `Dormant`，有等待者则共用一次恢复。

调用方放弃等待后，管理器继续处理已受理的复制。复制期间调用 `close` 会等到源回执，再撤销登记并保留已写好的文件。源明确拒绝时，`ForkFailed` 保留原始 `MailError`。若命令已交给源但回执丢失，`ForkOutcomeUnknown` 提示宿主核对目标文件。仍可单独发送 `SessionCommand::Fork`，再自行 `register`。

### 空闲自动卸载

宿主管理客户端连接。最后一位使用者离开后才开启计时，重新接入时先取消策略，再取得当前实例的地址。生命周期广播的订阅者只负责观测。

```rust
// 最后一位使用者离开。仍在执行的任务会先运行完。
manager.set_idle_timeout(id, Some(std::time::Duration::from_secs(60))).await?;

// 使用者重新接入。若旧实例已开始退出，resume 会等它退出后再打开。
manager.set_idle_timeout(id, None).await?;
let addr = manager.resume(id).await?;
```

设置策略本身不会唤醒会话。管理器在交接待投输入并发布地址后启用策略。[Session](../aelita-session/README.md)在空闲边界核对待办、模式和邮箱预约。进入 `Unloading` 后，来信等待旧实例交付 `SessionEvicted(IdleTimeout)` 并返回退出结果。无人等待时回到 `Dormant`，有来信或打开请求时从新起点恢复一次。

同一登记自动卸载后，管理器保留原队列的去重记录和已确认的回答边界。`SessionFactory` 只需重建运行资源，无需回放这些边界。唤醒失败后可重试，关闭登记时释放这些记录。

### 限时关停

`shutdown_bounded` 需要启用 Tokio 计时器。全部完成时得到 `ShutdownOutcome::Complete(report)`。到期时，`ShutdownOutcome::TimedOut(progress)` 的 `completed` 保留已确认的退出结果与错误，`pending` 标明 `Starting`、`Forking` 或 `Exiting`。调用 `progress.wait().await` 可取得同一次关停的完整报告。丢弃进度对象后，管理任务仍在当前运行时内回收迟到的实例。需要确认收尾结果时，宿主应等到任务完成再关闭运行时。

## 按 ID 投递和回信

`QueuedPrompt` 保留调用方指定的输入身份、内容、来源、信任级别和投递策略。下例与测试工具一致，把其他会话转发的内容标成外部输入，并让每条追加消息单独处理。

```rust
use aelita_agent_loop::{FollowUpMode, QueuedPrompt};
use aelita_session::Receipt;
use aelita_session_manager::{SendPromptError, SessionRouter};
use aelita_types::id::{PromptId, SessionId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt, TrustLevel};

async fn send_message(
    router: &SessionRouter,
    target: SessionId,
    id: PromptId,
    at: Timestamp,
    text: String,
) -> Result<Receipt, SendPromptError> {
    let mut prompt = Prompt::system_injection_text(id, at, Delivery::FollowUp, text);
    prompt.trust = TrustLevel::External;
    let input = QueuedPrompt { prompt, follow_up: FollowUpMode::Single };
    router.send_prompt(target, input).await
}
```

`Receipt::Queued` 表示目标已受理。用 `PromptId` 关联 `PromptQueueChanged`、`PromptRejected`、`PromptAdded` 或 `AgentLoopStarted`，用 `AgentLoopFinished` 判断执行结果。业务回信是一次独立投递，使用新的 `PromptId`。发件方取消等待后，已经交接的输入仍可能继续执行。

| 发送失败 | 发件方如何处理 |
| --- | --- |
| `Undelivered(reason, input)` | 取回原输入。队列已满时可稍后再投，装配失败时先修复资源，未登记时先核对目标身份 |
| `Rejected(error)` | 目标已明确拒绝。按原始 `MailError` 处理，例如空内容或待办已满 |
| `OutcomeUnknown` | 回执丢失。先依据目标 ID、Prompt ID 和事件核实处理结果，直接重发可能重复执行 |

## Subagent 如何接入

1. **创建**。宿主为独立子任务分配新的 ID、窗口路径和执行资源，调用 `create`。需要继承父会话历史时，先向父会话控制邮箱发送 `SessionCommand::Fork`，取得窗口路径，再用分支 ID 和 `SessionOrigin::Forked(parent)` 登记。两条路径各有独立的工作窗口。
2. **绑定工具**。宿主保存父子对应关系。父工具 `spawn_agent`、`unload_agent`、`terminate_agent` 向宿主请求生命周期操作。`send_message` 使用路由器发信。为子工具 `reply_parent` 绑定父 ID，避免让模型自行填写回信地址。
3. **交互**。子会话完成工作后主动用 `reply_parent` 投递答案。父会话可以在当前运行中收到回信，也可以由回信启动下一轮。需要并发委托时，上层保存每份任务、发件人、目标和请求 ID 的对应关系。
4. **复用或释放**。正常完成后继续向同一 ID 发信。需要释放运行资源时，先确认任务已结束并协调在途发送，再调用 `unload`。恢复时在 `SessionFactory::prepare` 中重新装配回信工具、权限和事件接收端。
5. **终止**。永久撤销本次登记用 `close`，执行中的任务随实例关闭而取消。后续投递得到 `UnknownSession`。只想中断当前运行并继续保留实例时，通过控制邮箱发送 `SessionCommand::Interrupt`。

可直接参考[五个工具的实现](tests/subagent/tools.rs)、[宿主与多子会话隔离测试](tests/subagent/mod.rs)、[真实模型交互和运行中终止测试](tests/subagent/live.rs)以及[分支登记测试](tests/manager.rs)。

## Team 如何接入

Team 层维护成员到 `SessionId` 的映射、可通信范围和任务归属。一个成员可以是独立创建的 Session，也可以来自已登记的分支。

- **点对点**。成员 A 给 B 发信时，工具先按团队关系解析 B 的 ID，再调用 `send_prompt`。B 回复时由上层关联记录确定回信目标。Prompt 本身没有发件会话地址。
- **分发与汇总**。向多个成员派发任务时，为每个目标创建独立输入 ID，分别保存受理、失败和回信结果。需要并发时限制同时发送的数量，避免单个满邮箱阻塞其他成员。按任务关联汇总答案。
- **权限与退出**。能够取得 `SessionRouter` 的代码可以向任意已登记 ID 投递。把路由器放在工具实现内，在进入路由器前检查成员权限。成员离队时由 Team 层撤销映射和授权，再按会话归属决定保留、卸载或关闭实例。

## 运行与恢复的设计决策

- **按 ID 寻址，按实例控制**。旧 `MailAddr` 在卸载后关闭。发件方持续使用原来的路由器，需要控制新实例时重新取得地址。
- **单一写入者**。管理循环独占登记和生命周期转换。在线地址按 ID 分片发布不可变快照，上下线只复制目标分片。等待邮箱容量期间只持有目标发送端。
- **按需分配**。创建命令通过 `Box<CreateSession<C>>` 移交配置和运行资源。管理循环只读取身份和路径，启动任务接管整份资源。这样可以限制管理通道每个槽位和等待入队的 Future 大小。目标邮箱有空位时直接投递，取得槽位后才创建受理回执。
- **同一目标共用一次恢复**。`Dormant` 收到首封信后进入 `Starting`。装配完成后先以 `Draining` 交接已收输入，再发布为 `Online`。卸载期间的来信等旧实例退出后再恢复。`Closing` 拒绝新信。`Failed` 保留退出错误，等待宿主提供已确认的恢复起点。
- **有界等待**。`ManagerLimits` 中的 `commands` 和 `wake` 分别限制管理、唤醒入口，`pending_total` 和 `pending_per_session` 限制尚未交接的总量与单目标数量。在线路径等待目标邮箱容量，唤醒入口或待投额度已满时返回 `WakeQueueFull`。
- **由宿主提供恢复资源**。[SessionFactory](src/model.rs) 根据 `SessionRecord` 和路由器构造 `PreparedSession`。使用登记的同一窗口路径，提供运行资源，可补充已确认的回答边界，并在返回前接好事件消费者。进程重启后，宿主从持久记录重新执行 `register`。工作窗口保存上下文，管理器的待投队列只存在于内存中。
- **显式释放实例**。`busy == false` 只表示查询时没有正在运行的循环。`unload` 可能中止已受理但尚未写入工作窗口的输入，宿主负责协调卸载时机。

## 验证入口

在工作区根目录运行。真实模型用例读取工作区 `.env` 中的 `AELITA_LIVE_BASE_URL`、`AELITA_LIVE_API_KEY` 和 `AELITA_LIVE_MODEL`。

```powershell
cargo test -p aelita-session-manager --test manager control:: -- --test-threads=1
cargo test -p aelita-session-manager -- --test-threads=1
cargo test -p aelita-session-manager --test manager subagent::live -- --ignored --test-threads=1
cargo test -p aelita-session-manager --test manager allocations:: -- --nocapture --test-threads=1
```

[分配测量](tests/allocations/mod.rs)记录当前测试线程向分配器请求的次数与字节数，包含该线程上的管理器和会话执行。文件工作线程单独运行。

[接口设计与取舍](../../Doc/Design/aelita-session-manager设计_2026-12-13.md) · [Grok Build、Codex、Claude Code 功能矩阵](../../Doc/References/SessionManager功能矩阵_GrokBuild_Codex_ClaudeCode.md)
