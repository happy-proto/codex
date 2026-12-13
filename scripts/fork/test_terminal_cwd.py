"""用已构建 CLI 验证本机会话的 OSC 7 生命周期，不访问真实凭据或模型。"""

import fcntl
import http.client
import json
import os
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socketserver import TCPServer
from unittest import mock
from urllib.parse import unquote, urlparse


class MockResponses(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[]}')

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        events = [
            {"type": "response.created", "response": {"id": "cwd-test"}},
            {
                "type": "response.output_item.done",
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "id": "cwd-message",
                    "content": [{"type": "output_text", "text": "CWD_TEST_SAVED"}],
                },
            },
            {
                "type": "response.completed",
                "response": {
                    "id": "cwd-test",
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
                },
            },
        ]
        body = "".join(
            f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class LoopbackHTTPServer(ThreadingHTTPServer):
    def server_bind(self):
        # 回环 mock 只需要字面地址，避免 CI resolver 的反向 DNS 等待。
        TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address


class MockServerTests(unittest.TestCase):
    def test_loopback_server_works_without_reverse_dns(self):
        with (
            mock.patch("socket.getfqdn", side_effect=AssertionError("unexpected DNS")),
            LoopbackHTTPServer(("127.0.0.1", 0), MockResponses) as server,
        ):
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                connection = http.client.HTTPConnection(
                    *server.server_address, timeout=2
                )
                self.addCleanup(connection.close)
                connection.request("GET", "/v1/models")
                response = connection.getresponse()
                self.assertEqual(response.status, 200)
                self.assertEqual(json.loads(response.read()), {"data": []})
            finally:
                server.shutdown()


class TerminalProcess:
    def __init__(self, command, cwd, env):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 160, 0, 0))
        try:
            # 新会话需要把 PTY 设为控制终端，才能走正常的终端输入链路。
            launcher = (
                "import fcntl, os, sys, termios; "
                "fcntl.ioctl(0, termios.TIOCSCTTY, 0); "
                "os.execv(sys.argv[1], sys.argv[1:])"
            )
            if sys.platform == "linux":
                command = [sys.executable, "-c", launcher, *command]
            self.process = subprocess.Popen(
                command,
                cwd=cwd,
                env=env,
                stdin=slave,
                stdout=slave,
                stderr=slave,
                start_new_session=True,
            )
        except BaseException:
            os.close(self.master)
            raise
        finally:
            os.close(slave)
        self.output = bytearray()
        self.answered = {}

    def wait_for(self, predicate, timeout=25):
        deadline = time.monotonic() + timeout
        while not predicate() and time.monotonic() < deadline:
            if not select.select([self.master], [], [], 0.1)[0]:
                continue
            try:
                chunk = os.read(self.master, 65536)
            except OSError:
                break
            if not chunk:
                break
            self.output.extend(chunk)
            for query, answer in [
                (b"\x1b[6n", b"\x1b[1;1R"),
                (b"\x1b[?u", b"\x1b[?7u\x1b[?1;2c"),
                (b"\x1b]11;?", b"\x1b]11;rgb:0000/0000/0000\x1b\\"),
            ]:
                count = self.output.count(query)
                if count > self.answered.get(query, 0):
                    os.write(self.master, answer)
                    self.answered[query] = count
        if not predicate():
            tail = bytes(self.output[-1600:])
            raise AssertionError(f"CLI 未完成隔离的目录验收场景，终端输出尾部 {tail!r}")

    def uris(self):
        return [
            item.decode()
            for item in re.findall(
                rb"\x1b\]7;([^\x1b\x07]*)(?:\x1b\\|\x07)", self.output
            )
        ]

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
        self.process.wait()
        os.close(self.master)


@unittest.skipUnless(
    os.environ.get("CODEX_FORK_TEST_BINARY"), "需要已经构建的 fork CLI"
)
class TerminalCwdTests(unittest.TestCase):
    def test_reports_startup_resume_cd_and_exit_directories(self):
        binary = str(Path(os.environ["CODEX_FORK_TEST_BINARY"]).resolve())
        server = LoopbackHTTPServer(("127.0.0.1", 0), MockResponses)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        with tempfile.TemporaryDirectory(prefix="fork-terminal-cwd-") as temporary:
            root = Path(temporary).resolve()
            home, saved, launch = root / "home", root / "中文 session", root / "launch"
            for directory in (home, saved, launch):
                directory.mkdir()
            # 切入子目录，避免向上切换时扩大工作区的可写范围。
            destination = saved / "child"
            destination.mkdir()
            (home / "config.toml").write_text(
                'model = "gpt-6-sol"\nmodel_provider = "test"\n'
                "analytics.enabled = false\nfeatures.daemon_auto_start = false\n"
                "features.shell_snapshot = false\n"
                'tui.resume_cwd = "session"\n'
                "tui.disable_paste_burst = true\n"
                '[model_providers.test]\nname = "Mock"\nwire_api = "responses"\n'
                "requires_openai_auth = false\nsupports_websockets = false\n"
                f'base_url = "http://127.0.0.1:{server.server_port}/v1"\n'
                f"[projects.{json.dumps(str(saved), ensure_ascii=False)}]\n"
                'trust_level = "trusted"\n'
                f"[projects.{json.dumps(str(root))}]\n"
                'trust_level = "trusted"\n'
            )
            env = {**os.environ, "CODEX_HOME": str(home), "TERM": "xterm-256color"}
            for key in ("OPENAI_API_KEY", "TMUX", "STY"):
                env.pop(key, None)
            options = [binary, "--no-daemon", "--no-alt-screen"]
            initial = TerminalProcess(
                options + ["-C", str(saved), "Save cwd history"], launch, env
            )
            try:
                initial.wait_for(lambda: bool(initial.uris()))
                self.assert_local_cwd(initial, saved)
                initial.wait_for(lambda: b"CWD_TEST_SAVED" in initial.output)
                initial.wait_for(
                    lambda: bool(list((home / "sessions").rglob("*.jsonl")))
                )
                rollout = next((home / "sessions").rglob("*.jsonl"))
                thread_id = json.loads(rollout.read_text().splitlines()[0])["payload"][
                    "id"
                ]
            finally:
                initial.close()
            # 使用另一启动目录并显式采用保存目录；非空 prompt 跳过升级提示，只调用 mock。
            resumed = TerminalProcess(
                options + ["resume", thread_id, "Verify resumed cwd"], launch, env
            )
            try:
                resumed.wait_for(lambda: bool(resumed.uris()))
                self.assert_local_cwd(resumed, saved)
            finally:
                resumed.close()

            # 使用独立存档验证 /cd，避免依赖恢复线程的首条 prompt 写入原文件。
            existing_rollouts = set((home / "sessions").rglob("*.jsonl"))
            changing = TerminalProcess(
                options + ["-C", str(saved), "Verify change directory"], launch, env
            )
            try:
                changing.wait_for(lambda: bool(changing.uris()))
                self.assert_local_cwd(changing, saved)
                changing.wait_for(
                    lambda: any(
                        b'"task_complete"' in path.read_bytes()
                        for path in (home / "sessions").rglob("*.jsonl")
                        if path not in existing_rollouts
                    )
                )
                changing.wait_for(lambda: b"Worked for" in changing.output)
                os.write(changing.master, b"/cd child\r")
                changing.wait_for(lambda: len(changing.uris()) == 2)
                self.assert_local_cwd(changing, destination)
                os.write(changing.master, b"/quit\r")
                changing.wait_for(lambda: len(changing.uris()) == 3)
                self.assert_local_cwd(changing, launch)
                self.assertEqual(changing.process.wait(timeout=10), 0)
            finally:
                changing.close()

    def assert_local_cwd(self, process, expected):
        uri = urlparse(process.uris()[-1])
        self.assertEqual(uri.scheme, "file")
        self.assertEqual(
            uri.hostname, "localhost", "Ghostty 必须能接受 OSC 7 的本机 authority"
        )
        self.assertEqual(unquote(uri.path), str(expected))


if __name__ == "__main__":
    unittest.main()
