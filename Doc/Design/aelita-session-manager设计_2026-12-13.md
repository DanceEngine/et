# Aelita Session Manager 设计

2026-12-13 · `aelita-session-manager` · [接口实现](../../modules/aelita-session-manager/src/manager.rs) · [功能矩阵](../References/SessionManager功能矩阵_GrokBuild_Codex_ClaudeCode.md)

**发件方只需要目标 `SessionId` 和一条输入。在线时直投目标邮箱，已卸载时先收下输入，恢复同一会话，再把原输入交给它执行。** 发件方无需查询在线状态、准备运行环境或显式调用恢复。两条路径都由目标 Session 确认受理。

```rust
// 宿主在装配时分发路由能力，发件方可以长期持有。
let router = manager.router();

// 即使目标已经卸载，调用方式也相同。追加策略由发件方明确选择。
let receipt = router.send_prompt(
    target_id,
    QueuedPrompt { prompt, follow_up: FollowUpMode::Single },
).await?;
```

`Single` 是本例选择的策略。接口直接接收 [`QueuedPrompt`](../../modules/aelita-agent-loop/src/prompt_queue.rs#L24)，保留 `FollowUpMode::Merge` 和原有 `Prompt.delivery` 的语义。发送成功得到 `Receipt::Queued`，生成结果仍从该会话的事件流读取。

## 1. 由谁收信，谁持有会话

```mermaid
flowchart LR
    A["发件方"] -->|"SessionId + QueuedPrompt"| R["SessionRouter"]
    R -->|"命中在线地址"| I["目标 MailAddr.input"]
    R -->|"未命中，携带原输入"| M["SessionManager"]
    M -->|"同 ID 合用一次恢复"| F["宿主装配运行资源"]
    F --> S["Session::resume"]
    S -->|"MailAddr + ActorHandle"| M
    M -->|"按序交接待投输入"| I
    M -.->|"发布或撤下在线地址"| R
    I --> B["目标 SessionLoop"]
    B -->|"原邮件的 oneshot 回执"| A
    B -->|"SessionRuntime.events"| H["宿主事件消费者"]
```

| 持有者 | 持有的数据或能力 | 职责 |
| --- | --- | --- |
| `SessionManager` 的管理循环 | 已登记的会话记录、当前状态、完整 `MailAddr`、独占的 `ActorHandle`、启动期间待投的输入 | 创建、恢复、登记和撤下地址，等待真实退出，按 ID 协调并发 |
| `SessionRouter` | 只读在线地址表、提交唤醒请求的发送端 | 按 ID 投递新 Prompt。可克隆，可在会话卸载和恢复之后继续使用 |
| 宿主 | 管理入口、所需会话的完整 `MailAddr`、运行资源装配和各会话事件接收端 | 发送控制命令、记录事件、保存可恢复的会话位置和元数据 |
| [`aelita-session`](aelita-session设计_2026-12-13.md) | 活跃 `Context`、邮箱、运行数据和内部队列 | 接受或拒绝邮件，驱动 AgentLoop，保存当前工作窗口 |

管理循环独占 `HashMap<SessionId, Entry>`。每个条目保存一份 `SessionRecord` 和当前状态所需的资源。管理循环只把在线条目的 `input` 发布给路由器，路由器没有独立任务。

宿主已持有 [`MailAddr`](../../modules/aelita-session/src/mail.rs#L21) 时，可继续直接使用 `input` 与 `control`。原始地址只指向一次运行实例。需要跨卸载继续寻址的发件方持有 `SessionRouter`。

这是对[原寻址方案](Actor通信寻址与跨层交互抽象概念模型_2026-11-29.md#L73)的一处调整。原先由发件方显式请求恢复的步骤，收进了 `send_prompt`。保留[输入、控制与退出所有权分离](Actor与Mail通信模型_必读_2026-12-02.md#L88)的约定。

## 2. 对外接口

### 按 ID 发 Prompt

```rust
// 结构示意。两个字段均为私有，业务层只能调用 send_prompt。
#[derive(Clone)]
pub struct SessionRouter {
    online: Arc<Routes>,
    wake: mpsc::Sender<WakeRequest>,
}

// SessionRouter 的公开方法签名
pub async fn send_prompt(
    &self,
    target: SessionId,
    input: QueuedPrompt,
) -> Result<Receipt, SendPromptError>
```

路由器只构造 `QueueRecord::Push(input)`，只向目标追加输入。只有宿主能通过 `SessionManager::get_online` 取得含控制端的完整邮箱。宿主负责决定把路由器和控制权分别交给谁。

### 宿主管理入口

下表省略异步签名中的 `Result`。管理命令和唤醒请求分别使用有界通道。普通发件方只持有后者。

| 入口 | 请求与结果 |
| --- | --- |
| `SessionManager::spawn(limits, factory)` | 启动一个管理循环。传入容量和恢复资源的装配实现，返回宿主持有的管理入口 |
| `router()` | 返回可独立克隆的 `SessionRouter`，无运行时泛型 |
| `create(request)` | 请求显式携带 `id, config, runtime`。先占用 ID 与路径，再调用 `Session::new`。成功后登记并返回 `MailAddr` |
| `register(record)` | 登记已有文件的身份和恢复起点，初始为已卸载。用于导入原有目录、登记新 Fork 或更新故障退出后的起点。此时不读入 Context，不启动 Actor |
| `resume(id)` | 无需投递输入即可主动打开会话并取得 `MailAddr`。已在线时复用，正在恢复时等待同一次结果 |
| `get(id)` | 查询一条 `SessionInfo`，未登记返回 `None`。不装配、不读盘 |
| `get_online(id)` | 只返回已发布且输入与控制通道均开放的 `MailAddr`，否则返回 `None`。不加入唤醒或打开队列 |
| `subscribe()` | 订阅管理器的 `LifecycleEvent`。各订阅者分别接收后续变化 |
| `fork(request)` | 接受 `ForkSession`，预占目标 ID 和路径，复制成功后返回 `Arc<SessionRecord>` |
| `list()` | 返回管理范围内的 ID 与生命周期状态，失败条目附带退出错误。详细忙闲、模式、权限及历史尾部从 `SessionCommand::Status` 获取 |
| `set_idle_timeout(id, timeout)` | 为当前登记设置或取消连续空闲时长。休眠时只记策略，后续每个实例发布地址时启用 |
| `unload(id)` | 结束当前运行实例，保留可唤醒记录，返回真实的 `SessionExit` 或错误 |
| `close(id)` | 结束运行并撤销此 ID 的路由登记。离线时直接撤销登记。保留工作窗口文件，归档、删除和工作区归属由宿主处理 |
| `shutdown(self)` | 停止接收新工作，等待启动中和退出中的实例，按 ID 返回退出结果及失败原因 |
| `shutdown_bounded(self, timeout)` | 共用一个总等待期限，返回 `Complete(report)` 或 `TimedOut(progress)`，到期后仍可用 `progress.wait()` 等待完整报告 |

`create` 消费传入的配置和运行资源。管理入口为 `SessionManager<C>`，其中 `C` 与 [`SessionRuntime<C>`](../../modules/aelita-session/src/data.rs#L147) 对齐。在线表、投递消息、路由器均无需引用 `C`。宿主控制面复用 [`SessionCommand`](../../modules/aelita-session/src/mail.rs#L101)，包括 `Fork`、`Rewind`、`Continue`、`Interrupt`、模式和配置操作。

## 3. 用什么恢复原会话

[`Session::resume`](../../modules/aelita-session/src/session.rs#L108) 从 `config.context_path` 读取当前窗口，身份和起点由调用方提供。[窗口文件](../../modules/aelita-session/src/storage.rs#L1)没有可反查的 Session ID，也没有可复用的运行资源。管理器保留一条轻量记录。

```rust
pub struct SessionRecord {
    pub session_id: SessionId,
    pub context_path: AbsolutePathBuf,
    pub origin: SessionOrigin,
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
}
```

- **新建**。沿用 [`Session::new` 的创建起点](../../modules/aelita-session/src/session.rs#L91)。成功后保留 ID、路径和来源。`create` 与 `register` 共用 ID 和路径的冲突检查，同一路径在管理范围内只归一个 ID。创建失败释放本次占位。
- **卸载再唤醒**。用 [`SessionExit`](../../modules/aelita-session/src/session.rs#L58) 返回的 `next_turn` 和 `total_usage` 更新记录，随后才能启动下一实例。发件方无需重新登记。
- **进程重启**。宿主从自己的会话目录和事件记录还原 `SessionRecord`，在开放路由前调用 `register`。只需登记允许唤醒的会话，无需逐个加载工作窗口。单独存在的无归属文件不能靠 ID 推断路径。
- **分支**。宿主用 [`ForkRequest::new`](../../modules/aelita-session/src/history.rs#L33) 生成 `child_id` 并指定目标路径和复制范围。`ForkSession` 还携带源 ID、`next_turn` 与 `total_usage`，新记录来源为 `SessionOrigin::Forked(source)`。
- **历史与归档**。完整事件由宿主消费。工作区归属和归档沿用 [WorkspaceRegistry 的职责划分](WorkspaceRegistry细化设计_2026-12-02.md#L168)。撤销路由登记时由宿主同步更新自己的可恢复目录，防止下次启动重新登记已关闭目标。

### 分支创建与登记

[管理循环](../../modules/aelita-session-manager/src/lifecycle/fork.rs)先确认源已登记，再用与 `create`、`register` 相同的规则占用目标 ID 和路径。冲突直接返回，休眠的源不会因此启动。取得占位后，源复用 `resume` 的打开流程。管理器异步发送 `SessionCommand::Fork`，源会话负责选择切点、独占创建文件和回信。分步调用 `Fork` 与 `register` 仍可用于导入已有分支。

目标在 `Forking` 期可以等候打开、接收待投输入。成功时无请求就进入 `Dormant`，已有请求就启动一次恢复。失败时退回输入和原始错误，释放目标 ID 与路径。源拒绝复制时 `ForkFailed` 携带 `MailError`。已投递却丢失回执时返回 `ForkOutcomeUnknown`，宿主需核对目标文件。

调用方取消等待不撤销已受理的复制。复制期间关闭目标会先拒绝待投输入，保留占位至复制结束。复制成功的文件保留，关闭返回 `None`。全局关停同样等待在途复制，成功且从未运行的分支没有 `SessionExit`，复制失败则保留错误。

### 恢复资源由宿主装配

每次恢复只需一个装配入口 `factory.prepare(record, router)`。它接收当前记录和可分发的路由器，异步返回 `SessionConfig`、一份新的 `SessionRuntime<C>`、已确认的 `Vec<AnswerBoundary>` 或装配错误。管理器用记录生成 [`ResumeOptions`](../../modules/aelita-session/src/session.rs#L29)，核对装配结果的路径与登记路径一致，调用 `Session::resume(options, config, runtime)`。

`factory` 负责提供宿主资源，管理器负责决定何时启动以及接管启动结果。配置、工具执行资源、权限实例、Hook、事件接收端的生命周期由宿主显式安排。宿主在启动前接好事件消费者，否则初始事件就可能塞满通道，导致后续邮件一直等不到受理回执。回答边界从已有记录提供，确实没有时传空集合，保留 Session 对无法确认的历史切点的处理。模式扩展进度按[现有恢复约定](../../modules/aelita-session/README.md#L95)装配。

## 4. 一条消息如何到达目标

### 在线投递

1. 从在线快照按 `SessionId` 查找，只克隆该目标的 `input`，在第一次 `.await` 前释放快照引用。
2. 建立一对 `oneshot`，把发送端随 `SessionMail { record: QueueRecord::Push(input), reply }` 交给目标。目标邮箱已满时由本次调用等待容量。
3. 等待目标的 `MailReply`。目标 [`Inbox::accept`](../../modules/aelita-session/src/session_loop/state.rs#L363) 校验输入，设置 `requested = true`，记录操作并回信。空闲时 [`Inbox::wait`](../../modules/aelita-session/src/session_loop/state.rs#L193) 进入 `Action::Run`，忙碌时沿用现有转发与排队策略。

常规消息不经过管理循环。只要调用方并发发起，B 的输入通道满不会让到 C 的投递排在 B 后面。

### 已卸载时先收信，再恢复

未命中在线地址时，路由器将原邮件连同目标 ID 交给管理器。此处的临时收件只存在于进程内存中。

```rust
// 取得目标容量后再创建 SessionMail，交接通知把目标受理回执交给发件人。
struct WakeRequest {
    target: SessionId,
    input: QueuedPrompt,
    handed_off: oneshot::Sender<Result<TargetReceipt, SendFailure>>,
}
```

1. **先收信**。管理循环按 ID 复查最新状态。目标已卸载时把邮件放入该 ID 的有界待投队列，再启动一次恢复。若先前的查询与上线交错，复查时已在线，直接交给现有实例。
2. **合并恢复**。恢复期间同 ID 的后续邮件追加到队尾。显式 `resume(id)` 也等待同一启动结果。不同 ID 的装配、文件读取和启动 Hook 可并行推进。
3. **交接输入**。取得 `(MailAddr, ActorHandle)` 后，管理器接管句柄，按顺序为队首输入预约邮箱容量。交接成功就用 `handed_off` 把回执接收端交给发件方，随后可以处理下一条。若目标邮箱关闭，退回尚未投出的各条，已经送入邮箱的邮件各自等回执。
4. **发布地址**。该 ID 已接收的待投队列为空且最后一次交接成功后，才发布在线地址，并向等候打开的宿主返回 `MailAddr`。管理循环中“检查队列为空”和“发布地址”之间没有异步等待。并发调用的顺序以进入待投队列或目标通道的次序为准。
5. **继续执行**。新 Prompt 本身会请求运行。恢复后只交接这一份 `Push`。[`Continue`](../../modules/aelita-session/src/session_loop/state.rs#L439) 留给宿主单独继续未完成历史的操作。模式扩展在冷恢复时的暂停规则保持不变。

例如 B 已卸载，先后收到 P1、P2。管理器为 B 只创建一个恢复任务。拿到 B 的新邮箱后依次提交 P1、P2，然后发布地址。此后 P3 直投 B。三条输入各自收到 B 的回执，模型是否合并回答由原有的 `delivery` 与 `follow_up` 决定。

### 失败与取消

| 发送方看到的结果 | 可以确定的事实 | 管理器的处理 |
| --- | --- | --- |
| `UnknownSession` | 没有可路由的登记，或该 ID 已撤销 | 退回未投输入。发送行为不会创建一个同名空会话 |
| `WakeQueueFull` | 唤醒入口或待投容量已满 | 退回此次输入，保留已接收的邮件 |
| `PrepareFailed`、`PathMismatch`、`StartFailed` | 运行环境装配、恢复路径核对、文件读取或启动 Hook 失败 | 向本次等候者返回同一个失败原因，各自取回未投输入。恢复失败保留原登记，创建失败释放占位 |
| `ForkFailed`、`ForkOutcomeUnknown` | 创建分支被拒绝，或命令交接后未收到复制回执 | 退还等待该分支的输入，撤销目标占位。结果未知时先核对窗口 |
| `ExitFailed` | 旧实例退出失败，未取得可更新计数的 `SessionExit` | 退回未投输入并保留退出错误，待宿主提供确认后的恢复起点 |
| `Closing`、`ShuttingDown` | 目标正在撤销登记，或管理器正在关停 | 退回尚未交接的输入，禁止新启动 |
| `Undelivered` | 目标通道明确退回原邮件 | 返回未投输入。已卸载时的重新寻址规则见下节 |
| `Rejected(MailError)` | 目标已经回信拒绝，例如 `EmptyContent`、`Full`、`Closed` | 保留目标原始错误，不代替它重试 |
| `OutcomeUnknown` | 交接结果丢失且无法证明未发出，或已发出但回执端消失 | 报告目标和 Prompt ID，不自动重发 |
| `Ok(Receipt::Queued)` | 目标已受理队列操作 | 后续归约看 [`PromptQueueChanged` 或 `PromptRejected`](../../modules/aelita-agent-loop/src/prompt_queue.rs#L65)，运行结束看 `AgentLoopFinished` |

失败结果保留 `SessionId` 与 `PromptId`。能够取回原邮件时移动其中的 `QueuedPrompt`，不复制图片或附件。共享的启动失败可用 `Arc` 保存原始错误。交接通知或目标回执中断时以 `OutcomeUnknown` 通知发件方。

唤醒请求交给管理器后，即使发件方取消等待，也继续处理已经接收的输入。在线路径以目标通道完成发送为交接点。取消等待不等同撤销投递。发件方超时后无法仅凭超时判断是否应重试。当前设计没有跨进程持久化待投箱，`Queued` 也不代表输入已写入 Context 或模型已经完成回答。

## 5. 生命周期与并发

| 状态 | 管理器持有什么 | 此时按 ID 投递 |
| --- | --- | --- |
| `Dormant` 已卸载 | 轻量记录 | 暂存首条，进入 `Starting` |
| `Forking` 正在复制 | 目标身份、路径、来源与计数起点 | 等待源回执。成功后按需恢复，失败则退信并移除占位 |
| `Starting` 正在创建或恢复 | ID、路径占位、启动任务和等候者 | 同 ID 追加待投。创建失败撤销新登记，恢复失败回到 `Dormant` |
| `Draining` 正在交接 | 新实例的地址、句柄、尚未投出的邮件 | 追加到队尾，交接完毕后进入 `Online` |
| `Online` 已在线 | 完整地址与独占句柄 | 直接投递至 `input` |
| `Unloading` 正在卸载 | 旧实例的退出任务，仍保留身份和路径 | 新邮件暂存。旧实例成功退出并更新起点后，有邮件或等待打开的宿主就恢复，否则回到 `Dormant` |
| `Closing` 正在关闭 | 退出任务和保留至退出完成的占位 | 拒绝新请求，退出后解除登记 |
| `Failed` 实例异常退出 | 绑定与原始退出错误，已无运行实例 | 直接返回退出错误。宿主用同 ID、同路径的 `register` 更新恢复起点后回到 `Dormant` |

### 生命周期通知

管理循环在占位、状态改变和撤销登记时发布事件，宿主用 `subscribe()` 接收。`StateChanged(id, state)` 采用与 `get`、`list` 相同的 `SessionState`。有故障登记时，`Failed(error)` 直接携带错误。操作失败且不保留故障登记时，先发 `OperationFailed(id, error)`，再发 `Dormant` 或 `Removed(id)`。`Removed` 表示释放登记，磁盘文件保持原状。

广播和命令队列分别以 `ManagerLimits.commands` 设定容量，管理循环不等订阅者消费。消费落后时接收端返回 `Lagged(n)`。宿主可先重新订阅再读 `list`，处理后续通知时按需用 `get` 核对当前状态。单会话的运行输出和审批仍由宿主持有的独立通道提供。

### 退出与重开

- **空闲自动卸载**。默认常驻。最后一位使用者离开时调用 `set_idle_timeout(id, Some(delay))`。重新接入时先调用 `set_idle_timeout(id, None)`，再 `resume(id)`。尚未开始的卸载被取消，已开始退出时沿用原有的等待与恢复路径。
- **手动卸载**。由宿主在确认当前工作已结束后发起。管理器撤下地址，再用 `ActorHandle::close(self)` 请求协作退出，等到实际结果后才允许同 ID 或路径再次启动。正在启动或交接时的卸载返回当前状态冲突。卸载失败进入 `Failed`，等候恢复的邮件得到实际失败。
- **旧地址与新实例**。撤下地址后，`get_online` 无法再取得它。已经克隆的发送端仍指向原实例。若预约旧邮箱容量失败，输入尚未交接，[路由器](../../modules/aelita-session-manager/src/router.rs)将原输入交给管理器按 ID 复查一次。已交接的输入只按旧实例的回执结算。
- **自然退出和故障**。管理器等待 `input.closed()`，用 `same_channel` 核对当前实例，撤下地址后消费句柄执行 `join(self)`。若主动关闭已经取走句柄，迟到的通知不再改变状态。[SessionLoop](../../modules/aelita-session/src/session_loop/mod.rs#L69) 在邮箱关闭后交付淘汰或关闭事件。管理器等 `join` 成功后更新记录，有待投输入或打开请求时恢复一次，其余回到 `Dormant`，失败则通过 `Failed` 向宿主保留原始错误。
- **单个关闭**。`close(id)` 撤销登记。若仍在启动，退回待投输入，等启动结束后收回可能产生的句柄。交接中的发送按实际结果结算。已在卸载的实例沿用原退出任务，取消后续唤醒。对已关闭的目标不再调用 `resume`。
- **全局关闭**。停止接收管理和唤醒请求，清空在线路由。退回未交接的邮件，正在发送的按实际结果结算。对已在线实例并行请求关闭，已在退出的继续等待。迟到的启动成功结果直接关闭，禁止重新发布。每个 [`ActorHandle`](../../modules/aelita-session/src/mail.rs#L133) 仅消费一次。宿主丢弃管理入口时也触发收尾，路由器的克隆不会延长管理入口的寿命。

### 限时关停

`shutdown_bounded` 从调用开始计算总期限，使用当前 Tokio 运行时的计时器。[关停流程](../../modules/aelita-session-manager/src/lifecycle/stop.rs)先关闭唤醒入口、撤下路由、退回未交接的输入，并行回收所有实例。原有 `shutdown()` 不设期限。

| 结果 | 宿主可用的信息 |
| --- | --- |
| `Complete(report)` | 所有退出任务均已完成，结果按 ID 保存，包含已知故障 |
| `TimedOut(progress)` | `completed` 是已确认的成功和错误。`pending` 按 ID 区分 `Starting`、`Forking` 和 `Exiting` |
| `progress.wait().await` | 等待原管理任务返回完整报告，包含此前已完成的结果 |

超时只结束首轮等待。迟到的实例直接进入退出流程。即使宿主丢弃进度对象，收尾也会在当前运行时继续。宿主需要确认最终结果时应保持运行时存活，等到 `wait()` 返回。

### 空闲时长与投递交接

空闲计时从最后一位使用者离开和工作结束两者中较晚的时刻开始，依据见[三家实现的取舍](../References/SessionManager功能矩阵_GrokBuild_Codex_ClaudeCode.md)。宿主统计真实使用者，`subscribe()` 仅观测管理事件。管理器在登记中保存时长，首次发布邮箱时或宿主更新策略时通知当前实例。计时器随 Actor 退出，旧实例的期限无法操作同 ID 的新实例。

- **等待工作完成**。启动、交接和执行期间不计时。回收条件见[单会话设计](aelita-session设计_2026-12-13.md)。只读查询和重复设置相同时长保留截止时间。宿主可按场景选择时长，例如短暂网络重连使用 60 秒。
- **到期复查**。当前实例复查最新策略、内部队列和两条邮箱。已有预约的发件人可以继续投递。若旧邮箱已经关停，路由器将尚未交接的输入按 ID 交给管理器。已交接的输入只等待原回执。
- **回填起点**。实例交付 `SessionEvicted(IdleTimeout)` 后返回轮次和累计用量。管理器更新记录，再按待投情况恢复。退出失败时保留错误并退回尚未交接的输入。宿主仍通过 `SessionFactory` 提供恢复时的配置和回答边界。

### 调度与资源开销

- 生命周期状态只由管理循环写入。状态转换取当前条目和请求或完成结果作为参数，异步任务只返回结果。启动、复制、交接、退出用 `FuturesUnordered` 与管理收件一起驱动。循环不在处理单个请求时阻塞等待磁盘、Hook、目标邮箱容量或退出。
- [在线表](../../modules/aelita-session-manager/src/router.rs)按 ID 分片发布不可变 `HashMap`，更新只复制目标分片。普通 Prompt 不改表。单条管理查询直接读取登记表，不需要构造或排序全量列表。
- 显式输入管理通道容量、唤醒通道容量、待投总量上限和每个目标的待投上限。容量沿用 [`ChannelCapacity`](../../modules/aelita-types/src/id.rs#L101)。待投额度覆盖加载、等待旧实例退出和正在交接的输入，直至交给目标或退信。唤醒通道满时立即退信，在线路径沿用 Session 自身的有界背压。
- 待投队列只用于启动和交接。队列编辑、挂起、优先级、历史修复、去重和合并继续由原有层处理。管理器不保存另一份 `PromptQueue`。

## 6. 后续双向通信怎样接入

A 已知 B 的 ID，就能通过同一个路由器给 B 发信。B 的业务逻辑若已知 A 的 ID，可以用另一条 Prompt 反向投递。两次投递各有自己的 Prompt ID 和受理回执。

```rust
// A 提交给 B。这里等到的是 B 的受理结果。
router.send_prompt(b_id, request).await?;

// B 产生业务答复后，由知道回信目标的调用方发起一次独立投递。
router.send_prompt(a_id, response).await?;
```

路由器可在宿主装配运行资源时注入需要发送消息的服务。现有 [`Prompt`](../../modules/aelita-types/src/prompt.rs#L14) 携带内容、来源、投递策略、时间和信任级别，[`PromptSource`](../../modules/aelita-types/src/prompt.rs#L83) 只有 `User` 与 `SystemInjection`。`SessionMail.reply` 类型限定为受理回执。目标无法从这两个类型自动得知发件会话。

本次提供独立的按 ID 投递能力。发件人身份、回信目标和请求关联由知道双方的上层服务保存。路由器原样移动 Prompt，既不改写来源或信任，也不在正文中追加隐藏标签。此 crate 不实现 Subagent、团队关系、工具或业务回信协议。

## 7. 三家的实现依据

对照[顶层会话功能矩阵](../References/SessionManager功能矩阵_GrokBuild_Codex_ClaudeCode.md)，本次采用以下设计。

| 参考 | 源码中的做法 | Aelita 的选择 |
| --- | --- | --- |
| Grok Build，矩阵 02、07、08、11、16 | 注册表区分驻留、加载与卸载，核对晚到的操作是否属于当前实例 | 同 ID 共用一次恢复，旧实例退出前保留路径和 ID，晚到的退出信号核对通道 |
| Codex，矩阵 03、05、09、10 | 以线程 ID 查在线句柄，运行实例与存储记录分离，拿到句柄后直接提交 | 在线表只发布输入端，独占句柄由管理器保留，离线记录负责提供启动起点 |
| Claude Code，矩阵 03、05、08、14 | 逻辑会话 ID、进程身份和终端接入分开，断开连接可以保留运行实例 | 在同一进程内区分逻辑 ID、当前邮箱和宿主接入，客户端断开不触发隐式关闭 |

### Codex 是否也按 ID 唤醒并投递

**Codex 有按 ID 提交的通用路径，也有按需恢复目标再提交的专用路径。**

- 普通 `turn/start` 从 [`turn_start_inner`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/turn_processor.rs#L618) 经 [`load_thread`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/turn_processor.rs#L477) 调用 [`get_thread`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager.rs#L2157)。这里仅查在线表。拿到线程后调用 [`start_or_steer_turn`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/turn_processor.rs#L771)，最终经 [`SessionIo::submit_turn_input`](file:///D:/Code/Github/codex/codex-rs/core/src/session/mod.rs#L1295) 发往提交通道并等待回执。
- 与本需求最接近的是 [`send(SendRequest)`](file:///D:/Code/Github/codex/codex-rs/core/src/agent/control/api.rs#L113)。它先解析目标。对已知目标的用户输入和需要触发执行的消息，按分支调用 [`ensure_v2_agent_loaded`](file:///D:/Code/Github/codex/codex-rs/core/src/agent/control/spawn.rs#L247)，保持目标驻留至提交完成。[`send_input`](file:///D:/Code/Github/codex/codex-rs/core/src/agent/control.rs#L142) 再按 ID 取得线程，走 [`start_or_steer_resolved_turn`](file:///D:/Code/Github/codex/codex-rs/core/src/codex_thread.rs#L893)。
- Codex 另有[只排队且不立即触发运行的路径](file:///D:/Code/Github/codex/codex-rs/core/src/agent/control.rs#L284)。本设计中向已卸载目标发送 Prompt 就触发恢复，调用方无需再选择唤醒模式。Aelita 沿用现有 `Queued` 回执，不推断 Codex 的 `Started` 或 `Steered` 状态。

## 8. 验收场景

[管理接口用例](../../modules/aelita-session-manager/tests/control/mod.rs)与[投递用例](../../modules/aelita-session-manager/tests/manager.rs)共用真实 Session、独立窗口文件、宿主事件和录制输入。离线测试使用真实采样器的请求大小限制。涉及模型生成和多轮内容的验证由单独的联网用例承接。

| 场景 | 可观察的结果 |
| --- | --- |
| 两个在线会话 | 只给 B 发送，只有 B 收到相应 Prompt ID。B 的输入通道受背压时，并发发送给 A 仍能得到回执 |
| 卸载后继续对话 | B 完成首轮并卸载。用卸载前取得的路由器给同一 ID 发下一条，观察一次 `SessionResumed`，原历史和累计计数保留，新输入推动运行，无需另发 `Continue` |
| 自动卸载与再唤醒 | [淘汰事件等待交付时投递](../../modules/aelita-session-manager/tests/control/mod.rs#L22)，确认未调用结束 Hook，旧实例退出后接续轮次与用量，原输入和新输入各写入一次，新实例空闲后再次卸载 |
| 同时唤醒 | 同 ID 的多个 Prompt 与显式 `resume` 交错，只产生一次恢复。按管理器接收顺序交给同一邮箱，每条独立回执。不同 ID 互不等待 |
| 路由身份 | 同 ID 或同路径的重复创建不覆盖原实例。旧地址在重开后不能向新实例投递，旧关闭通知不会摘除新路由 |
| 恢复失败 | 使用真实缺失或损坏的窗口文件。等候者收到原始错误和未投输入，未创建空会话。恢复文件后再次发信可重新启动 |
| 回执与实际执行 | 空输入由 Session 拒绝。重复 Prompt ID 可能先收到 `Queued` 再看到队列拒绝。回执丢失时不重复提交 |
| 关闭边界 | 卸载期间收到的输入等待旧实例退出后再启动。撤销登记后发送明确失败。全局关闭与恢复交错时，无迟到的地址重新上线 |
| 双向投递 | A 向已卸载的 B 投递，B 处理后由已知回信目标的服务向 A 反向投递。双方事件流可区分两条 Prompt 及各自受理、执行结果 |
| 单条查询与订阅 | 休眠和启动中查询不会触发或等待装配。慢订阅者能发现丢失并刷新，正常订阅者保持顺序 |
| 故障与恢复 | 新建失败撤销占位，装配失败保留登记，观测端关闭导致的异常退出可从通知和关停报告取到同一错误 |
| 顶层分支 | 路径冲突不唤醒源。写入后检查文件、来源与计数。复制失败释放两项占位，复制期间关闭或取消等待也能确定最终文件与登记状态 |
| 限时关停 | 同时观察正常退出、异常退出、仍在装配和等待结束 Hook。到期后能等齐全部结果，丢弃进度对象时仍会回收迟到的实例 |
