#!/usr/bin/env python3
"""Drive the real CLI on a small Unix PTY, using only a loopback fixture and temporary state."""
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import runpy
import threading
from http.server import ThreadingHTTPServer
import select
import signal
import struct
import subprocess
import tempfile
import termios
import time
import unittest

CLI = Path(os.environ.get("XU_TEST_BINARY", "target/debug/xu")).resolve()


@unittest.skipUnless(__name__ == "__main__" or "XU_TEST_BINARY" in os.environ or CLI.is_file(),
                     "build xu first")
class Terminal(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="tui-", dir=Path("/tmp").resolve())
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.project = self.root / "work"
        self.project.mkdir()
        self.env = dict(TERM="xterm-256color", HOME=str(self.root), PATH="/usr/bin:/bin",
                        LANG="en_US.UTF-8", XU_HOME=str(self.root / "state"))
        self.master, self.slave = pty.openpty()
        self.addCleanup(os.close, self.master)
        self.addCleanup(os.close, self.slave)
        self.original = termios.tcgetattr(self.slave)
        self.resize(34, 110)
        self.buf = b""
        self.transcript = bytearray()

    def resize(self, height, width):
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    def launch(self, *command):
        self.proc = subprocess.Popen([CLI, *command], stdin=self.slave, stdout=self.slave,
                                     stderr=self.slave, env=self.env, cwd=self.project,
                                     start_new_session=True)
        self.addCleanup(self.close)

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()

    def send(self, text):
        os.write(self.master, text.encode())

    def see(self, text, seconds=8):
        end = time.monotonic() + seconds
        key = text.encode()
        while key not in self.buf:
            ready, _, _ = select.select([self.master], [], [], max(0, end - time.monotonic()))
            if not ready or time.monotonic() > end:
                self.fail(f"missing {text!r}, exit {self.proc.poll()}: {self.buf[-1000:]!r}")
            try:
                chunk = os.read(self.master, 65536)
                self.buf += chunk
                self.transcript.extend(chunk)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                self.fail(f"terminal closed: {self.buf[-500:]!r}")
        previous, self.buf = self.buf.split(key, 1)
        return previous

    def quit(self):
        self.send("/quit\r")
        self.see("\x1b[?1049l")
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.assertEqual(termios.tcgetattr(self.slave), self.original)

    def run_approval(self, *, cancel, queued=""):
        model = runpy.run_path(str(Path(__file__).with_name("smoke.py")))["Model"]
        server = ThreadingHTTPServer(("127.0.0.1", 0), model)
        server.history = []
        server.steps = [[("write", {"path": "a", "content": "first_update\n"})]]
        if cancel:
            server.steps[0].append(("write", {"path": "b", "content": "second_update\n"}))
        thread = threading.Thread(target=server.serve_forever, args=(0.03,), daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        path = self.project / "a"
        path.write_text("baseline\n")
        self.launch("--model", "local/fake", "--local-port", str(server.server_port),
                    "--no-context-files", "--max-turns", "5")
        self.see(" Xu  ")
        self.send("Update the temporary files\r")
        self.see("first_update")
        self.see("Ctrl+Y")
        self.assertEqual(path.read_text(), "baseline\n")
        self.send("\x19")
        if cancel:
            self.see("second_update")
            self.see("\x1b[?25h")
            self.assertEqual(path.read_text(), "baseline\n")
            if queued:
                self.send(queued + "\r")
                self.see("排队 1")
            self.send("\x03")
            if queued:
                self.see("未送达的内容已放回输入框")
                # Submitting the restored text proves that it came back unchanged.
                self.send("\r")
                self.see("Finished.")
                self.assertEqual(server.history[-1]["messages"][-1]["content"], queued)
                self.assertEqual(len(server.history), 2)
            else:
                self.see("已中断")
        else:
            self.see("Finished.")
        self.quit()
        self.assertEqual(path.read_text(), "baseline\n" if cancel else "first_update\n")
        self.assertFalse((self.project / "b").exists())

    def test_approved_change(self):
        self.run_approval(cancel=False)

    def test_cancel_revokes_a_pending_batch(self):
        self.run_approval(cancel=True)

    def test_cancel_returns_queued_text_to_the_editor(self):
        self.run_approval(cancel=True, queued="use another name")

    def test_code_login_is_private_and_reload_keeps_effort(self):
        self.launch("--provider", "google")
        self.see("还没有可用模型")
        home = Path(self.env["XU_HOME"])
        auth = home / "auth.json"
        self.send("/login gemini\r")
        self.see("API key")
        self.send("temporary-hidden-key")
        self.see("•")
        self.send("\r")
        self.see("已登录 google")
        self.assertEqual(json.loads(auth.read_text())["google"]["key"], "temporary-hidden-key")

        # Esc discards all fields, including ones already submitted.
        self.send("/login cloudflare-ai-gateway\r")
        self.see("API key")
        self.send("discarded-key\r")
        self.see("CLOUDFLARE_ACCOUNT_ID")
        self.send("discarded-account\r")
        self.see("CLOUDFLARE_GATEWAY_ID")
        self.send("\x1b")
        self.see("已中断")
        self.assertNotIn("cloudflare-ai-gateway", json.loads(auth.read_text()))
        self.send("/logout google\r")
        self.see("已删除 google")
        self.assertEqual(json.loads(auth.read_text()), {})
        self.send("/default\r")
        self.see("请先用 /model 选择模型")
        self.assertFalse((home / "code.json").exists())
        (home / "settings.json").write_text(json.dumps({"defaultThinkingLevel": "low"}))
        provider = {"baseUrl": "http://127.0.0.1:1/v1",
                    "models": [{"id": "sample", "reasoning": True}]}
        (home / "models.json").write_text(json.dumps({"providers": {"lab": provider}}))
        self.send("/model lab/sample\r")
        self.see("lab/sample")
        self.send("/thinking high\r")
        self.see("high")
        self.send("/reload\r")
        self.see("已重新读取模型")
        self.send("/session\r")
        self.see('"thinking": "high"')
        self.quit()
        for value in (b"temporary-hidden-key", b"discarded-key", b"discarded-account"):
            self.assertNotIn(value, self.transcript)
            for path in home.rglob("*"):
                if path.is_file():
                    self.assertNotIn(value, path.read_bytes())

    def test_code_login_restores_terminal_on_interrupt(self):
        for stop in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(stop=stop):
                self.launch("--login", "google", "--login-method", "api-key")
                self.see("for google: ")
                self.assertFalse(termios.tcgetattr(self.slave)[3] & termios.ECHO)
                self.send("unfinished-secret")
                self.proc.send_signal(stop)
                self.assertNotEqual(self.proc.wait(timeout=5), 0)
                self.assertEqual(termios.tcgetattr(self.slave), self.original)
                self.assertFalse((self.root / "state/auth.json").exists())
                termios.tcflush(self.slave, termios.TCIFLUSH)


if __name__ == "__main__":
    unittest.main()
