# 上下文压缩机制分析：Grok Build

- **分析对象**：`G:\BACK\code\agent\grok-build`（包含核心 Rust Workspace `crates/`、跨产品共享压缩库 `crates/common/xai-grok-compaction`，以及仓内独立 TypeScript 运行时 `grok-bot-0.18-reconstructed/`）
- **分析日期**：2026-12-04
- **说明**：`crates/` 为 Grok Build 主运行时（CLI + ACP Server）；`crates/common/xai-grok-compaction` 同时供 Grok Build（`code_compaction`）与 Grok Chat（`intra_compaction` / `inter_compaction`）复用；`grok-bot-0.18-reconstructed/` 为基于 `@anysphere/agent` 架构的独立 TS 客户端运行时，下文分别完整记录。

---

## 一、核心设计共识与不变量

1. **KV Cache 前缀稳定性优先（Hysteresis & Prefix Alignment）**
   - 内联图片驱逐采用**迟滞预算**（`image_budget.rs`）：达到 `cap - 3 MiB` 才触发，一口气回收至 `cap / 2`，避免每轮微调导致前缀缓存高频失效。
   - 压缩采样首阶（`Verbatim`）发送与普通推理**完全一致的 `tools`、`hosted_tools`、`reasoning_effort`、`temperature = 1.0` 与 `tool_choice`**，并在对话末尾追加摘要请求，最大化命中上游前缀 KV Cache。
   - Fork 子会话持久化 `inherited_prefix_len`，压缩时先钉住父前缀复用缓存，仅在预估钉住后仍超压缩阈值时才自动释放父前缀（`prefix_released`）。
   - TS 运行时在回合结束未达持久阈值时，宁可取消并丢弃已生成的后台摘要，也不无谓改写前缀破坏缓存。
2. **双轨制账本分离（Working View ≠ Append-Only Audit Log）**
   - Rust 主运行时将 `chat_history.jsonl`（允许 Eager Pruning 与全量压缩替换）与 `updates.jsonl`（严格 append-only，仅追加 `CompactionCheckpointInfo` 与 `RewindMarker`）彻底分离，并把完整检查点落盘至 `compaction_checkpoints/{id}.json`、把可读历史段归档至 `compaction/segment_NNN.md` + `INDEX.md`。
   - 由此同时支撑：无限长会话压缩、跨压缩边界精准 Rewind 到压缩前任意 prompt、以及未来工作 Agent 按需回查原文细节。
3. **单一 Token 估算真源与整数确定性算术**
   - 独立叶 crate `xai-token-estimation` 统一收口 `BYTES_PER_TOKEN = 4`、`IMAGE_TOKEN_ESTIMATE = 765` 与 `used * 100 >= context_window * pct` 整数门控，杜绝浮点误差与各模块口径分歧。
   - 压缩后使用**服务端比率重播公式**（`min(round(base_est * pre_total / est_at_last_resp), pre_total)`），继承真实 tokenizer 膨胀系数与系统固定开销，同时用 `pre_total` 封顶防止虚高引发二次循环压缩。
4. **工具调用-结果原子配对不变量**
   - 每次构造请求前强制执行 `dedup_duplicate_tool_results`（同 ID 留最后一个）与 `repair_dangling_tool_calls_with`（按原调用顺序补合成结果）。
   - Two-Pass 95% 前缀切分（`snap_split_idx_to_tool_boundaries`）、预算拟合（`fit_conversation_to_budget`）、Grok Chat 前缀选择（`select_prefix_for_compaction`）与压缩后校验（`sanitize_compacted_history` / `validate_compacted_history`）全部以「永不产生孤立 `ToolResult` 或悬空 `ToolCall`」为硬约束；校验失败直接降级为最小安全历史（`System` + 摘要）。
5. **无损优先、逐阶降级、异常 Fail-Closed**
   - 输入侧：超大 prompt（`> 25K` tokens）与工具输出（`bash`/`mcp`/`web_fetch`）优先落盘并给读取窗口指引；`read_file` 宁可超限报错也绝不静默截断单行（防破坏压缩 JSON）。
   - 压缩侧：Rust 走 `Two-Pass → Verbatim → VerbatimFitted → Lossy` 阶梯；Grok Chat 轮内压缩走 5 阶 `FitRung`；TS 走 `Self-Summary → External LLM → 缩预算 Max-Min 公平重裁 → 确定性原文截断降级`。
   - 不可读栈顶 checkpoint、带预算子 Agent 恢复超阈值、压缩鉴权失败一律 fail-closed。
6. **精确分型的反死循环熔断**
   - Rust 用 **5 态自动压缩抑制机**（`NONE` / `TURN` / `STICKY` / `UNTIL_SUCCESS` / `AUTH`）精确区分瞬态错、尺寸/Schema 错、欠费错、鉴权错各自的解除条件，且严防将含 `"Request too large"` 文案的 HTTP 429 TPM 限流误判为 `ContextOverflow`；手动 `/compact` 豁免于自动抑制。
   - TS 用单调水位 `selfSummaryInputLimitFailureTokenCount` 阻断同一超限水位下的重复 self-summary。
7. **Clean Slate 全量替换 + 结构化工作态重注入**
   - Grok Build 压缩默认**不保留**工作尾部工具链（`recent_messages` 置空），而把易失运行时状态（近期编辑文件、AGENTS.md、Skills/Workflows、运行中后台/定时/子 Agent 任务、TODO、MCP、长期记忆、Plan/Goal Mode、已验证图片清单）确定性注入 `<system-reminder>`，不赌 LLM 摘要回忆。
8. **链式压缩防退化与防注入**
   - Rust 对摘要正文中回显的 `<summary>`/`<analysis>`/`<summary_request>` 标签插入零宽空格 `\u{200b}`，防止下轮解析误截断；显式禁止摘要器读取带外 `segment_*.md`；Grok Chat 轮间压缩将 `<grok_user_queries>` 剥离出 LLM 输入防滚雪球；TS 确定性降级摘要附带 Prompt Injection 安全警示头。

---

## 二、多层级压缩架构与执行流程

### 2.1 Grok Build（Rust 主运行时）六层防线流程

```mermaid
flowchart TD
  IN["用户输入进入 turn.rs"] --> L0["L0: 图片规范化 + 超大 Prompt (>25K tok) 落盘 prompts/prompt_n.txt"]
  L0 --> L2["L2 Eager Retained Pruning: >=10 轮前旧 ToolResult 原地替换为省略占位"]
  L2 --> T1{"T1 模型切换?"}
  T1 -- "跨模型家族" --> C_LOSSY["立即以 lossy_input=true 压缩"]
  T1 -- "切到更小窗口且超阈值" --> C_DOWN["清除非账号级抑制并压缩"]
  T1 -- "否" --> LOOP

  C_LOSSY --> LOOP
  C_DOWN --> LOOP

  LOOP["Agentic 采样循环每轮迭代"] --> TP{"L4 Two-Pass 预热开启<br/>且达 threshold - 10%?"}
  TP -- "是" --> SPAWN_P1["spawn_local 在 95% 对齐前缀跑 Pass-1 缓存 NOTE1"]
  TP -- "否" --> MF
  SPAWN_P1 --> MF

  MF["T6 异步 Memory Flush: 达 threshold - 4000 tok 每压缩周期刷写一次长期记忆"] --> T2{"T2 check_auto_compact_needed:<br/>force_compact 或 used*100 >= cw*pct?"}
  T2 -- "是 (未豁免/未抑制)" --> RUN_C["run_compact_inner:<br/>命中 Pass-1 指纹走 Pass-2; 否则 Verbatim -> VerbatimFitted -> Lossy"]
  T2 -- "否" --> REQ_B
  RUN_C --> REQ_B

  REQ_B["L3 build_conversation_request (仅改请求副本):<br/>1. 工具去重+悬空修复  2. 图片迟滞驱逐  3. >50% 窗口启用工具两级裁剪"] --> SAMPLE["发送采样请求"]

  SAMPLE -- "单图 ServerRejected" --> ISTRIP["image_strip 剥离失效图并落盘 ack -> 重试"]
  SAMPLE -- "报错且 metadata.cw > 0<br/>且 est > metadata.cw" --> T4["T4 被动溢出恢复: 更新窗口 -> run_compact_only -> 重试"]
  SAMPLE -- "finish_reason == Length" --> SALV["Length Salvage 按策略注入续写提醒"]
  SAMPLE -- "正常完成" --> TOOLS["L1 执行工具 (单工具独立截断/落盘)"]

  TOOLS --> T3{"T3 check_preflight_overflow:<br/>est > context_window (100%)?"}
  T3 -- "是" --> COMP_PF["立即 run_compact_only -> 下一迭代"]
  T3 -- "否" --> LOOP
```

- **自动压缩豁免条件**：存在 `task_output_token_budget`（带预算子 Agent）、会话处于 `parked`、处于 `length_salvage` 续写等待中、`memory.is_flushing`、或 5 态抑制状态机非 `SUPPRESS_NONE`。
- **手动触发**：`/compact [user_context]` 无视自动抑制状态机直接执行全会话压缩，并将可选文本拼接进摘要 prompt。

### 2.2 Grok Chat 共享层（`xai-grok-compaction`）

- **轮内压缩（`intra_compaction`）4 种模式**：`FullReplace`（默认，全量替换为单条摘要）、`StepsOnly`（步数 `>= 3` 且可压缩 token `>= 5,000` 才压当前轮步骤）、`HistoryOnly`（仅压历史对话）、`HistoryThenSteps`（先压历史，仍超限且步骤占比 `>= 0.3` 再压步骤）。摘要前走 5 阶 `FitRung`（`Verbatim` → `HistoryTurnSelected` → `ToolTruncated` → `StepTurnsSelected` → `Emergency`）。
- **轮间压缩（`inter_compaction`）**：`Basic`（单块全量）与 `DivideAndConquer`（按 `dnc_chunk_token_limit` 分块摘要输出 `<chunk_summary index="N">`），先剥离 `<grok_user_queries>` 再压缩。

### 2.3 `grok-bot-0.18-reconstructed`（TS 运行时）双阶段后台压缩流

- **并发启动**：每次发起模型调用后、消费流之前，若达 Start 阈值（`>= 90%`）或满足 Self-Summary 条件，后台并行启动摘要任务。
- **双阶段落盘**：下步循环前或回合结束时，若后台摘要已完成且满足 Persist 阈值（`>= 95%`）或图片数 `>= 85`，原子落盘并无损拼接后台运行期间新增的尾部消息；若后台未完成且严重超限（`used > max + min(0.25 * max, 50,000)`）则转同步阻塞等待；回合结束仍未达 Persist 阈值则取消丢弃。
- **被动恢复**：捕获 `ProactiveSummarizationThresholdError` / `InputTokenLimitError` / 图片超限错误，最多外层重试 5 次；后两者设 `forceExternalModel: true` 跳过同上下文 self-summary 直接走外部摘要器。

---

## 三、完整公式、阈值与常量体系

### 3.1 Token 估算、窗口与触发公式（Grok Build Rust）

| 项目 | 精确公式 / 常量 | 源码位置 |
| --- | --- | --- |
| 基础字节比 | `BYTES_PER_TOKEN = 4`；$\text{estimate\_tokens}(s) = \lfloor \text{len}_{\text{utf8}}(s) / 4 \rfloor$（向下整除） | `xai-token-estimation/src/lib.rs:11,19` |
| 单图估算 | `IMAGE_TOKEN_ESTIMATE = 765` | `xai-token-estimation/src/lib.rs:15` |
| 各消息项估算 | `User`: $\lfloor \text{text}/4 \rfloor + 765 \times N_{\text{img}}$<br>`Assistant`: $\lfloor (\text{content} + \sum \text{tc.args}) / 4 \rfloor$<br>`ToolResult`: $\lfloor \text{content} / 4 \rfloor$（不含内嵌图）<br>`Reasoning`: $\lfloor \max(\text{text\_bytes},\ \lfloor \text{enc\_bytes} \times 3 / 4 \rfloor) / 4 \rfloor$<br>`ToolSpec`: $\lfloor (\text{name} + \text{desc} + \text{params\_json}) / 4 \rfloor$ | `xai-chat-state/src/actor/state.rs:28-72` |
| 实时总占用 | `estimated_total = total_tokens + estimated_tokens_since_model` | `xai-chat-state/src/actor/queries.rs` |
| **压缩后比率重播** | 若 `pre_replace_total > 0 && est_at_last_resp > 0`：<br>$\text{reseeded} = \min\left(\text{round}\left(\text{base\_est} \times \frac{\text{pre\_replace\_total}}{\text{est\_at\_last\_resp}}\right),\ \text{pre\_replace\_total}\right)$ | `xai-chat-state/src/actor/mutations.rs:517-540` |
| 模型默认窗口 | `grok-4.6` / `grok-4.5`：`context_window = 500,000`，`auto_compact_threshold_percent = 80`，`compaction_at_tokens = true`，`compactions_remaining = 1`；代码兜底 `DEFAULT_CONTEXT_WINDOW = 256,000` | `xai-grok-models/default_models.json`；`remote/client.rs:589` |
| 阈值解析 6 级优先级 | `GROK_AUTO_COMPACT_THRESHOLD_PERCENT` > `[model.<id>]` > `[session]` > 远程 per-model `ModelInfo` > 远程全局 `RemoteSettings` > `DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT = 85`（范围 `0..=100`） | `util/config/resolve/compaction.rs:2,38-89` |
| **自动压缩门控** | `cw > 0 && used * 100 >= cw * threshold_percent`（严格饱和整数） | `xai-token-estimation/src/lib.rs:75-80` |
| **Memory Flush 门控** | `used * 100 >= cw * pct - soft_threshold_tokens * 100`；默认 `soft_threshold_tokens = 4,000`、`max_flush_write_chars = 8,000`、`idle_timeout_secs = 300`、语义去重 `0.92`（Top-3） | `xai-token-estimation/src/lib.rs:86-99`；`xai-grok-memory/src/flush.rs` |
| **Preflight 硬溢出** | `estimated_total > context_window`（严格 `> 100%`） | `session/acp_session_impl/turn.rs:3865` |
| **摘要输入预算阶梯** | `SUMMARY_BUDGET_RESERVE_TOKENS = 32,768`<br>$\text{fitted\_budget} = \text{cw} - 32{,}768 - \text{tool\_tokens}$<br>$\text{lossy\_budget} = \lfloor \text{cw} \times 7 / 10 \rfloor - \text{tool\_tokens}$ | `session/compaction.rs:406-456` |

### 3.2 裁剪、图片预算、截断、Two-Pass 与抑制熔断常量（Grok Build Rust）

| 子系统 | 精确常量 / 公式 |
| --- | --- |
| **工具结果两级裁剪 (`PruningConfig`)** | `keep_last_n_turns = 3`、`soft_trim_threshold = 4,000` chars（留头 `1,500` + `\n\n[…trimmed…]\n\n` + 尾 `1,500`）、`hard_clear_age_turns = 10`（占位 `"[Tool result omitted — too old]"`）；请求副本裁剪仅在 `total_tokens > cw / 2`（严格 >50%）激活；Eager 实时清理通过 `effective_threshold = hard_clear_age_turns + (total_user_items - prompt_index)` 补偿合成用户消息 |
| **图片迟滞字节预算 (`image_budget.rs`)** | 请求体上限 `cap`：`ChatCompletions`/`Responses = 50 MiB`，`Messages = 30 MB`；`TRIGGER_HEADROOM_BYTES = 3 MiB`；`trigger = cap - 3 MiB`（47 MiB / 27 MB），`reclaim_target = cap / 2`（25 MiB / 15 MB）；`MIN_REQUEST_BYTES = 12 MiB` |
| **超大 Prompt 卸载** | `estimate_tokens(msg) > 25,000`（`100,000` bytes）写 `prompts/prompt_{n}.txt`；内联保 80% 摘录、`BOUNDED_TAIL_BUDGET = 4,000`、`READ_WINDOW_BYTES = 90,000`、最多 6 个窗口提示 |
| **各工具输出上限** | `bash`/`task_output`: `20,000` chars（头尾截断）；`read_file`: `25,000` tokens / `100,000` bytes / `1,000` 行（绝不截断单行）；`mcp`: 默认 `20,000` bytes（先抽图，溢出写 `<session>/mcp/<call_id>.{json\|txt}`）；`web_fetch`: `min(cw * 4 * 0.03, 100,000)` chars（原响应上限 `10 MiB`，溢出落盘）；`grep`: `5 MB` stdout / `2,000` 行 / 单行 `1,000` chars；`list_dir`: `10,000` chars；`monitor`: 单行 `500` / 批 `3,000` / 总 `10,000` chars |
| **Two-Pass 预热** | 默认关；`DEFAULT_PREFIRE_LEAD_PERCENT = 10`（触发点 `cw * (threshold - 10) / 100`）；`TWO_PASS_DEFAULT_SPLIT_FRACTION = 0.95`（钳制 `[0.05, 0.95]`）；产物合法范围 `[1,000, 60,000]` chars |
| **带外段归档** | `CompactionMode` 默认 `Segments(Verbose)`；`SEGMENT_MAX_BYTES = 5 MiB`；`BALANCED_TEXT_CHARS = 2,000`；`BALANCED_RESPONSE_CHARS = 500` |
| **采样重试与退化校验** | `max_attempts = 3`、`retry_delay_secs = 3`、`DEFAULT_COMPACTION_WALL_CLOCK_BUDGET_SECS = 300`；短于 `MIN_SUMMARY_SEED_CHARS = 500` chars 视作瞬态退化重试；`MAX_PENDING_IMAGE_STRIPS = 16`；Length Salvage 重试 `5` 次（`CompleteToolCalls`）或 `2`/`5` 次（`CompletePartial`） |
| **5 态自动压缩抑制状态机** | `0=NONE`；`1=TURN`（`Other`，下回合开始清除）；`2=STICKY`（`Size`/`Schema`/释放前缀仍超限，仅压缩成功、rewind 或切模型清除）；`3=UNTIL_SUCCESS`（`CreditBlock`，**仅模型返回 200 清除**）；`4=AUTH`（`Auth`，登录/刷新 token 或 200 清除，失败立即中止当前 turn） |
| **子 Agent 恢复准入** | `RESUME_WINDOW_FIT_PERCENT = 95`；准入上限 `cw * min(95, threshold_pct) / 100`；落在 `[threshold_pct, 95%]` 区间时无预算置 `force_compact`，有 `output_token_budget` 直接 `AbortBudgeted` |

### 3.3 Grok Chat 与 `grok-bot-0.18-reconstructed`（TS）核心常量

- **Grok Chat `IntraCompactionConfig`**：`trigger_threshold_percent = 85`、`target_threshold_percent = 50`、`min_steps_before_compact = 3`、`min_compactable_tokens = 5,000`、`max_reduction_ratio = 0.8`、`steps_trigger_ratio = 0.3`、`DEFAULT_COMPACTION_MODEL_NAME = "grok-4.20"`、`sampling_timeout_secs = 120`、`max_attempts = 2`、`user_message_truncate_chars = 3,000`。
- **TS 运行时（`grok-bot-0.18-reconstructed`）**：
  - Token 估算两套口径：摘要器内 `Math.ceil(chars / 2.5)`（每条消息 `+25` chars、每个 tool call `+50` chars）；其余 `round/ceil(len / 4)`。
  - 后台双阈值（默认 `agentTokenLimit = 200,000`）：**Start** `used >= min(max - 10,000, max * 0.9)`（90%）；**Persist** `unused <= 5,000 || unused / max <= 0.05`（95%）；**Overage 阻塞** `used > max + min(0.25 * max, 50,000)`；**图片计数触发** `IMAGE_SUMMARIZATION_TRIGGER_COUNT = 85`。
  - 外部摘要器：`MAX_SUMMARIZATION_PROMPT_CHARS = 3,200,000`（`9 MiB` 字节上限）、`MAX_TOOL_CONTENT_PART_CHARS = 100,000`、`MIN_SUMMARIZATION_PROMPT_CHARS = 50,000`、`MAX_SUMMARIZATION_RETRIES = 3`（延迟 `2,000ms`）；缩输入公式 `divisor = attempt >= 2 ? 3 : 2`，`next = max(50,000, min(floor(cur / divisor), floor(origLen * 0.75)))`，末次重试附加剥离非打印字符。
  - 确定性降级摘要预算：`clamp(floor(cw * 0.02 * 4), 50,000, 3,200,000)` chars（Max-Min 公平截断）。
  - Self-Summary：`SELF_SUMMARY_CONTEXT_WINDOW_FRACTION = 0.9`、`TOOL_MESSAGE_DROP_THRESHOLD = 0.25`（超限时工具占比 `>= 25%` 整批丢工具消息，否则腰斩前半段）。
  - 专项 Handler：OpenAI 保留用户消息预算 `10,000` tokens；Anthropic beta 前置门槛 `50,000` est tokens；技能目录硬预算占窗口 `2%`（4 级退化）。

---

## 四、核心处理机制与数据流

### 4.1 三级输入阶梯与 Two-Pass 压缩（Grok Build Rust）

1. **Two-Pass 预热**：达到 `(threshold - 10%)` 时后台在 95% 对齐前缀跑 Pass-1 产出 `NOTE₁` 并记录 `(prefix_len, fingerprint_prefix, model_slug)`。真正压缩时若在飞则等待完成；严格校验三元组一致后仅对 `[System, NOTE₁, prepared_tail, prompt]` 执行 Pass-2；任何失配/退化无缝回退单阶段全量压缩。
2. **单阶段三级降级阶梯**：
   - **Stage 1 `Verbatim`**（首选）：保留工具调用/结果、图片（经迟滞预算与工具裁剪）与非 `ApiBackend::Messages` 的推理块，复用完整工具定义与参数命中 KV Cache；未压缩前缀请求附带 `x-compactions-remaining` 与 `x-compaction-at` 头。若预估超 `fitted_budget` 或遇 `ContextOverflow` 降级至 Stage 2。
   - **Stage 2 `VerbatimFitted`**：执行 `fit_conversation_to_budget` 锚定 `System`、按最旧完整 turn 淘汰，仅剩最后一组仍超预算时调用 `recover_truncated_tail_unit` 原地截尾。仍溢出则降级至 Stage 3。
   - **Stage 3 `Lossy`**（跨模型家族切换时直达）：`prepare_conversation_for_summarization` 彻底剥离 `ToolResult` / `BackendToolCall` / `Reasoning`，图片换 `"[image]"`，`Assistant.tool_calls` 展平为 `\n[Called tools: ...]`，再拟合至 `70%` 窗口减工具定义 token。仍溢出设 `SUPPRESS_STICKY`。

### 4.2 摘要 Prompt 模板与输出清洗

1. **`SummaryPromptKind::Structured`（默认，`full_replace_summary_prompt.txt`）**：
   - 要求思考留在私有推理中，**不输出 `<analysis>` 块**，仅输出单个 `<summary>...</summary>`，严禁调用工具（显式禁止读取 `/tmp/compaction/segment_*.md` 或 `INDEX.md`）。
   - 强制继承先前 `<conversation_summary>` / `"This session is being continued"` 内容。
   - 固定 **9 个编号章节**（空节写 `"None"`）：`1. Primary Request and Intent`、`2. Key Technical Concepts`、`3. Files and Code Sections`（含完整路径与近期完整代码）、`4. Errors and Fixes`、`5. Problem Solving`、`6. All User Messages`（显式排除本压缩指令）、`7. Pending Tasks`、`8. Current Work`、`9. Optional Next Step`（要求附最近消息逐字引用）。
2. **`SummaryPromptKind::SelfSummary`**：包裹于 `<summary_request>...</summary_request>` 的精简交接提示，用户上下文作同级 `<user_provided_context>` 追加。
3. **Grok Chat 共享模板**：轮间摘要为 7 章节纯文本（无 XML）；轮内摘要为 6 章节工具链摘要。
4. **输出清洗（`format_compact_summary`）**：剥离前导 `<analysis>...</analysis>`（含裸 `</analysis>` 结束块）；取最外层 `<summary>`..`</summary>` 改写为 `Summary:\n{inner}`；向正文中回显的 `<summary>`/`</summary>`/`<analysis>`/`</analysis>`/`<summary_request>`/`</summary_request>` 插入零宽空格 `\u{200b}`。

### 4.3 压缩后精确消息序列与状态重注入

Grok Build（Rust）按固定顺序组装替换历史（`compaction_utils.rs:920-991`），其中 **`recent_messages` 刻意置空**：
1. `System`（系统提示词）
2. `UserMeta(user_message_prefix)`（原始 `user_info` / 环境元信息）
3. `ProjectInstructions(AGENTS.md)`
4. `AgentMessageAnchor(BeforeHuman)`（如有）
5. `User(last_query + last_turn_image_files + last_turn_image_parts)`（保留最后一次人类提问与上一轮图片）
6. `AgentMessageAnchor(AfterHuman / Only)`（如有）
7. `UserMeta(formatted_summary + transcript_hint)`：依 `CompactionMode` 附加带外指针——`Segments(Verbose)` 写 `compaction/segment_NNN.md`（超 5 MiB 截断）与 `INDEX.md`（从第 8 节提取关键词）；`Transcript` 指向 `updates.jsonl`；`Summary` 无指针。
8. `UserMeta(<image_files>)`：磁盘验证仍存在的会话图片清单（最多 **32** 张）。
9. `SystemReminder`（确定性工作态重注入）：近期编辑文件、已发现各层级 `AGENTS.md`、已激活/可用 Skills 与 Workflows、运行中后台/定时/Workflow/Subagent 任务、活跃 TODO、已连接 MCP Servers、长期记忆（v1 Top-3 + v2 Manifests）、活跃 Plan Mode 与 Goal Mode 状态。

TS 运行时（`grok-bot-0.18-reconstructed`）支持 `external` / `self-summary` / `anthropic-compaction` / `openai-compaction` / `xai-compaction` 五种摘要风味，通过 `durable-blocks.ts` 统一按各自顺序重注入 7 类持久块（`mode-prompt`、`project-root`、`plan`、`transcript`、`automation-trigger`、`todos`、`skills`），可选保留最新 1 张用户/工具截图，并触发 `preCompact` Hook 与刷新命名 Agent 自述文档。

### 4.4 持久化、跨压缩 Rewind、Fork 与子 Agent

- **四类落盘产物（Rust）**：`chat_history.jsonl`（实时工作历史）、`updates.jsonl`（不可变事件流）、`compaction_checkpoints/{id}.json`（含完整 `compacted_history` + `original_user_info` + `reread_file_paths`）、`compaction_requests/{id}.json`（离线 A/B 回放）以及 `compaction/segment_NNN.md` + `INDEX.md`。
- **跨压缩精准回滚（`replay_to_prompt`）**：流式扫描 `updates.jsonl` 维护 `bases` 栈。若回滚目标 `target < compaction_at`，跳过该 checkpoint 历史（只提取 `original_user_info`）从更早原始事件完整复原；若 `target >= compaction_at`，直接装载 checkpoint 为 base（先跑 `strip_invalid_images` 剔除失效图）再重放增量事件。中间损坏 checkpoint 若被后续覆盖仅告警，栈顶有效 base 不可读则 fail-closed 报错。
- **Fork 与子 Agent**：Fork 拷贝父 `compaction/` 段归档并记录 `inherited_prefix_len`；子会话压缩先尝试保留父前缀，若预估重播 token 仍超阈值则自动释放前缀，释放后仍超限设 `SUPPRESS_STICKY`。带 `task_output_token_budget` 的子 Agent 全面跳过 prefire、memory flush、auto-compact 与 preflight overflow；恢复子 Agent 仅钉住开头 `System` 并执行 `min(95%, threshold)` 准入检查。
- **TS 持久化**：被摘要消息与摘要载体写入内容寻址 `BlobStore`，追加 `ConversationSummaryArchive`，替换后将后台运行期新产生的尾部消息 `allMessages.slice(messagesSummarized.length)` 无损拼在摘要之后。

---

## 五、关键源码模块索引

| 模块路径 | 核心符号 | 职责 |
| --- | --- | --- |
| `crates/codegen/xai-token-estimation/src/lib.rs` | `BYTES_PER_TOKEN`, `IMAGE_TOKEN_ESTIMATE`, `exceeds_threshold`, `exceeds_threshold_with_headroom` | 单一 Token 估算与整数阈值门控真源 |
| `crates/common/xai-grok-compaction/src/code_compaction/` | `run_full_replace_compaction`, `sample_summary`, `format_compact_summary`, `classify_compaction_error`, `full_replace_summary_prompt.txt` | 传输无关全量摘要采样、429/溢出分类、零宽空格清洗与 Prompt 模板 |
| `crates/common/xai-grok-compaction/src/{intra,inter}_compaction/` | `IntraCompactionMode`, `FitRung`, `select_prefix_for_compaction`, `DivideAndConquer` | Grok Chat 共享轮内/轮间压缩、5 阶拟合与安全切分 |
| `crates/codegen/xai-chat-state/src/` | `ChatStateActor`, `build_conversation_request`, `image_budget.rs`, `compaction_utils.rs`, `mutations.rs` | 实时历史状态、比率重播、图片迟滞驱逐、副本两级裁剪、预算拟合与校验 |
| `crates/codegen/xai-grok-shell/src/session/` | `compaction.rs`, `compaction_config.rs`, `two_pass.rs`, `compaction_segments.rs`, `helpers/replay.rs`, `acp_session_impl/{turn,sampler_turn,model_switch,prompt_offload,length_salvage,image_strip}.rs` | 三级阶梯编排、Two-Pass 预热、5 态抑制机、跨压缩 Rewind、被动溢出恢复与工具/Prompt 卸载 |
| `crates/codegen/xai-compaction-transcript/src/lib.rs` | `SEGMENT_MAX_BYTES`, `CompactionDetail` | `compaction/segment_NNN.md` 与 `INDEX.md` 渲染 |
| `crates/codegen/xai-grok-tools/src/` | `util/{truncate,mcp_truncate}.rs`, `implementations/grok_build/*` | 各工具独立输出截断与落盘 |
| `crates/codegen/xai-grok-memory/src/flush.rs` | `MemoryFlushConfig` | 压缩前长期记忆异步刷写策略 |
| `grok-bot-0.18-reconstructed/source/packages/` | `agent/actions/user-message-action/abstract-user-message-action-handler.ts`, `agent/summarization-orchestrator.ts`, `agent-summarization/{summarization-handler,prompt-truncation,deterministic-summary-builder,durable-blocks,background-summarization}.ts`, `self-summary/*` | TS 运行时双阶段后台摘要、5 种摘要风味、Max-Min 公平截断与确定性降级 |
