#!/usr/bin/env -S uv run --script
#
# /// script
# requires-python = ">=3.15"
# dependencies = [
#     "pyte>=0.8.2",
#     "typer>=0.29.2",
# ]
# ///


"""以真实 CLI、PTY 和隔离 Responses 服务验证流式列表布局。"""

import errno
import fcntl
import json
import os
import pty
import select
import signal
import struct
import tempfile
import termios
import threading
import time
from pathlib import Path
from typing import Annotated

import pyte
import typer
from test_terminal_cwd import LoopbackHTTPServer, MockResponses

WIDTH = 80
HEIGHT = 32
THIRD_LONG = "3. The third item has enough words to wrap onto a second row at the test terminal width.\n"
THIRD_SHORT = "3. Third short item.\n"
END = "\nLayout finished.\n"


class Mock(MockResponses):
    def do_POST(self):
        """按终端画面捕获进度释放模型响应。"""
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def emit(kind, **payload):
            self.wfile.write(
                ("data: " + json.dumps(dict(type=kind, **payload)) + "\n\n").encode()
            )
            self.wfile.flush()

        def item(text):
            return {
                "type": "message",
                "role": "assistant",
                "id": "answer",
                "content": [{"type": "output_text", "text": text}],
            }

        emit("response.created", response={"id": "resp-layout"})
        if "Layout probe" in body and 'thread_source\\":\\"system' not in body:
            emit("response.output_item.added", item=item(""))
            emit("response.output_text.delta", delta=self.server.first)
            assert self.server.release_second.wait(30)
            emit("response.output_text.delta", delta=self.server.second)
            if self.server.stream_tail:
                assert self.server.release_tail.wait(30)
                emit("response.output_text.delta", delta=self.server.tail)
            assert self.server.release_done.wait(30)
            emit(
                "response.output_item.done",
                item=item(self.server.first + self.server.second + self.server.tail),
            )
        else:
            emit("response.output_item.done", item=item('{"title":"Layout probe"}'))
        emit(
            "response.completed",
            response={
                "id": "resp-layout",
                "usage": {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0},
            },
        )

    def do_GET(self):
        self.send_error(404)


class LayoutServer(LoopbackHTTPServer):
    def __init__(self, third: str, stream_tail: bool):
        first_marker, second_marker = ("1.", "2.") if third else ("-", "-")
        self.first = f"Layout beginning.\n\n{first_marker} First short item."
        self.second = f"\n{second_marker} Second short item.\n"
        self.tail = third + END
        self.stream_tail = stream_tail
        self.release_second = threading.Event()
        self.release_tail = threading.Event()
        self.release_done = threading.Event()
        super().__init__(("127.0.0.1", 0), Mock)


def probe(
    binary: Path, third: str, expected_third_rows: int, *, stream_tail: bool = False
) -> None:
    """比较同一个列表在流式输出和完成事件后的画面。"""
    server = LayoutServer(third, stream_tail)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix="codex-stream-layout-") as root:
        root = Path(root)
        workspace = root / "workspace"
        workspace.mkdir()
        (root / "auth.json").write_text('{"OPENAI_API_KEY":"local-layout-test"}')
        (root / "config.toml").write_text(f"""
model = "gpt-5.6-terra"
model_provider = "layout_mock"
check_for_update_on_startup = false
suppress_unstable_features_warning = true
analytics.enabled = false
features.daemon_auto_start = false
notice.model_migrations."gpt-5.6-terra" = "gpt-6-sol"
[model_providers.layout_mock]
name = "Layout mock"
base_url = "http://127.0.0.1:{server.server_port}/v1"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
[tui]
fullscreen_transcript = true
alternate_screen = "always"
[projects."{workspace}"]
trust_level = "trusted"
""")
        binary = str(Path(binary).resolve())
        pid, fd = pty.fork()
        if pid == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", HEIGHT, WIDTH, 0, 0))
            os.chdir(workspace)
            env = {
                key: os.environ[key]
                for key in ("PATH", "HOME", "LANG", "TMPDIR")
                if key in os.environ
            }
            env.update(CODEX_HOME=str(root), TERM="xterm-256color")
            os.execve(binary, [binary, "--no-daemon", "Layout probe"], env)
        screen = pyte.Screen(WIDTH, HEIGHT)
        stream = pyte.ByteStream(screen)
        try:

            def pump(seconds):
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline:
                    if select.select(
                        [fd], [], [], min(0.05, max(0, deadline - time.monotonic()))
                    )[0]:
                        try:
                            data = os.read(fd, 65536)
                        except OSError as error:
                            if error.errno == errno.EIO:
                                break
                            raise
                        stream.feed(data)

            def capture(marker):
                deadline = time.monotonic() + 35
                while not any(marker in line for line in screen.display):
                    assert time.monotonic() < deadline, "\n".join(screen.display)
                    pump(0.1)
                pump(0.5)  # Drain remaining writes from the terminal frame.
                return screen.display.copy()

            partial = capture("First short item.")
            server.release_second.set()
            newline = capture("Second short item.")
            live_tail = None
            if stream_tail:
                server.release_tail.set()
                live_tail = capture("Layout finished.")
            server.release_done.set()
            completed = capture("Worked for")

            def section(frame, start_marker, end_marker):
                start = next(i for i, line in enumerate(frame) if start_marker in line)
                end = next(i for i, line in enumerate(frame) if end_marker in line)
                return [line.rstrip() for line in frame[start : end + 1]]

            frames = [("partial", partial), ("newline", newline)]
            if live_tail:
                frames.append(("live tail", live_tail))
            frames.append(("completed", completed))
            first_rows = section(partial, "Layout beginning.", "First short item.")
            for stage, frame in frames:
                rows = section(frame, "Layout beginning.", "First short item.")
                print(f"{stage}: {rows!r}")
                assert rows == first_rows, "列表首项在流式输出或完成时发生位移"

            live_items = section(newline, "First short item.", "Second short item.")
            expected_spacing = [""] if third else []
            for frame in (live_tail, completed):
                if frame is None:
                    continue
                later_items = section(frame, "First short item.", "Second short item.")
                print(f"initial items: {live_items!r}; later items: {later_items!r}")
                assert live_items == later_items, (
                    "前两项的间距在流式输出或完成时发生变化"
                )
                end = section(frame, "Second short item.", "Layout finished.")
                assert end[-2] == "", "列表和后续段落之间应有一个空白行"
                if third:
                    assert end[1] == "", "第二项和第三项之间应有一个空白行"
                    third_rows = end[2:-2]
                    assert len(third_rows) == expected_third_rows, end
                    assert (
                        " ".join(row.strip() for row in third_rows) == third.strip()
                    ), end
                    print(f"third item: {third_rows!r}")
                else:
                    assert len(end) == 3, end
            assert live_items[1:-1] == expected_spacing, (
                "第二项出现时的间距不符合列表规则"
            )
        finally:
            server.release_second.set()
            server.release_tail.set()
            server.release_done.set()
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)
            os.close(fd)
            server.shutdown()
            server.server_close()


def main(
    binary: Annotated[
        Path,
        typer.Argument(
            exists=True, file_okay=True, dir_okay=False, help="已构建的 Codex CLI"
        ),
    ],
) -> None:
    """验证编号列表前两项的位置和间距在回复完成前后保持一致。"""
    probe(binary, THIRD_LONG, expected_third_rows=2)
    probe(binary, THIRD_SHORT, expected_third_rows=1)
    probe(binary, THIRD_LONG, expected_third_rows=2, stream_tail=True)
    probe(binary, "", expected_third_rows=0, stream_tail=True)


if __name__ == "__main__":
    app = typer.Typer(pretty_exceptions_enable=False)
    app.command()(main)
    app()
