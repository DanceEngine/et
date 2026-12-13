# Session Manager 功能矩阵 · Grok Build、Codex、Claude Code

2026-12-13 · `aelita-session-manager` 前置调研 · 仅比较顶层会话

三家都把**找到历史记录**和**取得可接收输入的运行实例**分开处理。最能看出差异的是第二个客户端打开同一段会话时的行为。Grok 在 Leader 模式下把客户端接到驻留的会话线程，Codex 通过 App Server 把连接订阅到已有的 `CodexThread`，Claude Code 则区分前台恢复与后台作业接入。

| 实现 | 谁持有运行实例 | 谁管连接和交互 | 谁提供历史 |
| --- | --- | --- | --- |
| Grok Build | `MvpAgent` 内的 `SessionRegistry` 按 `SessionId` 保存资源、命令句柄和执行线程。每个会话线程运行自己的单线程 Tokio Runtime 与 `LocalSet` | ACP 入口查句柄并投递命令。Leader 维护订阅者和当前负责交互的客户端（driver） | 会话目录保存摘要、模型历史和界面更新。列表层可合并本地与远端记录 |
| Codex | Core 的 `ThreadManager` 管理 `ThreadId → Arc<CodexThread>`。`Thread` 表示逻辑会话 | App Server 的 `ThreadStateManager` 管连接、订阅、监听器和回放，生命周期代码决定何时卸载 | `ThreadStore` 抽象历史与元数据，在线写入经 `LiveThread`。本地实现使用 rollout 文件和可用的 SQLite 状态库 |
| Claude Code | 前台持有当前根会话，进程登记表用于跨进程发现。后台 daemon 用 `Map` 托管 worker 进程，键为 `job.short` | 前台通过 `switchSession` 切换身份。后台经控制通道和伪终端（PTY）接入已有进程 | 按项目定位 transcript 和会话元数据。进程登记、后台作业状态与对话记录分开保存 |

## 功能矩阵

下表的“冷恢复”指从已保存的内容启动执行实例，“重连”指接入已经运行的实例。“未确认”表示在所列入口中没有找到等价行为。末尾的源码索引按矩阵编号列出文件路径和行号。

### 创建、寻址与并发恢复

| 场景 | Grok Build | Codex | Claude Code |
| --- | --- | --- | --- |
| 01　新建身份 | 校验客户端传入的 `_meta.sessionId`，未指定时生成 UUIDv7 | 默认由 `ThreadId::new` 生成 UUIDv7 | 根会话可从远端环境取得 ID，也可生成新 ID。CLI 校验指定的 UUID，并检查项目内同名记录 |
| 02　启动并登记 | `session/new` 准备目录、运行参数和持久化资源，启动会话线程，登记句柄 | 等首个 `SessionConfigured` 事件，再向空槽登记。若已有实例，关闭重复启动的实例 | 前台 `registerSession` 按 PID 登记。后台可认领预热进程或新建 worker，再按作业短 ID 登记 |
| 03　按 ID 找在线实例 | `resident_handle` 只取驻留句柄。加载期间，取消等请求可等待加载结束 | `get_thread` 查在线表并返回共享句柄，找不到时返回错误。冷恢复有独立入口 | 按 `sessionId` 查活进程和通信端点。后台命令另用作业短 ID 定位 worker |
| 04　从历史冷恢复 | `load` 与 `resume` 共用 `attach_session`。非驻留时先在时限内等旧线程收尾，读取持久化资料后再启动 | `thread/resume` 支持 ID、rollout 路径或传入历史。服务端解析来源、装配运行参数并启动线程 | CLI 可从 ID 或 transcript 文件恢复。沿用原身份时恢复元数据、接管原记录，按条件恢复工作树 |
| 05　重连在线实例 | 检测到驻留实例后先请求刷写缓冲，再按请求决定是否回放，复用现有线程 | 优先尝试 `resume_running_thread`，复用运行实例并接入监听。重新连接可以继续接收在途轮次的输出 | 后台用 `attachJob` 接回已有 worker。前台 `--resume` 走恢复流程，遇后台占用时先尝试交接 |
| 06　身份或来源冲突 | 解析本地 ID 时会报告跨工作目录重复。`session/resume` 拒绝额外目录和 Chat 类型 | 同 ID 线程运行时，拒绝路径不匹配或另传历史的恢复请求。本地存储还检查跨进程写入权 | 非分支恢复检查其他非交互进程的占用，核对作业与会话 ID，可提示接入、停止或分支。此检查未覆盖所有前台进程 |
| 07　同时打开同一会话 | `Attaching` 保存原状态及等待者。后来的加载可以取代先前加载，失败时可还原原状态 | 同一规范 ID 的请求按队列排序。独立且来源明确的会话可并行恢复，别名、路径等来源先独占解析 | daemon 按 `job.short` 识别重复分发。已有作业在停止或回收时有限重试。未确认前台存在按会话 ID 合并恢复的机制 |
| 08　旧操作晚于新实例完成 | 身份写入结果匹配递增的 `install_id`。关闭前还会核对命令通道是否仍指向原实例 | 延迟卸载通过 `remove_thread_if_matches` 和 `Arc::ptr_eq` 核对实例，保留同 ID 的新实例 | 活进程发现及后台接管校验 PID 与启动时间，识别 PID 复用。保护的对象是进程身份 |

### 在线状态、客户端与空闲卸载

| 场景 | Grok Build | Codex | Claude Code |
| --- | --- | --- | --- |
| 09　投递输入与控制 | ACP 处理器解析 `SessionHandle`，通过命令通道投递提示或取消请求 | 拿到 `CodexThread` 后用 `submit` 提交操作，用 `next_event` 消费事件 | 前台由当前会话处理交互。后台可用 `replyToJob` 投递消息，或接入 PTY |
| 10　枚举在线会话 | 内部可枚举驻留 ID。看板名册还合入近期磁盘摘要，以 `resident` 区分在线和休眠 | `thread/loaded/list` 枚举内存中的 ID，`thread/list` 查询已保存的会话 | `listAllLiveSessions` 核验进程登记。`listAliveDaemonJobs` 单独列举活跃后台作业 |
| 11　判断会话状态 | 注册表区分 `Resident / Attaching / Evicted / Closed / Dead / Dormant`。展示层另算工作中、等待输入等状态 | `NotLoaded / Idle / Active / SystemError`。待审批和待用户输入都是 `Active` 的标志 | 进程登记可更新活动与后台状态。作业另有 `state`、`tempo` 和在途任务信息 |
| 12　多个客户端同时接入 | 同一会话维护订阅集合和 driver，driver 离线时可移交给其他订阅者 | 每个线程记录订阅连接，服务端协调监听器的安装与复用 | 后台按接入者登记并订阅输出。Windows 路径在新接入时会断开旧接入者 |
| 13　历史回放与实时输出 | `load` 可回放并按配置恢复代码，`resume` 固定跳过两者。Leader 单播历史给请求方，缓冲接入期间的实时更新，正常增量广播给订阅者 | 恢复可排除历史轮次或请求首屏分页。服务端分别管理连接回放和线程实时监听 | 前台从 transcript 重建对话。后台接入用终端重绘、缓冲输出和实时流，传递的是终端画面与交互 |
| 14　客户端退出 | 仍有订阅者时保留会话。最后一位离开后发送卸载检查，Leader 是否随全部客户端退出另有开关 | `thread/unsubscribe` 只解除该连接的订阅，结果区分未加载、未订阅、退订成功 | `detach` 移除终端接入者和流订阅，worker 可以继续运行 |
| 15　哪些活动阻止卸载 | 加载中、正在运行、计划等待批准或忙闲查询超时时保留实例。异步查询后再核对目标 | 无订阅且非 `Active` 才进入卸载倒计时。审批与用户输入等待也会阻止卸载 | 常规回收检查接入者、近期输入、刚接管、固定标记和在途任务。持续低内存时另有回收固定作业的分支 |
| 16　何时释放运行资源 | 断连检查确认空闲后记录恢复状态、请求正常关闭、移出驻留表并标为 `Dormant` | 从“无人订阅”和“变为非活动”两者中较晚的时间起算 `thread_unload_delay`，到期复查后异步关闭 | daemon 定期扫描并按内存压力触发额外检查，符合条件时回收 worker。前台进程登记表只负责发现 |

### 历史目录、检索与修改

| 场景 | Grok Build | Codex | Claude Code |
| --- | --- | --- | --- |
| 17　保存哪些内容 | `summary.json` 用于识别和展示会话，`chat_history.jsonl` 保存模型历史，`updates.jsonl` 保存回放更新 | 本地 rollout JSONL 保存历史，SQLite 可用时维护可查询元数据。活动会话经 `LiveThread` 追加历史和同步元数据 | 文件路径通常为项目目录下的 `<sessionId>.jsonl`，另存标题和归档等元数据。`--print` 可配合 `--no-session-persistence` |
| 18　列举已保存会话 | ACP `session/list` 限定指定目录的 Build 会话，合并本地与远端并返回游标。本地每页重读固定窗口，游标无法越过该窗口 | `thread/list` 支持目录、来源、归档态、排序和游标等条件 | 按项目、同仓库的多个工作树或跨项目渐进读取，同 ID 保留修改时间较新的记录 |
| 19　继续最近会话 | 可选当前目录最近一条或第 N 条，过滤隐藏和未使用的空记录。若最新记录是未打开的分支，会优先考虑其可选的源会话 | TUI `resume --last` 按更新时间取一条，按当前账号、来源和非归档态过滤，可限定目录。先查状态库，必要时再扫描 | `--continue` 跳过纯记账、被替代和已归档记录。非分支路径还检查后台占用 |
| 20　检索 | `x.ai/session/search` 接收查询词、目录、是否包含内容、偏移及条数 | 列表有 `searchTerm` 过滤，另有实验性 `thread/search`、流式搜索和命中位置查询 | 有自定义标题检索。选择器还可识别粘贴的 ID，并匹配条目的 `searchableText` |
| 21　只读历史 | `x.ai/session/updates` 过滤回退后废弃的分支，支持分页、尾部和按轮读取。`x.ai/session/state` 读取元数据 | `thread/read` 可读在线或离线视图，`thread/turns/list` 与 `thread/items/list` 分别按轮次和条目分页 | 可直接读 transcript 或最近日志。读取消息、按记录关系恢复对话与切换当前身份是不同步骤 |
| 22　修改标题 | 更新持久化标题、通知客户端，按存储配置同步远端 | `thread/name/set` 与元数据更新由管理器按在线与否转交 `LiveThread` 或存储层 | `saveCustomTitle` 持久化标题，`updateSessionName` 更新进程登记中的名称 |
| 23　创建分支 | `fork_session` 将历史复制到新 ID 和目标目录，可指定提示索引和模型。**返回文件结果，尚未启动** | 可在指定轮次之前、之后或最新位置分支，按历史模式引用或复制前缀。**返回已启动的新线程**，并接入监听 | `--fork-session` 用新身份进入恢复流程，继承选定元数据并去除原工作树与重定位目录信息。也有后台分支入口 |
| 24　回退对话 | `rewind/points` 列可选提示位置，`rewind/execute` 按位置和模式执行，区分对话和文件恢复 | `thread/revert` 面向已加载、持久化、分页的线程。停旧实例，切换历史，再按原 ID 重载并保留订阅 | REPL 的 `rewindConversationTo` 截断对话，`restoreCode` 单独调用文件历史恢复 |

### 归档、关闭、故障与重启

| 场景 | Grok Build | Codex | Claude Code |
| --- | --- | --- | --- |
| 25　归档 | Dashboard 要求已加载目标可关闭，移除工作区成员关系并关闭本地视图，保留会话历史 | 服务端先处理在线实例。本地存储检查写入者，把所属 rollout 移入归档目录并更新索引 | 选择器写入 `archived`、`at`、`by`，文件后端使用 `archived.json`，默认列表可隐藏归档项 |
| 26　恢复可见性 | 显式重新加载会登记工作区接纳请求。未确认存在与 Codex 等价的独立反归档 RPC | `thread/unarchive` 将归档文件移回活动存储并更新元数据 | 选择器可显示归档项并取消归档，发送新提示时也有解除归档的路径 |
| 27　关闭单个运行实例 | `session/close` 等待加载和输入受理，复查目标，取消当前运行并请求退出。结果区分已关闭、不驻留、实例已替换 | Core 提供 `shutdown_and_wait`。App Server 的 `thread/closed` 是通知，客户端退订另走 `thread/unsubscribe` | 前台退出时刷写存储并清理进程登记。后台 `killJob` 停止作业，终端分离可保留作业 |
| 28　删除持久化数据 | Build 删除入口先停止在线实例，再由 `delete_session_history` 按配置处理远端、本地目录和全文索引 | `thread/delete` 先处理在线实例，存储层检查引用与写入权，删除相应 rollout 和状态记录 | `deleteJob` 在确认停止后清理作业目录，另有过期消息清理。未确认普通会话的按 ID 永久删除入口 |
| 29　发现异常退出 | 监督器检查线程是否结束。仍驻留却退出的标记为 `DeadFailed`，正常卸载后结束的线程只回收句柄 | 恢复入口识别已停止实例并清理。状态层能呈现 `SystemError`，读取时可把失去运行实例的未完成轮次标为中断 | 活进程枚举核验进程身份，条件允许时清除已消失进程的记录。daemon 另处理 worker 崩溃、重试和最终失败 |
| 30　宿主重启后恢复 | 从磁盘摘要重建可发现的休眠条目，按需加载。未确认 Leader 自动恢复上次全部驻留线程 | daemon 可交接持久化线程 ID 快照，新进程消费快照后后台冷恢复，保留客户端已经接管的实例 | daemon 读取旧作业名册，核验存活的进程，满足条件时重新接管并恢复通信 |
| 31　全局退出 | `flush_all_sessions` 在同一宽限期内反复枚举活实例，按通道去重发送正常关闭请求，记录超时者 | `shutdown_all_threads_bounded` 并发等待，区分完成、提交失败和超时，仅移除完成项。App Server 传入 10 秒 | 前台刷写本进程会话。`daemon stop` 可用 `--keep-workers` 保留后台进程，无法确认归属的进程也会保留记录 |
| 32　等待超时或操作失败 | 显式关闭的多个等待阶段共用总预算。加载失败可恢复被替换的状态，忙闲查询超时则暂缓卸载 | 空闲卸载等待 10 秒后告警并继续等待同一个关闭操作。归档或删除准备阶段超时会继续交给存储层检查 | 后台删除若无法确认作业已停，返回 `kill_unconfirmed`，保留作业目录和工作树 |

**Codex 回退的两个前置条件发生在不同阶段。** App Server 首先用 `load_thread` 从在线表取实例，拒绝临时线程和非分页历史。随后它保存设置、停掉旧实例、等待监听器排空，才调用存储层。此时本地存储要求写入者已经退出，创建引用保留前缀的新 rollout 并切换 SQLite 中的路径，旧文件保持不变。服务端随后尝试用原 ID 重载，核对返回 ID 并恢复运行设置。

## 对照 Aelita 当前边界

本次检查时，`modules/` 和根工作区尚无 `aelita-session-manager`。以下区分冻结代码已经提供的接口与项目文档描述的管理职责。

| 场景 | 冻结的 `aelita-session` 已提供 | 与管理方或宿主的衔接 |
| --- | --- | --- |
| 新建与恢复 | [Session::new 与 Session::resume](../../modules/aelita-session/src/session.rs) 都返回 `(MailAddr, ActorHandle)`。新建时独占创建窗口文件，恢复读取当前 `Context` | 宿主提供会话 ID、[上下文绝对路径和运行配置](../../modules/aelita-session/src/data.rs)。会话来源、轮次起点、累计用量和回答边界可由宿主通过 `ResumeOptions` 传入 |
| 查址与投递 | [邮箱](../../modules/aelita-session/src/mail.rs) 可克隆，`input` 接收输入，`control` 接收状态查询、中断、继续、配置、压缩与历史操作 | [项目的寻址模型](../Design/Actor通信寻址与跨层交互抽象概念模型_2026-11-29.md)将在线地址簿和离线恢复交给管理层。获得地址后，常规消息直达会话 |
| 忙闲与所有权 | `SessionStatus` 返回 ID、模式、权限、`busy` 和 `tail`。`ActorHandle::close(self)` 请求关闭并等待，`join(self)` 等待自然退出。丢弃句柄也会请求关闭 | 可分发的邮箱地址和独占的退出句柄需要区分。客户端是否连接、是否已归档和是否有运行实例，不能从 `busy` 推出 |
| 分支与回退 | [ForkRequest](../../modules/aelita-session/src/history.rs) 预先生成分支 ID。空闲时复制内存窗口，忙时取最近提交版本，回信给出新文件路径。`Rewind` 在会话内执行 | 调用方关联分支 ID 与路径，选择何时恢复新分支。就“分支完成后是否已启动”而言，与 Grok 的文件分支相同 |
| 历史与归档 | [持久化说明](../../modules/aelita-session/README.md)明确窗口文件只保存当前上下文。`SessionRuntime.events` 交给宿主独立记录 | 完整对话回放依赖事件档案。[工作区设计](../Design/WorkspaceRegistry细化设计_2026-12-02.md)将归属与归档账本列在工作区侧，将在线实例生命周期列在管理侧 |
| 退出与故障 | [会话循环](../../modules/aelita-session/src/session_loop/mod.rs)区分用户关闭、宿主退出和致命错误，发布关闭事件并返回退出结果或错误 | 管理方可用独占句柄观察退出结果。关闭实例不会替宿主执行工作区归档或历史删除 |

## 源码索引

调研依据为下列本地版本的实现与测试源码，未运行三个产品或其测试套件。每个文件名后列出相关行段，链接指向首段起点。

### Grok Build

`G:\BACK\code\agent\grok-build` · Git `99628f24b8c96622dd4d6bca819b5cb2880ba827` · `SOURCE_REV` 为 `559751fdcec02d413e4c57c8832ab275e4f44980`。

路径相对 `crates/codegen/xai-grok-shell/src/`。标有 `pager/` 的路径相对 `crates/codegen/xai-grok-pager/src/`。

| 矩阵编号 | 核对内容 | 源码位置 |
| --- | --- | --- |
| 01–05、09 | ACP 入口、ID、启动与投递 | [`agent/mvp_agent/acp_agent.rs:1003-1055,1468-1487,1980-2045`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/acp_agent.rs#L1003)<br>[`agent/mvp_agent/session_setup.rs:486-506,579-590,764-867`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_setup.rs#L486)<br>[`session/handle.rs:53-60`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/session/handle.rs#L53)<br>[`session/acp_session_impl/spawn.rs:71-74,2567-2577,2763-2807`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/session/acp_session_impl/spawn.rs#L71) |
| 02–03、07–08、11 | SessionRegistry、原状态保留、实例编号与加载等待 | [`agent/mvp_agent/session_registry.rs:7-103,293-320,589-630,661-705,873-947`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_registry.rs#L7)<br>[`agent/mvp_agent/agent_ops.rs:2962-3085`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/agent_ops.rs#L2962) |
| 04–06、13、30 | AttachPolicy、重连刷写与冷启动 | [`agent/mvp_agent/session_setup.rs:237-278,1079-1166,1339-1477,2420-2442`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_setup.rs#L237)<br>[`agent/mvp_agent/agent_ops.rs:2912-2951`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/agent_ops.rs#L2912) |
| 06、17、19 | 目录识别、同 ID 歧义、最近会话与磁盘布局 | [`session/persistence.rs:506-525,779-837,1294-1322,1374-1437`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/session/persistence.rs#L506)<br>[`session/storage/mod.rs:28-38`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/session/storage/mod.rs#L28)<br>[`pager/app/cli.rs:1377-1419`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-pager/src/app/cli.rs#L1377) |
| 10–11、29–30 | 驻留 ID、名册合并、状态增量与线程回收 | [`agent/mvp_agent/session_lifecycle.rs:152-180,342-429,479-488,510-563`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_lifecycle.rs#L152)<br>[`agent/roster.rs:1-10,95-165`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/roster.rs#L1) |
| 12–16、32 | Leader 单播与断连、角色移交、忙闲复查 | [`leader/server.rs:423-433,1662-1708`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/leader/server.rs#L423)<br>[`agent/mvp_agent/agent_ops.rs:2819-2911`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/agent_ops.rs#L2819)<br>[`agent/mvp_agent/session_lifecycle.rs:564-584`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_lifecycle.rs#L564) |
| 18、20–21 | 目录过滤、本地窗口上限、搜索与分页读取 | [`agent/handlers/session.rs:291-344`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/handlers/session.rs#L291)<br>[`session/unified_list/mod.rs:208-273,369-387,432-475`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/session/unified_list/mod.rs#L208)<br>[`extensions/session_search.rs:78-176`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/extensions/session_search.rs#L78)<br>[`extensions/session_updates.rs:1-27,115-189`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/extensions/session_updates.rs#L1)<br>[`extensions/session_state.rs:1-2,46-88`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/extensions/session_state.rs#L1) |
| 22–24、28 | 改名、删除、分支创建与回退 | [`extensions/session_admin.rs:98-197,418-469`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/extensions/session_admin.rs#L98)<br>[`session/fork.rs:1-30,73-126,177-189`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/session/fork.rs#L1)<br>[`extensions/rewind.rs:1-20,66-89`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/extensions/rewind.rs#L1) |
| 25–26 | 看板移除成员与显式再次接纳 | [`pager/app/dispatch/dashboard.rs:2299-2356`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-pager/src/app/dispatch/dashboard.rs#L2299)<br>[`pager/app/workspace_membership.rs:269-334,448-466`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-pager/src/app/workspace_membership.rs#L269)<br>[`pager/app/workspace_sync.rs:94-130`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-pager/src/app/workspace_sync.rs#L94) |
| 08、27–28、31–32 | 目标校验、单会话关闭、删除前退出与批量刷写 | [`agent/mvp_agent/session_lifecycle.rs:42-137`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_lifecycle.rs#L42)<br>[`agent/mvp_agent/session_setup.rs:2443-2460`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_setup.rs#L2443)<br>[`agent/activity.rs:33-36,108-150`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/activity.rs#L33) |
| 07–08、14–16、32 | 测试源码涵盖加载失败、关闭与替换竞态、断连碰上加载 | [`agent/mvp_agent/tests/session_resume_close_tests.rs:123-153,220-270,292-339,393-400,604-636,709-718`](file:///G:/BACK/code/agent/grok-build/crates/codegen/xai-grok-shell/src/agent/mvp_agent/tests/session_resume_close_tests.rs#L123) |

### Codex

`D:\Code\Github\codex` · Git `7caec30d71274a454258e7cd8e24327225269e25`。路径相对 `codex-rs/`。

| 矩阵编号 | 核对内容 | 源码位置 |
| --- | --- | --- |
| 01–03、09–10 | ThreadId、注册表、首次配置、句柄操作 | [`protocol/src/thread_id.rs:28-33`](file:///D:/Code/Github/codex/codex-rs/protocol/src/thread_id.rs#L28)<br>[`core/src/thread_manager/registry.rs:23-45`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager/registry.rs#L23)<br>[`core/src/thread_manager.rs:174-176,198-218,1259-1303,3235-3252,3295-3349`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager.rs#L174)<br>[`core/src/codex_thread.rs:360-366,498-505,1170-1173,1436-1441`](file:///D:/Code/Github/codex/codex-rs/core/src/codex_thread.rs#L360) |
| 04–07、13、29 | 冷恢复、运行中重连、首屏与来源核验 | [`core/src/thread_manager.rs:2771-2807`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager.rs#L2771)<br>[`app-server/src/request_processors/thread_processor.rs:4060-4114,4161-4204,4577-4668,4809-4866,5132-5250`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L4060)<br>[`app-server/src/request_processors/thread_processor/resume_permit.rs:1-75`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor/resume_permit.rs#L1) |
| 06、17、22 | 在线与离线元数据写入、持久化与写入权 | [`thread-store/README.md:3-25`](file:///D:/Code/Github/codex/codex-rs/thread-store/README.md#L3)<br>[`thread-store/src/local/live_writer.rs:27-139`](file:///D:/Code/Github/codex/codex-rs/thread-store/src/local/live_writer.rs#L27)<br>[`thread-store/src/local/mod.rs:403-430`](file:///D:/Code/Github/codex/codex-rs/thread-store/src/local/mod.rs#L403)<br>[`core/src/thread_manager.rs:1326-1374`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager.rs#L1326)<br>[`app-server/src/request_processors/thread_processor.rs:2026-2049,2203-2222`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L2026) |
| 10、18、20–21 | 已保存列表、在线列表、搜索、读视图与轮次分页 | [`app-server/src/request_processors/thread_processor.rs:2796-2820,2906-2957,2975-3004,3199-3250,3276-3374,3456-3493,3819-3854`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L2796)<br>[`app-server-protocol/src/protocol/common.rs:818-828,891-954`](file:///D:/Code/Github/codex/codex-rs/app-server-protocol/src/protocol/common.rs#L818) |
| 11–14、29 | 订阅、监听器、回放、连接移除及状态推导 | [`app-server/src/thread_state.rs:479-503,579-605,740-885`](file:///D:/Code/Github/codex/codex-rs/app-server/src/thread_state.rs#L479)<br>[`app-server/src/thread_status.rs:441-463`](file:///D:/Code/Github/codex/codex-rs/app-server/src/thread_status.rs#L441)<br>[`app-server/src/request_processors/thread_processor.rs:1202-1232,1602-1614`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L1202) |
| 08、15–16、27、32 | 卸载计时、到期复查、异步等待与按实例移除 | [`app-server/src/request_processors/thread_lifecycle.rs:39-117,496-502,651-676,926-989`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_lifecycle.rs#L39)<br>[`core/src/thread_manager.rs:1754-1774`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager.rs#L1754)<br>[`app-server-protocol/src/protocol/common.rs:619-630,2103-2113`](file:///D:/Code/Github/codex/codex-rs/app-server-protocol/src/protocol/common.rs#L619) |
| 19 | TUI 最近会话筛选与扫描回退 | [`tui/src/lib.rs:811-895,1008-1030,1745-1777`](file:///D:/Code/Github/codex/codex-rs/tui/src/lib.rs#L811) |
| 23 | 分支边界、历史复制或引用、启动和挂接监听 | [`core/src/thread_manager.rs:231-250,1901-1955`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager.rs#L231)<br>[`app-server/src/request_processors/thread_processor.rs:5604-5667,5817-5836,5900-5929,6000-6047`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L5604) |
| 24 | 回退入口、等待退出、存储切换与原 ID 重载 | [`app-server/src/request_processors/thread_processor.rs:1154-1169,2306-2403,2454-2511,2569-2590`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L1154)<br>[`thread-store/src/local/revert_thread.rs:15-46`](file:///D:/Code/Github/codex/codex-rs/thread-store/src/local/revert_thread.rs#L15) |
| 25–26、28、32 | 服务端移除准备、归档、反归档与删除 | [`app-server/src/request_processors/thread_processor.rs:1234-1267,1879-1919,2266-2304`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L1234)<br>[`app-server/src/request_processors/thread_delete.rs:32-114`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_delete.rs#L32)<br>[`thread-store/src/local/archive_thread.rs:15-145`](file:///D:/Code/Github/codex/codex-rs/thread-store/src/local/archive_thread.rs#L15)<br>[`thread-store/src/local/unarchive_thread.rs:86-198`](file:///D:/Code/Github/codex/codex-rs/thread-store/src/local/unarchive_thread.rs#L86)<br>[`thread-store/src/local/delete_thread.rs:1-10,118-148,258-345`](file:///D:/Code/Github/codex/codex-rs/thread-store/src/local/delete_thread.rs#L1) |
| 30–31 | daemon 交接与全局退出结果 | [`app-server/src/daemon_thread_recovery.rs:1-49`](file:///D:/Code/Github/codex/codex-rs/app-server/src/daemon_thread_recovery.rs#L1)<br>[`core/src/thread_manager.rs:1777-1825`](file:///D:/Code/Github/codex/codex-rs/core/src/thread_manager.rs#L1777)<br>[`app-server/src/request_processors/thread_processor.rs:1463-1468`](file:///D:/Code/Github/codex/codex-rs/app-server/src/request_processors/thread_processor.rs#L1463) |
| 05–06、14、24 | 测试源码涵盖跨进程写入、在途重连、断连后延迟卸载和活动轮次回退 | [`app-server/tests/suite/v2/thread_resume.rs:546-572,5616-5628,5701-5715,5820-5833`](file:///D:/Code/Github/codex/codex-rs/app-server/tests/suite/v2/thread_resume.rs#L546)<br>[`app-server/tests/suite/v2/connection_handling_websocket.rs:522-558`](file:///D:/Code/Github/codex/codex-rs/app-server/tests/suite/v2/connection_handling_websocket.rs#L522)<br>[`app-server/tests/suite/v2/thread_revert.rs:425-435,616-633`](file:///D:/Code/Github/codex/codex-rs/app-server/tests/suite/v2/thread_revert.rs#L425) |

### Claude Code

`J:\Analysis\CC\JS-project-restored` · `2.1.332-reconstruction.1`。这是从 Claude Code 2.1.332 发布包恢复的 Bun 工程。版本及重建范围见 [package.json](file:///J:/Analysis/CC/JS-project-restored/package.json#L1) 与 [README](file:///J:/Analysis/CC/JS-project-restored/README.md#L1)。路径相对 `src/`，保留重建工程的 chunk 文件名。

| 矩阵编号 | 核对内容 | 源码位置 |
| --- | --- | --- |
| 01–02、04、17 | 根身份、切换通知、CLI 校验与关闭持久化 | [`_unclassified/chunk-14x7j5a0.js:5460-5499,5571-5604`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-14x7j5a0.js#L5460)<br>[`_unclassified/chunk-4xs6gdzs.js:1974-1980,5340-5349,5956-5959,6963-6969`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-4xs6gdzs.js#L1974)<br>[`runtime/shared-functions/sessionIdExists.js:9-19`](file:///J:/Analysis/CC/JS-project-restored/src/runtime/shared-functions/sessionIdExists.js#L9) |
| 02–03、08、10–11、22、27、29 | 进程登记、名称与活动更新，存活核验与清理 | [`_unclassified/chunk-fsawyn72.js:36865-36997,37032-37125`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-fsawyn72.js#L36865)<br>[`_unclassified/chunk-g4c7mkay.js:884-934,976-1022,1048-1074`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-g4c7mkay.js#L884) |
| 04–06、13、23 | 非分支占用检查、接管记录与分支身份 | [`cli/main.js:3542-3576,3612-3638`](file:///J:/Analysis/CC/JS-project-restored/src/cli/main.js#L3542)<br>[`_unclassified/chunk-czjxnb1j.js:24-77`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-czjxnb1j.js#L24)<br>[`_unclassified/chunk-5dpm0a9v.js:959-991,1058-1077`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-5dpm0a9v.js#L959)<br>[`runtime/shared-runtime.js:19002-19033,20747-20781`](file:///J:/Analysis/CC/JS-project-restored/src/runtime/shared-runtime.js#L19002) |
| 02、07–08、30 | 后台作业短 ID、去重、预热认领、启动与重新接管 | [`_unclassified/chunk-nm474f56.js:1005-1032`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-nm474f56.js#L1005)<br>[`_unclassified/chunk-3ck2n7pf.js:996-1008,1142-1156,1174-1215,1266-1332`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-3ck2n7pf.js#L996)<br>[`_unclassified/chunk-qcma485q.js:1570-1581,1622-1655`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-qcma485q.js#L1570) |
| 03、05、09–10、12–14 | 查找、投递、接入、重绘、Windows 替换连接与分离 | [`_unclassified/chunk-k6qnfmrm.js:1495-1537,1583-1610,1763-1808,1857-1885`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-k6qnfmrm.js#L1495)<br>[`_unclassified/chunk-fps4eaa3.js:1525-1536,1581-1625,1670-1685`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-fps4eaa3.js#L1525) |
| 11、15–16、29 | 回收条件、资源压力、退出登记与崩溃处理 | [`_unclassified/chunk-3ck2n7pf.js:1360-1390,1543-1561,1627-1655`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-3ck2n7pf.js#L1360)<br>[`_unclassified/chunk-qcma485q.js:1264-1304,1380-1463,2320-2403,2439-2453`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-qcma485q.js#L1264) |
| 17–19、21 | 记录位置、读取、项目聚合与最近会话筛选 | [`runtime/shared-runtime.js:14741-14763,20211-20249,23003-23044,23513-23572,23711-23771,24663-24688,65230-65280`](file:///J:/Analysis/CC/JS-project-restored/src/runtime/shared-runtime.js#L14741)<br>[`runtime/shared-functions/_unclassified/scc_00810-uue.js:6-17`](file:///J:/Analysis/CC/JS-project-restored/src/runtime/shared-functions/_unclassified/scc_00810-uue.js#L6)<br>[`runtime/shared-functions/_unclassified/scc_00406-oWt.js:5-11`](file:///J:/Analysis/CC/JS-project-restored/src/runtime/shared-functions/_unclassified/scc_00406-oWt.js#L5) |
| 20、22、25–26 | 选择器、标题写入、归档标记与解除归档 | [`runtime/shared-runtime.js:17357-17363,18449-18451,20506-20543,21626-21649`](file:///J:/Analysis/CC/JS-project-restored/src/runtime/shared-runtime.js#L17357)<br>[`_unclassified/chunk-95g86bxw.js:63-81,485-500,812-840,1172-1178`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-95g86bxw.js#L63)<br>[`_unclassified/chunk-c927a2t6.js:85-93,208-232,390-415`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-c927a2t6.js#L85) |
| 23–24 | 后台分支、前台切换、对话回退与文件恢复 | [`ui/repl/session-runtime.js:2505-2547,21050-21069,22109-22171,22232-22245,22331-22334`](file:///J:/Analysis/CC/JS-project-restored/src/ui/repl/session-runtime.js#L2505) |
| 27–28、31–32 | 前台退出、停止作业、删除目录、过期清理和停止 daemon | [`runtime/shared-runtime.js:11279-11289,15490-15511`](file:///J:/Analysis/CC/JS-project-restored/src/runtime/shared-runtime.js#L11279)<br>[`_unclassified/chunk-k6qnfmrm.js:1383-1414,2012-2035,2183-2228`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-k6qnfmrm.js#L1383)<br>[`_unclassified/chunk-kx5gd0n6.js:2166-2194,2205-2229`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-kx5gd0n6.js#L2166)<br>[`_unclassified/chunk-3ck2n7pf.js:3051-3104`](file:///J:/Analysis/CC/JS-project-restored/src/_unclassified/chunk-3ck2n7pf.js#L3051) |
