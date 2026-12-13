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
        busy -->|归还数据和未领取命令| save[原子提交工作窗口]
        save --> idle
        idle -->|Fork 转交内存窗口| fork[原子创建分支文件]
        busy -->|Fork 读取上次提交| fork
    end
    inbox -->|oneshot 回执| client
    fork -->|oneshot 返回绝对路径| client
    busy -->|过程事件| observer[宿主观测通道]
    save -->|AgentLoopFinished| observer
    owner[ActorHandle] -->|请求关闭| actor
```

## 调度顺序

1. 空闲时按批收件。遇到模式或权限变更，先执行门禁并回信，再回答同一控制邮箱后续的状态查询。
2. 运行时，AgentLoop 独占上下文、Hook、权限和工具执行资源。同一个 Actor 继续收件、处理取消和转发事件。有待应用的变更时，新输入留在收件队列。
3. 忙时创建分支期间继续收件、驱动 AgentLoop。原会话下一次提交前会等本次受理的分支读取完旧文件。
4. 运行归还后，未领取的命令排在后来邮件之前。提交工作窗口后，若本次正常回答且没有外部待办，允许当前模式提交下一条输入，随后交付 `AgentLoopFinished`。
5. 所有地址释放后，排完已受理且可运行的工作再退出。主动关闭时取消当前运行，等待归还，拒绝未处理的邮件，调用结束 Hook 并交付 `SessionClosed`。
