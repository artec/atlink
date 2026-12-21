"""从仓库根目录运行。使用临时 Codex 配置和本地 Responses 替身。"""
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time


class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        item = dict(type="message", role="assistant", id="msg_1", phase="final_answer",
                    content=[dict(type="output_text", text="fixture answer")])
        for event in [
            dict(type="response.created", response=dict(id="resp1")),
            dict(type="response.output_item.done", item=item),
            dict(type="response.completed", response=dict(id="resp1", status="completed", output=[item])),
        ]:
            self.wfile.write(f'event: {event["type"]}\ndata: {json.dumps(event)}\n\n'.encode())


def run(binary, port, shared):
    with tempfile.TemporaryDirectory() as home:
        Path(home, "config.toml").write_text(f"""
model = "gpt-5.4"
model_provider = "fixture"
[model_providers.fixture]
name = "fixture"
base_url = "http://127.0.0.1:{port}/v1"
wire_api = "responses"
""")
        env = {k: os.environ[k] for k in ["PATH", "TMPDIR", "SystemRoot"] if k in os.environ}
        env.update(CODEX_HOME=home, HOME=home, ATLINK_TEST_CWD=home)
        test = [binary, "codex::tests::local_codex", "--ignored", "--exact", "--nocapture"]
        daemon = None
        try:
            if shared:
                env["ATLINK_PROXY_TEST"] = "1"
                daemon = subprocess.Popen(["codex", "app-server", "--listen", "unix://"], env=env, cwd=home)
                for _ in range(100):
                    if Path(home, "app-server-control/app-server-control.sock").exists():
                        break
                    time.sleep(0.05)
            subprocess.run(test, env=env, check=True, timeout=40, cwd=home)
        finally:
            if daemon:
                daemon.terminate()
                daemon.wait(timeout=5)


if __name__ == "__main__":
    build = subprocess.check_output(["cargo", "test", "--locked", "-p", "atlink-cli", "--lib",
                                     "--no-run", "--message-format=json"], text=True)
    binary = next(row["executable"] for row in map(json.loads, build.splitlines())
                  if row.get("executable") and row["target"]["name"] == "atlink_cli")
    with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        run(binary, server.server_port, False)
        if os.name == "posix":
            run(binary, server.server_port, True)
