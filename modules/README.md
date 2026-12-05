# Modules

`modules/` 存放 Aelita 的核心运行时 crate、基础路径库与内置工具模块。各模块的详细职责、子模块划分与实现说明位于对应目录下的 `README.md`。

## 核心运行时与基础库

| Crate | 路径 | 内部依赖 | 职责简介 | 详细说明 |
| --- | --- | --- | --- | --- |
| `aelita-types` | `modules/aelita-types` | 无 | 全项目共享的强类型基础模型、会话上下文与协议回传结构 | [README](./aelita-types/README.md) |
| `aelita-protocol` | `modules/aelita-protocol` | 无 | OpenAI Chat Completions / OpenAI Responses / Anthropic Messages 上游 wire format 数据模型 | [README](./aelita-protocol/README.md) |
| `aelita-protocol-serialization` | `modules/aelita-protocol-serialization` | `aelita-types` | 协议无关的零拷贝、SIMD 加速 LLM 请求序列化引擎 | [README](./aelita-protocol-serialization/README.md) |
| `aelita-sampler` | `modules/aelita-sampler` | `aelita-protocol`, `aelita-types` | 基于单线程 Actor 的网络采样、有界零拷贝 SSE 分帧与三协议响应解码层 | [README](./aelita-sampler/README.md) |
| `aelita-events` | `modules/aelita-events` | `aelita-types` | 全链路统一观测事件模型、有界背压观测通道与协议语义错误分类 | [README](./aelita-events/README.md) |
| `aelita-token-estimation` | `modules/aelita-token-estimation` | 无 | 纯计算、零依赖的 Token 估算与上下文窗口占比算术原语 | [README](./aelita-token-estimation/README.md) |
| `aelita-compaction` | `modules/aelita-compaction` | `aelita-events`, `aelita-protocol-serialization`, `aelita-sampler`, `aelita-token-estimation`, `aelita-types` | 版本化上下文压缩策略、V1 实现、压缩后状态重建与跨版本共享工具库 | [README](./aelita-compaction/README.md) |
| `aelita-hooks` | `modules/aelita-hooks` | `aelita-events`, `aelita-tools`, `aelita-types` | 单所有权零锁 `AgentLoopHook` 全生命周期契约、组合链与防无限续跑护栏 | [README](./aelita-hooks/README.md) |
| `aelita-permission` | `modules/aelita-permission` | `aelita-events`, `aelita-tools`, `aelita-types`（可选 feature `llm-reviewer`: `aelita-protocol-serialization`, `aelita-sampler`） | 单所有权零锁工具权限裁决引擎、分层规则匹配、授权存储、自动审查与子代理权限收紧 | [README](./aelita-permission/README.md) |
| `aelita-tools` | `modules/aelita-tools` | `aelita-events`, `aelita-protocol-serialization`, `aelita-token-estimation`, `aelita-types` | 零拷贝 Trait 化工具定义、预编码 Schema Arena 注册表与 AgentLoop 工具运行时契约 | [README](./aelita-tools/README.md) |
| `aelita-tool-search` | `modules/aelita-tool-search` | `aelita-tools`, `aelita-types` | 零锁多通道混合语义检索（BM25F/词干/CJK/概念词簇/3-gram/向量 RRF）、三模式延迟投影与元工具 | [README](./aelita-tool-search/README.md) |
| `aelita-tool-executor` | `modules/aelita-tool-executor` | `aelita-events`, `aelita-protocol-serialization`, `aelita-tool-search`, `aelita-tools`, `aelita-types` | 零锁流式主动派发工具执行器、`O(1)` 截断落盘、三桶聚合预算与 1:1 配对修复 | [README](./aelita-tool-executor/README.md) |
| `aelita-agent-loop` | `modules/aelita-agent-loop` | `aelita-compaction`, `aelita-events`, `aelita-hooks`, `aelita-permission`, `aelita-protocol-serialization`, `aelita-sampler`, `aelita-token-estimation`, `aelita-tools`, `aelita-types` | L1 无持久状态、单所有权零锁 ReAct 执行循环内核、PromptQueue、控制面与语义恢复 | [README](./aelita-agent-loop/README.md) |
| `aelita-session` | `modules/aelita-session` | `aelita-agent-loop`, `aelita-compaction`, `aelita-events`, `aelita-hooks`, `aelita-permission`, `aelita-sampler`, `aelita-tools`, `aelita-types` | L2 单所有权无锁 Session Actor 邮箱、控制通道与会话主循环 | [README](./aelita-session/README.md) |
| `aelita-absolute-path` | `modules/aelita-absolute-path` | 无 | 主机本地绝对路径、词法归一化、根目录归属校验、OS 符号链接/NTFS Junction 检测与 Windows `.lnk` 解析 | [README](./aelita-absolute-path/README.md) |
| `aelita-path-uri` | `modules/aelita-path-uri` | `aelita-absolute-path` | 跨平台不可变 `file:` URI、配置路径/Glob 解析、压缩包 `!/` 虚拟子路径与带查询参数 `file:` URI 构造 | [README](./aelita-path-uri/README.md) |

## 内置工具模块（`agent-builtin -tools/`）

| Crate | 路径 | Workspace 状态 | 内部依赖 | 职责简介 | 详细说明 |
| --- | --- | --- | --- | --- | --- |
| `aelita-apply-patch` | `modules/agent-builtin -tools/aelita-apply-patch` | 已接入 | `aelita-absolute-path`, `aelita-path-uri` | 补丁解析与流式解析、Bash Heredoc 拦截校验、统一 Diff/Delta 及跨平台防符号链接穿透文件系统执行 | [README](./agent-builtin%20-tools/aelita-apply-patch/README.md) |
| `aelita-read-tool` | `modules/agent-builtin -tools/aelita-read-tool` | 待接入 | `aelita-absolute-path`, `aelita-path-uri`（另含待迁移依赖） | 图像、PDF、Office/EPUB、压缩包、Notebook、SQLite、Parquet、二进制摘要与链接披露提取辅助库 | [README](./agent-builtin%20-tools/aelita-read-tool/README.md) |
| `aelita-mcp` | `modules/agent-builtin -tools/aelita-mcp` | 待接入 | 待迁移依赖 | MCP 客户端集成（Streamable HTTP / stdio）、凭证存储、OAuth 编排与工具注册 | [README](./agent-builtin%20-tools/aelita-mcp/README.md) |

## 依赖关系

```text
aelita-session ──▶ aelita-agent-loop, aelita-compaction, aelita-events, aelita-hooks, aelita-permission, aelita-sampler, aelita-tools, aelita-types
aelita-agent-loop ──▶ aelita-compaction, aelita-events, aelita-hooks, aelita-permission, aelita-protocol-serialization, aelita-sampler, aelita-token-estimation, aelita-tools, aelita-types
aelita-compaction ──▶ aelita-events, aelita-protocol-serialization, aelita-sampler, aelita-token-estimation, aelita-types
aelita-tool-executor ──▶ aelita-events, aelita-protocol-serialization, aelita-tool-search, aelita-tools, aelita-types
aelita-tool-search ──▶ aelita-tools, aelita-types
aelita-hooks ──▶ aelita-events, aelita-tools, aelita-types
aelita-permission ──▶ aelita-events, aelita-tools, aelita-types [+ optional: aelita-protocol-serialization, aelita-sampler]
aelita-tools ──▶ aelita-events, aelita-protocol-serialization, aelita-token-estimation, aelita-types
aelita-events ──▶ aelita-types
aelita-protocol-serialization ──▶ aelita-types
aelita-sampler ──▶ aelita-protocol, aelita-types
aelita-token-estimation  (无内部依赖)
aelita-protocol  (无内部依赖)
aelita-types  (无内部依赖)

aelita-apply-patch ──▶ aelita-absolute-path, aelita-path-uri
aelita-read-tool ──▶ aelita-absolute-path, aelita-path-uri
aelita-path-uri ──▶ aelita-absolute-path
aelita-absolute-path  (无内部依赖)
```
