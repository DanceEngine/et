"""只在 unshare 创建的私有网络中运行。将标准输入经真实 TCP 连接转送到标准输出。"""

import json
import os
import select
import socket
import subprocess
import sys
import time


def tc(*args):
    return subprocess.check_output(["tc", *args], text=True)


def percentage(bps):
    return f"{bps / 100:.2f}%"


def configure(profile):
    # netem 的 rate 以比特计，丢包、相关性、重复和乱序均为百分比。
    options = ["delay", f"{profile['delay_ms']}ms", f"{profile['jitter_ms']}ms",
               "loss", percentage(profile["loss_bps"]), percentage(profile["correlation_bps"])]
    if profile["duplicate_bps"]:
        options.extend(["duplicate", percentage(profile["duplicate_bps"])])
    if profile["reorder_bps"]:
        options.extend(["reorder", percentage(profile["reorder_bps"])])
    if profile["rate_kbit"]:
        options.extend(["rate", f"{profile['rate_kbit']}kbit"])
    tc("qdisc", "change", "dev", "lo", "root", "netem", *options)


def report(connection, direction):
    # 私有网络内仅有这一对 TCP 端点，内核重传计数不会混入其他进程的流量。
    queue = json.loads(tc("-s", "-j", "qdisc", "show", "dev", "lo"))[0]
    with open("/proc/net/snmp", encoding="ascii") as source:
        keys, values = [line.split() for line in source if line.startswith("Tcp:")]
    print(json.dumps({"event": "netem", "connection": connection, "direction": direction,
                      "drops": queue["drops"], "packets": queue["packets"],
                      "retransmits": int(values[keys.index("RetransSegs")])}),
          file=sys.stderr, flush=True)


def relay(profile, connection, direction):
    # 只允许操作新命名空间中尚未启用的回环接口。
    interfaces = json.loads(subprocess.check_output(["ip", "-j", "link", "show"]))
    if len(interfaces) != 1 or interfaces[0]["ifname"] != "lo" or "UP" in interfaces[0]["flags"]:
        raise RuntimeError("需要全新的专用网络命名空间")
    subprocess.run(["ip", "link", "set", "lo", "mtu", "576", "up"], check=True)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        sender = socket.create_connection(listener.getsockname())
        receiver, _ = listener.accept()

    with sender, receiver:
        sender.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        sender.setsockopt(socket.IPPROTO_TCP, socket.TCP_USER_TIMEOUT, profile["tcp_timeout_ms"])
        sender.setblocking(False)
        # 建连后才施加丢包。首次有实际流量时开始计时，空闲启动不消耗断网时段。
        tc("qdisc", "add", "dev", "lo", "root", "netem", "loss", "100%")
        pending = os.read(0, 65536)
        if not pending:
            return
        restore = time.monotonic() + profile["blackout_ms"] / 1000
        next_report = 0
        eof = False
        while True:
            now = time.monotonic()
            if restore is not None and now >= restore:
                configure(profile)
                restore = None
            # 已写入内核的数据可能一直未确认。即使应用不再发送，也要感知 TCP_USER_TIMEOUT。
            reads = [receiver, sender]
            if not pending and not eof:
                reads.append(0)
            writes = [sender] if pending else []
            wait = None if restore is None else max(0, restore - time.monotonic())
            readable, writable, _ = select.select(reads, writes, [], wait)
            if sender in readable:
                error = sender.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)
                if error:
                    raise OSError(error, os.strerror(error))
                raise ConnectionAbortedError("内部 TCP 发送端提前关闭")
            if 0 in readable:
                pending = os.read(0, 65536)
                if not pending:
                    eof = True
                    sender.shutdown(socket.SHUT_WR)
            if sender in writable:
                pending = pending[sender.send(pending):]
            if receiver in readable:
                received = receiver.recv(65536)
                if not received or time.monotonic() >= next_report:
                    report(connection, direction)
                    next_report = time.monotonic() + 0.5
                if not received:
                    return
                sys.stdout.buffer.write(received)
                sys.stdout.buffer.flush()


connection_id, leg = int(sys.argv[2]), sys.argv[3]
try:
    relay(json.loads(sys.argv[1]), connection_id, leg)
except TimeoutError:
    report(connection_id, leg)
    print(json.dumps({"event": "netem_timeout", "connection": connection_id, "direction": leg}),
          file=sys.stderr, flush=True)
    sys.exit(1)
