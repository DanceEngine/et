# Subagent 与 Team 功能矩阵 · Grok Build、Codex、Claude Code 与 Aelita

2026-12-13 · [Session Manager 功能矩阵](SessionManager功能矩阵_GrokBuild_Codex_ClaudeCode.md) · [Aelita 会话管理边界](../Design/aelita-session-manager设计_2026-12-13.md#L235)

**先做 Subagent 的委托和结果回收。** 父会话把两个问题交给两个子会话，需要知道哪份委托成功、哪份失败、哪份还在运行。三个参考实现都由运行时报告结果。Aelita 已经能投递和唤醒，父子关系与回信工具目前只在测试宿主中。

**需要多人共享工作时再做 Team。** 主会话指定甲查接口、乙查实现、自己汇总，用两份委托就够。改成甲乙自行领活、丙等两项完成后集成、乙退出后别人接手，才需要共享任务、依赖和归属转移。三份样本中，Claude Code 的团队路径直接覆盖这组场景。

本地用例给出了一个直接证据。子会话[返回受理回执](../../modules/aelita-session-manager/tests/subagent/tools.rs#L119)后，采样器因请求大小限制[报告失败](../../modules/aelita-session-manager/tests/subagent/mod.rs#L305)，同一条输入仍能从子会话文件读到。父会话如果只看受理回执会误判成功，如果只等子模型回信就收不到这次失败。

## 一、分派、通信、等待与回收

| 场景 | Grok Build | Codex | Claude Code | Aelita 现状 |
| --- | --- | --- | --- | --- |
| 派发工作 | Task 带任务和角色，前台等结果或后台先返回标识。协调器管理排队、运行、完成和取消 | V2 的 `spawn_agent` 带任务名、消息、角色及模型选项 | Agent 带说明、提示、类型，支持前台返回和后台完成通知 | `create` 可启动独立会话。测试工具 `spawn_agent` 创建空闲会话，再用 `send_message` 派活 |
| 继承与隔离 | 可恢复已有代理，内部可复制父上下文。默认共享文件等后端，可选 worktree | V2 的 `fork_turns` 默认 `all`，可选 `none` | 普通代理与 fork 分开，支持 worktree 隔离 | `create` 与 `fork` 已分开。分支复制对话窗口，工作目录与工具资源由宿主装配 |
| 补充信息或再派一轮 | 运行中可引导、排到后续轮次或插话。符合条件的已完成代理可沿用身份恢复 | V2 的 `send_message` 只入邮箱，`followup_task` 触发轮次。本地已驱逐的对象可以暂存普通消息 | SendMessage 按对象路由，支持同进程队友恢复。队友可空闲待信 | Router 可按 ID 唤醒。测试走 `FollowUp + Single`，空闲目标收到消息可启动执行 |
| 等待什么 | `get_task_output` 支持单个或多个 ID，正超时下多个 ID 等全部。部分前台等待可转后台 | V1 可按 ID 等任一终态。V2 等邮箱活动、用户输入或超时，唤醒后仍须看消息 | 前台调用取返回值，后台按任务和运行标识通知所属方。队友另有空闲通知 | `Receipt::Queued` 只确认受理。可观察运行事件，缺少按委托等待和查询结果的生产入口 |
| 谁报告结果 | 运行时报告子会话、状态、输出或错误及用量。若调用方已阻塞等待，完成时不再自动唤醒父模型 | V2 控制层向父回送终态消息，消息本身不触发新轮次。完成活动可关联实际发起者 | 异步代理报告结果或失败，队友可报告可用、中断或失败 | 测试宿主要求子模型主动调用 `reply_parent`，回信只带正文。宿主可以从事件获知失败，即使子模型没调工具 |
| 取消与回收 | `kill_task` 可转交子代理后端取消。取消、显式终止会抑制自动唤醒 | V2 中断当前任务不会重载已卸载实例。驻留配额可回收空闲实例 | 队友可请求关停、同意或拒绝，空闲后仍能接活 | `Interrupt` 中断运行，自动空闲卸载保留登记，`close` 撤销登记。显式 `unload` 可能中止在途工作 |
| 谁能操作谁 | 记录根会话和直接派发链，校验发件人及可达目标。限制并发和嵌套深度 | V2 记录调用者与目标，限制深度和驻留，按角色处理权限，拒绝中断根代理或自身 | 按工具权限和角色筛选。队友名册扁平，同进程队友的授权应答要核对请求和领队身份 | 已有子权限派生与工具装配。Router 可投递任意已登记 ID，发件授权和可派任务数量由上层决定 |

## 二、共享任务、依赖与团队协作

| 场景 | Grok Build | Codex | Claude Code | Aelita 需要谁负责 |
| --- | --- | --- | --- | --- |
| 成员及通信 | 有派发关系、父子及部分同级寻址 | V2 可按路径前缀列出代理、按目标发信 | 开启 Agent Teams 后，交互式根会话可初始化隐式团队。符合条件的有名 Agent 走队友路径，可用同进程或窗格。此版本拒绝 `to: "*"` | Team 管名册、成员权限、可见范围。仍经现有 Router 逐个投递 |
| 共享任务与指派 | Todo 可合并或替换清单 | `update_plan` 维护步骤，`list_agents` 列执行者 | TaskCreate、TaskGet、TaskList、TaskUpdate 维护任务。指定 owner 后可发任务分配邮件 | Team 持有任务、负责人和状态。成员变为空闲时，依赖方仍需等前置任务明确完成 |
| 竞争领取和依赖 | Rhai workflow 可编排 `agent()`、`parallel()` 和调用预算 | 父代理可分派、等待、再派下一轮 | `blocks` 与 `blockedBy` 表达前置关系。有任务工具的同进程队友可筛选待办，专用认领路径复查负责人、完成状态和阻塞项 | Team 在同一次领取决定中检查归属与前置条件。仅查看列表无法防止两人同时领取 |
| 退出与交接 | 可追踪子任务终态，未确认共享任务归还机制 | 可保留或恢复代理，未确认共享任务归还机制 | 关停处理清空该成员未完成任务的 owner，并把状态改回 pending，已完成项保留 | Team 决定归还或改派。卸载执行实例不导致离队，旧执行者迟到的结果不能覆盖新负责人 |

Grok 的任务运行记录、脚本编排和 Codex 的代理树都能支撑多人协作。在这两份样本的上述路径中，未确认与 Claude Code 等价的共享认领、阻塞检查和离队归还组合。Claude Code 的通用 TaskUpdate 可直接改 owner，专用认领路径的冲突检查不能推广到所有更新。

## 三、Aelita 的职责划分

以下是逻辑职责，保留现有 crate 边界。

| 归属 | 负责的决定 | 复用入口 |
| --- | --- | --- |
| 宿主 | 装配模型、工作目录、工具、权限和事件接收端。恢复时重建绑定，持续消费每个实例的事件，供委托处理和界面共用 | [SessionFactory 与 PreparedSession](../../modules/aelita-session-manager/src/model.rs#L55)、[SessionRuntime](../../modules/aelita-session/src/data.rs#L147)、[单消费者事件通道](../../modules/aelita-events/src/lib.rs#L20) |
| 宿主内的 Subagent 协调逻辑 | 确定委托人、执行会话、谁可追问或中断。管理并发与深度、结果归属、等待、取消和完成通知。父任务结束时按归属处理子工作 | [创建、分支、寻址、卸载和关闭](../../modules/aelita-session-manager/src/manager.rs#L128)、[投递与失败分类](../../modules/aelita-session-manager/src/router.rs#L77)、[运行结果](../../modules/aelita-events/src/event.rs#L24) |
| Team 协作逻辑，按需启用 | 维护成员、角色和共享任务。决定分配、认领、解阻、交接及完成条件。派给成员执行时复用同一套委托逻辑 | 成员指向现有 `SessionId`，任务可用现有 [TaskId](../../modules/aelita-types/src/id.rs#L88)。一份共享任务可先后委托给不同成员 |
| 工具与权限 | 工具从宿主绑定获得真实调用者，解析目标、核对权限后再投递。派生子权限时收紧允许范围，交互审批沿用宿主审批入口 | [ToolSet](../../modules/aelita-tool-executor/src/binding.rs#L76)、[fork_for_subagent](../../modules/aelita-permission/src/engine.rs#L136)、[SubagentPermissionSpec](../../modules/aelita-permission/src/subagent.rs#L11) |
| Session Manager 与 Router | 管理登记、调用宿主装配实例、路由、唤醒和资源回收。管理队列容量限制的是投递压力，不能据此计算可并行的委托数 | [ManagerLimits](../../modules/aelita-session-manager/src/model.rs#L21)、[生命周期事件](../../modules/aelita-session-manager/src/model.rs#L111)、[send_prompt](../../modules/aelita-session-manager/src/router.rs#L135) |
| Session 与 AgentLoop | 执行一个会话的输入、控制命令和模型循环，产出过程事件、回答位置和运行结果。保持现有输入去重和回答边界 | [会话控制](../../modules/aelita-session/src/mail.rs#L81)、[输入归约](../../modules/aelita-agent-loop/src/prompt_queue.rs#L23)、[回答边界](../../modules/aelita-session/src/session_loop/run.rs#L87) |

### 最先要解决的三个场景

1. **两份委托逆序结束，或同一个子会话连续接活。** [测试工具](../../modules/aelita-session-manager/tests/subagent/tools.rs#L40)每次发信都会生成新 `PromptId`，回信只有正文。建议先用首次派发的 `PromptId` 标识一次委托，由上层保存发起者、执行者和后续消息的关联。同一子会话先串行接独立委托，需要并发就分开会话。追问沿用原委托，重新派活另计。[`SessionOrigin::Forked`](../../modules/aelita-events/src/session.rs#L31) 只记录历史来源。
2. **子会话在回信前失败，或父会话等到超时。** 按 `PromptId` 核对[输入拒绝或写入事件](../../modules/aelita-events/src/session.rs#L135)，再用运行和退出事件判定结果。一次循环可有多次 FollowUp，`Natural(None)` 没有最终回答。失败、中断和无答案分别记录。先保存结果再通知等待方，让后来等待的调用者也能查到。等待超时保留运行，前台已取走的结果无需再唤醒父模型。
3. **成员离队后任务被另一人接手。** 共享任务保留同一任务 ID，新委托使用新的派发 ID。提交结果时核对当前归属。旧委托的迟到结果留作该次执行记录，不能把新委托标成完成。只在出现共享领取、跨成员依赖或交接需求时引入这层状态。

### 接入时要注意的边界

- [投递错误](../../modules/aelita-session-manager/src/router.rs#L77)区分未送达、明确拒绝和受理结果未知。遇到 `OutcomeUnknown` 时先按原输入 ID 核实，换新 ID 重发会绕过已有去重。[生命周期订阅](../../modules/aelita-session-manager/src/manager.rs#L102)可能落后，重读会话列表只能找回实例状态，无法据此恢复委托结果。
- [InputSource::Agent](../../modules/aelita-types/src/context/origin.rs#L123) 已定义消息 ID、发件会话和是否启动任务。[QueuedPrompt](../../modules/aelita-agent-loop/src/prompt_queue.rs#L24) 当前在[入上下文时](../../modules/aelita-agent-loop/src/prompt_queue.rs#L261)经 [UserItem::from_prompt](../../modules/aelita-types/src/context/user.rs#L19) 写入，只从 Prompt 来源映射为 User 或 Engine。现阶段关联信息由调用方持有，正文按外部内容处理。需要只通知、不启动模型时，先交给上层等待者，避免直接调用唤醒式投递。
- `fork_for_subagent` 需要借用父权限实例。运行中的权限由 Session 持有，[控制邮箱](../../modules/aelita-session/src/mail.rs#L101)没有实时派生入口。宿主能在持有权限时预先派生。若需严格继承运行中刚变更的权限，需单独解决派生时点。仅选 `BubbleAsk` 仍需装配实际审批通道。

## 核验与源码索引

Aelita 基于 `a4c874a`。已运行[本地父子会话集成用例](../../modules/aelita-session-manager/tests/subagent/mod.rs#L319)，通过双向投递、兄弟会话隔离、按需重开与关闭后拒收检查。用例走真实工具、会话与文件，采样器触发请求大小限制，回信由测试调用。未运行[联网模型用例](../../modules/aelita-session-manager/tests/subagent/live.rs#L154)。三家对照依据本地静态源码。

### Grok Build

`G:\BACK\code\agent\grok-build` · `99628f24` · 以下路径以 `crates/codegen` 为根。

- 工具层在 `xai-grok-tools/src/implementations/grok_build/`。派发和关系见 `task/mod.rs:261`、`task/types.rs:88`、`task/coordinator/graph.rs:1`、`task/coordinator/queue.rs:16`、`task/coordinator/agent_targets.rs:14`。
- 投递和等待见 `send_subagent_message.rs:17,100,208`、`task_output/mod.rs:1`、`task/coordinator_state.rs:802`、`kill_task/mod.rs:218`。清单和脚本编排见 `todo/mod.rs:37,68`、`workflow/mod.rs:35,45,80`。
- 子会话在 `xai-grok-shell/src/agent/subagent/`。资源、策略和完成通知见 `mod.rs:3`、`handle_request.rs:789,1279`、`spawn.rs:8,390,470`。

### Codex

`D:\Code\Github\codex` · `7caec30d71` · 以下路径以 `codex-rs/core/src` 为根，主要对照 MultiAgent V2。

- V2 工具在 `tools/handlers/multi_agents_v2/`。见 `spawn.rs:112,212`、`message_tool.rs:65`、`send_message.rs:40`、`followup_task.rs:40`、`list_agents.rs:51`、`wait.rs:86`。
- 控制层在 `agent/control/`。见 `api.rs:158`、`completion.rs:51,93`、`interrupt.rs:1`、`spawn.rs:371,515`、`residency.rs:37,156`。深度见 `agent/registry.rs:93`。
- V1 等待与步骤清单见 `tools/handlers/multi_agents_spec.rs:908`、`tools/handlers/multi_agents/wait.rs:136`、`tools/handlers/plan.rs:87`。

### Claude Code

`J:\Analysis\CC\JS-project-restored` · 2.1.332 发布包恢复工程，见根目录 `README.md:1`。以下路径以 `src` 为根，chunk 文件位于 `_unclassified/`。

- 开关、初始化与代理分派见 `chunk-1fgcpmtg.js:11`、`chunk-4xs6gdzs.js:5105`、`chunk-9qkrvhq9.js:182`、`chunk-z4y9y8fg.js:893,907,1108,1147,1211,1664,1753,2004,2249`、`api/agents/team/spawnTeammate.js:869,1105,1229`。
- 后台结果、恢复、通信与空闲见 `chunk-6bhy6ybw.js:3306,8106,8175`、`chunk-3n14mjvg.js:821,2480,3258,3299`、`chunk-s8wgkyyz.js:194,262,483,571,980`。
- 任务操作、专用认领与退出归还见 `chunk-gnb0k6mq.js:6641,6788,6899,7017,7045,7214`、`chunk-n7r2b5bm.js:701,850`、`ui/repl/session-runtime.js:86586`。
