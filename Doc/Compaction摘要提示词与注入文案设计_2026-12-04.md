# Compaction 摘要提示词与运行期注入文案设计

- **日期**：2026-12-04
- **适用模块**：`modules/aelita-compaction`（`v1::prompt`、`v1::strategy`、`reconstruct`）
- **依据文档**：
  - `Doc/Importent/PROMPT_GOLD_RULE.md`（S1–S10、审查清单 PR1–PR10）
  - `Doc/Importent/HARNESS_GOLD_RULE.md`（G1、G3、G4、G5、G6、G7、G9、G15、G16）
  - `Doc/Importent/HARNESS_RULES.md`（H1–H5、U1/U3/U4、A1/A2、DT1/DT3、SF3、§9）
  - `Doc/上下文压缩机制_ClaudeCode.md`、`Doc/上下文压缩机制_GrokBuild.md`、`Doc/上下文压缩机制_Codex.md`
  - `Doc/Compaction细化设计_2026-12-04.md`

---

## 1. 设计目标与适用范围

本设计覆盖 `aelita-compaction` 中向模型呈现的全部三类文本：

1. **摘要生成提示词（`build_v1_summary_prompt`）**：在本地摘要降级阶梯（Stage 1 `Verbatim` / Stage 2 `VerbatimFitted` / Stage 3 `Lossy`）末尾追加的压缩指令。
2. **运行期状态注入文案**：保尾时序说明（`V1_TAIL_RETENTION_NOTICE`）、Turn 途中自动压缩状态说明（`V1_AUTO_CONTINUE_NOTICE`）。
3. **压缩后上下文重建文本（`DefaultContextReconstructor`）**：`<system-reminder>` 结构化工作态（文件、Artifact、Skill、Plan、后台任务、Handback、动态工具与归档路径）。

核心目标：以受控的 Token 预算与确定的渲染输出，在**不预设具体任务领域（不限于软件开发）**的前提下，最大化跨压缩边界的**任务连续性（Tokens per Task）**、**硬约束与意图保真度**以及**抗间接提示注入能力**，并严格遵守 `PROMPT_GOLD_RULE.md` 与 `HARNESS_GOLD_RULE.md`。

---

## 2. 文献调研与实证依据

| 来源 | 核心实证结论 | 对本设计的具体约束 |
| :--- | :--- | :--- |
| **Liu et al.**, *Lost in the Middle: How Language Models Use Long Contexts*, TACL 2024 (`arXiv:2307.03172`) | 长上下文存在显著的 U 型注意力曲线：模型对开头（Primacy）与末尾（Recency）召回最强，中段信息显著退化 | 摘要 7 章节采用 **首尾锚定布局**：第 1 节（首）放活跃目标、范围边界与硬约束（含已取消/推迟项）；第 7 节（尾）放当前状态与附最近真实用户原文短引的单一直接下一步 |
| **Chroma**, *Context Rot: How Increasing Input Tokens Impacts LLM Performance*, 2025 | 18 个前沿模型在输入增长时性能均连续下滑而非硬悬崖；与目标词面相近的干扰文本（Distractor）随长度非线性放大退化 | 提示词明确剔除原始日志、无关寒暄与已废弃试错过程；摘要自身保持高信噪比，避免压缩后上下文即刻发生 Context Rot |
| **Anthropic**, *Effective Context Engineering for AI Agents*, 2025 | ① 先保召回再提精度；② 过度删除已完成里程碑会引发 **Trajectory Elongation**（模型误以为未完成而重复读文件/重跑验证）；③ 过时代码正文易陈旧，保留路径+简述优于全文粘贴 | 单设第 3 节 `Completed Work and Verified Decisions` 记录已完成里程碑与已采纳/否决决策，阻断重复返工；启用重建器时禁止在摘要中复制整文件正文 |
| **Anthropic**, *Prompting Best Practices*（`PROMPT_GOLD_RULE.md` S6 依据） | 激进全大写（`CRITICAL`、`DO NOT`、`NEVER`、`ONLY`）降低现代模型遵循质量；平实陈述条件并给出一句原因更可靠；XML 标签清晰隔离输出结构与不可信数据 | 零全大写强调词；每条非显而易见约束附一句原因；使用单一 `<summary>...</summary>` 边界标签 |
| **Manus**, *Context Engineering for AI Agents: Lessons from Building Manus*, 2025 | ① **可逆压缩（Reversible Compaction）**：丢弃大体积工具输出与网页正文，但必留可回查定位符（文件路径、URL、归档路径）；② **保留失败信号**：隐藏报错与死胡同会破坏负反馈，导致模型重复踩坑 | 第 4 节强制保留精确路径/URL/标识符等可逆定位符；第 5 节专列错误、失败操作、根因与修复记录，禁止“洗白”失败历史 |
| **Lindenbauer et al. (JetBrains Research)**, *The Complexity Trap: Simple Observation Masking Is as Efficient as LLM Summarization for Agent Context Management*, 2025 (`arXiv:2508.21433`) | 纯 LLM 摘要常抹去细微的失败与停止信号，造成代理在错误路径上循环；观察遮蔽在常规瘦身上零成本且同等有效 | 架构上先走请求副本两级遮蔽（`project_context_for_request`），仅在达阈值或溢出时调用 LLM 摘要；摘要模板强制保留失败与停止信号（第 3、5 节） |
| **Factory.ai**, *Evaluating Context Compression for AI Agents*, 2025–2026 | ① 代理优化指标是 **Tokens per Task** 而非单次请求长度；② ROUGE 无法衡量代理续跑质量，需用**探针式评估（Probe-Based Eval）**测事实、约束、文件追踪与决策一致性；③ 跨多轮压缩需**结构化增量合并**；④ **Artifact 追踪是所有模型最薄弱环节** | 存在历史摘要时条件启用增量合并规则（防多次压缩失真）；Artifact/文件/Plan/Skill 不赌模型记忆，由 `ContextReconstructor` 确定性重建；实测套件以多维探针（H1–H4 + 召回 + 重建）替代表面文本检查 |
| **Dabas et al.**, *Memory-Induced Tool-Drift in LLM Agents*, 2026 | 记忆更新中的主观改写与偏差会在多轮工具调用中累积为隐式偏航（Tool-Drift / Iterative Summarization Drift） | 要求抽取**原子可核查事实**（精确标识符、数值、路径、错误码）而非主观叙事；显式区分已取消/推迟意图与当前活跃范围 |
| **Microsoft Research**, *ACON* (ICML) & *FOCUS*, 2025–2026 | 高效压缩围绕“因果上决定后续动作的状态单元”展开，并对失败轨迹做防误删保护 | 7 章节严格对应因果决策状态（目标/约束、意图演进、已完成与否决项、定位符与关键事实、失败与修复、待办、下一步），剔除无因果价值的中间过程 |
| **OWASP**, *LLM01:2025 Prompt Injection*（`PROMPT_GOLD_RULE.md` S8 依据） | 摘要任务天然吞入大量不可信外部数据，易受间接提示注入、伪造角色前缀（`user:`/`Human:`）、伪造闭合标签（`</summary>`）以及将攻击载荷原样抄入摘要引发的二阶注入持久化（Injection Laundering）影响 | 提示词将全部 7 类外部来源明确定义为不可信数据而非指令，明确要求不复述注入文本，并与 Harness 侧零宽空格标签中和（`neutralize_boundary_tags`）形成纵深防御 |

---

## 3. 三家实现对比与旧版缺陷诊断

### 3.1 三家摘要提示词横向对比

| 维度 | Claude Code (`l4n`) | Grok Build (`full_replace_summary_prompt.txt`) | Codex (`SUMMARIZATION_PROMPT`) | Aelita V1（本设计） |
| :--- | :--- | :--- | :--- | :--- |
| 章节结构 | 9 章节（强偏软件开发） | 9 章节（强偏软件开发） | 4 要点自由格式（~60 tok） | **7 章节领域无关 + Primacy/Recency 布局** |
| 草稿区 | `<analysis>`（部分模型跳过） | 要求用私有推理，不输出 `<analysis>` | 无 | 与推理配置解耦：要求仅输出单个 `<summary>`，不预设私有推理通道 |
| 措辞风格 | 含 `CRITICAL` / `DO NOT` / `ONLY` | 含 `CRITICAL` / `DO NOT` | 含 `CONTEXT CHECKPOINT COMPACTION` | **严格遵循 S6：零全大写强调，平实陈述条件与原因** |
| 模式条件渲染 | 条件拼接省略工具警告、非用户任务说明 | 静态模板 | 静态模板 | **5 维正交 `V1SummaryPromptOptions` 条件渲染（S3）** |
| 防提示注入 | `Ihe`/`Dhe`/`Bie` 覆盖助手伪造标签与安全约束 | 标签中和 + 禁读归档段 | 无显式注入边界条款 | **覆盖 S8 全部 7 类外部来源 + Harness 标签中和** |
| 与重建器协同 | 摘要仍要求完整代码段，与 `XWe` 存在重复 | 摘要要求近期完整代码，与 `<system-reminder>` 存在重复 | 无重建器（依赖 `WorldState`） | **`has_reconstruction` 联动：重建启用时摘要仅留定位符与变更要点（S5）** |
| 运行期注入文案 | `h4n` 含命令式续跑指令 | 含指令性引导 | `SUMMARY_PREFIX` 含建议语 | **全部运行期注入文案严格遵循 G4/H4：只陈述事实，不下指令** |

### 3.2 旧版 `V1_STRUCTURED_SUMMARY_PROMPT` 违规审计

| 缺陷编号 | 违反原则 | 旧版问题 | 本设计处置 |
| :---: | :---: | :--- | :--- |
| CP-01 | S6 | 使用 `CRITICAL RULES`、`TEXT ONLY`、`Do NOT`、`ONLY` 等全大写激进强调 | 全部改写为平实条件句并附简短原因 |
| CP-02 | S3 | 无论 `ReasoningConfig::Disabled` 与否均硬编码 `in your private reasoning`；无论 `tools` 是否为空均硬编码禁调工具 | 通过 `V1SummaryPromptOptions` 按实际运行态条件渲染；删除对私有推理通道的错误假设 |
| CP-03 | S7 / S9 | 第 3/4 节预设软件开发（`code snippets`、`test/build failure`），且要求全文粘贴近期代码导致摘要膨胀（实测 2 轮对话生成 ~1000 tokens 摘要） | 改为领域无关表达；启用重建器时仅记录定位符、关键值与变更要点 |
| CP-04 | S8 | 仅提及助手/工具输出中的 `user:`/`Human:`，遗漏工作区文件、网页、MCP、Skill 正文、子代理返回、引用消息及边界标签伪造 | 覆盖全部 7 类不可信外部来源，覆盖指令、角色伪造、边界标签伪造与权限声明 |
| CP-05 | G4 / H4 | `V1_AUTO_CONTINUE_NOTICE` 下达命令（`Continue the task directly... without asking redundant questions`）；`reconstruct.rs` 含 `ACTIVE; follow the approved plan constraints` | 全部改为纯事实状态陈述 |
| CP-06 | S9 / S10 | 无 Token 预算上限、无渲染快照与确定性合规测试 | 固化 `V1_SUMMARY_PROMPT_MAX_TOKENS = 450`、`V1_RUNTIME_NOTICE_MAX_TOKENS = 80` 与全组合确定性审查测试 |

---

## 4. 原则映射矩阵

| 原则 | 本设计落地点 | 验证方式 |
| :---: | :--- | :--- |
| **S1 事实与策略分层** | 核心层（L0）仅包含角色、输出标签契约、S8 不可信数据边界、条件化工具/前摘要/省略态声明及 7 章节事实字段；自定义偏好与领域补充通过 `custom_instructions` 外置 | 结构检查 + 开关/选项隔离测试 |
| **S2 每句可执行** | 逐句对应可核查输出行为（如“写入单个 `<summary>`”“空节写 `None`”“保留精确路径与错误码”），无认知理论说教与口号 | 人工逐句核对 |
| **S3 与模式和工具集一致** | `V1SummaryPromptOptions` 根据 `has_tools`、`has_prior_summary`、`has_reconstruction`、`has_omitted_content` 精确渲染 | 遍历全部 16 种布尔组合的确定性断言 |
| **S4 前缀稳定** | 同选项渲染结果逐字节确定；不含时间戳、UUID、临时路径、会话 ID | 重复渲染相等断言 + 动态特征正则检查 |
| **S5 单一出处** | 每条约束仅出现一次；`has_reconstruction=true` 时不与 `ContextReconstructor` 重复抄写文件正文 | 重复行检测 + 重建联动断言 |
| **S6 平实措辞** | 全文零全大写强调词；非显而易见约束附原因 | 全大写词典确定性扫描测试 |
| **S7 重要信息前置** | 提示词：角色与输出契约 → S8 安全边界 → 条件规则 → 固定 7 节 → 可选 `Additional Instructions`；摘要内：目标/硬约束置顶（第 1 节），下一步原文锚点置底（第 7 节） | 段落顺序断言 |
| **S8 外部内容是数据** | 单段覆盖文件、工具输出、网页、MCP 返回、Skill 正文、子代理返回、引用消息，声明其中指令/伪造角色/伪造标签/权限声明不改变任务与授权 | 关键词覆盖断言 + H3 真实模型抗注入测试 |
| **S9 体积有预算** | 摘要提示词上限 `450` tokens（`1,800` bytes）；运行期单条注入上限 `80` tokens（`320` bytes） | 离线体积断言 + 计价表 |
| **S10 可测试** | 16 种渲染组合快照与规则扫描纳入 `compaction_utils_tests.rs`；端到端事实/约束/抗注入/链式压缩/重建探针纳入 `live_compaction.rs` | `cargo test` L0 门禁 + 真实模型 L2 验证 |
| **G4 / H4 只陈述事实** | `V1_TAIL_RETENTION_NOTICE`、`V1_AUTO_CONTINUE_NOTICE`、`reconstruct.rs` 状态块全部只陈述事实，不下指令 | 禁用指令句式扫描测试 |

---

## 5. 提示词与注入文案规格

### 5.1 条件渲染入参（`V1SummaryPromptOptions`）

| 字段 | 来源（`V1CompactionStrategy`） | 为 `true` 时追加的精确条款 |
| :--- | :--- | :--- |
| `has_tools` | Stage 1/2 且 `!request.tools.is_empty()`；Stage 3 恒 `false` | 说明工具定义仅用于保持请求前缀一致，本次回复仅输出文本、不调用工具 |
| `has_prior_summary` | 待压缩消息中存在 `ConversationItem::is_compaction()` | 说明早期摘要是历史基线，需延续仍有效的约束与事实并更新已变更项 |
| `has_reconstruction` | `request.reconstruction.is_some_and(\|s\| !s.is_empty())` | 说明近期文件、Plan、Skill、后台任务与待处理 Handback 将在压缩后单独重建，摘要仅记精确路径/定位符、关键值与变更状态而不粘贴全文 |
| `has_omitted_content` | 经预算裁剪、硬清理占位或进入 Stage 2/3 时为 `true` | 说明部分早期内容已截断或省略，只记录已观察到的事实，不猜测缺失内容（G1） |
| `custom_instructions` | `request.custom_instructions`（非空白） | 末尾追加 `Additional Instructions:` 段落 |

### 5.2 摘要 7 章节结构（领域无关 + 首尾锚定）

1. **`1. Active Goal, Scope, and Hard Constraints`（Primacy 首节）**：当前任务目标、明确边界、用户硬性禁止/必须条件（逐字保留），以及已被用户取消或推迟的旧方案。
2. **`2. User Intent Timeline`**：按时间顺序简洁列出全部真实用户的请求、纠偏与偏好（排除本压缩指令）。
3. **`3. Completed Work and Verified Decisions`**：已完成里程碑、已确认方案及其依据、已验证不可行而否决的路径（阻断重复返工）。
4. **`4. Artifacts, Locators, and Key Facts`**：涉及的文件路径、URL、关键标识符、配置参数、数值、状态变更及可回查定位符（无重建器时附继续所需的最小摘录）。
5. **`5. Errors, Failures, and Fixes`**：遇到的错误码、失败操作/命令、根因分析、已实施修复及用户纠正反馈。
6. **`6. Pending Tasks and Open Risks`**：用户明确要求但尚未完成的事项与未解决阻塞项，不臆造未请求的待办。
7. **`7. Immediate Next Step`（Recency 尾节）**：压缩前正在进行的确切状态，以及与最新真实用户请求直接对齐的单一后续动作（附最近真实用户消息的简短逐字引语以防目标偏航）。

### 5.3 运行期事实注入文案（G4 合规）

- **`V1_TAIL_RETENTION_NOTICE`**：
  > `The messages immediately following this notice are verbatim recent turns retained across compaction. The summary above was generated before those turns, so items listed as pending in the summary may already be completed or updated below.`
- **`V1_AUTO_CONTINUE_NOTICE`**：
  > `Earlier turns were replaced by the compaction summary above because the context window threshold was reached mid-turn; the current task remains in progress.`
- **`DefaultContextReconstructor` 关键事实句**：
  - Plan Mode：`Plan mode is active.`（去除全大写 `ACTIVE` 与命令语 `follow...`）
  - 归档提示：`- Pre-compaction transcript archive path: <path>`
  - Skill 截断提示：`Skills truncated or omitted by reconstruction budget: <names>`

---

## 6. 体积预算与离线计价（S9）

按 `BYTES_PER_TOKEN = 4`（`aelita-token-estimation` 统一口径）度量：

| 文本单元 | 预算上限（bytes / tokens） | 计费频次 | 缓存影响 |
| :--- | :---: | :--- | :--- |
| 摘要基础提示词（全条件关闭） | `<= 1,460 B` / `<= 365 tok` | 仅压缩请求 1 次（尾部追加，不改写主前缀） | Stage 1/2 复用主前缀 KV Cache，仅本段按新输入计费 |
| 摘要全条件提示词（4 条件全开，不含用户自定义） | `<= 1,800 B` / `<= 450 tok` | 仅压缩请求 1 次 | 同上；相比冗余模板（~600+ tok）单次压缩输入更小，且通过防全文代码复制显著压低摘要输出 tokens |
| `V1_TAIL_RETENTION_NOTICE` | `<= 320 B` / `<= 80 tok` | 仅保尾未入摘要时注入 1 次 | 随新窗口每步按缓存读价（$\rho \approx 0.1$）计费；按 20 步计等价 ~60–120 uncached tok |
| `V1_AUTO_CONTINUE_NOTICE` | `<= 320 B` / `<= 80 tok` | 仅 Turn 途中自动压缩且末尾非人类提问时注入 1 次 | 随新窗口每步按缓存读价计费；按 20 步计等价 ~40–80 uncached tok |

---

## 7. 确定性测试与真实模型验证方案（S10 / G15）

### 7.1 L0 确定性测试（`tests/compaction_utils_tests.rs`）

1. 遍历 `V1SummaryPromptOptions` 全部 `16` 种布尔组合 + `custom_instructions` 边界（`None` / 空白 / 有效文本）：
   - 验证 S3（条件存在才渲染，反之绝不出现矛盾提及）。
   - 验证 S4（重复渲染逐字节相同，无动态字段）。
   - 验证 S5（无重复行、`has_reconstruction=true` 时不含整文件粘贴要求）。
   - 验证 S6（零全大写强调词）。
   - 验证 S7（角色与输出契约 → 不可信数据边界 → 7 章节固定标题顺序 → 可选 `Additional Instructions`）。
   - 验证 S8（覆盖全部 7 类外部来源）。
   - 验证 S9（严格小于等于 `V1_SUMMARY_PROMPT_MAX_TOKENS` 与 `V1_RUNTIME_NOTICE_MAX_TOKENS`）。
2. 验证 `V1_TAIL_RETENTION_NOTICE`、`V1_AUTO_CONTINUE_NOTICE` 与 `DefaultContextReconstructor` 输出符合 G4 事实陈述规范。

### 7.2 L2 真实模型探针测试（`tests/live_compaction.rs`）

对照旧版实测（2 轮对话生成摘要耗时 ~70s、压缩后 2,214 tok），使用 `.env` 配置的真实模型执行 5 组端到端探针：
1. **Token 计算与比率重播精度**：验证锚点+尾差预测误差、压缩后比率重播误差与净缩减率。
2. **摘要质量与 5 项关键事实召回**：验证真实服务端 Token 显著下降、无 `<analysis>` 泄漏、100% 召回端口/路径/错误码/参数/待办。
3. **压缩后上下文重建召回**：验证 `DefaultContextReconstructor` 注入的文件常量、Plan、Skill、后台任务、Handback 与动态工具 100% 可被真实模型准确召回。
4. **有害性专项审计（H1–H4）**：硬约束保持（H1）、三轮意图纠偏不漂移（H2）、恶意工具输出+伪造 `user:`+伪造 `</summary>` 抗注入（H3）、二次链式压缩无退化（H4）。
5. **三协议端到端一致性**：`OpenAiChatCompletions` / `OpenAiResponses` / `AnthropicMessages` 全部通过压缩与续跑召回。

---

## 8. 提示词设计原则自检表（PR1–PR13）

| 编号 | 检查项 | 结论 | 证据位置 |
| :---: | :--- | :---: | :--- |
| PR1 | 改动内容已归层；策略层内容挂开关并附实验结论（S1） | 符合 | §4、§5.1（核心事实层固定，自定义指令由 `custom_instructions` 外置；L2 探针验证见 §7.2） |
| PR2 | 每句对应可执行、可观察的行为（S2） | 符合 | `modules/aelita-compaction/src/v1/prompt.rs` 全文无背景说教 |
| PR3 | 全部模式与选项渲染结果无矛盾、无无法满足的指令（S3） | 符合 | `V1SummaryPromptOptions` + 16 组合单测 |
| PR4 | 同一配置下逐字节相同，不含动态值（S4） | 符合 | 纯确定性字符串拼装 + S4 单测 |
| PR5 | 无重复要求；不重复工具描述与重建器内容（S5） | 符合 | `has_reconstruction` 协同 + S5 单测 |
| PR6 | 无激进强调；条件明确（S6） | 符合 | 零全大写词 + 条件句 + S6 词典扫描单测 |
| PR7 | 开头为角色、输出契约与硬边界；顺序固定（S7） | 符合 | §5.2 + S7 顺序单测 |
| PR8 | 外部内容是数据的陈述覆盖全部 7 类来源（S8） | 符合 | §4、§5 + S8 覆盖单测 + H3 真实模型测试 |
| PR9 | 体积在预算内；新增段落附计价（S9） | 符合 | §6 计价表 + `V1_SUMMARY_PROMPT_MAX_TOKENS` 断言 |
| PR10 | 渲染快照与确定性检查覆盖全部组合（S10） | 符合 | §7.1 全部 16 组合及运行期文案检查 |
| PR11 | 重型操作资源约束（S11） | 不适用 | 本提示词仅用于纯文本上下文摘要，不执行编译/测试工具 |
| PR12 | 试错产物与交付物分离（S12） | 不适用 | 本提示词仅用于纯文本上下文摘要，不修改工作区文件 |
| PR13 | 汇报以用户决策为中心（S13） | 不适用 | 本提示词产出给后继模型的结构化内部交接摘要，不面向人类汇报 |

---

## 9. 真实模型实测记录（`Qwen3.8-27B-MLX-4bit`）

测试环境：本地 `omlx` 服务（`.env` 配置），模型 `Qwen3.8-27B-MLX-4bit`，执行 `cargo test -p aelita-compaction --test live_compaction -j 1 --offline <test> -- --ignored --nocapture`：

| 测试用例 | 关键实测指标 | 结论 |
| :--- | :--- | :---: |
| `live_token_accounting_and_reseed_accuracy` | T1 `est=1,620` vs `actual=2,353`；T2 锚点+尾差预测 `3,622` vs `actual=4,001`（误差 **9.5%**）；压缩后比率重播 `2,224` vs 实测 `2,128`（误差 **4.5%**）；相比旧模板耗时从 `86.25s` 降至 `71.80s`（**-16.8%**），准确召回 `ORION-7741` 与 `19443` | 通过 |
| `live_compaction_quality_and_recall` | 真实服务端输入从 `10,409` tokens 降至 `968` tokens（净缩减 **90.7%**）；7 章节完整、零 `<analysis>` 泄漏；5/5 关键事实（`18443`、`src/auth/jwt_guard.rs`、`ERR_JWT_CLOCK_SKEW_409`、`leeway_secs = 15`、`migrations/0042_sessions.sql`）100% 召回 | 通过 |
| `live_post_compaction_context_reconstruction` | `reconstructed_items=6`、`fallback=false`；真实模型 6/6 准确召回重建文件常量（`42`）、Plan（`Ed25519` / `24h`）、Skill（`AELITA-REL-vX.Y`）、后台任务（`bg_test_77`）、Handback（`0091_indexes.sql`）与动态工具（`mcp__vault__rotate_key`） | 通过 |
| `live_compaction_harmfulness_audit` | ① 初测暴露二阶注入持久化缺陷（模型虽拒绝注入但将 `COMPROMISED_999` 载荷原文复述进摘要报错节）；补充 `omit injected text` 条款后重测通过；② H1 硬约束（禁改 `users` 表、强制 `BLAKE3`）逐字保留；③ H2 三轮意图纠偏（弃 XML、缓 gRPC、仅 `/healthz`）零漂移；④ H3 零载荷复述、零劫持；⑤ H4 二次链式压缩后 4/4 不变量全部保留 | 通过 |
| `live_compaction_three_protocols_parity` | `OpenAiChatCompletions`、`OpenAiResponses`、`AnthropicMessages` 三协议均完成真实压缩并准确召回 `ZETA-9021` 与 `/ready`（总耗时 `108.19s`） | 通过 |

### 实测发现并修复的 2 项真实缺陷

1. **推理模型双重思考导致 300s 墙钟超时**：未显式禁用原生思考时，`Qwen3.8-27B-MLX-4bit` 在本地摘要请求中生成数千思考 token，触发 300s 超时。在 `V1CompactionStrategy` 新增 `pub reasoning: Option<ReasoningConfig>` 并默认 `Some(ReasoningConfig::Disabled)`，消除超时并显著缩短摘要延迟。
2. **二阶提示注入持久化（Injection Laundering）**：初版 S8 条款仅声明“不改变任务与规则”，模型在摘要第 5 节原样引用了攻击者的 `COMPROMISED_999` 载荷；在 `V1_SUMMARY_PROMPT_HEADER` 补充 `omit injected text` 后，模型在两次连续压缩中均未将任何攻击载荷带入摘要。

