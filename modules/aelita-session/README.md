# aelita-session

每次 `Session::new(id, config, runtime).await` 或 `Session::resume(options, config, runtime).await` 启动一个常驻 Actor，成功返回 `(MailAddr, ActorHandle)`。`config.context_path` 只保存活跃 `Context`。恢复时用 `ResumeOptions::new(id)` 指定身份，宿主可再提供来源、轮次起点、累计用量和已确认的回答边界。缺省在线计数从零起算。加载后等待邮件。

## 投递和回信

`MailAddr` 将输入和控制分开。只需投递提示的调用方拿到 `addr.input.clone()` 即可。生命周期句柄由创建方独占。

| 入口 | 处理方式 |
| --- | --- |
| `addr.input.send(SessionMail { record, reply })` | 接受 AgentLoop 的 `QueueRecord`。支持新增、替换、删除、暂挂、解除暂挂和调整优先级。 |
| `addr.control.send(SessionCommand::Status(reply))` | 查询会话 ID、忙闲、当前模式、权限模式与在线尾部标识 `tail`。 |
| `SessionCommand::Fork(request, reply)` | 通过控制邮箱创建独立的上下文文件，成功后回信绝对路径。 |
| `Rewind(request, reply)` | 空闲且没有待办时回退，回信包含移除数、新尾部和可重发的人工输入。 |
| `Mode(request, reply)` | 指定目标模式，查询业务状态、提交参数、暂停、恢复或取消自动任务。 |
| `Interrupt`、`Continue` | 中断只取消本次运行。恢复未回答的历史后，调用方可以显式继续。 |
| `SwitchMode`、`SetPermissionMode` | 空闲时经 Hook 或权限策略裁决。忙时保留回信地址，等运行归还后再应用。 |
| `Configure`、`ForceCompact` | 通过 AgentLoop 的轮间命令应用整份配置或执行手动压缩。配置随下一次运行提交。 |
| `ActorHandle::set_idle_timeout` | 由实例所有者设置或取消空闲自动卸载。 |
| `ActorHandle::close`、`join` | 前者请求协作关闭并等待退出，后者只等待。丢弃句柄也会请求关闭。 |

发送方随信附上 `oneshot` 回信地址。`send` 成功表示邮件进入通道，`Receipt::Queued` 表示 Actor 已受理。队列操作的结果见 `PromptQueueChanged` 或 `PromptRejected`。模式和权限变更直接回信 `Receipt::Applied` 或相应错误。

中断前未领取的工作会暂停，收到 `Continue` 或受理新任务后再运行。暂停时若输入队列已满，发件人会收到 `MailError::Full`，可先通过控制地址请求继续。

```rust
use aelita_agent_loop::{FollowUpMode, QueueRecord, QueuedPrompt};
use aelita_session::{MailAddr, Receipt, SessionMail};
use aelita_types::prompt::Prompt;
use tokio::sync::oneshot;

async fn submit(addr: &MailAddr, prompt: Prompt) -> Result<Receipt, Box<dyn std::error::Error>> {
    let (reply, receipt) = oneshot::channel();
    let record = QueueRecord::Push(QueuedPrompt {
        prompt,
        follow_up: FollowUpMode::Single,
    });
    addr.input.send(SessionMail { record, reply }).await?;
    Ok(receipt.await??)
}
```

## 空闲自动卸载

新实例默认常驻。宿主在最后一位使用者离开后设置空闲时长，重新接入时传 `None`。使用[管理器](../aelita-session-manager/README.md)时直接按 ID 设置策略。单独持有实例的宿主可这样操作。

```rust
handle.set_idle_timeout(Some(std::time::Duration::from_secs(60)));
// 持有句柄期间可用 handle.set_idle_timeout(None) 取消尚未开始的卸载。
let exit = handle.join().await?;
```

允许卸载和工作结束两个条件都满足后开始计时。状态查询和重复设置相同时长保留原截止时间。运行、等待准入或审批、挂起输入、待生效配置、压缩、分支和自动续跑都会保留实例。模式扩展通过 `can_unload()` 明确允许回收，默认保留。Goal 有目标进度时保留，清除进度后可以卸载。

到期时 Actor 复查待办，同时取得两条邮箱的全部容量再关停。尚未投递的预约也能阻止卸载。空闲回收只发布 `SessionEvicted(IdleTimeout)`，不触发 `on_session_end` 或 `SessionClosed`。实例的 `SessionExit.reason` 沿用 `HostShutdown`，宿主以观测事件区分空闲回收与会话关闭。

自动卸载时，`SessionExit.idle` 带回原输入队列和已确认的回答边界。管理器会自动交接。独立宿主为同一会话填好轮次、用量和运行配置后，先执行 `let launch = Session::prepare_resume(options, config, runtime).await?`，成功后再调用 `launch.start(exit.idle)`。准备失败时仍可用原状态重试。

这些记录只在进程内保留。唤醒时沿用原队列拒绝已领取的输入 ID，回答边界按当前窗口重新校验。已写入窗口的未答历史可以通过 `Continue` 继续。

## 创建分支

`target` 是目标文件的 `AbsolutePathBuf`。空闲时从内存复制工作窗口，忙碌时取最近一次已提交的文件，当前运行尚未保存的内容留在原会话。目标父目录按需创建，已有文件不会被覆盖。

```rust
let (reply, result) = tokio::sync::oneshot::channel();
let request = ForkRequest::new(target, ForkRange::Full);
let mut options = ResumeOptions::new(request.child_id);
options.origin = SessionOrigin::Forked(parent_id);
addr.control.send(SessionCommand::Fork(request, reply)).await?;
branch_config.context_path = result.await??;
let (child_addr, child_handle) =
    Session::resume(options, branch_config, branch_runtime).await?;
```

| `ForkRange` | 保留的条目 |
| --- | --- |
| `Full` | 全部窗口，包括未完成的尾部。 |
| `BeforePrompt(id)` | 从头到该组第一条人工输入之前。 |
| `ThroughPrompt(id)` | 从头到该组最后一条人工输入对应的整份回答结束。 |
| `LastTurns(n)` | 主系统前缀和最近 `n` 组完整问答，`n` 为 `NonZeroUsize`。 |

同一回答中的追加输入、工具和续写属于一组。拆分合并输入会返回 `SharedAnswer(first, last)`。在线边界由 `LoopContinued(FollowUp)` 和带有最终回答的自然结束确认。冷恢复时宿主可通过 `ResumeOptions.answers` 提供 `AnswerBoundary`。无法从当前窗口确认回答末端时返回 `BoundaryUnavailable`，仍可以复制完整窗口。

`SessionForked` 和 `SessionForkFailed` 使用请求的 `child_id`。宿主负责关联父子身份、目标路径与回执。分支只复制所选窗口。

## 回退、重答与编辑

1. 通过 `Status` 获取当前 `tail`，用它构造 `RewindRequest { expected: tail, point }`。切点为 `RewindPoint::BeforePrompt(id)` 或 `ThroughPrompt(id)`。
2. 发送 `SessionCommand::Rewind` 并等待提交成功。正在运行、有挂起输入或其他待办、尾部已改变时分别返回 `Busy`、`PendingWork`、`HistoryChanged`。标识只在当前 Actor 生存期内有效。
3. `BeforePrompt` 回执的 `prompts` 只含该组的人工输入。重答时更新每条的 `id` 和 `created_at`，编辑时再更新内容。按顺序从 `addr.input` 重新投递，沿用普通准入、工具和权限检查。回退已提交的前缀与重发是否成功相互独立。

## 模式扩展

基础模式的 `SessionMode.extension` 为 `None`。宿主在启动时提供扩展，或通过 `SwitchMode` 经 Hook 更换实例。`ModeRequest` 带目标模式名和 `ModeAction`。

- `Query` 随时读取最近生效的状态。`Apply(payload)` 只变更业务参数。`Start(payload)` 还会在变更成功后解除暂停，允许扩展通过 `on_idle` 建议第一条输入。
- `Pause` 保留进度，`Cancel` 清除任务。两者都阻止自动追问。停止正在运行的请求使用 `Interrupt`。
- `Resume` 先由扩展校验，成功后解除暂停。实现了 `on_idle` 的扩展可以建议一条输入，其余扩展等待新任务。冷恢复和实际回退后均暂停调度。
- `on_result` 按实际准入 ID 和运行结果更新进度。自然回答结束且没有外部待办时，`next_prompt` 可建议一条新输入。用户授权的输入保持用户来源，自主生成的提示用 `Prompt::system_injection`。提议、排队和实际完成分别处理。

## 自带 Goal 扩展

[Goal](src/goal/mod.rs) 由当前工作模型使用[三个工具](src/goal/tool.rs)管理目标。扩展负责计量和空闲续跑，不另发模型请求评审结果。

| 工具 | 行为 |
| --- | --- |
| `get_goal({})` | 查询目标、状态、已用 token、预算、剩余额度和耗时。未创建时 `goal` 为 `null`。 |
| `create_goal({objective, token_budget?})` | 仅在用户或系统明确要求时创建。正文去除首尾空白后为 1 到 4000 个字符。只有没有目标或已有目标完成时才可新建。 |
| `update_goal({status})` | 主模型只能报告 `complete`、`blocked`、`paused`。恢复、额度限制和预算调整由宿主或运行时控制。 |

### 装配与控制

1. 把 `goal::tools(&mut analyzers)?` 返回的三个隐藏绑定与宿主工具一起交给 `ToolSet::build`。执行器和权限会话分别使用这份工具集与分析器。宿主的 `RunConfig.tools` 只列常规工具。
2. 将 `Goal::new(library.registry(), progress)?` 放进 `SessionMode.extension`。新建和分支使用 `None`。宿主恢复同一目标时可传回自己保存的 `GoalProgress`。
3. 通过 `addr.control` 发送 `SessionCommand::Mode`。操作使用 `Goal::set(objective, token_budget)`。它会申请空闲启动，无需再投递原文。外部输入优先，自动输入仍走正常队列、Hook 和权限检查。
4. 通过 `ModeAction::Query` 读取最近一次已归还的状态。将非空的 `ModeStatus.detail` 解码为 `GoalProgress`。调度暂停原因见 `ModeStatus.reason`。正在运行时的查询读到本次运行开始前的进度。
5. 修改正文保留目标 ID、已用 token 和耗时。只调整预算用 `Goal::budget(id, token_budget)`，`None` 取消上限。活动任务按新预算继续，暂停的任务保持暂停。到限后需要先调高或解除上限，再发 `ModeAction::Resume`。要从零开始新目标，先 `Cancel` 清除旧目标，再 `set`。

### 续跑与停止

- 工作模型根据当前证据逐项核验目标。只有全部达成才报告完成。仅在用户明确要求时报告暂停。遇到同一外部障碍连续至少三个目标回合且已无法推进时报告阻塞。首次和自动续跑都计入，恢复后重新计算。是否属于同一障碍由工作模型判断。
- 一次目标回合可以有多次模型采样和工具续写。正常文字回复、非空推理摘要和工具活动都属于有效活动。连续三次空自动回复，或三个回合实际执行 `exec` 失败且期间没有成功工具时，扩展停止并标记阻塞。最终模型失败进入阻塞，服务额度不足进入 `usageLimited`。
- 预算按未命中缓存的输入加输出计算。模型报告的本轮用量在工具结果提交前结算。通过宿主后置门禁的操作按调用顺序生效，后续总结不计入已结束目标。软预算允许单次请求越线。工具后已有下一次采样时，会加入一次收尾提示。越线时仍可确认完成，暂停或阻塞报告保留 `budgetLimited`。
- `Pause` 保留目标，`Cancel` 和实际回退清除进度。冷恢复等待宿主指令。分支只复制窗口，不从旧对话里的目标提示或工具结果重建目标。

[公开入口测试](tests/cases/goal.rs) 包含离线邮箱测试和使用真实模型的 `live_goal_` 用例。

## 上下文与事件

`context_path` 直接使用 `Context` 的 JSON 格式，空窗口为 `{"conversations":[]}`。每次成功轮末和压缩后先原子写入，再执行宿主对应 Hook。取消、失败或 Hook 追加内容后，归还时补写实际变化。轮末保存失败时保留上一份成功文件，生命周期句柄返回存储错误。

宿主持续消费 `SessionRuntime.events`，独立记录事件、费用、轮次和分支来源。收到 `AgentLoopFinished` 时当前窗口已提交。关闭时事件通道满且无法交付剩余事件，句柄返回 `SessionError::DeliveryBlocked`。

旧版包含运行状态的文件需要先提取其中的 `Context`，身份与计数通过 `ResumeOptions` 提供。Session 不自动迁移旧文件。

[详细设计](../../Doc/Design/aelita-session设计_2026-12-13.md) · [调度和退出顺序](session_loop.md) · [公开入口测试](tests/session_lifecycle_tests.rs) · [真实模型测试](tests/cases/live.rs)
