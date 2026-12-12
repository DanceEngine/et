# aelita-compaction

负责会话窗口评估、请求投影、原生压缩、文本摘要和压缩后的上下文重建。调用方持有 `Context` 与对应的 `CompactionState`，并负责事件发布、持久化和主推理重试。

## 图片处理

模型不支持视觉、内联图片接近字节上限时，调用 `CompactionStrategy::project_for_request`。它返回本次发包使用的 `ProjectedContext`，保留原始会话。正常路径直接借用历史。字节预算只驱逐旧的内联图片，非视觉模型则去掉全部图片。

主推理已经拒图或请求体超限，且调用方决定修改会话并重试时，使用根模块的 `strip_images_for_retry`。

```rust
use aelita_compaction::{ImageRemoval, strip_images_for_retry};

let removed = strip_images_for_retry(context, state, ImageRemoval::Rejected(message));
```

- `ImageRemoval::Rejected(message)` 根据错误正文里的 URL 定向删除，找不到匹配图片时全量删除。
- `ImageRemoval::PayloadTooLarge` 用于明确的请求体字节溢出，直接全量删除。普通 token 超窗和限流不触发去图。
- 返回值复用 `aelita_types::context::StripImagesOutcome`。用 `count` 判断是否确实删除了图片，`urls` 存放去重后的地址。只有实际删除才更新会话版本、清除用量锚点和估算缓存。采样游标与抑制状态保持不变。
- 压缩采样复用同一套去图逻辑，仅处理本次摘要请求的副本。它不会改写主会话或单独发布事件。

## 策略与调用约定

通过 `V1CompactionStrategy::new(config, sampler)?` 创建策略。构造时检查阈值、重试预算、图片迟滞区间和保尾策略。对外入口定义在 [CompactionStrategy](src/strategy.rs)。

| 调用 | 使用方式 |
| --- | --- |
| `evaluate` | 计算总用量、有效窗口和五级水位。模型返回后通过 `on_model_response_ok` 校准用量，通过 `tracker.mark_sampled` 标记主推理已消费的历史。 |
| `compact` | 传入借用系统提示、工具目录和传输配置的 `CompactionRequest`。根据 `CompactionTrigger` 决定是否执行自动熔断和溢出收敛检查。 |
| `deterministic_truncate` | 在无模型请求的情况下生成截断摘要。不能用明文重建的原生密文历史会返回错误。 |
| `try_start_prefire` | 用 `PrefireRequest` 把后台采样需要的资源移交给任务。V1 的关联类型 `Prefire` 为 `PrefireSlot`，丢弃槽会取消任务。 |
| `try_install_prefire` | 消费槽并核对模型画像、会话版本、前缀指纹和拼接后水位，保留前缀之后的新输入。返回 `None` 时原会话保持不变。 |
| `evaluate_model_switch` | 若返回 `PreCompactPortable(reason)`，切换前先在旧端点生成便携摘要。 |
| `reconstruct_context` | 按 `ReconstructionBudget` 恢复目标、工具状态、计划、文件、技能、任务和待交还结果。关键状态装不下时，策略拒绝提交。 |

`compact` 和 `try_install_prefire` 显式接收 `&mut Usage`，结算已收到的模型用量。成功结果的 `outcome.usage` 表示该次用量，调用方无需再次累加。`replaced_items` 保存替换前的历史。会话回滚后调用 `on_context_rewound`，防止复用过期估算和后台候选。

## 压缩路径

- [Grok Build](../../Doc/References/上下文压缩机制_GrokBuild.md) 的分级降级用于本地摘要。依次尝试原文、按完整工具组拟合、去工具的有损输入和确定性截断。鉴权失败、欠费和取消不会触发内容降级。
- [Codex](../../Doc/References/上下文压缩机制_Codex.md) 的 Responses 原生路径按模型能力选择触发项或独立压缩端点。保留原生回放窗口，后台压缩只覆盖校验通过的前缀，未采样的邮件与插话按原顺序保留。
- [Claude Code](../../Doc/References/上下文压缩机制_ClaudeCode.md) 的摘要与结构化恢复分开执行。Messages 原生签名内容和可读摘要分开保存。显式要求便携摘要、切换模型或指定摘要指令时使用文本摘要。

原生压缩依赖实际端点能力。通过 `CompactionOutcome.kind` 区分 `NativeResponses`、`NativeAnthropic`、`Summary` 和 `Truncation`。模型错误直接使用采样器的 `CanonicalErrorKind`。事件类型转换、模型选择、历史归档和工具执行由调用方处理。

## 验证

在工作区根目录执行以下命令。

```powershell
cargo check --offline -p aelita-compaction --all-targets -j 2
cargo clippy --offline -p aelita-compaction --all-targets --no-deps -j 2 -- -D warnings
cargo test --offline -p aelita-compaction -j 2 -- --test-threads=1
```

离线测试读取 [协议录制](../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json) 和仓内文件。专项测试额外读取 `AELITA_CODEX_ROOT` 下的 `.github/codex-cli-splash.png`。真实模型测试使用环境变量或工作区根目录 `.env` 中的 `AELITA_LIVE_BASE_URL`、`AELITA_LIVE_API_KEY`、`AELITA_LIVE_MODEL`，执行时会产生模型用量。

```powershell
cargo test --offline -p aelita-compaction -j 2 --test compaction_utils_tests -- --ignored --test-threads=1
```
