"""从仓库根目录运行：真实 Grok CLI + 临时 GROK_HOME + 本地 OpenAI 兼容模型替身。"""
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, body, content_type="application/json", pause=False):
        data = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if pause:
            first_end = body.find("\n\n") + 2
            try:
                self.wfile.write(data[:first_end])
                self.wfile.flush()
                time.sleep(2)
                self.wfile.write(data[first_end:])
            except (BrokenPipeError, ConnectionResetError):
                pass
        else:
            self.wfile.write(data)

    def do_GET(self):
        if self.path.endswith("/models"):
            self.reply(json.dumps({"object": "list", "data": [{"id": "fixture", "object": "model"}]}))
        else:
            self.send_error(404)

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
        raw = json.dumps(request)
        answer = "GROK_JOB_OK" if "GROK_JOB_OK" in raw else "GROK_CANCEL_PARTIAL" if "GROK_CANCEL" in raw else "GROK_ADAPTER_OK"
        if self.path.endswith("/chat/completions"):
            self.chat(request, answer)
        elif self.path.endswith("/responses"):
            self.responses_api(answer)
        else:
            self.send_error(404)

    def chat(self, request, answer):
        if not request.get("stream"):
            self.reply(json.dumps({
                "id": "chat_fixture", "object": "chat.completion", "created": int(time.time()),
                "model": "fixture", "choices": [{"index": 0, "message": {"role": "assistant", "content": answer}, "finish_reason": "stop"}],
            }))
            return
        chunks = [
            {"id": "chat_fixture", "object": "chat.completion.chunk", "created": int(time.time()), "model": "fixture", "choices": [{"index": 0, "delta": {"role": "assistant", "content": answer}, "finish_reason": None}]},
            {"id": "chat_fixture", "object": "chat.completion.chunk", "created": int(time.time()), "model": "fixture", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
        ]
        body = "".join(f"data: {json.dumps(chunk)}\n\n" for chunk in chunks) + "data: [DONE]\n\n"
        self.reply(body, "text/event-stream", pause=answer == "GROK_CANCEL_PARTIAL")

    def responses_api(self, answer):
        item = {"type": "message", "role": "assistant", "id": "msg_fixture", "phase": "final_answer", "content": [{"type": "output_text", "text": answer}]}
        events = [
            {"type": "response.created", "response": {"id": "resp_fixture"}},
            {"type": "response.output_item.done", "item": item},
            {"type": "response.completed", "response": {"id": "resp_fixture", "status": "completed", "output": [item]}},
        ]
        body = "".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events)
        self.reply(body, "text/event-stream")


def main():
    build = subprocess.check_output([
        "cargo", "test", "--locked", "-p", "atlink-cli", "--lib", "--no-run", "--message-format=json",
    ], text=True)
    binary = next(row["executable"] for row in map(json.loads, build.splitlines())
                  if row.get("executable") and row["target"]["name"] == "atlink_cli")
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        with tempfile.TemporaryDirectory() as home:
            grok_home = Path(home, "grok-home")
            grok_home.mkdir()
            Path(grok_home, "config.toml").write_text(f"""
[cli]
auto_update = false
[models]
default = "fixture"
[model.fixture]
model = "fixture"
base_url = "http://127.0.0.1:{server.server_port}/v1"
api_key = "fixture"
context_window = 131072
[features]
support_permission = true
telemetry = false
feedback = false
""")
            env = {key: os.environ[key] for key in ["PATH", "TMPDIR", "SystemRoot"] if key in os.environ}
            env.update(HOME=home, GROK_HOME=str(grok_home), ATLINK_TEST_CWD=home)
            subprocess.run([
                binary, "grok::tests::local_grok", "--ignored", "--exact", "--nocapture",
            ], env=env, cwd=home, check=True, timeout=90)


if __name__ == "__main__":
    main()
