# aelita-session

每次 `Session::new(id, config, runtime).await` 或 `Session::resume(config, runtime).await` 启动一个常驻 Actor，成功返回 `(MailAddr, ActorHandle)`。恢复时从 `config.context_path` 读取会话 ID 和工作窗口。模型、模式、权限策略和运行资源由宿主在每次启动时提供。

## 投递和回信

`MailAddr` 将输入和控制分开。只需投递提示的调用方拿到 `addr.input.clone()` 即可。生命周期句柄由创建方独占。

| 入口 | 处理方式 |
| --- | --- |
| `addr.input.send(SessionMail { record, reply })` | 接受 AgentLoop 的 `QueueRecord`。支持新增、替换、删除、暂挂、解除暂挂和调整优先级。 |
| `addr.control.send(SessionCommand::Status(reply))` | 查询会话 ID、忙闲、当前模式和权限模式。 |
| `SessionCommand::Fork(target, reply)` | 通过控制邮箱创建独立的上下文文件，成功后回信绝对路径。 |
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
addr.control.send(SessionCommand::Fork(target, reply)).await?;
branch_config.context_path = result.await??;
let (branch_addr, branch_handle) = Session::resume(branch_config, branch_runtime).await?;
```

分支保留上下文、压缩进度和注入去重键，使用新会话 ID，轮次和累计用量从零开始。原会话报告 `SessionForked` 或 `SessionForkFailed`。分支恢复时，`SessionResumed.origin` 为 `SessionOrigin::Forked(原会话 ID)`。分支不包含未领取的输入或宿主保存的事件历史。

## 模式扩展

基础模式的 `SessionMode.extension` 为 `None`。宿主可以传入实现 `ModeExtension` 的对象，或通过 `SwitchMode` 在运行期间更换。正常回答完成且没有排队输入、压缩或待应用的变更时，Actor 调用 `next_prompt`。扩展从 `ModeInput` 读取本次结束事件和工作窗口，返回一条 `QueuedPrompt` 或结束续跑。下一条输入仍走 AgentLoop 的普通队列。扩展自行管理业务进度。

## 上下文与事件

- `context_path` 指向一个 JSON 文件。新建采用排他创建。每次 AgentLoop 归还后，Session 将 ID、实际 `Context`、下一轮序号、累计用量、压缩进度和注入去重键原子写入同一文件。尚未领取的队列、在线配置及扩展对象仅在内存中保留。旧版分开的 `meta.json` 和 `context.json` 不会自动迁移。
- 宿主通过 `SessionRuntime.events` 提供每会话独立的观测通道，负责持续消费和保存事件。收到 `AgentLoopFinished` 时，对应工作窗口已经提交。运行中断和失败也会提交已写入的内容。
- 接收端断开时 Actor 结束并返回错误。显式关闭时若通道已满且无法交付剩余事件，句柄返回 `SessionError::DeliveryBlocked`。

[调度和退出顺序](session_loop.md) · [公开入口与真实模型测试](tests/session_lifecycle_tests.rs)
