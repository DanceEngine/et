# AgentLoop 与关联模块不变量与契约规范

- **生效日期**：2026-12-06
- **适用范围**：`aelita-types`、`aelita-tools`、`aelita-permission`、`aelita-tool-executor`、`aelita-hooks`、`aelita-sampler`、`aelita-compaction`、`aelita-agent-loop`
- **强绑定回归测试集**：[bugfix_property_tests.rs](../modules/aelita-agent-loop/tests/bugfix_property_tests.rs)（26 项离线确定性属性与契约测试，零锁、零网络依赖）

---

## 一、不变量与契约的文档化治理规范

防止契约腐化或被后续修改静默破坏，所有核心不变量与接口契约按以下四项规则沉淀与维护：

1. **四元绑定（缺一不可）**：每条不变量必须同时登记 **编号 + 形式化谓词（前置/后置/不变式）+ 源码符号锚点 + 对应自动化测试函数**；无测试锚点的文字约束视为无效文档。
2. **分层落位（不污染总纲）**：
   - 跨 crate 协作不变量与状态机契约集中登记于本规范文档；
   - 单模块 API 前置/后置边界紧邻对应 `trait` / 结构体 / 入口函数的 Rust doc comment（1–3 行事实性陈述，不含历史背景与辩解）；
   - 不将具体实现细节与逐条 bug 清单写入 `AGENTS.md`。
3. **反例留痕**：凡通过形式化审校或故障复现构造出的反例，直接登记到对应不变量条目下，并将该反例输入固化为确定性回归用例（禁止仅靠随机抽样或宽松阈值覆盖）。
4. **变更门禁**：修改任意锚点函数前，必须核对所涉 `INV-*` 谓词；若业务语义变化需放宽不变量，必须同步修订本规范与绑定测试，禁止静默削弱断言。

---

## 二、权限与流式工具准入不变量（`INV-01`–`INV-04`）

| 编号 | 类型 | 形式化不变量 / 契约谓词 | 源码锚点 | 绑定测试 |
| :--- | :--- | :--- | :--- | :--- |
| **INV-01** | 显式安全不变量 | `decision ∈ {HumanOnly, RequiresManualReview} ⇒ hook_allow_forbidden == true`；权限决策为上述两态时，任何 `PermissionRequestHook` 返回的 `Allow` 均不得绕过人工审批或自动审查链。 | [engine.rs](../modules/aelita-permission/src/engine.rs)、[tool_admission.rs](../modules/aelita-agent-loop/src/runner/tool_admission.rs) | `prop_bug01_bug02_human_only_and_manual_review_forbid_hook_allow` |
| **INV-02** | 隐式并发屏障不变量 | 对同一 Turn 内任意待派发并发安全槽位 `j` 与前序未决独占槽位 `i < j`（`PendingApproval \| DeferredCandidate \| ReadyToDispatch`）：设路径归一化分量为 `C(p) = split('/', '\\').filter(c != "" && c != ".")`：<br>1. `(Some(a), Some(b))`：若 `C(a)` 或 `C(b)` 含 `".."` 或两者存在忽略 ASCII 大小写的前缀匹配，则 `j` **必阻塞**；否则允许预执行；<br>2. `(None, Some(_))`（前序为 `bash`/`apply_patch` 等无显式路径的独占工具，当前为有路径读工具）：`j` **必阻塞**；<br>3. `(None, None)` 或 `(Some(_), None)`：允许无路径并发安全工具预执行（满足 `t05` 并发预执行契约）。 | [tool_admission.rs](../modules/aelita-agent-loop/src/runner/tool_admission.rs) (`pump_dispatches`, `paths_overlap`) | `prop_bug04_streaming_write_barrier_path_overlap_vs_unrelated_read`、`prop_inv02_barrier_normalizes_slashes_dotdot_and_blocks_pathless_exclusive` |
| **INV-03** | 活性不变量 | 有界 `permission_tx` 满载时，审批投递必须与 `turn_token`、`ask_token`、`control_rx` 共同 `select!`；任意取消或 `Interrupt`/`Preempt` 到来时，投递在有界步内中止，绝不永久阻塞。 | [tool_admission.rs](../modules/aelita-agent-loop/src/runner/tool_admission.rs) (`send_permission_request`) | `prop_bug03_bounded_permission_tx_never_deadlocks_on_cancel_or_interrupt` |
| **INV-04** | 协议完整性不变量 | 1. 仅当调用工具名为已注册的 `MetaInvoke`（`use_tool`）时才允许解包内部目标调用，未注册同名工具不得触发解包；<br>2. 单次模型响应内重复 `ToolCallId` 在提交上下文前去重，保证上下文内 `ToolUse` 与 `ToolResult` 严格按顺序 1:1 配对；<br>3. 流式阶段若已派发 `k > 0` 个工具后后续工具参数畸形，恢复提示必须如实报告 `k` 个已派发调用，不得谎报“无工具执行”。 | [executor.rs](../modules/aelita-tool-executor/src/executor.rs)、[run_turn.rs](../modules/aelita-agent-loop/src/runner/run_turn.rs) (`deduplicate_response_tool_call_ids`) | `prop_bug35_1_and_sa03_shared_obs_dedup_and_unregistered_use_tool`、`prop_sa01_sa02_duplicate_tool_ids_and_truthful_partial_dispatch_notice` |

> **已拦截反例（`INV-02`）**：
> - **反例 #1A**：早期字符串前缀比对将 `dir//target.txt`、`dir/./target.txt`、`dir/sub/../target.txt`、`./.\dir/target.txt` 误判为与 `dir/target.txt` 不重叠，导致读工具绕过写屏障提前读取旧文件。已改为零分配路径分量迭代器 + `".."` 保守阻断。
> - **反例 #1B**：早期 `(None, _) => false` 使无路径独占工具 `bash`（如 `echo NEW > dir/target.txt`）无法阻塞后续 `read_file("dir/target.txt")`；若盲目改为 `_ => true` 又会破坏无路径并发工具预执行契约（`t05`）。已精确收敛为 `(None, Some(_)) => true`。

---

## 三、可观测性背压与执行隔离不变量（`INV-05`–`INV-07`）

| 编号 | 类型 | 形式化不变量 / 契约谓词 | 源码锚点 | 绑定测试 |
| :--- | :--- | :--- | :--- | :--- |
| **INV-05** | 观测一致性不变量 | 当且仅当 `permission.emits_observation_to(loop_obs_tx)` 为真（同一底层 mpsc 通道）时，Loop 跳过重复发 `ToolPermissionRequested`/`ToolPermissionDecided`；使用独立通道或 `None` 时由 Loop 完整补发，确保观测流恒为恰好 1 次请求 + 1 次决策。 | [engine.rs](../modules/aelita-permission/src/engine.rs) (`emits_observation_to`)、[tool_admission.rs](../modules/aelita-agent-loop/src/runner/tool_admission.rs) | `prop_bug35_1_and_sa03_shared_obs_dedup_and_unregistered_use_tool`、`prop_inv05_inv07_separate_obs_and_progress_shedding` |
| **INV-06** | 故障隔离不变量 | 工具在 `prepare`（同步）、inline 执行（单任务 `catch_unwind`）或 spawned 执行（`JoinSet`）任一阶段发生 Panic，均被隔离为 `is_error = true` 的事实性 `ToolResultItem`，绝不击穿执行器或破坏同批其他工具与 `ToolUse`/`ToolResult` 1:1 配对。 | [executor.rs](../modules/aelita-tool-executor/src/executor.rs) (`safe_prepare_tool`, `poll_active_tasks`) | `prop_bug05_inline_and_spawned_tool_panic_isolated` |
| **INV-07** | 有界通道背压不变量 | 1. 对有界观测通道容量 `C > 1`，瞬态事件（`ModelStreamDelta`、`ModelRawFrame`、`ToolCallProgress`）在剩余容量 `tx.capacity() <= C / 2` 时主动丢弃，恒为持久事件保留至少 `floor(C / 2)` 槽位；<br>2. 持久事件（`ToolCallStarted`/`ToolCallCompleted` 等）在 `try_send` 满载时转为异步排队冲刷，绝不静默丢失；接收端关闭或 `discard_token` 取消时立即释放等待，不死锁。 | [observation.rs](../modules/aelita-agent-loop/src/runner/observation.rs)、[context.rs](../modules/aelita-tools/src/context.rs) (`ToolProgressSink::emit`)、[executor.rs](../modules/aelita-tool-executor/src/executor.rs) (`poll_flush_events`, `emit_persistable_async`) | `prop_bug15_sa08_bounded_observation_preserves_persistable_under_transient_flood`、`prop_inv05_inv07_separate_obs_and_progress_shedding` |

---

## 四、上下文压缩、预算与正向 ROI 不变量（`INV-08`–`INV-13`）

| 编号 | 类型 | 形式化不变量 / 契约谓词 | 源码锚点 | 绑定测试 |
| :--- | :--- | :--- | :--- | :--- |
| **INV-08** | 隐式双锚点公平不变量 | `prepare_fitted_input` 拟合任意超长上下文时，对两个头部锚点（Turn-0 初始人类目标与最近一次 `CompactionItem`）按剩余预算均分上限 `cap = head_rem / left` 且未用份额顺延；只要总拟合预算 `rem >= 2`，无论哪个锚点体积庞大，两者**必同时保留**且互不饿死。 | [ladder.rs](../modules/aelita-compaction/src/v1/ladder.rs) (`plan_budget_fit`) | `prop_bug06_fitted_and_fallback_preserve_prior_compaction_and_initial_goal`、`prop_inv08_inv09_dual_anchor_fairness_and_fallback_edge_bounds` |
| **INV-09** | 显式边界安全不变量 | `build_deterministic_fallback_summary(items, max_bytes)` 对所有 `max_bytes >= 0` 恒满足：<br>1. `out.len() <= max_bytes` 且截断位落在合法 UTF-8 字符边界；<br>2. 四类压缩边界标签（`<summary>`、`<analysis>`、`<summary_request>`、`<tools-used-before-summary>`）均经零宽字符中和；<br>3. `build_fallback_summary_text` 的最小字节下限按 `(cw / 4 * bpt).max(512)` 封顶，禁止在紧窗口（如 `cw = 2048`）强加 20KB 兜底导致压缩负收益膨胀。 | [truncation.rs](../modules/aelita-compaction/src/util/truncation.rs)、[v1/strategy.rs](../modules/aelita-compaction/src/v1/strategy.rs) (`build_fallback_summary_text`) | `prop_inv08_inv09_dual_anchor_fairness_and_fallback_edge_bounds`、`prop_extra02_extra03_chat_reasoning_anchor_and_redundant_compact_guard` |
| **INV-10** | 隐式预算单调不变量 | 压缩摘要采样阶段维护上界 `max_reserve`：一旦上游返回 `400 BadRequest` 且 `*cur_reserve > model_max_out`，必须同时执行 `(*cur_reserve, max_reserve) = (model_max_out, model_max_out)`，保证后续重试与阶段永不再超过 `model_max_out`；当因 `MaxTokens`/输出预算耗尽或无工具阶段产生 `InvalidSummary` 时立即跳出阶段循环转确定性截断，且失败压缩的全部 `Usage` 必须累加计入 `total_usage`。 | [v1/strategy.rs](../modules/aelita-compaction/src/v1/strategy.rs) (`run_local_summary_ladder`, `sample_stage_summary`) | `prop_bug07_bug09_bug10_compaction_ladder_transport_and_rapid_refill_fallback`、`prop_inv10_inv14_compaction_monotonic_reserve_cap_and_404_parity` |
| **INV-11** | 数值稳定不变量 | `TokenTracker::reseed_after_compaction` 计算缩放分母时必须包含锚点后新增估算 `a.estimate_at_anchor + (pre_compaction_total - a.reported_tokens)`，避免仅用历史 `estimate_at_anchor` 作为分母产生数倍虚高膨胀。 | [types.rs](../modules/aelita-compaction/src/types.rs)、[v1/strategy.rs](../modules/aelita-compaction/src/v1/strategy.rs) | `prop_extra01_extra04_reseed_bounded_and_v1_prompt_contract` |
| **INV-12** | 正向 ROI 压缩不变量 | 1. 禁用推理摘要时，摘要输出上限受 `(before_tokens / 4).max(384)` 约束，禁止产出大于输入 1/4 的低收益冗长摘要；<br>2. 后台投机 Prefire 仅当 `pre_tokens * 3 >= status.active_tokens` 时启动，禁止对不足 1/3 的短前缀消耗并发推理并破坏 KV Cache；<br>3. `OpenAiChatCompletions` 下水位锚点与尾部冗余判定均扣除不回放的 `reasoning_tokens`/`Thinking`；<br>4. 单回合最多触发一次自动压缩，且紧窗口下 `TailRetention::RecentTurns` 按 `(eff_win / 4).max(256)` 封顶；<br>5. `WindowLevel::Blocked` 或 `ContextOverflow` 遇到 `RapidRefillThrashing`/非鉴权抑制时通过 `deterministic_truncate`（返回 `Result`，禁 `.ok()` 吞错）降级脱困。 | [v1/strategy.rs](../modules/aelita-compaction/src/v1/strategy.rs)、[strategy.rs](../modules/aelita-compaction/src/strategy.rs)、[run_turn.rs](../modules/aelita-agent-loop/src/runner/run_turn.rs) (`should_skip_redundant_auto_compact`) | `prop_bug07_bug09_bug10_compaction_ladder_transport_and_rapid_refill_fallback`、`prop_extra02_extra03_chat_reasoning_anchor_and_redundant_compact_guard`、`prop_bug22_to_bug25_compaction_dedup_cancel_interrupt_and_ledger` |
| **INV-13** | 提示词预算与作用域不变量 | `build_v1_summary_prompt` 在 `has_tools × has_prior_summary × has_reconstruction × has_omitted_content` 全部 16 种掩码组合下估算 token 恒 `<= V1_SUMMARY_PROMPT_MAX_TOKENS (450)`，且“不调用工具”指令仅限定于当前摘要生成本身（含 `in this summary only`），避免向压缩后正常执行轮次泄露永久禁调工具偏置。 | [v1/prompt.rs](../modules/aelita-compaction/src/v1/prompt.rs) | `prop_extra01_extra04_reseed_bounded_and_v1_prompt_contract` |

> **已拦截反例（`INV-08`、`INV-10`、`INV-12`）**：
> - **反例 #2（`INV-08`）**：Turn-0 用户目标达 50KB 且紧随历史 `CompactionItem` 时，原有顺序消耗导致锚点 0 耗尽全部 `head_rem`，锚点 1（历史摘要）被静默丢弃。已改为按剩余锚点数均分并顺延未用份额。
> - **反例 #3（`INV-10`）**：`400 BadRequest` 仅钳制 `*cur_reserve = model_max_out` 而未钳制 `max_reserve`，后续 `MaxTokens` 重试再次翻倍超限触发二次 `400`；且 `InvalidSummary` 后未跳出阶段循环白跑 `Lossy`。已改为同时钳制 `max_reserve` 并在输出预算耗尽/无工具阶段立即 `break`。
> - **反例 #5（`INV-09`/`INV-12` 实测超时根因）**：`cw = 2048` 紧窗口下 20KB 兜底摘要下限使 Turn 3/4 prompt 反向膨胀至 `4889` tokens；`cw = 24000` 下 `pre_tokens = 2371` 的后台 Prefire 生成 `1310` tokens 仅换来 `11110 -> 10971`（1.2%）净减量。已通过紧窗口兜底封顶 + 正向 ROI 上限 + Prefire 1/3 前缀门禁根治。

---

## 五、错误分类、传输与协议边界不变量（`INV-14`–`INV-16`）

| 编号 | 类型 | 形式化不变量 / 契约谓词 | 源码锚点 | 绑定测试 |
| :--- | :--- | :--- | :--- | :--- |
| **INV-14** | 跨模块分类同构不变量 | 1. HTTP `404` 响应若非 `model_not_found`、正文不含 `"model"` 且匹配路由误配特征（`Cannot POST`/`route not found`/`<html>` 等），`classifier` 与 `V1CompactionStrategy` 均归类为 `BadRequest`，其余 `404` 归类为 `ModelNotFound`；<br>2. `StreamError` 区分鉴权、权限、配额、模型缺失、413 字节溢出与上下文溢出；<br>3. Unary 回退失败文案不谎称 SSE 流错误；<br>4. `extract_rejected_image_urls` 正确提取 JSON 转义引号 `\"https://...\"` 中的 URL；<br>5. `emit_raw_frames = true` 在 OpenAI Chat Completions / OpenAI Responses / Anthropic Messages 三协议均透传原始帧，且自定义 `request_path` 与 `extra_headers` 同步透传到压缩通道。 | [classifier.rs](../modules/aelita-agent-loop/src/classifier.rs)、[v1/strategy.rs](../modules/aelita-compaction/src/v1/strategy.rs)、[task.rs](../modules/aelita-sampler/src/task.rs) | `prop_bug14_sa06_classifier_and_image_url_extraction`、`prop_bug13_emit_raw_frames_across_all_three_protocols`、`prop_bug11_bug35_2_3_retry_attempts_unary_msg_and_turn_start_abort`、`prop_inv10_inv14_compaction_monotonic_reserve_cap_and_404_parity` |
| **INV-15** | 元数据与可见性边界不变量 | 1. `apply_model_metadata` 接受任意外部响应头/体（含 `0`、`u64::MAX`、`max_completion_tokens > context_window`）后，恒维持 `0 < spec.max_output_tokens <= spec.context_window`；<br>2. `extract_last_assistant_text` 过滤 `AssistantPhase::Commentary`，不将旁白阶段误作最终答案；<br>3. `compute_final_output_index` 对 `StopReason::MaxTokens` 截断响应与推理饥饿空正文分别给出正确索引语义。 | [sampling.rs](../modules/aelita-agent-loop/src/runner/sampling.rs) (`apply_model_metadata`)、[state.rs](../modules/aelita-agent-loop/src/state.rs) | `prop_sa04_sa05_sa07_metadata_clamp_images_and_commentary_phase`、`prop_bug08_extra05_reasoning_starvation_server_tool_cut_and_max_tokens_final_index`、`prop_inv15_to_inv18_metadata_edges_nested_images_multi_queue_and_stop_max_turns` |
| **INV-16** | 递归媒体清理不变量 | `Context::strip_images_by_url` / `strip_all_images` 递归覆盖 `User`、`ToolResult`、`Assistant.content`、`Assistant.messages_content`、`MessagesPause`、`ResponsesOutput` 全变体；仅含图片的 `ToolResultItem` 剥离后必注入 `IMAGE_STRIP_PLACEHOLDER`，保持 `content` 非空。 | [context/mod.rs](../modules/aelita-types/src/context/mod.rs) | `prop_sa04_sa05_sa07_metadata_clamp_images_and_commentary_phase`、`prop_inv15_to_inv18_metadata_edges_nested_images_multi_queue_and_stop_max_turns` |

---

## 六、PromptQueue、Hook 与循环生命周期不变量（`INV-17`–`INV-18`）

| 编号 | 类型 | 形式化不变量 / 契约谓词 | 源码锚点 | 绑定测试 |
| :--- | :--- | :--- | :--- | :--- |
| **INV-17** | 队列代数与隔离不变量 | 1. 任意 `Push`/`Replace`/`Hold`/`Unhold`/`Remove`/`Claim` 操作序列后，`PromptPendingQueue.pending` 内 `PromptId` 严格无重复；<br>2. 已消费 `PromptId` 进入 `consumed` 后不可逆，重复重投必被丢弃；<br>3. 队列去重与状态完全隶属实例自身（零 `thread_local` 全局状态），任意数量并发/交错队列实例间零串扰；<br>4. 被拦截的 `Steering` 不触发幽灵回合；`Preempt` 无效目标不中断已空队列；达 `max_turns` 时不提前消费 `FollowUp`。 | [prompt_queue/mod.rs](../modules/aelita-agent-loop/src/prompt_queue/mod.rs)、[agent_loop.rs](../modules/aelita-agent-loop/src/runner/agent_loop.rs) | `prop_bug21_prompt_queue_zero_duplicate_ids_under_random_ops`、`prop_bug27_to_bug34_queue_ghost_turns_preempt_max_turns_and_state_reuse`、`prop_inv15_to_inv18_metadata_edges_nested_images_multi_queue_and_stop_max_turns` |
| **INV-18** | 生命周期闭合与状态卫生不变量 | 1. 每个发出的 `TurnStarted` 必由且仅由一个终态事件（`TurnFinished` / `TurnInterrupted` / `TurnFailed`）闭合；每个 `LoopStarted` 必由 `LoopFinished` 闭合（含致命错误路径）；<br>2. `HookChain` 中单 Hook 失败/Panic 按 `HookFailurePolicy` 隔离，不毒化同链其他 Hook；`max_stop_continuations > 8` 完整生效；<br>3. `after_compact` 清空 `dedup_keys` 以允许重注固定上下文；`Interrupted` 保留 `context_compacted` 与 `total_usage` 账本；<br>4. `LoopState` 跨多次 `run_agent_loop` 复用时 `turn_count`/`next_turn`/`total_usage` 单调连续；<br>5. 已达 `max_turns` 时，若 `before_stop` 返回 `StopHookAction::Continue`，立即返回 `LoopEnd::MaxTurnsReached`，**严禁**将未执行的 `StopHookFeedback` 与 `additional_context` 写入 `io.context`。 | [agent_loop.rs](../modules/aelita-agent-loop/src/runner/agent_loop.rs)、[chain/mod.rs](../modules/aelita-hooks/src/chain/mod.rs)、[chain/lifecycle.rs](../modules/aelita-hooks/src/chain/lifecycle.rs) | `prop_bug16_17_18_19_20_26_35_4_hooks_and_fatal_lifecycle`、`prop_bug22_to_bug25_compaction_dedup_cancel_interrupt_and_ledger`、`prop_bug27_to_bug34_queue_ghost_turns_preempt_max_turns_and_state_reuse`、`prop_inv15_to_inv18_metadata_edges_nested_images_multi_queue_and_stop_max_turns` |

> **已拦截反例（`INV-18`）**：
> - **反例 #4**：在 `at_max_turns == true` 且 `before_stop` 返回 `StopHookAction::Continue` 时，原逻辑先向 `io.context` 注入了 `StopHookFeedback` 与 `additional_context`，随后才在 `'outer` 顶部因 `turn_count >= max_turns` 退出，导致上下文尾部残留永不被消费的孤儿消息。已在 `StopHookAction::Continue` 入口加 `if at_max_turns { return Ok(LoopEnd::MaxTurnsReached); }` 提前返回。

---

## 七、跨模块硬工程约束与静态门禁

1. **零锁并发模型**：受管 8 个 crate 源码修改零引入 `Mutex`、`RwLock`、`parking_lot`、`RefCell`、`thread_local`，全部状态通过单所有权 `&mut`、不可变 `Arc` 与有界异步通道传递。
2. **零崩溃与严格错误处理（`C1`–`C5`）**：热路径零 `.unwrap()` / `.expect()` / `panic!` / `todo!` / `.ok()` 吞错；外部边界可恢复错误显式分流，严重错误立即向上传播；结构体非必要不派生 `Clone`（如 `OwnedCompactionTransport`）；数值下限/比例均常量化。
3. **热路径零分配验证**：`aelita-hooks`、`aelita-permission`、`aelita-tool-executor`、`aelita-compaction`、`aelita-agent-loop` 全部自带 `zero_alloc_hotpath_tests`，与 `clippy -D warnings` 构成提交前必过门禁。
