"""macOS 离线 CLI 探针。仅检查握手，不访问真实模型或读取项目会话。"""
import json
import os
import selectors
import subprocess
import sys
import tempfile
import time
from pathlib import Path

COMMANDS = ["agy acp", "gemini --acp", "opencode acp", "dsh acp", "qodercli --acp",
            "mcode acp", "kimi acp", "pi --mode rpc"]


def probe(command, directory):
    args = command.split()
    pi = args[0] == "pi"
    packet = {"id": "probe", "type": "get_state"} if pi else {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}},
    }
    env = dict(PATH=os.environ["PATH"], HOME=directory, TMPDIR=directory,
               ATLINK_STATE_DIR=str(Path(directory) / "state"), PI_OFFLINE="1")
    profile = "(version 1)(allow default)(deny network*)"
    if args[0] == "opencode":
        # OpenCode 的 stdio 前端依赖随进程启动的回环服务。
        profile = '(version 1)(allow default)(deny network-outbound (remote ip "*:*"))'
        profile += '(allow network-outbound (remote ip "localhost:*"))'
    with subprocess.Popen(["sandbox-exec", "-p", profile, *args], cwd=directory, env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          start_new_session=True) as proc:
        try:
            proc.stdin.write(json.dumps(packet).encode() + b"\n")
            proc.stdin.flush()
            with selectors.DefaultSelector() as selector:
                selector.register(proc.stdout, selectors.EVENT_READ)
                data = b""
                end = time.monotonic() + 12
                while time.monotonic() < end and selector.select(max(0, end-time.monotonic())):
                    chunk = os.read(proc.stdout.fileno(), 65536)
                    if not chunk:
                        return "exited"
                    data += chunk
                    while b"\n" in data:
                        line, data = data.split(b"\n", 1)
                        try:
                            obj = json.loads(line)
                        except ValueError:
                            continue
                        if not isinstance(obj, dict) or obj.get("id") != packet["id"]:
                            continue
                        valid = (obj.get("success") is True if pi else
                                 (obj.get("result") or {}).get("protocolVersion") == 1)
                        return "ok" if valid else "unsupported"
            return "timeout"
        finally:
            proc.stdin.close()
            try:
                proc.wait(timeout=1)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    if sys.platform != "darwin":
        raise SystemExit("需要 macOS sandbox-exec")
    failed = False
    for command in COMMANDS:
        with tempfile.TemporaryDirectory() as tmp:
            status = probe(command, tmp)
            print(command, status, flush=True)
            failed |= status != "ok"
    sys.exit(int(failed))
