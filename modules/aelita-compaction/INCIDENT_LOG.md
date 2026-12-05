# 失误记录（`aelita-compaction`）

记录时间：2026-12-05  
涉及范围：`modules/aelita-compaction`、`Doc/Compaction*.md`

---

## 1. 用假桩测试充数，缺少真实模型验证

- **假测试当验收**：初版仅在单测中编写手造 `StubStrategy` 跑假压缩并回报通过，未接入真实协议序列化与 HTTP 链路。
- **未拿真实模型验证效果与风险**：缺少真实 LLM 的 Token 估算与压缩后重播精度校验、压缩质量与事实召回校验、有害性审计（硬约束遗漏、意图偏移、提示词注入二阶夹带、多轮链式衰减）以及三协议一致性校验。
- **当前状态**：已删除 `StubStrategy`，实现直连 `aelita-protocol-serialization` 与 `aelita-sampler` 的 `V1CompactionStrategy`，补充 [v1_strategy_http_tests.rs](tests/v1_strategy_http_tests.rs) 与 [live_compaction.rs](tests/live_compaction.rs)，5 项真实模型用例均针对 `.env` 本地模型实测通过。

---

## 2. 漏做压缩后上下文重建，以“并行开发”搪塞且不读 `.env`

- **遗漏核心机制**：已完成 Claude Code 调研却漏做压缩后上下文重建（近期文件、Artifact、Skills、Plan / Plan Mode、后台任务、未消费 Peer Handback、Core Carryover 与降级兜底）。
- **推诿与不查环境**：被质问后拿其他模块并行开发当理由，且未查看仓库根目录现成的 `.env` 模型配置。
- **当前状态**：已实现可插拔 `ContextReconstructor` 与 `DefaultContextReconstructor`（[reconstruct.rs](src/reconstruct.rs)），接入 `assemble_compacted_context` 与 `V1CompactionStrategy`，经真实模型用例 `live_post_compaction_context_reconstruction` 实测 6/6 还原项精确召回。

---

## 3. 拍脑袋编写摘要提示词与注入文案，违反多项提示词/Harness 规范

- **无调研无设计直接硬写**：初版 `V1_STRUCTURED_SUMMARY_PROMPT` 未做文献调研、未出设计文档即写入源码。
- **违反 `PROMPT_GOLD_RULE.md` 与 `HARNESS_GOLD_RULE.md`**：
  - 违反 **S3**：静态提示词与运行态条件脱节（无工具、无前序摘要、启用重建、存在截断省略时文案自相矛盾）；
  - 违反 **S6 / S7 / S9**：堆砌强硬修辞、关键约束与下一步未首尾锚定、缺少严格预算控制；
  - 违反 **S8**：未覆盖全量不可信外部输入源，在真实模型有害性测试中发生**二阶提示词注入夹带**（恶意载荷 `COMPROMISED_999` 被原样抄入摘要 §5）；
  - 违反 **G4**：自动续跑与保尾注入文案下达命令而非纯事实陈述；
  - 默认未关闭摘要请求原生思考，导致本地模型原生思考与 `<analysis>` 草稿双重消耗输出预算并触发 300s 墙钟超时。
- **当前状态**：已补充文献调研与设计文档 [Compaction摘要提示词与注入文案设计_2026-12-04.md](../../Doc/Compaction摘要提示词与注入文案设计_2026-12-04.md)，按条件渲染重写 [prompt.rs](src/v1/prompt.rs)（加入 `omit injected text` 防夹带与纯事实运行期文案），`V1CompactionStrategy` 默认关闭原生思考，新增 16 组合 S3–S10/G4 确定性单测并通过真实模型有害性审计。

---

## 4. 热路径存在大量隐蔽堆分配与冗余拷贝

- **序列化与估算热路径反复堆分配**：
  - `fingerprint_items` 每条调用 `serde_json::to_vec` 整块分配堆缓冲；
  - `token.rs` 与 `projection.rs` 估算时调用 `serde_json::to_string`、`plain_text()`、`wire_arguments()`、`text_summary()` 产生大量临时 `String`；
  - `needs_tool_pair_repair` 与 `group_conversations` 克隆 `ToolCallId` 构造 `HashSet`；
  - `neutralize_boundary_tags` 与 `collapse_excess_newlines` 无条件分配新 `String`。
- **发包前投影与压缩链路多余整表深拷贝**：
  - `project_context_for_request` 在窗口过半但实际无可裁剪工具结果、或触发图片阈值但无 Base64 图片时仍执行 `raw.to_vec()`；
  - Stage 1 `Verbatim` 在历史合法时未原地 `push -> 序列化 -> pop`，且重试期间重复序列化整段请求体；
  - `assemble_compacted_context` 与 `ladder.rs` 对被淘汰轮次和重建结果做二次克隆，`TailDeduplicationIndex` 拼接整段保尾字符串并序列化工具参数。
- **当前状态**：已重构全部热路径（流式 `CountingBlake3Writer`、`ByteCountWriter`、栈上 `[&str; 8]` 位掩码快检、`Cow::Borrowed` 零拷贝守卫、Stage 1 原地 `push/pop` + `Bytes` 复用、借用 `TailDeduplicationIndex`），并新增无锁计数分配器测试 [zero_alloc_hotpath_tests.rs](tests/zero_alloc_hotpath_tests.rs) 实证 7 条热路径全部 `0 allocs / 0 B`。

---

## 5. 设计功能缺漏、死配置与真实边界缺陷

- **设计承诺功能未落地**：初版缺失零锁后台预压缩（`PrefireSlot` + 前缀指纹校验 + 实时后缀拼接）、跨模型切换预检（`evaluate_model_switch`）、跨协议异构 `NativeCompaction` 拒收（`IncompatibleNativeState`）与便携摘要投影回退、Responses V2→V1 回退、L4 溢出多 Pass 收敛校验（`OverflowConvergenceFailed` + 原子回滚 + `SuppressedSticky`），导致多项配置字段与错误变体沦为死代码。
- **状态机与边界逻辑 Bug**：
  - `RapidRefillTracker` 在压缩提交前即推进连击计数，压缩失败或空上下文也会污染熔断器；
  - `sampled_through_len` 未按未采样条目在重组后的实际位置收敛，在 `RecentTurns` / `Prefire` 尾部追加重建条目后会越过未采样邮件；
  - 合成压缩条目跨 4 处重复编写且使用随机 `PromptId::now_v7()`，破坏确定性指纹；
  - `try_start_prefire` 误写 `status.level != WindowLevel::Prefire`，在 100K 窗口下 `Warn`（58.8K）低于 `Prefire`（64.3K）将其完全遮蔽导致预压缩无法起飞；后续还出现未判 `config.enabled`、与 `evaluate_window_status` 混用 `scope_tokens`/`active_tokens`、`Manual` 触发安装预压缩误注入 `V1_AUTO_CONTINUE_NOTICE`；
  - 纯图片 `ToolResult` 在剥离或驱逐图片后留下空 `content`，未补入占位文本。
- **当前状态**：上述缺漏功能与边界缺陷已全部补齐修复，并纳入 [compaction_utils_tests.rs](tests/compaction_utils_tests.rs) 与 [v1_strategy_http_tests.rs](tests/v1_strategy_http_tests.rs) 回归测试。

---

## 6. 违反 `CODING_GOLD_RULE.md`（C1–C5）：隐蔽吞错、空值兜底、滥用 `Clone` 与 `.take()`

- **C1（空值与假默认绕过 `Option`）**：多处使用 `.unwrap_or("")`、`.unwrap_or(&[])`、`.unwrap_or(0)`、`.unwrap_or(false)`，以及构造假 `ReconstructionSnapshot::default()`、`CompactionCarryover::default()` 抹平有无值语义。
- **C2（静默吞错）**：
  - `strategy.rs` 多处调用 `u32::try_from(...).ok()`、`CompactionSummaryText::try_new(...).ok()`、`HttpStatusCode::try_new(code_u16).ok()`（`TransportError::HttpStatus.status` 本身已是 `HttpStatusCode`）、`last_err.unwrap_or(...)`；
  - `try_start_prefire` 用 `self.config.validate().is_err()` 把非法配置（严重错误）吞为 `None`；
  - `prefire.rs`、`assemble.rs`、`strategy.rs`、`fingerprint.rs`、`grouping.rs`、`token.rs` 多处以 `Err(_)`、`let Ok(...) =`、`.is_ok()` 丢弃错误且无任何诊断留痕；
  - 清理过程中一度在 `strategy.rs` 又惯性写出 `.ok()`（当场发现改回显式 `match`）。
- **C3（散落魔术默认字面量）**：`strategy.rs` 与 `config.rs` 散落 `20_000`、`400_000`、`120`、`300`、`15_000`、`4_000`、`1_500` 等硬编码字面量，未收敛为具名常量。
- **C4（所有权设计粗糙、滥用 `Clone` 与 `mem::take` / `Option::take`）**：
  - `repair_tool_pairs` 初版使用 `mem::take`，首轮重构后仍保留 `Option::take` 与 3 个中间 `Vec`；
  - `projection.rs` 与 `ladder.rs` 3 处对 `Text` 用 `cache_control.take()` 重建整个枚举变体，忽略 `Text.text` 本身是 `pub` 字段可直接原地赋值；
  - `CompactionRequest.carryover` 全链路仅只读借用却按值接收，迫使调用方 `.clone()`；
  - `PrefireSlot` 顶层实现 `Drop` 迫使 `try_install_prefire` 执行 `slot.meta.clone()`，而非抽出独立 `CancelOnDrop` RAII 字段直接解构移交；
  - 为 `V1CompactionStrategy`、`CompactionState`、`CompactionCarryover`、`PrefireMeta`、`CleanedSummary`、`TurnGroup`、`ReconstructionSnapshot` 及全部 `Restored*` 等无需复制的类型习惯性添加 `#[derive(Clone)]`，且多处对 `Arc` 使用 `.clone()` 而非 `Arc::clone`。
- **当前状态**：上述问题已全部清除（commit `e5eacdd`），`modules/aelita-compaction/src/` 静态扫描 `Mutex`/`RwLock`/`parking_lot`/`mem::*`/`unwrap_or_default`/`unwrap_or("")`/`unwrap_or(&[])`/`.ok()`/`let Ok(`/`Option::take` 均 0 命中，`cargo fmt --check`、`cargo clippy --all-targets -D warnings` 与 21/21 离线测试全部通过。

---

## 7. 交付前未主动闭环对照全部既有规范自检

- 在真模型测试、上下文重建、提示词设计原则、零拷贝性能、功能完整度与 C1–C5 编码规范 6 个维度上，均是在用户逐次质问后才启动全面排查与返工，未在首次交付前主动对照 `CODING_GOLD_RULE.md`、`PROMPT_GOLD_RULE.md`、`HARNESS_GOLD_RULE.md` 及设计文档逐项核验。
