# aelita-compaction

版本化上下文压缩策略契约、V1 生产级压缩策略、上下文重建器与跨版本无锁共享工具库。

## 内部依赖

- `aelita-events`
- `aelita-protocol-serialization`
- `aelita-sampler`
- `aelita-token-estimation`
- `aelita-types`

## 职责与模块

- **可插拔策略契约与版本体系（`strategy` / `version` / `types` / `error`）**：定义无锁、`Send + Sync` 的 `CompactionStrategy` trait（`evaluate`、`project_for_request`、`compact`），配合 `CompactionVersion`、`StrategyDescriptor`、`ModelWindowSpec`、`CompactionState`、`TokenTracker` 及五级窗口水位（`Ok < Prefire < Warn < Compact < Blocked`）。
- **压缩后状态重建（`reconstruct`）**：提供 `ContextReconstructor` / `DefaultContextReconstructor` 及 `ReconstructionBudget`、`ReconstructionSnapshot`，在压缩后按预算恢复关键文件（`RestoredFile`）、计划（`RestoredPlan`）、技能（`RestoredSkill`）、任务（`RestoredTask`）与回传上下文（`RestoredHandback`）。
- **跨版本共享工具（`util`）**：覆盖活跃 Token 估算与水位判定（`token`）、原子 `TurnGroup` 分组与工具配对修复/头部合法性兜底（`grouping`）、发包前只读投影防护（视觉降级、内联图片迟滞字节驱逐与工具结果软硬裁剪，`projection`）、无锁 5 态自动压缩抑制机与 Rapid-Refill 熔断器（`guard`）、`blake3` 前缀确定性指纹（`fingerprint`）、摘要清洗与边界 XML 标签中和（`summary`）以及 UTF-8 安全截断与 Max-Min 公平预算降级（`truncation`）。
- **V1 压缩策略实现（`v1`）**：`V1CompactionStrategy` 直连 `aelita-protocol-serialization` 与 `aelita-sampler`，支持 `Summary`、`NativeResponses`、`NativeAnthropic`、`Truncation` 四种执行形态、本地摘要四阶降级输入构造（`Verbatim` → `VerbatimFitted` → `Lossy` → 确定性截断兜底）以及压缩后规范化重组（`assemble_compacted_context`）。
