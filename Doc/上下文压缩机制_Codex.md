# 上下文压缩机制分析：Codex

- **分析对象**：`D:\Code\Github\codex`（全部压缩与上下文管理实现位于 `codex-rs/`；`codex-cli/` 仅启动包装脚本）
- **分析日期**：2026-12-04
- **核心入口**：`codex-rs/core/src/compact*.rs`、`codex-rs/core/src/session/{turn,context_window,async_compaction,compaction_replacement,rollout_reconstruction,token_budget,world_state,mod}.rs`、`codex-rs/core/src/context_manager/`

---

## 一、核心设计共识与不变量

1. **远端压缩与主推理共享同一 Responses 端点与字节级 Prompt 前缀**
   - 已移除旧版独立 `/responses/compact` 端点，全面转向 **Remote Compaction V2**：复用与正常采样完全一致的端点、`base_instructions`、`tools` 与 `output_schema`（仅对旧模型家族豁免 `output_schema`），仅在请求末尾追加一条不入库、不落盘的 `ResponseItem::CompactionTrigger {}`，服务端流式返回 1 个加密不透明的 `ResponseItem::Compaction { encrypted_content }`，最大化复用前缀 KV Cache。
2. **声明式 `WorldState` 快照 + RFC 7386 Merge-Patch 杜绝重复注入**
   - 所有动态运行时上下文（权限、沙箱、cwd、AGENTS.md、Skills、Plugins、MCP、Collaboration/Persistent Mode、子 Agent 列表、模型目录、延迟工具命名空间等）统一收口为 `WorldStateSnapshot`。
   - 压缩替换历史时原子更新 `world_state_baseline` 与 `reference_context_item`；新窗口全量渲染，后续稳态回合仅注入 diff merge-patch，彻底消除重复注入或状态漂移。
3. **Canonical History Ordering（符合模型训练分布的上下文布局）**
   - 压缩后的普通初始上下文**并非机械塞在开头**，而是通过 `insert_initial_context_before_last_real_user_or_summary` 精确插入到「最后一条真实用户消息 / 非终态 `AgentMessage` / 保留独立工具输出」之前（无则置于最后一条摘要或 `Compaction` 项之前），仅 `Placement::Prefix` 项（如增量工具定义、`BaseInstructionsFragment`）置顶。
4. **工具配对完整性与确定性合成 ID**
   - 每次构建 Prompt 前（`for_prompt_annotated`）运行 `ensure_call_outputs_present` 与 `remove_orphan_outputs`；缺失输出的调用补 `"aborted"`（`ToolSearchCall` 补空 `tools: []`），其 `id` 由固定命名空间与 `"{prefix}:{source_call_id}"` 经 **UUIDv5 确定性生成**，保证重试或恢复时不改变 ID、不破坏 Prompt Cache。
   - 本地压缩遇 `ContextWindowExceeded` 删除最旧项时，同步调用 `remove_corresponding_for` 成对删除关联 call/output。
5. **采样进度与未消费跨 Agent 邮件保序不变量**
   - `SamplingProgress` 维护 `history_sequence` 与 `sampled_through_sequence`；**只有常规推理推进后者，压缩与重放绝不推进**。
   - 尚未被常规推理消费的跨 Agent 邮件（`history_sequence > sampled_through` 且 `<= 10,000` tokens）跨压缩完整保留，且摘要/`Compaction` 检查点必插入在第一条未采样邮件之前，保证模型先读摘要再处理新邮件。
6. **投机后台预压缩的原子校验与无损后缀拼接**
   - 后台异步压缩达到 65% 水位即提前起飞，持有 `sess.state` 锁安装时原子校验 `(history_version, items.len >= prefix.len, auth_owner)`，将压缩期间新增的 live suffix 无损拼在摘要之后；若叠加 suffix 后仍触发阈值，立即追加一次前台完整压缩。
7. **自包含 Rollout 检查点与反向段扫描重建**
   - 每次压缩原子持久化 4 元组（`Compacted` 含完整 `replacement_history` 与 `resume_metadata`、`WorldState(full)`、`TurnContext`、`ThreadSettingsApplied`），支持 Resume / Fork / Rollback 在 Paginated 模式下直接定位最新有效 `CompactedItem` 边界反向重建，并向后兼容无 `replacement_history` 的历史 rollout。

---

## 二、压缩体系、模式路由与触发路径

### 2.1 三套压缩实现与路由优先级

1. **Token-Budget 窗口重置（`compact_token_budget.rs`）**：启用 `Feature::TokenBudget`（显式配置、模型目录 `model_messages.token_budget.enabled = true`，或 `Feature::ContextManagement` + 实验模型 + 符合条件订阅）时命中。**不调用任何摘要模型/服务端接口**，直接执行 `start_new_context_window` 开启新窗口（保留 `PreCompact`/`PostCompact` hooks、`ContextCompaction` 生命周期与显式 pinned client items，依靠外置 Notes/Memory 工具跨窗口延续）。
2. **Remote Compaction V2（`compact_remote_v2*.rs`）**：非 TokenBudget 且 `provider.capabilities().remote_compaction == V2`（OpenAI、Azure Responses、GCP、Amazon Bedrock 默认启用，支持配置覆盖）。复用 Responses 端点发 `CompactionTrigger`，服务端返回单个加密 `ResponseItem::Compaction`，客户端按 64K 预算筛选保留消息重建历史；**唯一支持后台异步预压缩（`AsyncCompaction`）的模式**。
3. **Local Compaction（`compact.rs`）**：非 TokenBudget 且 `remote_compaction == Unsupported` 时命中。追加 `SUMMARIZATION_PROMPT` 调用无工具（`tools: []`）常规生成，提取最后一条 assistant 文本拼接 `SUMMARY_PREFIX` 构造 user-role `CompactionSummary`，客户端按 20K 预算保留用户消息重建历史。

### 2.2 完整触发时机与 Turn 循环交互

```mermaid
flowchart TD
  MAN["手动 Op::Compact (/compact)"] --> ABORT["中止旧 turn -> CompactTask (StandaloneTurn)"]
  ABORT --> WAIT_BG["Remote V2 先尝试 wait_for_pending 复用同版本后台任务"]

  TURN["run_turn 开始 (记录新用户输入前)"] --> PREV{"存在 previous_turn_settings<br/>且 CompHashChanged 或 ModelDownshift?"}
  PREV -- "是" --> OLD_C["先用旧模型执行压缩 (失败满足条件回退新模型重试一次)"]
  PREV -- "否" --> PRE_CHK
  OLD_C --> PRE_CHK

  PRE_CHK{"token_limit_reached<br/>或 async take_ready?"} -- "是" --> PRE_C["PreTurn 自动压缩 (失败先保存用户输入再报错)"]
  PRE_CHK -- "否" --> REC_IN["记录用户输入 + 尝试发起 PreTurn 后台预压缩 (需已有 turn_state)"]
  PRE_C --> REC_IN

  REC_IN --> STEP["采样循环: 常规推理 sampling"]
  STEP -- "ContextWindowExceeded" --> OVF{"会话类型?"}
  OVF -- "普通会话" --> FULL_MARK["set_total_tokens_full(cw) 并报错 (下次 PreTurn 自动触发压缩)"]
  OVF -- "Guardian 审查会话<br/>(非 TokenBudget, 每步限 1 次)" --> G_COMP["触发一次 MidTurn 摘要压缩并重试"]
  G_COMP --> STEP

  STEP -- "采样成功" --> AUDIO["解析工具新增音频时长 + 计算 token_status"]
  AUDIO --> BG_START["async_compaction::maybe_start (>=65% 且未达硬阈值)"]
  BG_START --> FU{"needs_follow_up?"}

  FU -- "是" --> TB_REM["TokenBudget 模式下注入低余量 reminder 或 auto_compact_fallback_prompt"]
  TB_REM --> ROLL{"new_context 请求<br/>或 token_limit_reached<br/>或 async ready?"}
  ROLL -- "是" --> MID_C["MidTurn 自动压缩 -> 跑 SessionStart(Compact) hooks -> 回到采样循环"]
  MID_C --> STEP
  ROLL -- "否" --> STEP

  FU -- "否 (Stop hooks 通过)" --> POST_CHK{"非 TokenBudget 且 post_turn_percent > 0<br/>且无 pending 且达 turn_end 阈值或 async ready?"}
  POST_CHK -- "是" --> POST_C["PostTurn 自动压缩 (非取消失败仅 warn, 保留已完成回答)"]
  POST_CHK -- "否" --> DONE["结束 Turn"]
  POST_C --> DONE
```

- **`ModelDownshift` 精确判定**：切换模型且 `old_context_window > new_context_window` 时，`Total` 作用域下 `active > new_auto_compact_limit || active >= new_cw` 触发，`BodyAfterPrefix` 作用域下 `active >= new_cw` 触发。
- **模型主动工具**：`get_context_remaining` 查询 `base_window_tokens_remaining`；`new_context` 设置标记让下一轮直接滚动开启新窗口。

---

## 三、完整公式、阈值与常量体系

### 3.1 上下文窗口与多级阈值公式

| 名称 | 精确公式 / 默认值 | 源码位置 |
| --- | --- | --- |
| `resolved_context_window` | `model.context_window.or(model.max_context_window)`；用户覆盖 `config.model_context_window` 必钳制为 `<= max_context_window`；未知模型兜底 `272,000` | `protocol/src/openai_models.rs:564`; `models-manager/src/model_info.rs:21-29,128` |
| `effective_context_window_percent` | 默认 **`95`** | `protocol/src/openai_models.rs:408` |
| `full_context_window_limit` | $\lfloor \text{resolved\_context\_window} \times \text{effective\_percent} / 100 \rfloor$（硬顶，独立于 scope） | `session/context_window.rs:87-89` |
| `ModelInfo::auto_compact_token_limit()` | $\text{context\_limit} = \lfloor \text{resolved\_cw} \times 9 / 10 \rfloor$（90%）；若存在配置覆盖 `config_limit`，取 $\min(\text{config\_limit},\ \text{context\_limit})$ | `protocol/src/openai_models.rs:575-586` |
| Scope 计数口径 | `Total`（默认）：`scope_tokens = active_context_tokens`，`scope_limit = model.auto_compact_token_limit()`<br>`BodyAfterPrefix`：`scope_tokens = active.saturating_sub(prefill_input_tokens)`，`scope_limit = config.limit.or(model.auto_compact_token_limit())` | `session/context_window.rs:64-84` |
| `base_window_tokens_remaining` | $\min(\max(0,\ \text{scope\_limit} - \text{scope\_tokens}),\ \max(0,\ \text{full\_limit} - \text{active}))$ | `session/context_window.rs:92-98` |
| `buffered_auto_compact_limit` | `scope_limit + fallback_buffer_tokens`（仅配置了 `token_budget.auto_compact_fallback_prompt` 时有 buffer，否则 `0`） | `session/context_window.rs:101-106` |
| `token_limit_reached` | `(scope_tokens >= buffered_auto_compact_limit) \|\| (active >= full_context_window_limit)` | `session/context_window.rs:109-113` |
| `turn_end_compaction_threshold_reached` | `post_turn_pct > 0 && (token_limit_reached \|\| active * 100 >= full_limit * post_turn_pct)`（默认 `post_turn_pct = 0` 关闭） | `session/context_window.rs:114-120` |
| **后台异步预压缩触发公式** | `active * 100 >= resolved_context_window * async_pct`（注意分母为原始 `resolved_cw`）；默认 `DEFAULT_ASYNC_COMPACTION_THRESHOLD_PERCENT = 65`（范围 `1..=100`） | `core/src/config/mod.rs:254`; `session/async_compaction.rs:73-81` |

### 3.2 Token 统计与多模态/加密项估算公式

| 项目 | 精确公式 / 常量 | 源码位置 |
| --- | --- | --- |
| 字节 ↔ Token 换算 | `APPROX_BYTES_PER_TOKEN = 4`；$\text{approx\_token\_count}(s) = \lceil \text{len}(s) / 4 \rceil = (\text{len} + 3) / 4$ | `utils/string/src/truncate.rs:6,94-107` |
| 活跃上下文总 Token | `last = token_info.last_token_usage.total_tokens`<br>`unreported = Σ estimate_item_token_count(items[last_reported_idx..])`<br>• 若 `last_usage_includes_reasoning == Some(true)`：`last + unreported`<br>• 否则：`last + non_last_reasoning_tokens + unreported`（补充最后指令边界前加密推理项） | `context_manager/history.rs:1255-1314` |
| 服务端上报边界推进 | 成功 sampling：`covered = max(last_model_output_item_count, input_item_count)`；失败/incomplete（`SpendingOnly`）只累计账单不推进边界；压缩后 `recompute_token_usage` 置为 `items.len()` 且 `includes_reasoning = Some(true)` | `context_manager/history.rs:1215-1253`; `session/mod.rs:6119-6234` |
| 加密推理项（`Reasoning.encrypted_content`） | 字节估算 `max(0, len * 3 / 4 - 650)`，再 `ceil(bytes / 4)`（无密文明文推理计 `0`） | `context_manager/history.rs:1436-1442` |
| 加密 Compaction 项（`Compaction`/`ContextCompaction`） | 字节估算 `ceil(len / 3)`，再 `ceil(bytes / 4)` → 等价于 **12 密文字节 / token** | `protocol/src/protocol.rs:3858-3860` |
| 加密工具输出 / `AgentMessage` 密文 | 字节估算 `ceil(len * 9 / 16)`，再 `ceil(bytes / 4)` | `context_manager/history.rs:1444-1446` |
| 图像估算（`InputImage` / `ImageGenerationCall`） | 非 `Original`：固定 `RESIZED_IMAGE_BYTES_ESTIMATE = 7373` 字节（**`1,844` tokens**）<br>`ImageDetail::Original` 内联 base64：解码宽高 `patches = min(ceil(w/32) * ceil(h/32), 10_000)`，**`1 patch = 1 token`**（`bytes = patches * 4`，LRU 缓存 32 条）<br>`ImageDetail::Original` 文件引用：保守按上限 `10,000` patches（`40,000` 字节）计 | `context_manager/history.rs:1470-1487,1650-1712` |
| 音频估算（`InputAudio`） | `AUDIO_TOKENS_PER_SECOND = 10`；文件引用时长钳制并默认保守按 **20 分钟**（**`12,000` tokens**）预留，`tokens = ceil(duration_ns * 10 / 1e9)`；内联音频用 symphonia 解码时长按 10 tok/s，失败回退数据大小 | `utils/audio/src/lib.rs:33-34,154-195` |
| 溢出满载标记 `set_total_tokens_full(cw)` | `total_tokens = cw`；`last_token_usage.total_tokens = max(0, cw - prev_total)`；`last_usage_includes_reasoning = None` | `protocol/src/protocol.rs:2664-2689` |

### 3.3 四层截断与保留/重试常量

| 类别 | 精确常量 / 规则 | 源码位置 |
| --- | --- | --- |
| L1 入历史截断（仅内存） | `with_serialization_allowance(policy) = ceil(policy * 1.2)`（20% 序列化余量；模型目录常见 `Tokens(10,000)`，未知模型 `Bytes(10,000)`）；不改写 rollout 原始载荷 | `context_manager/history.rs:819-829`; `utils/output-truncation/src/lib.rs:50-52` |
| L2 Rollout 落盘截断 | `Paginated` 模式下 `CommandExecution.aggregated_output` 与 `McpToolCall.result` 硬顶 **`64 KiB`**（`64 * 1024` bytes） | `rollout/src/policy.rs:17-18,258-288` |
| L3 远端压缩前尾部改写 | 总估算超 `context_window` 时逆序将尾部非 retained 工具输出体替换为 `"Output exceeded the available model context and was truncated"`，遇非输出项或 retained 项即停 | `compact_remote_history.rs:112-169` |
| L4 压缩保留消息预算 | Local 压缩：`COMPACT_USER_MESSAGE_MAX_TOKENS = 20,000`<br>Remote V2：`RETAINED_MESSAGE_TOKEN_BUDGET = 64,000`<br>保留 `AgentMessage` 单条上限：`MAX_RETAINED_AGENT_MESSAGE_TOKENS = 10,000` | `compact.rs:69`; `compact_remote_v2.rs:98`; `compact_pending_input.rs:10` |
| 通用头尾截断切分 | 50/50 切分：`left = budget / 2`, `right = budget - left`；Tokens 标记 `…{n} tokens truncated…`；Bytes 标记 `…{n} chars truncated…` | `utils/string/src/truncate.rs:28-54` |
| 重试与退避 | Remote V2 流重试上限 `min(provider.stream_max_retries()[默认5], MAX_REMOTE_COMPACTION_V2_STREAM_RETRIES[2])`；连接退避 `5s` 起步指数翻倍上限 `60s`（压缩不启用无限连接重试） | `compact_remote_v2.rs:101,357-361`; `responses_retry.rs:23-24` |
| TokenBudget 文案上限 | Reminder / Guidance / Fallback Prompt 各自硬顶 `2,000` bytes | `core/src/config/mod.rs:1317-1319` |

---

## 四、核心处理机制与数据流

### 4.1 本地压缩流程（`compact.rs`）

1. **Prompt 模板（逐字）**：
   - `SUMMARIZATION_PROMPT`（覆盖优先级：`config.compact_prompt` > `experimental_compact_prompt_file` > 默认模板）：
     ```text
     You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.

     Include:
     - Current progress and key decisions made
     - Important context, constraints, or user preferences
     - What remains to be done (clear next steps)
     - Any critical data, examples, or references needed to continue

     Be concise, structured, and focused on helping the next LLM seamlessly continue the work.
     ```
   - `SUMMARY_PREFIX`（拼接在提取出的摘要之前，作为 user-role `CompactionSummary`）：
     ```text
     Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:
     ```
2. **执行与溢出自救**：克隆历史并追加摘要 prompt，以 `tools: []`、`output_schema: None` 发起请求。若收到 `ContextWindowExceeded` 且 `turn_input_len > 1`，循环调用 `history.remove_first_item()`（联动 `remove_corresponding_for` 成对删除 call/output 并清空 `world_state_baseline`）重置重试计数再试；减至 `<= 1` 项仍溢出则置满 token 报错。
3. **保留消息与重组（`20,000` token 预算）**：
   - 先保留全部显式 pinned（`is_always_retained`）客户端项；
   - 逆序遍历真实用户消息（排除旧摘要）：全文本且不超余量则原样保留，否则抽纯文本用 `truncate_annotated_text` 跨 part 50/50 截断（不保留图片/音频）；
   - 尾部追加 `CompactionSummary`；若存在未采样 `AgentMessage` 邮件，则经 `insert_summary` 将摘要插在第一条未采样邮件之前。

### 4.2 远端压缩 V2 与 64K 保留预算算法（`compact_remote_v2*.rs`）

1. **请求构造与响应校验**：
   - 先运行 `trim_function_call_history_to_fit_context_window` 防尾部大工具输出导致请求超窗，再 `for_prompt_annotated` 规范化并过滤已被服务端拒收的 `file_id` 音频。
   - 携带与主推理完全相同的 `tools`、`base_instructions` 与 `output_schema`（仅对在 final channel 输出摘要的旧家族 `gpt-5*`/`5.1*`/`5.2*` 非 codex / `5.4-nano*` 省略 `output_schema`），末尾压入 `ResponseItem::CompactionTrigger {}`（发送完毕立即 `pop()` 剔除）。
   - 流式收集（`collect_compaction_output`）严格断言收到**恰好 1 个** `ResponseItem::Compaction`；前台失败支持 WebSocket → HTTP 自动降级，音频文件拒收自动记录 `unavailable` 并原地重投影重试。
2. **两遍保留筛选算法（`select_retained_items`，预算 `64,000` tokens）**：
   - 候选范围：显式 pinned 项、开启 `RetainClientToolOutputs`（默认开）的独立工具输出（`call_id: None, name: Some(_)`）、开启 `RetainClientDeveloperMessages` 的 developer 消息、真实 `UserMessage` / `HookPrompt`、非子代进度/非终态 `AgentMessage`（`<= 10,000` tok）与未采样 pending mail。
   - 先按 `newest_history_item_groups` 将相邻的 `(pinned tool_call?, source, attached ImageResizeNotice?)` 绑成原子组：
     - **Pass 1**：所有显式保留钉子项（`ItemRetention::Always` / `AlwaysInThread`）**豁免 64K 预算，无条件完整保留**。
     - **Pass 2**：从新到旧消耗 `remaining = 64,000`：整组放得下即整组保留；结构化项（独立工具输出或非 `Message` 项）不可截断直接 `break`；普通 `Message` 放不下但剩余大于 notice 开销时，若含计费图片（`CompactionImageBudget` 默认开）或文件音频则先将 `remaining` 归零（防跳过大媒体回填更老消息）并调用 `media::truncate_message_to_token_budget` 从尾部反向保留完整「媒体 + 起止标签」块与截断文本，否则仅头尾截断文本。
   - 用 `BTreeMap` 按原序还原，再调用 `insert_summary` 将 `ResponseItem::Compaction` 放在已采样保留消息之后、未采样 pending mail 之前。

### 4.3 初始上下文渲染、Canonical Insertion 与原子安装

1. **全量 `WorldState` 重渲染**：新窗口收集全部 20+ section（`TopLevelToolsState`、`ModelInstructionsState`、`TokenBudgetContext`、`AgentsMdState`、`PermissionsState`、`EnvironmentsState`、`Apps/Plugins/ToolsState`、扩展 `host_skills`、`MultiAgent*`、`ModelCatalogState` 等），拆分为 `prefix`（`Placement::Prefix` 置顶）与 `context`（同 role `Mergeable` 片段合并）。
2. **Canonical Insertion 4 级定位（`insert_initial_context_before_last_real_user_or_summary`）**：
   1. 紧邻最后一条真实用户消息 / 非 `FINAL_ANSWER` `AgentMessage` / retained 独立工具输出之前；
   2. 否则紧邻最后一条类用户消息（如本地 `CompactionSummary`）之前；
   3. 否则紧邻最后一条 `Compaction` / `ContextCompaction` 项之前；
   4. 否则追加末尾。最后头部拼接 `prefix`。
3. **后台预压缩前缀安装（`PrefixCompactionInstallation`）**：
   - 在 `sess.state` 锁内原子核对 `history_version == prefix.generation && items.len() >= prefix.len && auth_owner == prefix.auth_owner`；切分 `(replaced, suffix)`，用 cutoff 时的 `WorldState` 渲染初始上下文（若 `suffix` 含真实用户消息则放 `suffix` 前），保留当前 `world_state_baseline` 并重置易失 section，拼接 `suffix`。
   - 安装后复查 `context_window_token_status`：若叠加 `suffix` 后仍达限，立即追加执行一次前台完整压缩。
4. **原子提交（`replace_compacted_history`）**：
   - 持有 `thread_settings` 持久化锁，给最新 `Compaction` 写入 `compaction_model_hash`，分配确定性 prefix ID，完整替换时保留压缩期间并发到达的 `UserGoalUpdate`（按 `input_goal_ids` 差集追加），保持 `sampled_through_sequence` 不前进，更新 `history_version += 1`、`world_state_baseline`、`reference_context_item`、置 `reasoning_effort_pin = Compacted`，入队 `SessionStartSource::Compact` hook，并调用 `recompute_token_usage` 重建 `BodyAfterPrefix` 的初始 `Estimated` prefill（待首次服务端响应返回后升级为 `ServerObserved`）。

### 4.4 Rollout 持久化、反向重建与子 Agent / 审查隔离

1. **4 元组落盘**：每次压缩顺序写入 `RolloutItem::Compacted`（含完整 `replacement_history`、`window_number`/`window_id` UUIDv7 链、`guardian_history`、`retained_context`、`mcp_resource_origins`、`resume_metadata`）、`RolloutItem::WorldState(full)`、`RolloutItem::TurnContext` 与 `RolloutItem::EventMsg(ThreadSettingsApplied)`。
2. **反向重建与兼容（`rollout_reconstruction.rs`）**：
   - 先收集全局不可撤销的 `rejected_audio_file_ids`；
   - `select_input_compaction` 定位最新具备 `replacement_history` + `window_number`（非 `Paginated` 需有 `resume_metadata`）的 `CompactedItem` 作为重放边界；
   - 反向遍历剩余段处理 `ThreadRolledBack(num_turns)`（跳过最近 N 个真实用户 turn 段），提取最新存活的 `history_checkpoint`、`previous_turn_settings`、`reference_context_item`、`window` 链与 `world_state_replay`；
   - 以 `replacement_history` 为底重放后续增量项（对旧版无 `replacement_history` 的 `CompactedItem` 自动回退调用 `compact::build_compacted_history` 重建并清空 `reference_context_item`），再按时间正序重放 `WorldState(full)` 与后续 RFC 7386 merge-patch 恢复精确基线。
3. **溢出恢复、模型切换回退与子 Agent**：
   - 普通会话遇 `ContextWindowExceeded` 置满 token 并结束当前 turn（下次 PreTurn 触发压缩）；**Guardian 审查会话**在输入构建或采样溢出时自动执行最多 **1 次**摘要压缩并重试（`!guardian_budget_compacted`，禁用 TokenBudget 重置以防丢失审查证据）。
   - 切换模型时若旧模型压缩失败（非终端/非取消/非策略违规且 OpenAI provider），自动回退当前新模型重压一次（`compact_model_fallback.rs`）。
   - 子 Agent Fork 继承父 rollout 时由 `sanitize_forked_rollout_item` 清洗 `CompactedItem`（清空父 `latest_token_usage_record`、`guardian_history`、`turn_attribution`，剥离 `multi_agent_usage_hint` 并按 `child_retention` 过滤 `replacement_history`）；启用 `Feature::SubagentDefaultContextLimits` 时清除子 Agent 的窗口与阈值覆盖；`Feature::AsyncCompactionRootOnly` 可限制仅根会话启用后台预压缩；注册 `AutoCompactionDisabled` 扩展可禁用自动压缩与 `new_context` 工具。

---

## 五、关键源码模块索引

| 模块路径 | 核心结构体 / 函数 | 职责 |
| --- | --- | --- |
| `codex-rs/core/src/compact.rs` | `run_compact_task`, `build_compacted_history`, `insert_initial_context_before_last_real_user_or_summary`, `AutoCompactionDisabled` | 本地压缩、20K 保留预算、Canonical Insertion |
| `codex-rs/core/src/compact_remote_v2*.rs` | `RETAINED_MESSAGE_TOKEN_BUDGET`, `run_remote_compact_v2_attempt`, `select_retained_items`, `run_compaction`, `truncate_message_to_token_budget` | 远端压缩 V2 请求/流收集、64K 两遍保留算法、媒体原子截断、前后台统一安装 |
| `codex-rs/core/src/compact_{remote_history,pending_input,model_fallback,retained_tool_outputs,token_budget}.rs` | `trim_function_call_history_to_fit_context_window`, `insert_summary`, `should_retry_with_current_model`, `run_inline_auto_compact_task` | 压缩前尾部改写、未采样邮件保序、切模型回退、独立工具输出保留、TokenBudget 窗口重置 |
| `codex-rs/core/src/session/{turn,context_window,async_compaction,compaction_replacement,rollout_reconstruction,token_budget,world_state,mod}.rs` | `context_window_token_status`, `AsyncCompactionState`, `PrefixCompactionInstallation`, `replace_compacted_history`, `reconstruct_rollout`, `WorldStateSnapshot` | 全生命周期触发、水位计算、65% 后台预压缩、前缀原子替换、4 元组落盘与反向重建 |
| `codex-rs/core/src/context_manager/{history,normalize,sampling,updates}.rs` | `ContextManager`, `get_total_token_usage`, `ensure_call_outputs_present`, `SamplingProgress` | Token 估算、UUIDv5 确定性配对修复、采样游标与片段合并 |
| `codex-rs/utils/{string/src/truncate.rs,output-truncation/src/lib.rs,audio/src/lib.rs}` | `APPROX_BYTES_PER_TOKEN`, `with_serialization_allowance`, `AUDIO_TOKENS_PER_SECOND` | 4 bytes/token 换算、50/50 截断、1.2x 余量、音频 10 tok/s 估算 |
| `codex-rs/prompts/templates/compact/{prompt.md,summary_prefix.md}` | `SUMMARIZATION_PROMPT`, `SUMMARY_PREFIX` | 本地压缩摘要 Prompt 与前缀模板 |
| `codex-rs/protocol/src/openai_models.rs` + `codex-rs/rollout/src/policy.rs` | `ModelInfo::auto_compact_token_limit`, `PERSISTED_*_MAX_BYTES` | 90% / 95% 窗口公式与 64 KiB Rollout 持久化截断 |
