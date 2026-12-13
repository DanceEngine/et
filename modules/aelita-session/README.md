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

- `Query` 随时读取最近生效的状态。`Apply(payload)` 将业务参数交给扩展校验，首条任务仍由发件人投递。
- `Pause` 保留进度，`Cancel` 清除任务。两者都阻止自动追问。停止正在运行的请求使用 `Interrupt`。
- `Resume` 仅解除自动暂停。冷恢复时装入的扩展初始暂停。成功回退会通知 `on_rewind` 并暂停扩展。
- `on_result` 按实际准入 ID 和运行结果更新进度。自然回答结束且没有外部待办时，`next_prompt` 可建议一条新输入。用户授权的输入保持用户来源，自主生成的提示用 `Prompt::system_injection`。提议、排队和实际完成分别处理。

## 上下文与事件

`context_path` 直接使用 `Context` 的 JSON 格式，空窗口为 `{"conversations":[]}`。每次成功轮末和压缩后先原子写入，再执行宿主对应 Hook。取消、失败或 Hook 追加内容后，归还时补写实际变化。轮末保存失败时保留上一份成功文件，生命周期句柄返回存储错误。

宿主持续消费 `SessionRuntime.events`，独立记录事件、费用、轮次和分支来源。收到 `AgentLoopFinished` 时当前窗口已提交。关闭时事件通道满且无法交付剩余事件，句柄返回 `SessionError::DeliveryBlocked`。

旧版包含运行状态的文件需要先提取其中的 `Context`，身份与计数通过 `ResumeOptions` 提供。Session 不自动迁移旧文件。

[详细设计](../../Doc/Design/aelita-session设计_2026-12-13.md) · [调度和退出顺序](session_loop.md) · [公开入口测试](tests/session_lifecycle_tests.rs) · [真实模型测试](tests/cases/live.rs)
