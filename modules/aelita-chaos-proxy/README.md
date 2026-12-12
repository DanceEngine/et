# aelita-chaos-proxy

独立的 HTTP 正向代理，用于验证客户端在超时、断流、限流和网络恢复时的行为。客户端保留原始目标 URL，只需把 HTTP 和 HTTPS 代理地址设为 `http://127.0.0.1:8080`。

代理负责转发请求、按配置注入故障、输出观测事件。它不解析业务协议，不自动重试、跟随重定向或解压响应。客户端负责决定是否重试、何时取消以及收到的数据是否完整。

| 需要验证的场景 | 配置入口 | 生效范围 |
| --- | --- | --- |
| 首次失败后恢复、连续超时、指定位置断流 | `schedule` | 符合条件的 HTTP 请求或 CONNECT 隧道 |
| 按概率返回异常状态、损坏正文、分片传输 | `rules` | 每个符合条件的请求最多选一种故障 |
| 抖动、低带宽、连续重传等待 | `type: "network"` | HTTP 正文或隧道字节流，可选上下行 |
| 真实丢包、TCP 重传、乱序和重复包 | 顶层 `netem` | 代理内部的隔离 TCP 链路，覆盖 HTTP 头和正文，可与上述规则叠加 |

## 快速开始

以下 PowerShell 命令均从仓库根目录执行。这个 crate 有独立的 Cargo 工作区和锁文件。构建需要 Rust 和 Cargo，普通代理模式无需 WSL。

```powershell
Push-Location .\modules\aelita-chaos-proxy
cargo build --locked --target-dir ..\..\target
Pop-Location
.\target\debug\aelita-chaos-proxy.exe --help
```

### 本地验证一次失败和一次恢复

这个示例用 Python 3 提供仓库内已有的 JSON 文件，用 curl 连续发出两个 GET 请求。全程只访问本机。

**终端 1** 启动源站，仅共享示例目录。

```powershell
python -m http.server 9000 --bind 127.0.0.1 --directory .\modules\aelita-chaos-proxy\examples
```

**终端 2** 让代理只拒绝第一次符合条件的请求。`-` 表示从标准输入读取一份 JSON，读到输入结束后启动。

```powershell
@'
{
  "listen": "127.0.0.1:8080",
  "seed": 42,
  "method": "GET",
  "path_prefix": "/chaos.json",
  "schedule": [
    { "requests": 1, "fault": { "type": "reject", "code": 503, "retry_after_secs": 1 } }
  ],
  "rules": []
}
'@ | .\target\debug\aelita-chaos-proxy.exe -
```

看到 `listening` 事件后，在**终端 3** 发出请求。`--noproxy` 在本次调用中覆盖环境里的绕过列表，确保访问回环地址时也经过代理。

```powershell
1..2 | ForEach-Object {
    curl.exe --proxy http://127.0.0.1:8080 --noproxy example.invalid --max-time 5 `
        --silent --show-error --dump-header - --output NUL http://127.0.0.1:9000/chaos.json
}
```

第一次应收到 **503** 和 `Retry-After: 1`，第二次应收到 **200**。终端 1 只会记录一次 GET。终端 2 中，第一条请求有 `injected` 事件，第二条有 `upstream` 事件。两个请求由上面的循环发出。

按 `Ctrl+C` 停止代理和源站。重启代理会重新读取配置，并从头计算请求和连接序号。

## 接入已有服务

将示例配置文件作为唯一参数传给代理。三个示例都监听 `127.0.0.1:8080`，切换配置前先停止当前实例。

```powershell
.\target\debug\aelita-chaos-proxy.exe .\modules\aelita-chaos-proxy\examples\outage.json
```

| 示例 | 行为 |
| --- | --- |
| [chaos.json](examples/chaos.json) | 20% 概率选中 HTTP 或正文故障，剩余 80% 直通。 |
| [outage.json](examples/outage.json) | 第 1 次直通，第 2～4 次各静默 45 秒，第 5～6 次各延迟响应头 15 秒，第 7 次返回 503，第 8～9 次直通。之后随机注入网络劣化、断流或停顿。 |
| [netem.json](examples/netem.json) | 上下行各从首次有数据起全丢包 115 毫秒，之后启用抖动、相关丢包、限速、乱序和重复包。需要下文的 Linux 或 WSL 环境。 |

- **HTTP** 客户端向代理发送带完整目标 URL 的请求。代理从请求行确定源站，去除逐跳头和代理凭据，再将请求发往源站。
- **HTTPS** 客户端通过 HTTP 代理发起 CONNECT。代理按隧道抽签一次，TLS 由客户端和源站处理。要匹配隧道建连，可设 `"method": "CONNECT"`，不要用加密后的业务路径做过滤。状态码故障作用于 CONNECT 响应，字节故障可能影响 TLS 握手。复用隧道的请求共用同一次抽签。
- **监听范围** 代理没有访问认证。单机测试使用回环地址。并行测试可设 `"listen": "127.0.0.1:0"`，从首条 `listening` 事件读取实际的 `address` 和 `seed`。

## 配置与执行顺序

配置使用 JSON。必填字段为 `listen` 和 `rules`。只转发、建立健康基线时可使用以下配置。

```json
{"listen":"127.0.0.1:8080","rules":[]}
```

1. 可选的 `netem` 先作用于 TCP 连接。它独立于 HTTP 过滤条件和故障抽签。
2. 可选的 `method` 和 `path_prefix` 同时满足时，请求才计入 `ordinal`。路径前缀以 `/` 开头，匹配时不含查询参数。省略某个条件即不限制该项。
3. `first_n` 限制可注入故障的前 N 个合格请求，超过后跳过 `schedule` 和 `rules`。计数由所有客户端共享，每次重试都按新请求计数。
4. `schedule` 按数组顺序执行。每段指定正整数 `requests` 和 `fault`，直通阶段显式写 `"fault": null`。阶段按请求数推进，互相并发的请求可能处在不同阶段。
5. 阶段用完后按 `rules` 抽签。每条规则包含 `chance_bps` 和 `fault`。概率使用万分比，`500` 表示 5%。每条权重必须为正，总和不超过 `10000`，剩余概率直通。

可选的 `seed` 控制规则抽签。复现时使用相同的配置、种子和合格请求顺序。并发时以代理记录的 `ordinal` 为准。内核丢包和实际网络耗时独立于该种子。

可选的 `timeout_ms` 限制普通 HTTP 上游请求的总时长，包含响应体读取。对 CONNECT 只限制向目标建立 TCP 连接的时长。要观察客户端自行超时，应把故障的等待时间设得比客户端超时更长。

## 故障字段

下表中的字段与 `type` 一起放在 `fault` 对象内。时间单位为毫秒，`retry_after_secs` 单位为秒。

| `type` | 字段 | 实际行为 |
| --- | --- | --- |
| `reject` | `code`，可选 `retry_after_secs` | 直接返回错误，源站不会收到请求。 |
| `status` | `code`，可选 `retry_after_secs` | 等源站返回响应头或 CONNECT 目标建连成功后，丢弃原结果并返回错误。源站可能已经执行了操作。 |
| `blackhole` | `ms` | 转发前静默等待，期满时连接仍在则返回 504。 |
| `delay_headers` | `ms` | 收到上游响应头或隧道建连成功后，延迟向客户端发送响应头。 |
| `stall` | `after_bytes`、`ms` | 先交付指定字节数，暂停后继续发送。 |
| `truncate` | `after_bytes` | 只交付前缀，正常结束字节流。普通 HTTP 会移除原始 `Content-Length`。 |
| `disconnect` | `after_bytes` | 交付前缀后以传输错误中断字节流。 |
| `corrupt` | `offset`、`xor` | 将指定位置的一个字节与 `1`～`255` 的掩码做异或。 |
| `fragment` | `max_bytes`、`gap_ms` | 按最大分片长度发送，相邻片段间等待指定时间。客户端仍可能合并读取。 |
| `network` | 见下节 | 在指定方向组合分段、时延、限速和重传等待。 |

错误码范围为 `400`～`599`。字节偏移从零开始，普通 HTTP 按响应正文计算，CONNECT 按隧道下行原始字节计算。若正文长度未超过指定偏移，或响应没有正文，就不会触发该位置的故障。

## 两种网络故障模式

### 跨平台分段模拟

下面是一条可放入 `rules` 数组的完整规则。它对每个合格请求的上下行施加 5～75 毫秒的分段延迟，每个方向限速 4096 字节/秒。

```json
{
  "chance_bps": 10000,
  "fault": {
    "type": "network",
    "direction": "both",
    "segment_bytes": 256,
    "delay_ms": 40,
    "jitter_ms": 35,
    "bytes_per_second": 4096,
    "loss": { "chance_bps": 2500, "repeat_bps": 6000, "retry_ms": 80, "max_retries": 4 }
  }
}
```

`direction` 取 `upload`、`download` 或 `both`。`segment_bytes` 是分段上限。`jitter_ms` 不得超过 `delay_ms`。`bytes_per_second` 和 `loss` 可省略，至少启用延迟、限速或丢失策略中的一项。

外层 `chance_bps` 决定请求是否选中该规则。内层 `loss.chance_bps` 决定每段首次丢失的概率，`repeat_bps` 决定重传再次丢失的概率。示例中的四次重传分别等待 80、160、320、640 毫秒。`max_retries` 范围为 0～16。等待期间后续分段暂停交付，恢复后保持字节顺序，耗尽重传次数后断流。

### Linux 内核丢包

使用 [netem.json](examples/netem.json) 时，每条受影响连接的每个选定方向都会启动一个辅助进程，在独立网络命名空间的回环接口上建立 TCP 链路并配置 `tc netem`。故障只影响经过这条内部链路的数据，主机网卡配置保持不变。

- Linux 需要支持用户及网络命名空间、`sch_netem` 和 `TCP_USER_TIMEOUT`，并提供 `unshare`、`ip`、`tc`、`python3`。
- Windows 需要安装满足上述条件的 WSL 发行版。用 `wsl.exe --list --quiet` 查看名称，修改 `netem.wsl_distribution` 与之匹配。示例使用 `Ubuntu`。

| `netem` 字段 | 含义 |
| --- | --- |
| `direction`、`delay_ms`、`jitter_ms` | 受影响方向、基础延迟和抖动。方向取值与分段模拟相同。 |
| `loss_bps`、`correlation_bps` | 丢包概率及相关性，单位为万分之一。 |
| `duplicate_bps`、`reorder_bps` | 重复和乱序概率，单位为万分之一。启用乱序需要正的基础延迟。 |
| `rate_kbit` | 可选，限速单位为千比特/秒。 |
| `blackout_ms` | 每个方向首次传输数据时的全丢包时长，设为 0 可跳过。 |
| `tcp_timeout_ms` | 内部 TCP 连接对未确认数据的超时时间。 |
| `first_connections` | 可选，只损伤前 N 条 TCP 连接，后续新连接恢复。已有连接继续沿用原配置。 |

要复现前三次连接上行全丢、第四次恢复，在示例的 `netem` 对象中设置 `"direction": "upload"`、`"first_connections": 3`、`"loss_bps": 10000`，将相关性、重复和乱序设为 0。客户端需要发起新连接，才能推进连接计数。

## 读取日志与定位问题

标准输出每行一条 JSON 事件，诊断信息写入标准错误。可以按以下顺序确认故障是否生效。

| 观察到的事件 | 如何判断 |
| --- | --- |
| `listening` | 获取代理地址和随机种子。启用 `netem` 时，辅助进程在连接到达后才启动。 |
| `request` | 用 `id` 关联请求，查看 `ordinal` 和选中的 `fault`。没有匹配过滤条件时 `ordinal` 为 `null`。 |
| `upstream`、`connected` | 分别表示已收到源站 HTTP 响应头、已建立到 CONNECT 目标的 TCP 连接。 |
| `injected` | 已实际到达故障注入位置。若只有 `request` 选中故障，检查响应长度、上游是否失败或客户端是否提前取消。 |
| `link`、`loss_exhausted` | 按请求和方向查看模拟分段、丢失、重传、字节数、耗时及重传耗尽的位置。 |
| `netem` | 按 `connection` 和 `direction` 取最后一条累计值。查看队列丢包 `drops` 和 TCP 重传 `retransmits`，不要把多次快照相加。 |
| `netem_end`、`netem_bypass` | 分别表示连接传输结束、连接已超过 `first_connections` 限制并跳过内核故障。 |
| `upstream_error`、`upstream_body_error`、`netem_timeout`、`netem_error` | 分别检查上游请求、正文传输、内部 TCP 超时和隔离链路诊断。 |

HTTP 请求 `id` 与 TCP 连接 `connection` 分别计数，一条连接可以承载多个请求。上行全丢包可能发生在 HTTP 请求行到达之前，此时只有连接事件。若连连接事件和请求事件都没有，先检查客户端的代理地址和 `NO_PROXY`。
