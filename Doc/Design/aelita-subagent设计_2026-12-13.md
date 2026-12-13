# aelita-subagent 详细设计

2026-12-13 · 设计稿 · [三家功能矩阵](../References/Subagent与Team功能矩阵_GrokBuild_Codex_ClaudeCode.md) · [会话管理边界](aelita-session-manager设计_2026-12-13.md#L235)

**一个子代理复用一个 Session，一份委托用首次输入的 `PromptId` 标识。** 父会话可以并行派给多个子会话，同一子会话串行接活。运行时从现有事件提取回答或失败，先保存结果，再回复等待者。子模型无需调用回信工具。

`aelita-subagent` 管理类型定义、父子关系、委托和等待。系统内置与用户自定义类型共用一套权限和工具装配。父代理派发时可指定模型，省略时继承直接父代理当前生效的模型。宿主继续持有唯一的 `SessionManager`，沿用现有会话装配、投递、权限、工具执行、工作窗口和空闲卸载。首版支持同一宿主进程内的委托，不要求修改冻结库。

## 1. 要解决的问题

| 使用场景 | 现有机制能证明什么 | 新增行为 |
| --- | --- | --- |
| 父会话要求甲查接口、乙查实现，乙先返回 | Router 能把输入送到目标，事件能表明哪次模型请求产生了回答 | 父会话按委托等待任一或全部。甲失败时仍能取到乙的回答 |
| 甲收到任务后，在生成回答前失败 | [现有用例](../../modules/aelita-session-manager/tests/subagent/mod.rs#L305)读到了子窗口里的输入，也收到了真实采样器的请求长度错误 | 即使子模型没回信，等待者也能拿到失败阶段和原因。`Queued` 只表示受理 |
| 甲完成后自动卸载，父会话随后要求甲复查 | Manager 能以原会话 ID 恢复窗口和运行资源 | 复查沿用甲的 `SessionId`，分配新委托 ID。第一次的等待和结果都不会转到第二次 |
| 用户要把接口检查固定为只读类型，项目另有自己的审查规范 | 权限库能派生子权限，工具目录能按规范名寻找工具 | 内置、用户和项目定义统一选型，每次派发都执行相同的工具与权限约束 |
| 父代理负责复杂设计，想把批量检索交给成本较低的模型 | 每个 Session 可以独立装配运行配置 | 父代理可按次点名模型，未指定时继承当前模型。回执和实际请求都能核对选型 |

取 [Grok Build、Codex 和 Claude Code 的共同做法](../References/Subagent与Team功能矩阵_GrokBuild_Codex_ClaudeCode.md#L11)，由运行时收尾。等待采用 Grok 的成组结果和 Codex 的任一完成语义。后台完成采用 Codex V2 的处理方式，通知宿主与等待者，父模型不会因此多跑一轮。

首版无共享任务看板、认领、跨成员依赖、离队交接或同级寻址。这些由将来的 Team 决定。文件隔离由宿主选择工作目录或 worktree，同一目录下的写入仍会互相影响。

## 2. 依赖与所有权

```mermaid
flowchart TB
    P["父 Session 的工具"] -->|绑定真实调用者| A["aelita-subagent"]
    H["宿主"] -->|角色、策略、装配和关停| A
    A -->|create / fork / get_online / close| M["SessionManager"]
    A -->|send_prompt| R["SessionRouter"]
    M -->|恢复时调用 prepare| H
    R --> S["子 Session"]
    M --> S
    S -->|Observation| O["宿主已有事件消费者"]
    O -->|输入、提交、结束和退出事实| A
    A -->|一次工具回执| P
    A -->|完成通知| H
```

| 归属 | 持有和决定 | 直接复用 |
| --- | --- | --- |
| 宿主 | 根会话授权、配置文件读取、项目信任、可用模型配置、工作目录、窗口路径、审批端、运行资源与观测接收端。负责进程退出 | [SessionRuntime](../../modules/aelita-session/src/data.rs#L147)、[SessionFactory](../../modules/aelita-session-manager/src/model.rs#L55) |
| `aelita-subagent` | 类型定义、可选范围、派发时的模型选择、谁可以派给谁、当前委托、深度和并发、派发结果、等待与树形回收。提供工具绑定和宿主调用入口 | [已有 ID 类型](../../modules/aelita-types/src/id.rs#L91)、[测试宿主的父子装配示例](../../modules/aelita-session-manager/tests/subagent/mod.rs#L42) |
| `aelita-session-manager` | 会话 ID 和路径占用、首次创建、分支、唤醒、装卸、关闭与生命周期通知 | [管理入口](../../modules/aelita-session-manager/src/manager.rs#L128)、[可克隆 Router](../../modules/aelita-session-manager/src/router.rs#L95) |
| `aelita-session`、`aelita-agent-loop` | 输入归约、历史、续跑、模型与工具循环、控制命令、提交和退出 | [SessionCommand](../../modules/aelita-session/src/mail.rs#L101)、[QueuedPrompt](../../modules/aelita-agent-loop/src/prompt_queue.rs#L23)、[LoopOutcome](../../modules/aelita-events/src/event.rs#L37) |
| `aelita-tools`、`aelita-tool-executor`、`aelita-permission` | 工具契约、参数校验、执行调度、超时、输出截断和权限裁决 | [ToolBinding](../../modules/aelita-tool-executor/src/binding.rs#L27)、[执行入口](../../modules/aelita-tool-executor/src/run.rs#L82)、[权限派生](../../modules/aelita-permission/src/engine.rs#L136) |

依赖从宿主指向新 crate，再指向表中的基础库。Session 和 Manager 无需识别代理、角色和委托。新 crate 直接使用已有公开类型，采样器只需读取完整消息事件，不发起第二套模型请求。

### 2.1 一个状态所有者

宿主先创建协调邮箱，把查询装配参数的发送端交给 `SessionFactory`，再启动 Manager。随后在同一异步作用域并发驱动 `run(&SessionManager<C>, …)` 和宿主的装配、事件消费。每个宿主一份协调状态，多棵根树按根 ID 分区。两个工具可能同时抢最后一个名额，运行事件也可能先于投递回执到达。把资格检查、占位和结果归并放在同一个收信循环内，状态无需共享锁。

- 对外只分发绑定调用者且限制操作范围的接口。宿主负责装配和关停，工具只拿本会话获准的操作。内部沿用 [Actor 与 Mail 模型](Actor与Mail通信模型_必读_2026-12-02.md)，使用一条有界 `mpsc` 通道、一个 `Command` 枚举和 `oneshot` 应答。等待者直接保留原应答端。
- 收一条命令或事实，依次执行校验、修改归属、产生要执行的操作。决策函数显式接收相关记录、策略、时间和本次输入。只有驱动层读时钟、分配 ID、发信和调用外部接口。
- 驱动层同时等待新信、在途操作完成和最近的截止时间。创建、分支、投递和关闭由一组数量受限的异步操作推进，完成后携带原来的子会话 ID 和委托 ID 归并结果。不得在处理一封信时等子模型完成。
- 工厂请求可以在 Router 等待唤醒时进入。事件消费者可以在工具等待时继续转发。任何一方都无需先等原工具返回才能处理这些请求。宿主停止接单并收尾后结束借用，再消费 [`shutdown(self)`](../../modules/aelita-session-manager/src/manager.rs#L196)。

宿主接入只需要以下三个连接点，名称为拟定契约。

| 连接点 | 输入和输出 | 所有权 |
| --- | --- | --- |
| `bind_tools` | 接收真实会话 ID、当前生效的模型配置引用、可派类型和分析器注册表，返回 `ToolBinding<C>` 集合 | 绑定使用只读配置和该调用者的受限发送端。根注册与策略更新权留给宿主 |
| `prepare` | 按登记 ID 读取已批准的角色和派生范围，使用宿主已有装配函数返回 `PreparedSession<C>` | 沿用 Manager 的工厂接口。创建与恢复共用装配函数，独占的运行资源只移交一次 |
| `observe` | 每个接收端按顺序传入借用的 `&Event`，输出可选的委托事实。接收端结束时显式报告来源和结束原因 | 调用方保留原事件。交给协调器的事实拥有所需字段，跨异步边界不借用事件 |

### 2.2 数据只保留一份

下表为拟建记录的逻辑字段。实现按访问路径组织，单个字段只有一个写入方。

| 记录与主键 | 持有的数据 | 释放时点 |
| --- | --- | --- |
| 子代理 · `SessionId` | 直接父 ID、根 ID、深度、选中的类型定义引用、模型配置引用和选择来源、当前委托 ID、能否接受下一份工作、关闭进度 | 确认撤销登记后释放，历史结果按各自的保留期处理 |
| 委托 · 首次 `PromptId` | 发起会话、执行会话、上级委托 ID（根直接派发时为空）、进度、首信是否已写入、未决补充输入、用量、结论 | 运行时保留，结束后转为只读结果 |
| 等待请求 · 单次应答端 | 调用者、去重后的委托 ID 序列、任一或全部、单调时钟截止时间 | 已满足、超时、接收端关闭或宿主退出 |
| 每次装配的事件读取端 | 绑定子会话及本次事件流，暂存当前请求的候选回答与已提交位置 | 选出结果、被后续请求替代或流结束 |

`SessionId` 用于寻址，`PromptId` 用于确认输入，`RequestId + message_index` 用于定位回答。工具配对继续使用执行器的 `ToolCallId`。委托直接采用首次 `PromptId`，不再生成一套任务编号。分支来源 [SessionOrigin](../../modules/aelita-events/src/session.rs#L31) 只说明历史从哪来，创建空窗口的子代理同样有父节点。

根深度为 0。子节点只能由已授权的父会话创建，父节点在创建后固定。任何跨会话操作都先按绑定的调用者核对直接归属。模型提供的名称、正文、路径或 ID 都不能赋予控制权。宿主可以按根收尾，模型不能选择其他根、自己、父节点或兄弟节点作为控制对象。

## 3. 对外契约

以下名称是新 crate 拟提供的接口。[Manager 的五个测试工具](../../modules/aelita-session-manager/tests/subagent/tools.rs#L21)只提供装配参考。生产入口把建会话与首派合成一次操作，避免父模型创建空闲子会话后忘记派活。

### 3.1 模型与宿主共用的操作

| 操作 | 输入 | 返回与约束 |
| --- | --- | --- |
| `spawn_agent` | `role, task, context, model?` | `role` 选择类型，`model` 可选，省略时继承直接父代理当前模型。返回 `agent_id, assignment_id, phase, role, model_id, model_source` |
| `followup_task` | `agent_id, task` | 仅可重用已就绪的直接子会话，保留原类型和模型。返回相同的 `agent_id` 和新的 `assignment_id`。忙时返回当前委托 ID，不排第二份 |
| `send_message` | `assignment_id, message` | 向正在执行的这份委托补充信息，返回独立的 `prompt_id` 和投递状态。已结束或暂停时拒绝，不把补充自动改成新委托 |
| `wait_agent` | `assignment_ids, mode, timeout_ms` | 非空列表，`mode` 为 `any` 或 `all`。返回每份委托的当前状态和结束等待的原因。零时长只读一次 |
| `list_agents` | 当前调用者，由绑定提供 | 列出直接子代理、类型、实际模型与选择来源、当前委托和可查的最近结果 ID。包含已占位但尚无投递回执的委托，以及已关闭子会话仍保留的结果 ID。仅取摘要，不唤醒会话 |
| `interrupt_agent` | `assignment_id` | 请求中断指定工作。返回控制回执和当前进度，最终是否中断由运行事件确认 |
| `continue_agent` | `assignment_id` | 仅继续同一份已中断工作，沿用原 ID。没有可续内容时明确返回原因 |
| `terminate_agent` | `agent_id, expected_assignment_id` | 关闭子树并撤销登记。空值只匹配无在途委托的子代理。旧请求遇到新委托返回冲突，禁止误杀 |

工具入口不接受 `sender`、根 ID、任意上下文路径、凭据、权限规则或运行时对象。调用者由宿主在装配本会话的 `ToolBinding::typed` 时绑定。[现有闭包](../../modules/aelita-tool-executor/src/binding.rs#L34)只收到解析后的工具输入，不能假定它会提供调用者或工具调用 ID。

**两种用法共用同一条派发路径。** 并行调查时先调用两次 `spawn_agent`，父模型可以继续自己的工作。需要立即汇总时调用一次 `wait_agent`。宿主的前台操作可在得到 ID 后直接复用等待入口，不需要另一种执行模式。父会话想复查已结束的结论时用 `followup_task`。想纠正正在调查的范围时用 `send_message`。

### 3.2 返回数据

| 对象 | 字段及含义 |
| --- | --- |
| 派发回执 | `agent_id` 为 `SessionId`，`assignment_id` 为首次 `PromptId`。`phase` 取已观察到的最新进度。带回已选类型、模型和选择来源。若投递结果未知，仍返回这两个 ID |
| 委托状态 `AssignmentStatus` | 上述标识、进度、未决补充输入 ID、已知的补充失败、是否可继续、查询时能否复用子会话。一旦结论已确定就附上结论，即使登记仍在收尾 |
| 结论 | 结果类别、可选回答正文与 `AssistantPosition`、可选失败阶段和原因、已报告用量及其完整性。暴露给模型的错误只保留可行动信息，原始错误链交给宿主 |
| 等待结果 | `reason` 取 `ready`、`needs_action`、`timeout` 或 `shutdown`。按委托 ID 首次出现的顺序返回各项状态，明确哪些仍在执行。超时不丢弃已完成项 |

工具参数或归属错误沿用 `ToolError`。已分配 ID 后发生的执行失败随该委托返回，等待一组时某一项失败不吞掉其余项。每次工具调用只产生一次工具结果，后到的状态通过查询取得。模型输出是外部数据，展示时分开标记来源、结论和正文。读取一份回答不等于确认任务要求已达成。

### 3.3 宿主显式输入

- **类型与模型目录**由宿主显式装配。类型决定用途、权限、允许的工具、可派下级和历史范围。宿主决定可用模型及完整运行配置、工作目录和授权上限。父代理只能选择当前获准的组合。
- **根级限制**给出允许的最大深度、同时活跃委托数、保留的子会话数、可查结论数及正文预算。**宿主级限制**给出命令容量、在途操作数、等待请求数、单次等待项数与最长期限。宿主明确给出空闲时长或禁用自动卸载。
- **资源**包含借用的 Manager、宿主已有的装配入口、时钟、结果接收端和关停信号。配置在宿主入口解析完整，内部不另设默认值。模型请求的采样限制沿用 [RunConfig](../../modules/aelita-session/src/data.rs#L37)，工具时限和输出大小沿用执行器。

### 3.4 内置类型与用户自定义类型

`role` 就是 Subagent 类型的选择键。类型是可复用的定义，实例是运行中的子会话。父代理可以同时派出两个 `builtin/explore`，二者共享只读定义，各有自己的会话、权限实例、工作窗口和委托结果。

| 来源 | 拟定入口 | 选择键示例 |
| --- | --- | --- |
| 系统内置 | 新 crate 随包提供定义，宿主选择启用项。无需在用户目录生成副本 | `builtin/general`、`builtin/explore`、`builtin/plan` |
| 用户自定义 | 宿主读取 `~/.aelita/agents/*.md`，供该用户跨项目使用 | `user/api-review` |
| 项目自定义 | 宿主只在[工作区通过信任检查](../Importent/HARNESS_RULES.md#L195)后读取当前项目的 `.aelita/agents/*.md` | `project/api-review` |

来源由装配入口提供，文件不能自报内置身份。同名类型通过来源区分。同一来源内重名时指出冲突文件，不按磁盘遍历顺序覆盖。每份定义只解析一次。宿主把启用的定义交给新 crate 授权筛选，派发路径不遍历目录。修改配置后重新装配目录，新的派发使用新定义，既有子会话保留创建时的定义引用。授权撤销按第 8 节立即处理。

#### 三个内置类型

| 类型 | 任务分工 | 工具和权限 |
| --- | --- | --- |
| `builtin/general` | 执行父代理明确委托的通用任务 | 可用本次获准委托的全部业务工具，沿用授权范围内的模式和审批策略。继续派生由宿主另行授权 |
| `builtin/explore` | 定位文件、符号、调用点和证据 | 宿主提供的检索、读取工具清单，`read_only`、`non_interactive`，不派生下级 |
| `builtin/plan` | 核对约束、梳理改动范围和验证步骤 | 复用只读工具清单及只读权限，独立的任务说明，不派生下级 |

内置类型和自定义类型都生成同一份 `SubagentDefinition`。系统内置定义直接由新 crate 提供，宿主可以按同一结构注册业务专用类型，无需先写到磁盘。内置的只读工具名由宿主根据实际安装的工具绑定提供。父模型看到的是经筛选的类型键、用途、允许的历史范围和可选模型。宿主可为模型键提供简短的用途或成本说明，帮助父代理区分低成本检索模型和主力模型。未启用或超出父级允许范围的类型在展示和派发时都被排除。类型说明放进现有 `spawn_agent` 的说明或参数描述，不把所有类型的长指令塞进父模型上下文。`list_agents` 继续列执行实例。

#### 定义文件与字段

拟采用 Markdown 文件，开头用 YAML 声明参数，正文写该类型的职责、处理方法和交付要求。以下是用户配置示例。工具名和模型名用于演示，实际值取自宿主目录。

```markdown
---
name: api-review
description: 核对接口兼容性，给出调用方和受影响位置
permission:
  mode: read_only
  interaction: non_interactive
  allowed_tools: [read_file, search_files]
  disallowed_tools: [apply_patch]
allowed_children: []
contexts: [empty, full]
max_turns: 8
---

核对公开接口的输入、返回值和错误语义。
每个问题给出文件位置、受影响的调用方和可复现的触发条件。
```

将以上内容保存到 `~/.aelita/agents/api-review.md`。文件名用于定位，`name` 用于寻址。定义中的可选项在宿主读入时一次性补齐。

| 字段 | 解释与复用 |
| --- | --- |
| `name`、`description`、正文 | 名称在来源内唯一，描述供父代理选型。正文只随选中的类型装入子会话，使用现有 [SystemPromptSegment](../../modules/aelita-types/src/prompt.rs#L147) 标明来源，任务正文仍走外部输入 |
| `permission` | 直接使用 [SubagentPermissionSpec](../../modules/aelita-permission/src/subagent.rs#L17)。模式、交互、允许工具、禁用工具和附加规则只有这一处定义。具体语义见第 8 节 |
| `allowed_children` | 可继续派发的类型键集合，与宿主和上级允许范围取交。外部自定义类型省略或填空列表都不开放嵌套。显式列出也须通过深度、配额和派发工具权限检查 |
| `contexts` | 允许的历史范围。外部定义省略时只允许 `empty`。其余取值为 `full`、`before_prompt`、`through_prompt`、`last_turns`，参数沿用 [ForkRange](../../modules/aelita-session/src/history.rs#L18) |
| `allowed_models` | 可进一步收窄宿主提供的可用模型。省略时沿用宿主允许范围，空列表表示没有可用模型。该字段不指定默认模型 |
| `max_turns` | 按当前类型和宿主上限中较小的值装配 [LoopLimits.max_turns](../../modules/aelita-agent-loop/src/config.rs#L21)。省略时沿用宿主上限，按一次 AgentLoop 计数 |

宿主在解析配置时检查未识别的字段，尤其是嵌套的 `permission` 字段。拼错 `allowed_tools` 时，指出文件和字段并停用这份定义，不能当作省略允许清单。正文只能描述工作，不能授予工具、改写审批模式或修改模型地址。

### 3.5 父代理指定模型

**`spawn_agent` 省略 `model` 时，继承发起这次调用的直接父代理当前生效的模型。填写 `model` 时，使用父代理点名且获准的模型。** 两条规则适用于全部类型。选择低成本模型由父代理在本次派发时明确表达。

例如，父代理用当前模型设计方案，同时让成本较低的模型查找调用位置。以下 `economy` 是宿主示例目录中的模型键，映射到用户已配置的低成本模型。

```json
{"role":"builtin/plan","task":"列出接口调整步骤","context":"empty"}
```

```json
{"role":"user/api-review","task":"核对旧接口的所有调用方","context":"empty","model":"economy"}
```

| 派发情况 | 解析结果 |
| --- | --- |
| 父模型为 A，省略 `model` | 子代理使用 A。之后父代理切换到 B，下一次新建继承 B |
| 父模型为 A，显式指定可用的 B | 子代理使用 B。父代理、其他子代理及同类型的后续新实例不受影响 |
| 子代理 B 再向下派发且省略 `model` | 下一级继承 B。仍受允许类型、权限和模型范围限制 |
| 指定模型不存在、未获准或无法装配 | 派发失败，给出可选项或具体原因。不能静默改用父模型，避免意外消耗更高费用 |
| 省略模型但父模型不在允许范围 | 返回可选模型，要求本次派发显式选择。不会自选最便宜或列表首项 |
| 已有子代理收到补充、复查、继续或从空闲恢复 | 沿用该子会话选定的模型。需要另一模型时新建子代理，避免悄悄更换同一窗口的模型与协议 |

#### 生效模型从哪里取

1. [AgentLoop 在每轮创建工具批次](../../modules/aelita-agent-loop/src/agent_loop.rs#L203)时把当前 `LoopConfig` 传给 [SessionRuntime.execution](../../modules/aelita-session/src/data.rs#L144)。用这份配置里的 `window.model_id`、协议和端点定位宿主模型配置。已排队但尚未通过的切换不参与继承。
2. `ToolBinding::typed` 只收到模型填写的参数。宿主为生效配置选择已绑定当前调用者和模型配置引用的 [ToolSet](../../modules/aelita-tool-executor/src/executor.rs#L22)。配置不变时复用同一份只读绑定，切换成功时使用对应绑定。这样并发派发不需要可变全局模型名，也无需等待界面处理 `ModelChanged`。
3. 宿主把模型键解析到一份完整运行配置。相同模型 ID 在不同端点出现时，继承路径保留父代理实际使用的端点。显式选择使用宿主能唯一解析的键。按 [ModelWindowSpec](../../modules/aelita-compaction/src/types.rs#L70) 和 [RunConfig](../../modules/aelita-session/src/data.rs#L38) 一并装配协议、端点、请求限制、上下文窗口、输出上限和推理选项。再应用子类型自己的提示词、权限、工具和轮次限制。沿用 [AgentLoop 一致性检查](../../modules/aelita-agent-loop/src/config.rs#L58)。
4. 创建前固定类型、选中模型配置及选择来源。重装检查该配置是否仍获准，凭据由宿主取用。工具回执、查询和委托结果保留 `role`、`model_id` 和 `model_source`（`inherited` 或 `explicit`）。用 [ModelRequestStarted](../../modules/aelita-events/src/sampling.rs#L12) 核对请求实际采用的模型与协议，用量沿用第 5 节。仅创建了会话但尚未发起请求时只报告选中模型。

#### 选择其他模型并继承历史

空窗口直接按所选模型启动。继承历史时，`fork` 只复制窗口，无法自动触发在线会话的[模型切换与便携摘要流程](../../modules/aelita-agent-loop/src/config.rs#L120)。

对跨模型分支，在首次装配时保留源、目标窗口规格。利用 [Session 启动时提供的实际上下文](../../modules/aelita-session/src/session.rs#L189)，在宿主的启动 Hook 中复用 [evaluate_model_switch](../../modules/aelita-compaction/src/v1/prefire.rs#L151) 和本次会话的压缩配置。评估使用与[新分支启动](../../modules/aelita-session/src/session.rs#L172)相同的初始压缩状态。正常兼容时继续启动。若要求先生成便携摘要，首版用 [ContextHookAction::Abort](../../modules/aelita-session/src/session.rs#L211) 返回原因，允许改用空窗口并明确传入任务摘要，或选择兼容模型。不能丢弃历史、暗用旧模型采样或将不兼容的原生状态交给新端点。

## 4. 创建、恢复与派发

### 4.1 一次派发的顺序

1. 用绑定的真实调用者核对类型、任务正文、历史范围、模型及配额。解析类型定义和生效模型后才占位。复用已有子会话时同时核对直接父节点、原类型、原模型仍获准且可以接单。
2. 新建时分配子会话 ID 和独立窗口路径。为本次委托分配首次 `PromptId`。在一次状态更新中写入父子关系、类型及模型引用、委托和名额，随后才发起异步操作。此时 `list_agents` 已能定位它。
3. 宿主先让子 ID 能解析到获准的装配参数，再按下表创建或分支。装配失败时关闭已由本次创建的登记。ID 或路径冲突时保留其他调用者原有的登记和窗口。
4. 用 [SessionRouter::send_prompt](../../modules/aelita-session-manager/src/router.rs#L135) 投递首次输入。收到受理回执即可返回派发标识。若运行事件先到，回执不得把已运行或已结束的记录改回排队中。
5. 由子会话自己的观测流报告输入、采样、提交与结束。等待者收到结果后可再次查询。会话允许复用时，下一次派发从步骤 2 的委托占位开始。

| 上下文选择 | 使用的现有 API | 具体语义 |
| --- | --- | --- |
| 独立窗口 | [`create(CreateSession<C>)`](../../modules/aelita-session-manager/src/model.rs#L29) | 宿主先接好事件消费者，再移交 `id, config, runtime`。首次创建不经过恢复工厂 |
| 继承调用者窗口 | [`fork(ForkSession)`](../../modules/aelita-session-manager/src/model.rs#L36) 与 [`ForkRequest`](../../modules/aelita-session/src/history.rs#L17) | 用 `ForkRequest::new` 产生的 `child_id` 占位。只允许以当前调用者为 `source`。分支成功后由第一封信唤醒。子会话独立计数，采用[新会话的计数起点](../../modules/aelita-session/src/session.rs#L37)，从第 0 轮、零用量开始 |
| 继续已有窗口 | 直接按子 ID 调用 Router | 在线时直投，休眠时共用 Manager 的恢复。无需先 `resume` 再投递，也不缓存上次的邮箱 |

继承范围沿用 `Full`、`BeforePrompt`、`ThroughPrompt`、`LastTurns`。忙时只能取得[已提交的窗口](../../modules/aelita-session/src/session_loop/run.rs#L150)，当前工具调用和未提交内容不能依赖分支带过去，任务正文必须独立说明目标。按轮次截取依赖[已确认的人工输入组](../../modules/aelita-session/src/history.rs#L233)。边界缺失或共享回答被切开时返回原错误，不扩大复制范围。外部代理输入不能充当人工输入边界。

`Full` 可以包含未完成尾部。角色只有获准读取和继续处理这段历史时才开放该选项。首信被拒绝时，即使继承的历史产生了回答，也要关闭本次分支并报告首信被拒。读取范围与工具权限分别控制，给子会话收紧写权限也无法收回已经复制给它的正文。

### 4.2 新建和重装共用的装配步骤

宿主用选定的类型定义、模型配置和授权范围构造 `SessionConfig` 和 `SessionRuntime<C>`。初建直接移交。分支首次启动与空闲后重装走 [`SessionFactory::prepare(record, router)`](../../modules/aelita-session-manager/src/model.rs#L63)。工厂只收到登记与路由器，按 `record.session_id` 取装配信息，不从历史文字推算类型，也不读取父代理后来的模型作为恢复值。

1. 宿主可以沿用[现有宿主的装配请求方式](../../modules/aelita-session-manager/tests/host/mod.rs#L217)。工厂按 ID 请求只读装配参数，实际构造资源在协调收信循环之外完成。关停中的子节点拒绝新装配。
2. 子会话使用[基础模式](../../modules/aelita-session/src/mode.rs#L14)，`extension = None`。模型请求、工具调用、压缩和同一任务内的多轮执行继续由 AgentLoop 处理。子会话的业务输入统一经委托入口，避免另一位写入者把无关任务混进同一回答。
3. 使用同一份已选模型配置和类型定义装配权限、审批、工具绑定、采样和事件端。恢复时使用登记路径，返回 `PreparedSession`。已有自动卸载交接的回答边界交给 Manager 恢复，无需重扫或改写窗口。
4. 宿主持有每次装配的事件接收端，先开始消费，再交付运行资源。每次装配用独立的接收端标记来源。旧流按原顺序排空，新流已经启用时，旧流的退出事件只能结束旧实例的观测。

### 4.3 输入与信任

使用 [`Prompt::system_injection_text`](../../modules/aelita-types/src/prompt.rs#L56) 构造输入，把[构造器赋予的内部信任](../../modules/aelita-types/src/prompt.rs#L39)显式改为 `trust = TrustLevel::External`，包装为 `QueuedPrompt`。首派、复查和补充都使用 `Delivery::Steering` 与 `FollowUpMode::Single`。子会话的串行接单由协调状态保证。

[现有归约顺序](../../modules/aelita-agent-loop/src/prompt_queue.rs#L159)在续跑已有历史时先取 Steering，暂不取 FollowUp。这样完整分支的第一轮就能读到本次任务。Steering 在下一次可领取输入的边界生效，无法改写已经发出的模型请求。多个 Steering 可以一起进入同一轮，`Single` 只影响 FollowUp 的合并选择。

[现有类型](../../modules/aelita-types/src/context/origin.rs#L123)能表达代理来源，但 [QueuedPrompt 写入路径](../../modules/aelita-agent-loop/src/prompt_queue.rs#L261)使用 [UserItem::from_prompt](../../modules/aelita-types/src/context/user.rs#L19)，系统注入会被标为 Engine 和 SystemReminder。真实发件人和委托归属保存在上层。禁止把代理文本伪装成人类输入，或经[内部 Hook 注入](../../modules/aelita-agent-loop/src/input.rs#L52)提升信任。

### 4.4 投递结果

| 收到的事实 | 处理 |
| --- | --- |
| `Receipt::Queued` | 标记邮箱已受理。继续等首信的 `PromptAdded` 或明确拒绝 |
| [`Undelivered`](../../modules/aelita-session-manager/src/router.rs#L75) | 该次投递确定未交接，取回原输入。首次投递失败时结束本次委托并清理本次新增登记。补充失败只记录该条失败 |
| `Rejected` | 返回明确的邮箱错误。结合当前登记决定能否继续复用，保留其他有效输入 |
| `OutcomeUnknown` | 保留原 ID 和占位，等待对应输入、退出或人工终止。先到的更强证据优先，禁止换 ID 自动重发 |
| [`ForkOutcomeUnknown`](../../modules/aelita-session-manager/src/model.rs#L105) | 保留子 ID 和目标路径供宿主核对，暂停首派。核对登记和窗口后由宿主明确恢复或放弃。不得覆盖目标文件或直接重新分支 |

执行器取消派发调用后只关闭该调用的接收端。协调器已经接手的创建和投递继续收尾。再次调用工具前可通过 `list_agents` 找回已有 ID，不能假定同样的任务文字代表同一次请求。

## 5. 怎样认定一份委托结束

### 5.1 状态转换

状态只描述一份委托。实例在线、休眠、启动中和关闭中从 Manager 读取，模型忙闲从 Session 读取。两者都不能代替委托进度。

| 进度 | 进入条件 | 允许的后续变化 |
| --- | --- | --- |
| 准备中 | 通过校验并占位，创建、分支或首信投递正在进行 | 受理、运行、待核对、失败或终止 |
| 已受理 | 首信进入邮箱，尚未确认写入 | 收到该输入的写入或拒绝，或收到所属运行的中断、失败和退出 |
| 运行中 | 首信已写入，或确认同一份委托正在续跑 | 可以补充、等待、中断或终止。结束时先核对未决输入 |
| 已中断 | 所属运行确实报告 `Interrupted` | 等待者可见原因。只可继续原委托或终止 |
| 待核对 | 交接结果未知、观测中断，或无法判明旧输入是否还会运行 | 原始证据到达后归并，或由宿主核实并关闭。等待者立即知道需要处理 |
| 收尾中 | 已有结论需要关闭残留工作，或已接受终止请求 | 不再派发。等在途操作和所需关闭结果，报告清理失败 |
| 已结束 | 结论已确定，旧工作不会被当作下一份委托继续 | 只读。允许复用时另开一份委托，旧结果保持原值 |

从受理到运行以 [`PromptAdded.item.prompt.id`](../../modules/aelita-events/src/session.rs#L158) 为准。`AgentLoopStarted.trigger_prompt_id` 可以为空，`PromptQueueChanged` 也仅表示队列操作生效。若还没写入就中断或失败，用子会话当前唯一在途委托、所属事件流、该次启动和首信记录核对。证据无法对上时保留待核对状态，不能借用上一轮的回答。

[`PromptRejected`](../../modules/aelita-events/src/session.rs#L135) 中的空内容、阻止和中止按该条输入处理。首信被拒后不能返回成功，补充被拒应让父会话知道哪一条未采用。`Queue` 表示某次队列操作失败，原条目可能仍然有效，不能据此抹掉已经观察到的写入。

### 5.2 复用事件，精确取回回答

[ObservationReceiver](../../modules/aelita-events/src/lib.rs#L20) 是有界单消费者通道。宿主在已有消费点借用事件做以下提取，原事件继续供界面和记录使用。完整采样流、思考、工具参数和历史窗口均无需复制到协调器。

| 顺序 | 已有事件 | 处理 |
| --- | --- | --- |
| 1 | [`AgentLoopStarted`](../../modules/aelita-events/src/event.rs#L24)、输入写入或拒绝 | 在该接收端内标明本次运行，关联实际写入的输入 ID。上一轮的完成事实不能跨委托复用 |
| 2 | [`Sampler`](../../modules/aelita-agent-loop/src/turn/sampling.rs#L141) 中的 `Ok(StreamEvent::Message(reply))` | 以 `sample.envelope.request_id` 暂存这一份完整消息里的可见文本，保留 `reply.messages` 原始下标。跳过 delta、重试片段和传输结束信号 |
| 3 | [`AssistantCommitted(request_id)`](../../modules/aelita-agent-loop/src/turn/mod.rs#L214) | 只采纳与该请求匹配的候选。被放弃的尝试不能覆盖已提交回答。只需保留当前请求和最近一次提交 |
| 4 | [`TurnEnded`](../../modules/aelita-events/src/event.rs#L102) | 对归属本委托的轮次累加 `usage`。轮次用量含已报告的压缩消耗，缺值或中断时标明统计不完整 |
| 5 | [`AgentLoopFinished`](../../modules/aelita-events/src/event.rs#L50) | 按下表分类。自然结束有位置时，用相同的 `request_id` 和 `message_index` 定位已提交消息。只向协调器转交这次结束需要的正文和事实 |

[AgentLoop 已选择最终位置](../../modules/aelita-agent-loop/src/agent_loop.rs#L517)，照该位置取 [`AssistantItem::text_content()`](../../modules/aelita-types/src/context/assistant.rs#L80)。同一响应有多条助手消息时不能按最后一条、最后一个 delta 或响应 ID 猜答案。匹配不到已提交消息时返回结果提取失败，保留原位置供核对。

Session 先[完成窗口提交](../../modules/aelita-session/src/session_loop/run.rs#L358)，再[发布运行结论](../../modules/aelita-session/src/session_loop/mod.rs#L54)。外部只看到采样或助手提交时仍可能遇到保存失败。会话累计用量 `AgentLoopFinished.total_usage` 只用于会话展示，连续委托之间不得重复相加。

### 5.3 运行结论与能否再派

| 事实 | 给父会话的结论 | 处理子会话 |
| --- | --- | --- |
| `Natural(Some(position))` | 首信已写入、最新要求已覆盖且位置可取时返回回答 | 无未决输入、控制和下级工作时可再派 |
| `Natural(None)` | 已写入但没有最终回答时返回无回答。已明确拒绝时返回拒绝原因 | 正常耗尽工作且无遗留时可再派 |
| `MaxTurnsReached`、`HookStopped`、`ToolStopped`、`ModelStopped` | 停止并保留原类别和可用原因，不能从中间文本拼出成功 | 有未完成历史的可能，结束本次工作并关闭该子会话 |
| `Deferred` | 原样报告延后，当前委托进入待核对 | 现有接口没有承诺可用 `Continue` 解决这类延后，不自动重试 |
| `Interrupted(reason)` | 报告中断原因，等待方可选择继续或放弃 | 保留本次委托及名额，阻止新工作进入 |
| `Failed(error)` | 保留实际失败阶段和错误类别，包括首个请求即失败的情况 | 关闭有遗留风险的登记。重做时开新委托 |
| 运行未报告结束，实例异常关闭或观测断开 | 能确认会话故障时报告失败，否则报告结果未知 | 排空当前接收端，再核对 Manager 的登记和退出结果。未确认停止前禁止复用 |

**结果和清理分开记录。** 已有确定错误即可答复等待者，清理失败不能覆盖原始错误。若运行结论先确定，后续终止只关闭子会话。若终止先被受理，则归档随后到达的运行事实，确认关闭后报告已终止，不发布两份结论。登记仍在退出时保留名额，关闭失败交由宿主重试或核对。已经确定的结果只发布一次。

### 5.4 补充恰好遇到上一轮结束

一次只允许一条尚未确认写入或拒绝的补充，避免在子会话外再设输入队列。发送前先把该 `prompt_id` 关联到仍在运行的原委托，然后投递。首先处理到的命令决定是否接纳补充。

- 已经归档结论时直接拒绝，父会话可显式发起 `followup_task`。
- 补充先占位，随后看见旧的自然结束时，暂存旧结论。[Session 会归还末尾尚未领取的输入](../../modules/aelita-session/src/session_loop/run.rs#L369)，该补充可能进入下一次运行。此时不放开子会话，也不把旧答案交付为最终回答。
- 补充的 `PromptAdded` 到达后丢弃早于该写入的候选结论，等待覆盖它的运行结束。同一轮已读取补充时只需一次结束事件。多轮用量归入同一份委托。
- 补充明确未送达或被拒绝时，保留对应输入错误。如果旧结论已经完整，返回旧结论并明确列出未采用的补充。若还有拒绝该输入的运行正在收尾，先等它结束再允许复用。
- 投递未知时等待原 ID 的事实或显式终止。若先发生中断、故障或关闭，按对应结论处理残留输入，不能让旧补充流向新委托。

## 6. 等待与后台通知

1. 在同一次收信处理中校验归属、读取已有结论、判断条件，未满足时保存这次请求的应答端。完成与注册之间没有漏收通知的间隙。已完成的委托可以重复查询，多个等待者互不消费对方的结果。
2. `any` 在至少一项有结论时返回本次查询中每份委托的状态。`all` 在全部有结论时返回，失败、无回答和已终止都算有结论。条件未满足但有人中断或待核对时立即返回 `needs_action`，让父会话决定如何处理。
3. 到期时重新检查各项委托状态，已满足的条件优先。仍未满足时返回 `timeout` 和未决 ID。超时只结束这次等待。接收端关闭后，在处理下一条命令或到期时清理失效等待者。检查等待名额前先清理，避免失效请求挤占名额。
4. 写入结论后再回复等待者，并向宿主现有事件处理入口报告委托 ID、父子 ID 和结果类别。只发一次结论通知，宿主凭 ID 查正文。通知消费失败不抹掉结论。协调器不得等待父会话的邮箱回执才能完成收尾。
5. 首版不向父会话自动投递完成 Prompt。父模型正在等待时通过本次工具结果获得正文。后台完成时宿主可立即展示，父模型在下一次查询时读取。若父模型已停下且没有等待调用，不会自行开始汇总。需要本轮交付汇总时使用前台等待。

[执行器在取消和超时时会丢弃业务 future](../../modules/aelita-tool-executor/src/run.rs#L184)。宿主设置等待期限时应给外层工具留出返回时间。工具已取消时，等待者被移除，已派发的任务仍可按 ID 找回。等待只用事件和截止时间驱动，禁止定时查询子模型或反复向 Manager 读取忙闲。

## 7. 中断、终止和回收

### 7.1 三种控制动作

| 意图 | 调用路径 | 结果判定 |
| --- | --- | --- |
| 暂停正在执行的工作 | 按委托核对当前子节点，用 [`get_online`](../../modules/aelita-session-manager/src/manager.rs#L164) 取得短期邮箱，发 [`Interrupt`](../../modules/aelita-session/src/session_loop/state.rs#L430) | `Applied` 只确认已请求取消，`Idle` 只说明当时空闲。若正常完成先到，以真实结束为准。不为中断唤醒休眠会话 |
| 继续同一份工作 | 确认状态为已中断后，用 `get_online` 查找原实例。若已经回收则报告无法继续，仍在线时发 [`Continue`](../../modules/aelita-session/src/session_loop/state.rs#L439) | `Queued` 后等新运行。`Busy` 时先核对在途运行。`NoPendingHistory` 时告诉调用者没有可续内容，不重发原文 |
| 放弃工作且不再复用该子会话 | 停止接收新操作，按子树从叶到根调用 [`close`](../../modules/aelita-session-manager/src/manager.rs#L191) | 已确认关闭才释放登记名额。休眠登记可以直接撤销。保留窗口文件，已经发生的外部副作用不会回滚 |

中断可能早于首次领取。此时旧输入仍留在 Session，后续新信可能让它重新运行。另一种情况是首信已写入，但 [SystemReminder 属于环境输入](../../modules/aelita-types/src/context/origin.rs#L90)，[待续历史判断](../../modules/aelita-types/src/context/mod.rs#L492)可能找不到可续内容。前者只能继续原委托或关闭，后者可终止后重新派发。不得把 `Continue` 描述成从任意中断点恢复。

同一子节点有中断、继续或关闭操作在途时，先等该控制调用收尾，再允许下一份委托。仅在发命令时比较委托 ID 仍可能让迟到的中断打到下一份任务。创建或唤醒中收到终止请求时先标记关闭，未交接的首信不再投递，迟到的创建成功由原请求负责关闭。

### 7.2 父子生命周期

| 上级事件 | 下级处理 |
| --- | --- |
| 根会话某轮正常结束，或等待工具被取消 | 保留已派出的后台工作。它们属于根会话，允许稍后取回 |
| 根会话自动卸载 | 父子关系和结果由宿主持有。子任务继续完成，不唤醒根模型 |
| 作为执行者的子会话又委托给下一级 | 下级工作绑定派发时的上级委托。上级中断时保留这组下级工作以便继续。上级结束或被放弃时关闭这次派生的下级子树，收尾后才能复用该执行者 |
| 根会话明确关闭、宿主撤销该根授权 | 冻结本树的新派发，按叶到根关闭，向剩余等待者交付可确认的结论和未完成项。根本身仍由宿主关闭 |
| 宿主关停 | 停止新请求，保留装配应答和事件消费直至在途操作结束。交回 Manager 的所有权，由宿主统一关停并检查关停报告 |

子会话作为派发者时，工具绑定确定它的 `SessionId`，协调器在接单时记录当前上级委托 ID。上级结束后迟到的下级结果只归原委托。若同一会话的旧工具请求仍在途中，须先排空该次执行产生的派发请求再允许复用。

### 7.3 空闲卸载与异常退出

- 正常完成且允许复用的子会话按宿主策略调用 [`set_idle_timeout`](../../modules/aelita-session-manager/src/manager.rs#L174)。重新使用时可取消该策略，完成后重新设置。是否能安全卸载由 [Session 原子检查](../../modules/aelita-session/README.md#L53)。不另起扫表定时器，不以显式 `unload` 代替自动卸载。
- [`SessionEvicted` 和 `SessionClosed`](../../modules/aelita-session/src/session_loop/mod.rs#L83) 分开处理。前者结束一次实例驻留，保留子节点与结果。后者和 Manager 退出事实共同决定是否还能使用登记。旧实例的退出不能把新实例置为离线。
- [生命周期广播](../../modules/aelita-session-manager/src/manager.rs#L102)只辅助发现故障和撤销。落后时用 `get/list` 核对登记。流提前关闭时，先排除正常卸载及已处理退出，再处理受影响的未决委托。登记列表无法还原丢失的回答。
- 同一登记的自动卸载可沿用输入去重和已确认的回答边界。进程重启后只凭窗口无法恢复谁派了什么、未决投递、等待者和权限授权。首版不从窗口推导旧代理树，不新增委托日志或另一份会话持久化格式。

## 8. 权限和工具装配

### 8.1 可实现的权限边界

运行时权限实例在 [`SessionRuntime.permission`](../../modules/aelita-session/src/data.rs#L151) 内。[控制邮箱](../../modules/aelita-session/src/mail.rs#L101)能切换模式、查询状态，无法借出这份实例。首版采用**宿主明示授权的派生范围**。它能约束新建和重装，无法自动同步父会话运行中新增的每一条局部规则。

1. 宿主在把根权限实例移交给 Session 之前，按本根允许委托的范围调用 [`fork_for_subagent`](../../modules/aelita-permission/src/engine.rs#L136)，保留受限派生依据。基线的交互方式也要显式给出，后续角色无法放宽基线已经施加的非交互限制。未配置允许委托的角色时不装配派发工具。
2. 实际创建子会话时从这份依据和所选角色的 [`SubagentPermissionSpec`](../../modules/aelita-permission/src/subagent.rs#L17) 派生独立权限。允许集合取交、禁止集合取并、模式受上限约束，额外允许规则不会通过派生放宽权限。嵌套委托沿父级已收紧的范围继续派生，禁止直接回到根权限。
3. 宿主明确传入满足派生上限的 `SessionConfig.permission_mode`，[Session 启动时调用 `set_mode`](../../modules/aelita-session/src/session.rs#L181) 校验。例如父级采用 `Default`、类型要求非交互时，装配 `DontAsk`。父级已经只读时仍用 `ReadOnly`。越过上限时装配失败。重装重新执行同一套派生，禁止改用宽松的默认权限。会话临时授权不会靠重装自动继承。
4. `NonInteractive` 使用权限库的非交互限制。`BubbleAsk` 由宿主给该子实例装配真实审批通道，把子会话和委托来源与 [`PermissionRequest`](../../modules/aelita-permission/src/lib.rs#L66) 一并交给审批端。按原请求的 `respond_to` 回答，父模型不能替用户批准。
5. 宿主收紧或撤销授权时先停止受影响范围的新派发和恢复，关闭受影响子树，再按新授权装配。若业务要求每次派发严格继承运行中父实例的即时规则，现有公开接口不足，该类角色暂不开放。不能用 `Status.permission_mode` 代替完整授权。

### 8.2 类型如何限制工具和审批

**内置类型和用户自定义类型都支持使用全部已授权工具，也可以用允许清单和禁止清单进一步收窄。** 从上级允许委托的工具中选取，配置了允许清单就取交集，再移除上级和本类型禁止的工具。禁止优先，结果为空时保持为空。每次调用仍须通过权限和审批检查。

| `permission` 配置 | 含义 |
| --- | --- |
| 省略 `allowed_tools` | 使用宿主允许委托且上级仍可授予的全部候选工具。对应原生 `None`，无需特殊通配符 |
| `allowed_tools: []` | 明确不使用任何工具，适合只根据给定材料作答的类型 |
| `allowed_tools: [read_file, search_files]` | 只在列出的工具中取与上级授权相交的部分。列表不能使原本未授权的工具变为可用 |
| `disallowed_tools: [apply_patch]` | 从候选中移除指定工具。与上级禁止项取并集，允许和禁止同时命中时禁止优先 |
| `mode` | 沿用 [PermissionMode](../../modules/aelita-permission/src/mode.rs#L6)。省略时以派生依据的模式起算。即使请求 `bypass`，也不能突破父级模式和策略锁 |
| `interaction` | [现有外部配置](../../modules/aelita-permission/src/subagent.rs#L9)省略时为 `non_interactive`。显式 `bubble_ask` 且上级允许交互时才接入宿主审批 |
| `extra_rules` | 复用 [PermissionRule](../../modules/aelita-permission/src/rule.rs#L80) 限制工具、操作类别或目标。派生只接纳收紧规则，`allow` 不产生新增授权。需要增加授权时由用户在宿主权限策略中决定 |

假设宿主已安装读取、检索、写补丁和执行命令四个工具，父级只允许委托前三个。下表展示清单筛选后的候选范围。

| 允许清单 | 禁止清单 | 子代理可用范围 |
| --- | --- | --- |
| 省略 | 省略 | 读取、检索、写补丁 |
| 省略 | 写补丁 | 读取、检索 |
| 读取、执行命令 | 省略 | 读取 |
| 读取、检索 | 检索 | 读取 |
| 读取 | 读取 | 无工具 |
| 空列表 | 省略 | 无工具 |

[现有权限测试](../../modules/aelita-permission/tests/permission_tests.rs#L370)覆盖了嵌套派生后交集中的唯一工具又被禁止的情况。该层拒绝所有工具调用。

**复用顺序**

1. 宿主使用 [ToolRegistry::get](../../modules/aelita-tools/src/registry.rs#L29) 将已安装的工具名和别名归一为规范名。清单无法解析时向用户报告对应项，不能删掉整个允许清单后继续派发。动态来源更新后重新核对限制。
2. 把类型的权限配置交给 [`fork_for_subagent`](../../modules/aelita-permission/src/engine.rs#L136)。[工具范围交并](../../modules/aelita-permission/src/subagent.rs#L43)、模式收紧、禁止持久化和附加规则处理都由权限库完成。协调器不复制这套算法。
3. 用子权限的 [`allows_tool`](../../modules/aelita-permission/src/engine.rs#L119) 过滤候选。宿主只装配允许的执行绑定，再从同一 [ToolSet](../../modules/aelita-tool-executor/src/binding.rs#L76) 构造请求工具目录和[延迟工具索引](../../modules/aelita-tool-search/src/index.rs#L177)。沿用 [Direct、Deferred、Hidden](../../modules/aelita-tools/src/definition.rs#L28) 的可见性分类。搜索、别名和间接调用都不能绕过对最终目标的裁决。
4. 清单及目录筛选只决定候选。参数级限制和[只读模式对修改操作的拒绝](../../modules/aelita-permission/src/engine.rs#L477)继续在真正执行前判断。即使类型开放了全部工具，也不能据此开放任意下级类型。

### 8.3 复用现有工具链

工具声明和实际执行共用 [`ToolContract` 与 `ToolBinding::typed`](../../modules/aelita-tool-executor/src/binding.rs#L34)，沿用 [Goal 的注册方式](../../modules/aelita-session/src/goal/tool.rs#L73)。模型可见目录与当前执行器的 `ToolSet` 来自同一组获准绑定。叶节点不需要派生能力时不装配相关工具。恢复时重新绑定真实调用者。

- 在 [`AnalyzerRegistry`](../../modules/aelita-permission/src/analyzer.rs#L133) 中注册[访问类别](../../modules/aelita-permission/src/analyzer.rs#L17)。查询和等待使用 `Access::ReadOnly`，派发、继续、补充、中断使用 `Access::Other`，放弃在途工作并关闭子树使用 `Access::Destructive`。工具名称、类型、模型及目标作为可检查的输入。子会话是否能写文件仍由它自己的权限裁决。
- [AgentLoop 在执行前裁决权限](../../modules/aelita-agent-loop/src/turn/tools.rs#L148)。通过后，工具只把拥有的参数和受限发送端移入 [`Invocation::concurrent`](../../modules/aelita-tool-executor/src/run.rs#L82)。等待不独占父会话的可变工具资源，协调器仍需在处理时复查目标归属和当前委托。
- 每次调用的进度、工具配对、取消、超时和[长输出处理](../../modules/aelita-tool-executor/README.md#L55)沿用执行器。子模型的最终答案不经 `reply_parent` 回送，不把一次派发工具调用拆成两条工具结果。

## 9. 容量、清理与代价

| 资源 | 计入和释放 | 达到限制时 |
| --- | --- | --- |
| 根内活跃委托 | 从占位到完成必要收尾，包含创建中、等待审批、已中断和结果未知的工作 | 立即返回配额原因。父任务不会占着最后一个名额等待排队中的子任务 |
| 根内子会话 | 从新建占位到撤销登记。休眠仍计入，复用已有子会话不新增登记 | 提示复用或终止已有子代理。空闲卸载只回收运行资源 |
| 嵌套深度 | 取父深度加一，在创建前检查角色和根上限 | 拒绝本次派生，不创建文件 |
| 在途操作与等待者 | 单独计数，等待不占用创建、投递和关闭的执行名额 | 新业务请求返回繁忙。已有事件、工厂应答和退出收尾仍能推进 |
| 结论和正文 | 按根限制条数与正文总量。优先释放没有等待者引用的最早已结束结果。运行记录不参与淘汰 | 结果归档预算和工具展示限额分开计。单份正文超过归档预算时保留位置与超限标记，已在等待的调用直接使用本次结果，交给执行器按原规则截断。已淘汰 ID 返回不可用，不触发重做 |

[ManagerLimits](../../modules/aelita-session-manager/src/model.rs#L19) 已限制管理邮件和唤醒待投压力。上述配额只计算它无法得知的委托、代理和结果。每个根的活跃数直接按持有名额的委托计算，避免在线数、忙闲和名额三份统计互相漂移。

按子 ID 和委托 ID 直接查记录。列出直接子代理、唤醒相关等待者和清理一棵树可先在本根受限记录中扫描。首版无需额外的全局反向索引、共享锁、常驻轮询任务或完整事件副本。

## 10. 实现拆分与验收

### 10.1 新 crate 内的职责

| 文件 | 负责内容 |
| --- | --- |
| `src/lib.rs` | 导出宿主驱动入口、受限调用端、类型定义与限制、查询结果。内部记录不对外暴露 |
| `src/definition.rs` | 持有统一定义和内置类型，解析宿主提供的文件内容，按调用者授权筛选可见类型。独立的选择函数根据显式模型和本批父模型选出配置引用。文件发现、读取和模型接入留给宿主 |
| `src/model.rs` | 定义派遣、补充、等待和终止的输入，以及委托进度、结论、失败原因和宿主限制 |
| `src/assembly.rs` | 创建和恢复共用受限的工具目录、权限、角色指令和模型配置。跨模型分支在首次采样前检查历史兼容性 |
| `src/assignment.rs` | 单份委托的输入写入、补充边界、中断、恢复和结果归并 |
| `src/state.rs` | 校验父子归属和配额，管理子树、归档和等待者 |
| `src/driver.rs` | 提供宿主、父会话和调用端的公开接口，将命令和回执交给同一个协调邮箱 |
| `src/runtime.rs` | 驱动在途操作和等待期限，调用 Manager 与 Router，按实例和委托归并操作回执、会话事件和关闭结果 |
| `src/observe.rs` | 供宿主现有消费者按顺序调用，提取输入事实、提交位置、正文、用量和退出原因 |
| `src/tools.rs` | 工具输入与输出、权限分析、真实调用者绑定和结果呈现。宿主直接调用与模型调用复用同一套决策 |

[宿主接入顺序](../../modules/aelita-subagent/src/lib.rs)和[可运行的会话工厂](../../modules/aelita-subagent/tests/support/mod.rs)使用同一个 Manager。宿主保留模型凭据、项目可信性判断和审批端。协调器只接收派发所需的授权范围和模型配置键。

### 10.2 一次完整交互

| 顺序 | 父会话看到的行为 | 应保留的事实 |
| --- | --- | --- |
| 1 | 派甲核对接口，派乙核对实现 | 得到甲与委托 A、乙与委托 B 两对标识 |
| 2 | 乙先完成，随后才调用 `wait_agent([A, B], any)` | 立即返回 B 的回答和 A 的进度，没有漏掉已发生的完成 |
| 3 | 等待全部到期，甲仍在运行 | B 的回答仍可查，甲未被取消 |
| 4 | 甲在模型请求阶段失败，未调用任何回信工具 | 再等全部会同时取得 A 的失败原因和 B 的回答 |
| 5 | 乙空闲卸载后再派复查 | 原乙会话获得新委托 C。查 B 仍返回原答案。对 B 发出的迟到中断不能影响 C |

### 10.3 验收清单

通过真实宿主、权限裁决、工具执行器、Session、Manager 和模型路径验收。观察工具结果、会话事件、模型请求次数与窗口回读。以下是实现后的验收要求。

| 场景 | 可观察的通过条件 |
| --- | --- |
| 受理后立即失败 | 沿用[真实请求长度限制用例](../../modules/aelita-session-manager/tests/subagent/mod.rs#L305)的配置。父工具拿到模型错误，窗口有对应输入，没有虚构的成功或永久等待 |
| 真实回答与位置 | 参考[真实模型路径](../../modules/aelita-session-manager/tests/subagent/live.rs#L155)。核对返回文本和已提交位置，覆盖多消息、工具调用后再回答、自然结束无答案。中间文本不能成为最终回答 |
| 逆序完成和晚等待 | 按上表走完整交互。并发等待与事后重复查询得到相同结论，父模型没有被额外唤醒 |
| 补充跨越结束边界 | 在子会话最后一次采样期间补充新要求。按实际 `PromptAdded` 顺序核对，旧回答不能提前结算。补充被拒时明确指出未采用的输入 |
| 中断与终止 | 在首次领取前、模型执行中、等待审批时分别中断。能继续时只继续原任务，无待办时返回真实原因。参考[运行中关闭用例](../../modules/aelita-session-manager/tests/subagent/live.rs#L245)，终止后旧地址不能接活 |
| 并发和深度 | 两个真实派发同时争最后一个名额，只有一个创建成功。达到深度上限的嵌套派发立即返回。失败及关闭后名额可复用 |
| 真实装配与权限 | 独立创建、分支、自动卸载后恢复三条路径分别验证工具目录与实际裁决。冒用其他根的 ID、越权读写和越权派生均无副作用。交互审批由实际用户端收到并答复 |
| 用户定义与内置类型 | 实际加载用户和受信任项目的同名定义，两者与内置类型能独立选择。未信任项目不得出现在派发目录。配置拼写错误显示源文件与字段，不扩大可用范围 |
| 工具范围与审批 | 内置和用户自定义类型分别验证第 8.2 节的六种组合。核对请求工具目录、延迟搜索和实际执行结果。清单冲突时禁止优先，空集合不得回退到全部工具。别名不能绕过禁止项，非交互任务不能弹出审批 |
| 继承及点名模型 | 父模型 A 同时派发两份，一份省略模型，一份显式指定 B。核对派发回执、子会话启动、真实请求的模型和协议。父模型切换成功后新派发继承新模型，切换被拒时仍继承原模型 |
| 嵌套派发与重装 | 子代理 B 向下派发时继承 B。父级改为 C 后，卸载并唤醒原来的子会话，仍用 B。指定未授权模型、不可用模型及需要便携摘要的分支均不得静默改用 A 或 C 发起请求 |
| 历史与信任 | 使用含工具调用、已确认回答和未完成尾部的真实窗口。核对允许的分支边界、首个请求里的委托正文及外部信任标记。共享回答边界错误不能退化成复制全部 |
| 观测故障和晚到退出 | 让实际接收端断开、关闭期间发生投递或使生命周期订阅落后。可查询明确错误或待核对状态。既不自动重发，也不把旧实例退出记给新委托 |
| 取消、背压与清理 | 小容量下并发派发和等待，取消父工具、关闭根会话。核对等待者释放、子树撤销和关停报告。没有卡在等待父工具或工厂应答的会话 |

现有 [Manager 测试宿主](../../modules/aelita-session-manager/tests/subagent/tools.rs#L119)已示范跨会话发信和工具装配。以上验收还要求新入口自动关联委托、报告失败和取回回答，不能以测试宿主主动调用回信工具替代。

#### 验证入口与判据

[父会话装配](../../modules/aelita-subagent/tests/support/mod.rs)调用 `SessionManager::create`。根会话只安装委托工具，不安装文件工具。[用户消息](../../modules/aelita-subagent/tests/live/mod.rs)经 `SessionRouter::send_prompt` 投递。共享回答用例额外通过父会话的公开输入邮箱同批发送两个问题。两种入口都由父模型决定是否调用工具并生成参数。用户可以点名工具、角色、模型和历史范围，测试不向模型注入工具调用或结果。

| 入口 | 发起操作的一方 | 核对内容 |
| --- | --- | --- |
| [模型工具交互](../../modules/aelita-subagent/tests/live/mod.rs) | 宿主通过 Router 发送用户消息。父模型自行生成正式工具调用、参数及对先前回执中 ID 的引用 | 逐项核对采样器原始消息、执行位置、调用 ID 和落盘结果。读取文件的子代理调用文件工具，父代理只能通过委托取得结果。用独立读取的源码字节数校验两端答案 |
| [模型选择与恢复](../../modules/aelita-subagent/tests/live/mod.rs) | 用户指定另一模型，父模型派发并等待。子会话自动卸载后，用户要求继续上题，父模型自行选择原会话续派 | 核对两次真实请求的模型和协议、同一会话的不同委托、恢复前后的历史和两次回答。第二条用户消息不提供会话 ID 和上题答案 |
| [中断、继续和终止](../../modules/aelita-subagent/tests/live/mod.rs) | 子模型申请写入备份，用户在审批期间通过父模型改变任务。嵌套派发用例由父、子模型逐层派遣，宿主直接撤销子树 | 核对实际审批撤销、补充输入、只读结果、磁盘无未批准写入、子树关闭和最终关闭事件 |
| [历史分支](../../modules/aelita-subagent/tests/live/history.rs) | 父模型按用户选择的范围调用派遣工具。未完成尾部由用户在真实采样时中断形成 | 逐项比对分支历史、首信正文和信任等级。共享回答的中间切点、未完成尾部、需要摘要的跨模型分支均不得发起子采样 |
| [模型切换与多消息回答](../../modules/aelita-subagent/tests/live/models.rs) | 用户和项目通过父会话控制端请求切换模型。父模型同一轮派遣继承和点名两份委托 | 分别核对模型变更事件、派遣回执、实际请求的模型和协议。用原始消息中的请求 ID 和消息下标校验最终回答 |
| [定义、权限与审批](../../modules/aelita-subagent/tests/live/permissions.rs) | 本地模型输出 Markdown，宿主保存并按实际信任范围加载。父模型派遣内置和自定义类型，子模型请求操作源文件 | 核对六组清单的原字段、实际工具目录、权限裁决和文件结果。一次审批只放行当次写入。另一根会话冒用委托标识时不能获取或改变任务 |
| [中断、补充和晚查](../../modules/aelita-subagent/tests/live/timing.rs) | 在启动确认、真实采样及结束事件之后给父会话发消息，由父模型执行继续、中断、补充及等待 | 对照实际写入顺序、最终提交、空回答和无待办原因。超时不取消，迟到的中断不能影响新委托 |
| [故障、名额和关停](../../modules/aelita-subagent/tests/live/lifecycle.rs) | 父模型并行派发，宿主控制请求长度上限、断开观察端、取消等待或关闭根会话 | 请求长度超限发生在采样器发送前。核对实际错误、旧地址关闭、审批撤销、名额复用与关停结果 |

[宿主接口测试](../../modules/aelita-subagent/tests/subagent.rs)直接调用 `Client`。其中 `host_live_` 使用联网子模型，离线用例使用录制输入及真实采样器的请求大小限制。两者都不计入父模型交互验收。

联网用例读取工作区的两组模型配置。常规 Cargo 测试跳过联网用例。以下两条命令分别运行一次本地模型完整委派和整组父模型交互。

```powershell
cargo test -p aelita-subagent --test subagent -j 1 live::parent_delegates_and_uses_child_answer -- --ignored --exact --nocapture
cargo test -p aelita-subagent --test subagent -j 1 live:: -- --ignored --test-threads=1 --nocapture
```

#### 2026-12-13 真实模型验收记录

主要使用 `local/qwen`。涉及跨模型、Responses、无正文回答及父子同时采样的场景也使用第二组配置。启动确认、权限答复、配置切换、取消和撤销由测试宿主通过公开接口完成。父子模型的工具参数、工具调用标识和回答从实际事件中读取。

首轮运行 24 项，全部通过。增加受限文件的分支用例并加强补充冲突检查后，第二轮运行 25 项，22 项通过，3 项失败。

| 第二轮未通过项 | 观察结果与后续修改 |
| --- | --- |
| 审批期间补充和恢复 | 恢复后的实际回答为「2250 字节」。原断言要求整条回答等于「2250」，使终止步骤未执行。两个文件读数用例改为共用数值核对 |
| 分支读写拒绝 | 测试按会话标识构造文件路径导致回读失败。分支统一使用 Manager 登记的 `context_path` |
| 权限组合 | 模型将要求的 `rust_lines` 生成为 `source_lines_placeholder`，原始清单核对失败。每组配置改由独立会话生成，保留原字段和实际裁决的断言 |

对这三处改动涉及的 6 项进行复测，5 项通过。受限分支中，子模型实际发出读取和备份两次调用，均被针对文件路径的权限规则拒绝。六种权限配置分别由独立会话生成，内置和用户类型共 12 次委派通过。审批恢复一项收到「2,250 字节」，原断言把千分位分隔符两侧当作两个数。修正后带逗号的读数须从右侧起每三位一组。

再次联跑 25 项，24 项通过，1 项失败，用时 423.35 秒。审批期间的补充冲突、中断、恢复和终止全部执行。基础委派用例要求「沿用当前模型」，模型显式填入了 `model`，没有覆盖省略字段时的行为。用户请求改为明确要求省略该字段，保留原有继承断言。单独复测时模型省略了字段，在结论和工具依据中各报告一次 2250，原断言因数字出现两次而失败。最终判据要求至少报告一次读数，每个读数都须与磁盘字节数相等。工具返回值、原始调用和已提交回答仍各自核对。

最后重跑共用读数断言的 `parent_controls_a_child_during_approval` 和 `parent_delegates_and_uses_child_answer`，2 项通过，用时 39.40 秒。25 项均有真实模型通过记录，最后一次修改后只重跑了受影响的两项。

下面是最后一次本地模型委派的实测标识，可通过上面的单项命令观察相同流程。每次执行会生成新标识。

| 观察点 | 实际记录 |
| --- | --- |
| 父会话和模型 | `01a26f8d-cf63-73e7-9bdc-e2a85ca12de1`，`local/qwen` |
| 父模型生成的派遣调用 | `call_087f3e8582371dbd187c19bba747018c_0`，调用 `spawn_agent`，选择 `builtin/explore` 和空窗口，省略 `model` |
| 子会话和委托 | `01a26f8d-d641-7039-8886-76c9960ff027`，`01a26f8d-d641-7039-8886-76c8d065bf6d` |
| 子模型生成的文件调用 | `call_d71dc2fb11b7dde55eedea35cb538d0d_0`，调用 `file_bytes` 读取 `src/lib.rs` |
| 子模型最终回答请求 | `01a26f8d-d9af-745b-875f-480647b36500`。文件工具、磁盘元数据、子回答和父回答均为 2250 字节 |

实测的 Responses 请求分别返回 3 条和 1 条助手消息，最终回答下标为 0。最终回答位于非零下标的情况还没有对应实测样本。延迟工具已核对装配目录、别名以及禁止项。当前 `aelita-tool-search` 的 `delta.rs`、`meta_tools.rs`、`projection.rs` 和 `semantic.rs` 有未解析导入，实际搜索和间接调用仍未验收。

### 10.4 类型与模型选择的本地源码依据

沿用[三家矩阵中的本地版本和根目录](../References/Subagent与Team功能矩阵_GrokBuild_Codex_ClaudeCode.md)。下列定位对应各自仓库，Aelita 的字段和优先级以本设计为准。

| 样本 | 已核实的做法 | 源码定位 |
| --- | --- | --- |
| Grok Build · `99628f24` | 按来源发现类型，校验父级允许的类型。定义带工具、能力和权限模式。创建时按能力与递归权限裁剪工具 | `crates/codegen/xai-grok-agent/src/config.rs:692`、`crates/codegen/xai-grok-agent/src/discovery.rs:420`、`crates/codegen/xai-grok-subagent-resolution/src/definition.rs:105,220` |
| Grok Build · 模型 | 派发覆盖、角色配置和父会话模型分层解析 | `crates/codegen/xai-grok-subagent-resolution/src/overrides.rs:51`、`crates/codegen/xai-grok-shell/src/agent/subagent/mod.rs:615,673` |
| Claude Code · 恢复工程 2.1.332 | 内置 Explore 和 Plan 各带用途、系统提示、禁用工具和模型继承配置。自定义定义可声明工具和权限。派发参数含可选模型 | `src/runtime/shared-runtime.js:6857,6882,26955`、`src/_unclassified/chunk-z4y9y8fg.js:894` |
| Codex · `7caec30d71` | 派发请求分别传递类型与可选模型，创建后从会话配置读取实际模型 | `codex-rs/core/src/tools/handlers/multi_agents_v2/spawn.rs:124,163` |
