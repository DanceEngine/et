```mermaid
flowchart LR
    MAIL["MailAddr(SessionMail)\n(mpsc::Sender · 仅投递邮箱)"]
    CADDR["ControlAddr\n(多写端 · 运行控制 · 无销毁权)"]
    OWNER["OwnerHandle\n(严格独占 · Evict / Close / join)"]

    subgraph SESS["单在线 Session 实例"]
        MBOX["mail\n(有界 mpsc)"]
        CMD["commands\n(有界 mpsc)"]
        PQ["内部 PromptQueue\n(无界 mpsc)"]
        CTRL["control_task\n(run_session_loop · 唯一串行控制循环)"]
        RUN["run_task (瞬态 · 至多 1 个)\nAgentLoop::run 或 ManualCompaction"]
        PERS["persistence_task\n(独立写入任务 · 独占 Storage 插件)"]
        BCAST["broadcast::Sender\n(非阻塞扇出 → L3 Observation 根 / UI)"]
    end

    MAIL -- "SessionMail + oneshot 受理回执" --> MBOX
    CADDR -- "控制命令 + oneshot 回执" --> CMD
    OWNER -- "Evict / close_token + join" --> CTRL
    OWNER -. "双向监护 join 后销毁 Cordis 子作用域" .-> PERS
    MBOX --> CTRL
    CMD --> CTRL
    CTRL -- "同步写入内部 PromptQueue" --> PQ
    PQ -. "Idle: CTRL 归约\nBusy: run_task 持有读端" .-> RUN
    CTRL -- "开工: move Box(RunData) + RunControl" --> RUN
    RUN -- "Observation (有界 mpsc)" --> CTRL
    RUN -- "结束: JoinHandle 归还 (Box(RunData), outcome)" --> CTRL
    CTRL -- "PersistenceRequest (有界 mpsc)\nSharedRecord / CommitOwned" --> PERS
    CTRL -- "Arc(ObservationRecord)" --> BCAST
```



## 三、单轮主循环与状态流转全景

```mermaid
flowchart TD
    BOOT["入口: Create / Load / Fork\n初始化或冷恢复修复尾部 → 写初始基点 → 挂载 Cordis 子作用域\n触发 on_session_start / on_fork → 安装 Occupancy::Idle"] --> DRAIN

    subgraph LOOP["run_session_loop 主循环"]
        DRAIN["步骤 1: 有界排空 owner_commands、commands 与 mail_rx (各最多容量条)\n检查 close_token.is_cancelled()"]
        DRAIN -- "Evict 放行 / Close / 通道全关 / 致命错" --> EXIT_TAIL
        DRAIN -- "继续" --> OCC{"occupancy?"}

        OCC -- "None" --> LOST["OccupancyLost"] --> EXIT_TAIL

        OCC -- "Idle(Box)" --> DECIDE["步骤 2: Idle 顺序契约\n① drain_plugin_ops → 未消费配置同步 → 延迟 SwitchMode\n② 若存在 pending_compact → 启动 ManualCompaction (转 Busy)\n③ 排空 data.queue 新记录执行算法 S 归约 (不领取)\n④ 若 deferred_call 为 None 且有可领取项 → 启动 AgentLoop (转 Busy)"]

        DECIDE -- "已转 Busy" --> SEL_BUSY
        DECIDE -- "保持 Idle" --> SEL_IDLE["步骤 3a: Idle select! (biased) → 收成拥有所有权的 Wake\n① close_token.cancelled()\n② owner_commands.recv()\n③ commands.recv()\n④ mail_rx.recv()"]

        OCC -- "Busy(ActiveRun)" --> SEL_BUSY["步骤 3b: Busy select! (biased) → 收成拥有所有权的 Wake\n① owner_commands.recv()\n② commands.recv()\n③ mail_rx.recv()\n④ active.obs_rx.recv() [if !active.obs_closed]\n⑤ &mut active.handle\n⑥ close_token.cancelled()"]

        SEL_IDLE -- "Wake::OwnerCmd / Command(Some)" --> H_CMD["步骤 4: handle_command"] --> DRAIN
        SEL_IDLE -- "Wake::Mail(Some)" --> H_MAIL["步骤 4: handle_mail\n写入内部 prompt_tx 并立即回执"] --> DRAIN
        SEL_IDLE -- "Wake::Command(None) / Close" --> EXIT_TAIL

        SEL_BUSY -- "Wake::OwnerCmd / Command(Some)" --> H_CMD
        SEL_BUSY -- "Wake::Mail(Some)" --> H_MAIL
        SEL_BUSY -- "Wake::Observation(Some)" --> PUB["单点定序 ObservationRecord: 赋 seq · 受检累加 UsageTracker · 核销 preempt\n→ 扇出 persistence_task + broadcast"] --> DRAIN
        SEL_BUSY -- "Wake::Observation(None)" --> MARK["置 active.obs_closed = true (保持 Busy)"] --> DRAIN
        SEL_BUSY -- "Wake::Completed(Ok)" --> RESTORE["take Busy → 唯一归还路径 restore_idle\n同步覆盖配置并写回 Idle → 排空剩余 obs_rx → 更新 deferred_call"] --> DRAIN
        SEL_BUSY -- "Wake::Completed(Err)" --> PANIC["occupancy = None · ActiveTaskLost"] --> EXIT_TAIL
        SEL_BUSY -- "Wake::Command(None) / Close" --> EXIT_TAIL
    end

    EXIT_TAIL["统一退出收尾\nEvict 路径: 见 8.1\nClose / 异常路径: 见 8.2"]
```