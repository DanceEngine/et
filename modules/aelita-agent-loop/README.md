# aelita-agent-loop

L1 无持久状态、单所有权零锁 ReAct 执行循环内核。

## 内部依赖

- `aelita-compaction`
- `aelita-events`
- `aelita-hooks`
- `aelita-permission`
- `aelita-protocol-serialization`
- `aelita-sampler`
- `aelita-tool-executor`
- `aelita-tools`
- `aelita-types`

## 职责与模块

- `agent_loop` 接收宿主的 `&SamplerMailAddr` 和会话状态，逐轮调用 `run_turn`。宿主从 `AgentLoopFinished` 读取终止原因，流程故障由 `LoopError` 返回。
- `prompt_queue` 在轮前处理输入变更、插话、抢占和后续任务。`config` 在配置通过 Hook 和模型切换预检后提交变更。
- `compaction` 在轮前检查窗口，压缩已消费的历史并保留待处理输入。`recovery` 根据失败原因和剩余额度决定是否重发。
- `turn/mod.rs` 执行一次请求。`sampling` 转发采样事件，完整工具块到达时立即交给 `tools` 审批和执行，结果按调用顺序写回。`lifecycle` 处理轮次 Hook、用量与结束事件。

## 中断与继续

宿主取消当前运行的令牌，等待循环结束。再通过 `LoopCommand::Prompt` 提交新输入，复用原有会话、队列和采样器邮箱，用新的令牌调用 `run_agent_loop`。

真实测试读取工作区的模型配置。混沌用例使用 `aelita-chaos-proxy`，默认从测试构建目录查找可执行文件，也可以用 `AELITA_CHAOS_PROXY_BIN` 指定路径。代理只监听本机回环地址。

```powershell
cargo build --manifest-path modules/aelita-chaos-proxy/Cargo.toml --target-dir target
cargo test -p aelita-agent-loop --test turn agent_loop::resume:: -- --ignored --nocapture --test-threads=1
```
