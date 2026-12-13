# SessionLoop 的调度与归还

```mermaid
flowchart LR
    client[发件人] -->|SessionMail| input[MailAddr.input]
    client -->|SessionCommand| control[MailAddr.control]
    subgraph actor[单个 Session Actor]
        input --> inbox[有界收件队列]
        control --> inbox
        inbox -->|逐件处理| idle[空闲]
        idle -->|独占借用 LoopState| busy[运行 AgentLoop]
        inbox -->|轮间输入或中断| busy
        busy -->|轮末和压缩 Hook| save[原子提交活跃 Context]
        busy -->|归还时补写变化| save
        busy -->|归还数据和未领取命令| idle
        idle -->|Rewind 先写后换| save
        idle -->|Fork 读取内存窗口| fork[排他创建分支文件]
        busy -->|Fork 读取上次提交| fork
    end
    inbox -->|oneshot 回执| client
    fork -->|oneshot 返回绝对路径| client
    busy -->|过程事件| observer[宿主观测通道]
    idle -->|提交完成后发送 AgentLoopFinished| observer
    owner[ActorHandle] -->|请求关闭| actor
    owner -->|设置或取消空闲时长| idle
    idle -->|连续空闲到期且两条邮箱无在途投递| evict[SessionEvicted]
    evict --> observer
```

## 调度顺序

1. 空闲时按批收件。遇到模式或权限变更，先执行门禁并回信，再回答同一控制邮箱后续的状态查询。
2. 运行时，AgentLoop 独占上下文、Hook、权限和工具执行资源。同一个 Actor 继续收件、处理取消和转发事件。有待应用的变更时，新输入留在收件队列。
3. 每个成功 Turn 和每次成功压缩都提交活跃窗口。忙时 Fork 在打开源文件的时刻取得最近一次完整提交。范围只在该版本上解析。回信给出目标绝对路径，随后发送分支事件。
4. 归还时等待已受理的分支任务，补写最后一次提交后的变化，未领取的命令排在后来邮件之前。原模式先接收运行结果。扩展建议在外部输入、控制变更和关闭检查之后才进入队列。
5. 回退复用同一组切点。先写入选定前缀，成功后替换内存窗口、更新尾部标识并通知扩展。已发生的用量和轮次保留。
6. 宿主允许自动卸载时，运行归还、待办清空且模式允许后才计时。控制邮件与到期同时就绪时先收信，查询沿用原期限。到期复查策略和待办，只有同时取得两条邮箱全部容量才关闭，交付 `SessionEvicted(IdleTimeout)` 后释放实例。
7. 所有地址释放后，排完已受理且可运行的工作再退出。主动关闭时取消当前运行，等待归还，拒绝未处理的邮件，调用结束 Hook 并交付 `SessionClosed`。
