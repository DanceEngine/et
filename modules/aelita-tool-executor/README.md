# aelita-tool-executor

零锁流式主动派发工具执行器、结果截断落盘、三桶聚合预算治理与 1:1 配对修复运行时。

## 内部依赖

- `aelita-events`
- `aelita-protocol-serialization`
- `aelita-tool-search`
- `aelita-tools`
- `aelita-types`

## 职责与模块

- **流式并发执行器与运行时实现（`executor` / `runtime`）**：提供 `DefaultToolRuntime` 与 `DefaultTurnToolExecutor`，在模型流式输出工具调用期间按并发安全属性与屏障顺序主动派发执行，支持最大并发度、单工具超时、取消宽限期与有序/完成序输出（`OutputOrder`）。
- **截断、落盘与聚合预算（`truncation`）**：`apply_single_result_limit` 在预算内走 `O(1)` 零拷贝直通，超限时优先经 `OutputSpillStore` 落盘生成 2,000 字符预览，否则执行对称 50%/50% UTF-8 字符边界安全头尾截断；`apply_turn_aggregate_budget` 按 `ContentReplacementState` 三桶算法（`mustReapply` / `frozen` / `fresh`）执行单 Turn 200K 聚合文本预算治理，保持跨轮重放前缀稳定。
- **1:1 配对修复（`pairing`）**：`ensure_tool_result_pairing` 双向校验会话历史中的 `ToolUse` ↔ `ToolResultItem` 1:1 关系，剔除孤儿与重复结果，并基于确定性 UUIDv5（`deterministic_synthetic_id`）为缺失结果的调用就近补齐合成错误结果。
