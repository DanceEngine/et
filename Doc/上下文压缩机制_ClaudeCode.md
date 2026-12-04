# 上下文压缩机制分析：Claude Code

- **分析对象**：`J:\Analysis\CC\JS-project-restored`（Claude Code 2.1.332 重建源码）
- **分析日期**：2026-12-04
- **核心入口**：`src/agent/query-runtime.js`、`src/runtime/shared-runtime.js`、`src/api/public/createContextHintController.js`、`src/runtime/shared-functions/_unclassified/scc_*.js`

---

## 一、核心设计共识与不变量

1. **Prompt Cache 亲和性优先于激进压缩**
   - 工具结果预算（`jkl`）严格区分 `frozen`（已发过请求）与 `fresh`（本轮新增），已发送内容永不事后替换。
   - 主压缩路径走 `runForkedAgent` 缓存安全分叉，强断言复用主会话的 `systemPrompt`、`userContext`、`systemContext`、`tools`（引用一致断言）、`stickyBetas` 与消息前缀，并显式设置 `skipCacheWrite: true`（只读主缓存，不付一次性写缓存开销）。
   - 服务端闲置清理（`clear_tool_uses_20250919`）设定 `minIdleSeconds = 3900`（65 分钟），刻意落在 1 小时 prompt cache TTL（3600s）失效之后，只对冷缓存会话执行清理。
   - 闲置预压缩（`YVn`）定在 1 小时缓存生命期的 90%（54 分钟）趁热缓存触发；若定时器迟到超过 60s 宁可放弃也不冷写；若用户在缓存过期前返回，直接丢弃 idle 预计算结果（`returned_early`）保住原热缓存。
2. **协议拓扑完整性不可破坏**
   - `wee` 按「同一 `message.id` 的完整 `assistant` + 其后全部 `tool_result` 与用户消息 + 挂起未闭环工具调用的错误消息 + `resumedFromIncompleteThinking` 续写」原子分组，绝不在 `tool_use` 与 `tool_result` 之间或未闭合 thinking 中间切分。
   - 头部截断（`Whe`）丢弃最早分组后，若剩余首条消息落到 `assistant`，必前置 meta `user` 占位消息（`"[earlier conversation truncated for compaction retry]"`）满足 API 首条必须为 `user` 的硬约束。
   - 内容剥离（`C6` / `Gvs`）只改写 block 载荷，不破坏 `tool_use` ↔ `tool_result` ID 拓扑。
3. **双轨制状态保持：摘要 + 确定性结构化重注入**
   - 压缩后不依赖 LLM 摘要单方面记忆运行时状态，而是由 `XWe` 在摘要之外确定性重注入最近读取文件、已调用 Skills、Plan 文件/模式、活跃后台 Agent/Bash 任务、Deferred Tools 发现集、Peer Handback 队列、环境与模型身份及 `SessionStart(compact)` hooks。
   - 保留尾部原文消息时，显式追加警示（`n4n`）告知模型「摘要写于保尾消息之前，摘要中声称未发生的事可能已在保尾消息中完成」。
   - 摘要 Prompt 内置安全指令（`Ihe` 逐字保留用户安全约束、`Dhe` 禁止将助手消息中的 `"user: ..."`/`"Human: ..."` 伪造文本归属为人类指令、`Bie` 转义伪造的 `<tools-used-before-summary>` 标签），并附带完整 JSONL transcript 路径供模型按需 `Read` 回溯。
4. **多重硬护栏防死循环**
   - 永不递归：`querySource === "compact"` 禁止再触发任何压缩。
   - 连续失败熔断（`Yho = 3`）：连续失败 3 次后阻断非 blocking 自动压缩；仅在达到 blocking limit 且 `tengu_reflective_thimble` 开启时允许破闸重试一次。
   - 快速回填抖动熔断（Rapid-Refill Thrashing，`Pps = 3, Ops = 3`）：压缩后 `< 3` 轮即重新填满记一次 rapid refill，连续 3 次立即停机报错 `autocompact_thrashing`。
   - Reactive 多 Pass 收敛性证明（`El = 10, gy = 20`）：Pass `>= 3` 必须证明真实拒绝 token 相比上次下降 `>= limit / 20`（5%），否则终止。
   - 模型降级防缩窗：压缩请求触发模型可用性/拒绝回退时（`qWe`），严禁回退到上下文窗口更小的模型。
5. **物理断链、逻辑连链的非破坏性持久化**
   - JSONL 永远追加写入；`compact_boundary` 写入 `parentUuid: null` 斩断活跃上下文链以实现尾部快速扫描，同时写入 `logicalParentUuid` 保持完整历史可追溯；`kOi` 刻意不重复写入已落盘的 `messagesToKeep`，仅在 `compactMetadata.preservedMessages` 中记录 UUID 锚点；JSONL 达到 `5 MiB` 才按需触发物理 GC。

---

## 二、多层级压缩架构与执行流程

### 2.1 层级盘点（含仓库实际存在与已裁剪项）

| 层级 | 状态 | 机制与核心符号 |
| --- | --- | --- |
| L0 单次工具输出截断与落盘 | **生效** | `Pe` / `hV` 落盘为 `<persisted-output>`（失败回退 `<truncated-output>`）；Bash 独立上限 `OTs = 30000` |
| L1 Per-Message 聚合工具结果预算 | **生效** | `jkl` / `De` 单轮聚合上限 `200,000` 字符，只替换 `fresh`、冻结 `frozen` |
| L2 超长用户 Prompt 落盘 | **生效** | `ks` / `Gcr`（`prompt_as_file`）将单条超窗用户消息落盘为文件，避免无辜压掉正常历史 |
| L3 固定负载自动抬窗 | **生效** | `Ry` / `xps` / `jqn` 当固定负载超过用户自定义 `autoCompactWindow` 一半时自动抬窗 |
| L4 Microcompact 三套子机制 | **生效** | ① 服务端闲置清理 `clear_tool_uses_20250919` + `clear_thinking_20251015` + `clear_at: "next_user_message"`；② 客户端闲置工具结果撤回 `Gc`/`Rps` 与工具自撤回 `Kc`；③ 服务端协同 `context_hint`（HTTP 422/424 触发 `Ysl` keepRecent=5） |
| L5 预计算 / 并行 / 回合末 / 闲置压缩 | **生效** | `e1n` 后台预计算 + `precompact.json` 落盘；`gg`/`Th` 回合中并行启动、回合末换入；`fg` 回合后预计算；`YVn` 1h cache 90% 闲置压缩 |
| L6 自动压缩（Auto-Compact） | **生效** | `M_s`：按模式路由至 Reactive 引擎 `jho`（优先消费预计算 `N_s`）或传统全量压缩 `O_s`；`auto` 窗口且默认启用 `mU()` 时交由 Reactive / 预计算接管 |
| L7 手动 `/compact` 与局部压缩 | **生效** | `compactManually`（复用 `yOi` 与预计算）与 `Ecl`（`from` / `up_to` 方向局部摘要） |
| L8 响应式压缩（Reactive Compact / 413 PTL） | **生效** | `jho` / `yOi` / `pwr`：轮次阶梯保尾 → `summarize_all` 大工具结果剔除 + 媒体剥离 + 头部截断；支持多 Pass 收敛重试 |
| Context Collapse | **不存在** | 仓库内无压缩层实现（`collapsed_read_search` 仅 TUI 展示折叠） |
| Session Memory Compact | **不存在** | 仓库内无以 session memory 替代摘要的压缩路径 |
| History Snip | **已裁剪置空** | `tXr = null`、`snip: false`、`snipTokensFreed` 恒为 `0` |

### 2.2 单轮查询主循环执行顺序

```mermaid
flowchart TD
  S0["循环顶部: mr() 切到最后 compact_boundary 之后"] --> S1["Kc 工具自撤回 + jkl 单轮 200K fresh 工具结果预算 + Gcr 应用已落盘 prompt"]
  S1 --> S2["ks(beforeCompaction=true): 超窗单条用户 prompt 先落盘"]
  S2 --> S3["Ry: 固定负载超自定义阈值一半时自动抬窗"]
  S3 --> S4["M_s 自动压缩判定"]

  S4 --> C1{"就绪 idle 预计算<br/>且缓存已过期?"}
  C1 -- "是" --> SWAP_IDLE["TOi 直接换入 idle 预计算摘要"]
  C1 -- "否" --> C2{"被 blocking 且前轮<br/>来自更大窗口模型?"}
  C2 -- "是" --> BIG["hRs 用原大窗口模型单次压缩"]
  C2 -- "否" --> C3{"触发阈值 / classifier 溢出<br/>且未熔断?"}
  C3 -- "beside_turn 命中" --> DEF_BT["gg 启动并行预计算, 推迟到回合末 Th 换入"]
  C3 -- "是 (mU 路径)" --> RC_ROUTE["jho: 先试 N_s 消费预计算, 未命中跑 yOi/pwr"]
  C3 -- "是 (传统路径)" --> LEGACY["O_s -> I9n (cache-safe fork, 失败回退无缓存)"]
  C3 -- "否" --> PREARM

  SWAP_IDLE --> PREARM
  BIG --> PREARM
  DEF_BT --> PREARM
  RC_ROUTE --> PREARM
  LEGACY --> PREARM

  PREARM["未压缩且达预计算阈值 xqn: 后台启动 e1n 预计算"] --> BLK{"保守估算 vfo >= blockingLimit<br/>且非 auto+reactive 全权接管?"}
  BLK -- "是" --> BLK_TRY["尝试 ks 落盘超长用户 prompt; 仍超则返回 blocking_limit"]
  BLK -- "否" --> REQ["发 API 请求: 注入 clear_thinking / 闲置 clear_tool_uses / clear_at / context_hint"]

  REQ -- "HTTP 422 / 424" --> CH["createContextHintController: Ysl 保留最近 5 条 (>=20K) 后立即重试"]
  CH --> REQ

  REQ -- "成功返回 usage" --> POST_USE["按真实 E0(usage) 再次检查 AOi 触发预计算"]
  POST_USE --> END_CHK{"end_turn?"}
  END_CHK -- "有 beside_turn" --> TH["Th 等待并换入 compact_at_turn_end"]
  END_CHK -- "开启 after_turn" --> FG["fg 启动 after_turn 后台预计算"]

  REQ -- "413 / Prompt Too Long" --> PTL1["1. 撤回 PDF 附件 -> 2. 撤回 @ 整文件文本 -> 3. 有 actualTokens 时 ks 落盘"]
  PTL1 -- "仍需压缩" --> PTL2["4. 校验 Deeper Pass 收敛与 Rapid-Refill 熔断 -> 5. 校验组数 >= 2"]
  PTL2 --> PTL3["6. 优先 N_s 消费/借用预计算 (不消耗 reactive 机会) -> 7. 执行 jho 响应式压缩 -> 8. 兜底 ks 落盘"]
  PTL3 -- "压缩成功" --> REQ
```

---

## 三、完整公式、阈值与常量体系

### 3.1 模型上下文窗口与输出上限

- **标准与扩展窗口常量**：`rA = 200_000`（标准窗口）、`Y_ = 1_000_000`（1M 窗口）；未知模型未禁 1M 时默认 `1_000_000`，默认输出 `32_000` / 上限 `128_000`。
- **模型目录与估算字节比（`bytesPerTokenForModel`）**：
  - `claude-opus-4-7` / `4-8` / `5` / `5-5`、`sonnet-5` / `5-5`、`haiku-5-5`、`fable-5*`、`mythos-5*`：原生 `1,000,000` 窗口，`max_output_tokens` 为 `64,000~128,000`，**`bytesPerToken = 3`**。
  - `claude-opus-4-6` / `sonnet-4-6` / `4-5` / `4-0` 等 4.6 及更早模型：默认 `200,000`（部分支持 1M beta 扩展至 `1,000,000`），**`bytesPerToken = 4`**。
- **有效物理窗口 `cT(modelFacts)`**：
  - `DISABLE_COMPACT` 且 `CLAUDE_CODE_MAX_CONTEXT_TOKENS > 0` 直接使用环境变量。
  - 若模型含 `[1m]` 或带 1M beta 且未被拒绝/未禁 1M，取 `max(servedWindow, maximum_window, 1_000_000)`；若 1M 需额外 credits 且被阻塞则钳制回 `200_000`。

### 3.2 `autoCompactWindow` 优先级与四级水位公式

**窗口解析优先级 `JS(modelFacts, autoCompactWindow)`**（由高到低）：
1. `QFe`：固定负载动态抬窗包裹层（`min(maxWindow, raisedTo)`）。
2. `e$n`：Subagent 自定义上限钳制 `{ ceiling, inner }`（`min(cT, ceiling)`）。
3. 环境变量 `CLAUDE_CODE_AUTO_COMPACT_WINDOW`（`min(cT, envVal)`）。
4. Settings 配置：`modelSettings[key].autoCompactWindow` 优先于顶层 `autoCompactWindow`。
5. 默认解析链 `GRi`：`clientdata` → `experiment` → `model-default`（如 `claude-sonnet-5` 在 `remote_cowork`/`local-agent` 为 `500_000`，其余 `1_000_000`）→ `unknown-model` → `auto`。

**精确常量与公式**：

| 指标 | 精确公式 / 常量 | 源码符号 |
| --- | --- | --- |
| 输出预留 `outputReserve` | $\min(\text{maxOutputTokens},\ 20{,}000)$ | `Ifo = 20000` |
| 自动压缩有效窗口 `effWin` | $\text{JS}(\text{facts},\ \text{win}).\text{window} - \text{outputReserve}$ | `bse` |
| 硬有效窗口 `hardEffWin` | $cT(\text{facts}) - \text{outputReserve}$ | `iTt` |
| 自动压缩阈值 `compactAt` | 无覆盖：$\text{effWin} - 13{,}000$<br>有 `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` $p \in (0, 100]$：$\min(\lfloor \text{effWin} \times p / 100 \rfloor,\ \text{effWin} - 13{,}000)$ | `AUe = 13000`, `$G`, `ik` |
| 预计算武装阈值 `precomputeAt` | $\min(\text{effWin} - \text{round}(\text{effWin} \times f),\ \text{compactAt},\ \text{precomputeArmTokens})$<br>默认 $f = 0.2$（`OUe`，可被实验表覆盖）；经抬窗 `QFe` 时按 $f \times \text{effWin}_{\text{inner}} / \text{effWin}_{\text{raised}}$ 缩放以维持绝对余量不变；显式窗口 `< 200,000` 时不预计算 | `OUe = 0.2`, `xqn`, `Jns`, `Gqn` |
| 警告阈值 `warnAt` | $k - 20{,}000$（开启自动压缩时 $k = \text{compactAt}$，否则 $k = \text{effWin}$） | `jns = 20000`, `mwt` |
| 硬阻塞阈值 `blockingLimit` | `CLAUDE_CODE_BLOCKING_LIMIT_OVERRIDE` 否则 $\text{hardEffWin} - 3{,}000$ | `Pfo = 3000`, `mwt` |
| 剩余百分比 `pctLeft` | $\max(0,\ \text{round}((k - \text{tokens}) / k \times 100))$ | `mwt` |
| 固定负载自动抬窗 | 仅用户窗口 $\ge 300{,}000$ 且 $< \text{maxWindow}$：若 $\text{loadTokens} > \text{compactAt}_{\text{inner}} / 2$，抬升至 $A_{qn}(2 \cdot \text{loadTokens}) + \text{outputReserve}$，其中 $A_{qn}(x) = \max(\lceil x / (p/100) \rceil,\ x + 13{,}000)$ | `Zns = 300000`, `Aqn`, `jqn`, `xps` |

四级水位判定顺序（`mwt`）：`tokens >= blockingLimit` → `"blocked"`；否则 `enabled && tokens >= compactAt` → `"compact"`；否则 `tokens >= warnAt` → `"warn"`；否则 `"ok"`。

### 3.3 Token 统计与本地估算公式

1. **API Usage 锚点 + 尾差统计（`Dht` / `Cf` / `vfo` / `q2`）**
   - 锚点定位（`Dht`）：倒序扫描消息，遇到 `compact_boundary` 立即返回 `0`（截断历史 usage 泄漏）；遇到最后一条 `input_tokens + cache_creation_input_tokens + cache_read_input_tokens > 0` 的 `assistant` 消息，向前合并同 `message.id` 所有流式分片。
   - 锚点总量：`E0(usage) = input_tokens + cache_creation_input_tokens + cache_read_input_tokens + output_tokens`（存在 `usage.iterations` 时取最后一条非 `advisor_message`/非 `compaction` 迭代）。
   - 当前上下文总量：
     $$\text{Cf} = \text{anchor.tokens} + \text{tailEst} - \min(\text{sameReplyTailEst},\ \text{anchor.outputTokens})$$
   - 保守 Blocking 估算：`vfo = Math.min(Cf(msgs, bpt), Cf(msgs, _N(bpt)))`。
   - 触发自动压缩的校正总量（`vOi`）：`Cf(msgs, _N(bpt)) - snipFreed + q2(msgs)`，其中 `q2` 加回服务端 `context_management` 已清理量（优先取客户端实测前后差值或 `min(serverCleared, clientEst)`），避免服务端清理掩盖真实水位。
2. **本地内容估算（无 usage 或尾部增量）**
   - 标量估算：`Math.round(str.length / bpt)`（`bpt = 4` 或 `3`；`.json/.jsonl/.jsonc` 文本文档取 `min(bpt, 2)`）。
   - Unicode 字符类分段 BPE 估算（`m`）：15 个码点桶（ASCII 分 6 类、拉丁/希腊/西里尔/闪米特/印度/假名、CJK 系数 `1.07`、韩文 `1.31`、其他非 ASCII `0.92`），按连续同类 run 长度 `16` 分段累加切换开销与重复折减，并区分 Opus 4.7 前后两组权重表。
   - Block 规则：`tool_use` 字符类模式为 `40 + m(name) + Σ(18 + m(key + val))`，标量模式为 `Math.round((name.len + jsonLen) / bpt)`；`image` / 非文本 `document` 固定 `2,000` tokens；无提取文本的 PDF 按 `pages * 3,000` tokens；服务端清理精确图片估算按缩放至 `1568×1568` 后的 `ceil(w/28) * ceil(h/28)` patch 数。

### 3.4 各层级预算、微压缩、重试与熔断常量

| 子系统 | 精确常量 / 公式 |
| --- | --- |
| 单条工具结果落盘 | 默认天花板 `hb = 50,000` chars（无上限兜底 `J9l = 400,000`）；预览 `lU = 2,000` chars；落盘单文件硬顶 `1 GiB`；Bash 默认 `30,000`（env 封顶 `150,000`，setting `[4,000, 128,000]`）；Hook 输出上限 `10,000` chars |
| Per-Message 聚合工具预算 | 单轮总上限 `t0e = 200,000` chars，按大小降序持久化 `fresh` 结果直至 `frozen + fresh <= 200,000` |
| Context-Hint Microcompact | 可清理 8 类工具（`Read`/`Bash`/`PowerShell`/`Grep`/`Glob`/`WebSearch`/`WebFetch`/`Edit`/`Write` 及容器变体）；`keepRecent = 5`；最少节省 `Cfo = 20,000` tokens；`target_tokens_saved = 75,000`；beta `context-hint-2026-04-09`；触发码 `422` / `424` |
| 服务端闲置清理 | `minIdleSeconds = 3900`（65min）；`keepToolUses = 12`（实验可调 `12..64`）；`clearAtLeastTokens = 20,000`；`minTriggerToolUses = 27`（`keep + 15`）；`triggerToolUsesBelowCount = 3`；旧 thinking 损失上限 `25%` |
| 闲置预压缩（1h Cache） | `ttl = 3,600,000ms`；触发点 `0.9`（54min）；迟到容忍 `60,000ms`；最小上下文 `max(100,000, env ?? 200,000)` |
| Precompute Sidecar | `precompact.json` 版本 `7`；文件上限 `8 MB`；复水有效期 `7 天`（`604,800,000ms`）；连续失败不再重武装上限 `3`；缩水超 `50%` 拒用 |
| 超长用户 Prompt 落盘 | 候选判定 `text.length * 3 > window`（`zcr = 1/3`）；确定超窗 `text.length / 4 > window`（`_ns = 4`） |
| 熔断与重试上限 | 连续失败熔断 `Yho = 3`；Rapid-Refill 熔断 `Pps = 3` 次且间隔 `< Ops = 3` 轮；传统 PTL 头部截断最多 `bee = 3` 次（无 `gap` 丢 `max(1, floor(groups * 0.2))`）；Reactive 多 Pass 上限 `El = 10`（Pass `>= 3` 需下降 `>= limit / 20`）；Reactive Last-Resort 工具剔除最多 `3` 次（单组门槛 `750` tok，每次目标 `gap * 1.1` 或 `50%`，末次全剔）+ 头部截断最多 `3` 次；PTL 动态超时 `clamp(round(max(est, actual) * 1.5), 600s, 3600s)`；单轮不可压缩归因阈值 `Oos = 0.8` |

---

## 四、核心处理机制与数据流

### 4.1 消息分组、轮次阶梯与边界切片

1. **API 轮次原子分组（`oCt` / `wee`）**：先 `mr()` 切到最后 `compact_boundary` 之后并过滤 `progress`，再仅在遇到新 `assistant`（`message.id` 变化、非 `resumedFromIncompleteThinking`、且当前组非空）时开新组。挂起未闭合 `tool_use` 时的 API 错误消息与 display-only 消息均并入当前组，确保配对完整。
2. **Reactive 轮次阶梯（`pwr`）**：
   - 默认保留末尾至少 1 组（或按 `keptTailTokens` 预算保尾，遇未知大小文档停止扩展；次新组 `<= 15,000` tokens 且含真实用户消息可一并保留）。
   - 发生 413/PTL 时解析报错中的 `actual > limit` 差值 `gap`：首次 413 用 `serverTokensPerEstimate = max(1, (actual - sysTokens) / msgTokens)` 标定真实膨胀系数；从待摘要尾部反向累加估算 token 达到 `gap` 来递增保尾组数（若步进覆盖 `n - 1` 组则折半）；无 `gap` 时按待摘要总量 10% 步进。
   - 若步进至待摘要前缀不含任何 `assistant`，转入 `summarize_all` 兜底模式：先剥媒体（`C6`）→ 尝试仅摘要首轮（`I4n`）→ 最多 3 次剔除大工具结果（替换为 `[Tool result left out: ...]`）→ 最多 3 次头部整组丢弃（`Whe`）。
   - 在 rapid-refill 状态下触发 blocking 且首轮阶梯成功后，若开启 `summarizeKeptRounds`，自动对 `[summary, ...keptToSummarize]` 再做一次二次摘要以消除抖动。
3. **Last-Resort 尾问保真（`Vbt` / `AF`）**：定位最后一条有效 `assistant` 或非虚拟 `tool_result` 之后尚未得到回答的真实用户消息，拆入 `toKeep`，避免压掉用户刚发出的问题。

### 4.2 压缩请求构造与降级回退

- **主路径（`runForkedAgent`）**：复用主会话完整前缀与工具定义；`querySource: "compact"`、`maxTurns: 1`、`canUseTool` 拒绝全部工具、`skipTranscript: true`、`skipCacheWrite: true`；流式消费推送 `compact_progress` 与 `response_length` 进度。若响应缺失完整 `<summary>...</summary>`，追加一次性纠偏提示（`qbt`）立刻重问 1 次。
- **非缓存回退路径（`I9n` fallback）**：当 fork 失败/空输出或 `stripNonEssential = true` 时，切换极简 system prompt（`"You are a helpful AI assistant tasked with summarizing conversations."`）、关闭 `enablePromptCaching`、强制执行 `C6` 剥离所有图片/文档为 `"[image]"` / `"[document]"`；`stripNonEssential = true` 时再执行 `Wvs` + `Gvs` 将所有 `tool_use.input` 字符串与 `tool_result.content` 截断到 `100` 字符并清空 `tools`。

### 4.3 压缩 Prompt 结构与输出解析清洗

1. **三套模板**：
   - 全量模板 `l4n`：强约束纯文本禁调工具（`i4n`）+ `<analysis>` 草稿区（支持 `no_summary_scratchpad` 模型省略）+ **9 个固定章节**（`1. Primary Request and Intent`、`2. Key Technical Concepts`、`3. Files and Code Sections`、`4. Errors and fixes`、`5. Problem Solving`、`6. All user messages`、`7. Pending Tasks`、`8. Current Work`、`9. Optional Next Step` 含最近消息逐字引用）。
   - 局部压缩模板 `Eas`（`direction = "from"`，摘要前缀之后）与 `vas`（`direction = "up_to"`，摘要早期供后续衔接，第 8/9 节改为 `Work Completed` 与 `Context for Continuing Work`）。
   - 动态追加段落：非用户任务说明（`bas`）、跨会话投递隔离说明（`Tas`）、被省略工具结果禁臆测警告（`m4n`）、用户 `/compact <text>` 与 `PreCompact` hook 合并后的 `Additional Instructions`。
2. **输出清洗与包装（`Bie` / `Gbt` / `mOi` / `Nhe`）**：
   - 先转义伪造的 `<tools-used-before-summary>` 标签；若 `<analysis>...</analysis>` 位于 `<summary>` 之前则整段剥离丢弃；提取 `<summary>` 内容改写为 `Summary:\n...` 并折叠多余空行。
   - 头部拼接续接声明（`"This session is being continued from a previous conversation that ran out of context..."`），按需附加工具清单、完整 transcript 文件路径、头部截断/工具留空警告、REPL 绑定状态、保尾消息时序说明（`n4n`）及自动续跑静默指令（`h4n` + `Bbt`）。

### 4.4 压缩后消息重组与边界元数据

- **`compact_boundary` 系统消息（`zcn` / `qho`）**：
  - 携带 `uuid`、`logicalParentUuid`（指向压缩前最后一条入链消息）、`compactMetadata`（`trigger`、`preTokens`、`postTokens`、`durationMs`、`cumulativeDroppedTokens`、`precomputed`、`preCompactDiscoveredTools`、`preCompactArtifactReadVersions`、`preCompactOrganizations`、`runningTurnSends`、`denyLists`、`preservedMessages: { anchorUuid, uuids, allUuids }`）。
- **摘要消息**：`type: "user"`、`isCompactSummary: true`、`isVisibleInTranscriptOnly: true`，经 `f0i` 继承原 turn provenance（是否人类发起、`promptId`、`withdrawnTools` 等）。
- **工作视图 vs 落盘流分离**：
  - 模型工作数组 `bJ`：`[boundaryMarker, ...summaryMessages, ...(replacement ?? []), ...messagesToKeep, ...attachments, ...hookResults]`。
  - Transcript 追加流 `kOi`：刻意不含 `messagesToKeep`，避免把已落盘的保尾消息重复写入 JSONL。

### 4.5 压缩后上下文确定性重注入（`XWe`）

压缩后先重置 `readFileState`、stickyBetas 缓存、system prompt section 缓存与内存选择器，再通过 `XWe` 重建并注入以下附件（若 `XWe` 整体抛错，由 `zas` 降级仅恢复 plan_mode、peer handback、auto-mode/goal 与核心附件）：

| 恢复项 | 预算与规则 |
| --- | --- |
| 最近读取文件 & Saved Artifacts (`Vvs`) | 按 `timestamp` 倒序排除保尾已读与内存文件；最多 **5 个普通文件 + 5 个 artifacts（仅路径）**；单文件上限 **`5,000` tokens**；总预算 **`50,000` tokens** |
| 已调用 Skills & MCP Skill (`Xvs`/`rEt`) | 按 `invokedAt` 倒序排除保尾已有；单 skill 上限 **`5,000` tokens**；总预算 **`25,000` tokens**；被截断/挤出项写入 `skillsToReload` 提醒 |
| Plan 文件与 Plan Mode (`Yvs`/`sEt`) | 重注入完整 `planContent` 引用与 `plan_mode` full reminder |
| 活跃后台 Agent / Bash 任务 (`tRs`/`nRs`) | 注入未回收 `local_agent` 状态与运行中 `local_bash`（`command <= 500` chars、`description <= 200` chars） |
| 未消费 Peer Handback (`dEt`/`uEt`) | 总预算 **`50,000` chars**（单条保底 `4,000` chars），超限落盘 `<persisted-output>` |
| 延迟工具 / 目录 / 环境 / 身份 | 依次恢复 `DeferredToolsDelta`（利用 `preCompactDiscoveredTools`）、`AgentListing`、`SkillListing`、`McpInstructions`、`McpDroppedTools`、`SandboxInstructions`、环境与模型身份重申 |
| 活跃目标与 Hooks | 恢复 `activeGoal`、auto-mode 状态、auto-mode classifier 跳过工具提醒，并执行 `SessionStart(source: "compact")` hooks |

### 4.6 持久化、快速回放与 Precompute Sidecar

- **快速尾部扫描（`shared-runtime.js:21665-21955`）**：读取 JSONL 时直接用 Buffer 字节搜索 `'"compact_boundary"'`。若该边界无保尾消息，直接丢弃之前全部行偏移；若有 `preservedMessages`，从边界向前按 64 行为步长反向回读最多 **2,048 行**捞回保尾 UUID 及其祖先链，找不齐才回退全量扫描。
- **物理日志 GC**：JSONL `>= 5 MiB` 时保留最后边界之后全部行 + 保尾引用行及对应 file-history 快照 + last-wins 元数据行，回收更早行。
- **Precompute 严格一致性校验（`ZBn` / `u3s` / `Nt`）**：Resume 复水核对 `sessionId`、7 天有效期、`precomputedAtUuid` 仍在链上、未缩水超 50%；消费换入前核对覆盖消息未变、无未见回复、无 hook 改写、所有保尾 UUID 完好，且换入后 `postSwapTokens < threshold`（否则拒绝换入并重算）。

### 4.7 子 Agent、Hooks 与异常边界

- **子 Agent**：继承父会话 `autoCompactWindow` 并受自身定义的 `ceiling` 钳制；Fork 子 Agent 可向父会话借用预计算摘要（`borrowFrom`），不重复拷贝主历史；跳过估算期预计算、终轮预计算及 `after_turn`/`beside_turn`/idle 压缩；辅助查询（`prompt_suggestion`/`away_summary`/`agent_summary`/`hook_prompt` 等）全部跳过压缩。
- **Hooks 与插件中间件**：
  - `PreCompact`（默认 10 分钟超时，输出截断 10,000 chars）可注入 `newCustomInstructions` 或 `blockedBy` 拦截压缩；但当 `requestCannotGoOut === true`（413/blocking 导致请求完全无法发出）且开启远端强制旗标时，无视 hook 拦截强制压缩。
  - `PostCompact` 接收摘要，非 abort 异常不阻断主流程。
  - `session.compact`（`ZOi`）允许插件跳过或直接提供替换消息。
- **单轮不可压缩诊断（`gil`）**：分组 `< 2` 且撤回 PDF/`@`文件/落盘 prompt 均失败时，按 `conversationEst >= actual * 0.8` 区分「单轮对话自身过大」与「system prompt/tools 固定开销过大」并报错退出。

---

## 五、关键源码模块索引

| 模块路径 | 核心符号与行号 | 职责 |
| --- | --- | --- |
| `src/agent/query-runtime.js` | `jkl`(10374), `ks`(7466), `Ry`(9227), `M_s`(10555), `AOi`/`e1n`(10682,12481), blocking(11251), PTL(12830-13132), `Th`(13351) | 主循环压缩调度、PTL 恢复链、多 Pass、回合末/闲置接入 |
| `src/runtime/shared-runtime.js` | `Cf`/`vfo`/`oXr`(43524-43580), `QGe`/`Kyr`/`Ysl`(56613-57687), `AUe`..`mwt`/`JS`/`bse`/`ik`(57946-58481), `YVn`(62070), `l4n`..`pwr`/`jho`/`yOi`(65492-67394), `runForkedAgent`(70389), `O_s`/`Ecl`/`I9n`/`XWe`(74715-76356), `M_s`/`precompact.json`(76357-77910), JSONL 扫描与 GC(11645,17522,21665) | 窗口阈值、估算、Microcompact、Prompt、Reactive/全量/局部压缩、预计算、状态恢复、持久化与回放 |
| `src/api/public/createContextHintController.js` | `createContextHintController`(747), `A=75000`, `S=5` | 服务端协同 `context_hint`（HTTP 422/424）微压缩 |
| `src/_unclassified/chunk-mb5gygac.js` | `hb=50000`, `t0e=200000`, `lU=2000`, `hV`, `Pe`, `De`, `jkl` | 工具结果落盘与单轮聚合预算 |
| `src/_unclassified/chunk-fsawyn72.js` + `chunk-5ffnq7dm.js` | `bytesPerTokenForModel`(19880), `pG`/`hk`/`S$r`(20506-20768) | 模型目录、1M 窗口解析与输出上限 |
| `src/_unclassified/chunk-5a4ehrha.js` + `chunk-9y6ef7q8.js` | `m`/`Wl`/`Hve`/`SBi`, `E0`/`WCe`/`r0t` | Unicode 分段 BPE 估算、图片/PDF 估算、API usage 提取 |
| `src/runtime/shared-functions/_unclassified/scc_*.js` | `wee`, `oCt`, `Dht`, `q2`, `dPe`, `Wbt`, `Gbt`, `mOi`, `zcn`, `bJ`, `kOi`, `Dfo`, `eos`, `OGn`, `oHn`, `lto` | 原子分组、Usage 锚点、PTL 解析、摘要标签剥离、边界构造、抖动熔断 |
