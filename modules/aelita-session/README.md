# aelita-session

L2 单所有权无锁 `Session` Actor 邮箱、控制通道与会话核心控制循环。

## 内部依赖

- `aelita-agent-loop`
- `aelita-compaction`
- `aelita-events`
- `aelita-hooks`
- `aelita-permission`
- `aelita-sampler`
- `aelita-tools`
- `aelita-types`

## 职责与模块

- **Actor 邮箱通信（`mail`）**：定义 `MailAddr` / `MailBox` 与会话邮箱 `SessionMailAddr` / `SessionMailBox`，承接外部投递的 `SessionMail` 并返回 `MailReceipt` / `MailReply`。
- **控制面通道（`control`）**：定义 `ControlAddr` / `ControlBox` 与 `SessionCommand`、`ControlDisposition`、`ControlReply`，支持运行中会话的控制指令派发与延迟设置生效（`DeferredControl` / `DeferredSetting`）。
- **会话主循环与运行态治理（`session_loop`）**：`run_session_loop` 单所有权持有 `SessionLoopState`、`ActiveRun`、`UsageTracker`（含溢出保护 `UsageOverflowError`）、`SessionPermission` 与 `ReconstructionProvider`，驱动 L1 `aelita-agent-loop` 运行并统一记录观测事件（`ObservationRecord`）与退出原因（`SessionExitReason` / `SessionLoopExit`）。
