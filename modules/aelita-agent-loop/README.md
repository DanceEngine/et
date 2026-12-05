# aelita-agent-loop

L1 无持久状态、单所有权零锁 ReAct 执行循环内核。

## 内部依赖

- `aelita-compaction`
- `aelita-events`
- `aelita-hooks`
- `aelita-permission`
- `aelita-protocol-serialization`
- `aelita-sampler`
- `aelita-token-estimation`
- `aelita-tools`
- `aelita-types`

## 职责与模块

- **核心执行循环（`runner` / `deps` / `state` / `config` / `error`）**：`run_agent_loop` 串联模型采样、流式增量转发、工具准入（Hook + Permission 裁决）与并发执行、上下文压缩预检与溢出重试、`max_tokens` / `pause_turn` 续跑及终止结果汇总（`LoopEnd`、`LoopState`、`TurnState`、`TurnUsage`）。
- **语义错误分类与恢复（`classifier`）**：统一分类空响应、畸形工具参数、传输与模型错误（`ClassifiedModelError`、`RecoveryHint`），计算退避等待与 `Retry-After` 上限，提取被拒图片 URL 供定向剥离恢复。
- **运行期控制面（`control`）**：提供 `LoopControlSender` / `LoopControlReceiver` 与 `LoopControlCommand`、`InferencePatch`，支持会话级动态配置覆盖与中断控制。
- **Prompt 队列与归约（`prompt_queue`）**：提供无界多写单读通道（`PromptQueueSender` / `PromptQueueReceiver`）与读端缓冲 `PromptPendingQueue`；按确定性归约规则处理 `Push` / `Replace` / `Remove` / `Hold` / `Unhold`，支持分级领取 `Steering`、`FollowUp`（`Single` / `Merge`）及按 `PromptId` 抢占领取。
