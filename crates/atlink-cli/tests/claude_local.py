"""使用隔离 HOME、临时 Hub 与模拟 Messages 接口验证本机 Claude Code。"""
import http.server
import json
import os
import subprocess
import tempfile
import threading
import uuid


class Messages(http.server.BaseHTTPRequestHandler):
    def do_HEAD(self):
        self.send_response(200)
        self.end_headers()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = json.dumps(body["messages"])
        if "question1" in messages:
            assert "question0" in messages
        if "report" in messages:
            assert "question0" not in messages
            assert {t["name"] for t in body.get("tools", [])} <= {"Read", "Glob", "Grep"}
        answer = "ATLINK_P0_OK" if "ATLINK_P0_OK" in messages else "mock answer"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for v in [
            dict(type="message_start", message=dict(
                id="msg_" + uuid.uuid4().hex, type="message", role="assistant",
                content=[], model="claude-sonnet-4-6", stop_reason=None,
                usage=dict(input_tokens=3, output_tokens=1))),
            dict(type="content_block_start", index=0, content_block=dict(type="text", text="")),
            dict(type="content_block_delta", index=0, delta=dict(type="text_delta", text=answer)),
            dict(type="content_block_stop", index=0),
            dict(type="message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None),
                 usage=dict(output_tokens=3)),
            dict(type="message_stop"),
        ]:
            self.wfile.write(f'event: {v["type"]}\ndata: {json.dumps(v)}\n\n'.encode())


def binary(package, name, *flags):
    build = subprocess.check_output(
        ["cargo", "test", "--locked", "-p", package, *flags, "--no-run", "--message-format=json"],
        text=True)
    return next(r["executable"] for r in map(json.loads, build.splitlines())
                if r.get("executable") and r["target"]["name"] == name)


if __name__ == "__main__":
    cases = [
        (binary("atlink-cli", "atlink_cli", "--lib"), "claude::tests::local_claude"),
        (binary("atlink-test-hub", "live_external_acp", "--test", "live_external_acp"),
         "local_claude_roundtrip"),
    ]
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Messages) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        for exe, test in cases:
            with tempfile.TemporaryDirectory() as home:
                env = dict(HOME=home, PATH=os.environ["PATH"], CLAUDE_CONFIG_DIR=home+"/config",
                           ANTHROPIC_API_KEY="test-only", ATLINK_TEST_CWD=home,
                           ANTHROPIC_BASE_URL=f"http://127.0.0.1:{server.server_port}",
                           CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1")
                out = subprocess.check_output([exe, test, "--exact", "--ignored", "--nocapture"],
                                              env=env, cwd=home, timeout=60, text=True)
                print(out)
                assert "1 passed" in out
