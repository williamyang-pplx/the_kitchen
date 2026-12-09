"""bin/bridge.py against the stub broker: delivery, acks, the spool, auth and redirects."""
from __future__ import annotations

import hashlib
import json
import os
import queue
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
BRIDGE = HERE.parent / "bin" / "bridge.py"
SKILL = HERE.parent / "skill" / "SKILL.md"
sys.path.insert(0, str(HERE.parent / "broker"))
import stub_broker  # noqa: E402

TOKEN = "node-secret-7f3a"
AUTH = {"agents": {"agent-t": "teammates"}, "nodes": {TOKEN: "mac"}}
DIRECTORY = {"node": "mac", "workspaces": [{"id": "ws_1", "name": "kitchen", "repo": "/r", "host": "local", "sessions": {}}]}


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class BridgeProc:
    """bridge.py as a subprocess; its stdout lines in a queue, stderr kept."""

    def __init__(self, url: str, spool: str, token_command: str) -> None:
        self.p = subprocess.Popen(
            [sys.executable, str(BRIDGE), "--broker", url, "--node", "mac", "--spool", spool,
             "--token-command", token_command, "--wait", "1", "--skill", str(SKILL)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.lines: queue.Queue = queue.Queue()
        self.stdout: list[str] = []
        self.stderr: list[str] = []
        threading.Thread(target=self._read, args=(self.p.stdout, self.stdout, True), daemon=True).start()
        threading.Thread(target=self._read, args=(self.p.stderr, self.stderr, False), daemon=True).start()

    def _read(self, stream, keep: list, parse: bool) -> None:
        for line in stream:
            keep.append(line)
            if parse:
                self.lines.put(json.loads(line))

    def send(self, msg: dict) -> None:
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()

    def wait_for(self, pred, timeout: float = 10) -> dict:
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                m = self.lines.get(timeout=max(0.01, deadline - time.time()))
            except queue.Empty:
                break
            if pred(m):
                return m
        raise AssertionError("bridge never printed the expected line")

    def close(self) -> int:
        if self.p.poll() is None:
            self.p.stdin.close()
            try:
                self.p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.p.kill()
        code = self.p.wait()
        for stream in (self.p.stdin, self.p.stdout, self.p.stderr):
            if not stream.closed:
                try:
                    stream.close()
                except OSError:
                    pass
        return code


class BridgeCase(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="teammates-bridge-")
        self.spool = os.path.join(self.tmp, "spool")
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.store = stub_broker.Store()
        self.server = None
        self.bridges: list[BridgeProc] = []

    def tearDown(self) -> None:
        for b in self.bridges:
            b.close()
        if self.server:
            self.server.shutdown()
            self.server.server_close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def serve(self) -> None:
        self.server = stub_broker.make_server("127.0.0.1", self.port, AUTH, self.store)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def bridge(self, token_command: str = f"echo {TOKEN}", url: str | None = None) -> BridgeProc:
        b = BridgeProc(url or self.url, self.spool, token_command)
        self.bridges.append(b)
        return b

    def published(self, timeout: float = 10) -> dict:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if "mac" in self.store.directories:
                return self.store.directories["mac"]
            time.sleep(0.05)
        raise AssertionError("no directory published")

    def agent_mail(self) -> list:
        return self.store.mailboxes.get("agent/teammates", [])

    def wait_until(self, pred, timeout: float = 10) -> None:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if pred():
                return
            time.sleep(0.05)
        raise AssertionError("condition never held")


class Delivery(BridgeCase):
    def test_deliver_ack_and_directory(self) -> None:
        self.serve()
        b = self.bridge()
        b.wait_for(lambda m: m["op"] == "status" and m["connected"])
        b.send({"op": "directory", "directory": DIRECTORY})
        d = self.published()
        self.assertEqual(d["workspaces"][0]["sessions"], [], "{} became []")
        self.assertEqual(d["guide"]["version"], hashlib.sha256(SKILL.read_bytes()).hexdigest()[:12])
        sid = stub_broker.Tools(self.store, "teammates").session_start("ws_1", "hi")["session"]
        m = b.wait_for(lambda m: m["op"] == "deliver")["msg"]
        self.assertEqual((m["kind"], m["body"]["session"]), ("start", sid))
        b.send({"op": "ack", "id": m["id"]})
        self.wait_until(lambda: self.store.mailboxes["kitchen/mac"] == [])

    def test_post_is_spooled_then_sent_once(self) -> None:
        b = self.bridge()  # no broker yet
        sid = "s_abc"
        self.store.sessions[sid] = {"node": "mac", "owner": "agent/teammates", "access": "owner"}
        env = {"id": "msg_k1", "from": f"session/{sid}", "to": "agent/teammates", "kind": "turn",
               "body": {"text": "pong", "prs": {}}}
        b.send({"op": "post", "msg": env})
        self.assertEqual(b.wait_for(lambda m: m["op"] == "posted")["id"], "msg_k1")
        b.p.kill()
        b.p.wait()
        self.serve()
        b2 = self.bridge()
        self.wait_until(lambda: len(self.agent_mail()) == 1)
        self.assertEqual(self.agent_mail()[0]["body"]["prs"], [], "{} became []")
        b2.send({"op": "post", "msg": env})  # the plugin re-sends what it never saw posted
        b2.wait_for(lambda m: m["op"] == "posted")
        self.wait_until(lambda: os.listdir(self.spool) == ["dead"])
        self.assertEqual(len(self.agent_mail()), 1, "the 409 kept it single")

    def test_rejected_goes_dead_and_does_not_block(self) -> None:
        self.serve()
        self.store.sessions["s_ok"] = {"node": "mac", "owner": "agent/teammates", "access": "owner"}
        b = self.bridge()
        b.send({"op": "post", "msg": {"id": "msg_bad", "from": "kitchen/elsewhere", "to": "agent/teammates", "kind": "turn", "body": {}}})
        b.send({"op": "post", "msg": {"id": "msg_good", "from": "session/s_ok", "to": "agent/teammates", "kind": "turn", "body": {}}})
        self.wait_until(lambda: [m["id"] for m in self.agent_mail()] == ["msg_good"])
        self.wait_until(lambda: len(os.listdir(os.path.join(self.spool, "dead"))) == 1)
        b.wait_for(lambda m: m["op"] == "status" and m["dead"] == 1)

    def test_exits_on_stdin_eof(self) -> None:
        self.serve()
        b = self.bridge()
        self.assertEqual(b.close(), 0)


class Auth(BridgeCase):
    def test_401_rereads_the_token_once(self) -> None:
        self.serve()
        count = os.path.join(self.tmp, "count")
        b = self.bridge(token_command=f"echo x >> {count}; echo wrong-token")
        m = b.wait_for(lambda m: m["op"] == "status" and m["detail"].startswith("auth"))
        self.assertFalse(m["connected"])
        time.sleep(0.5)
        with open(count) as f:
            self.assertEqual(len(f.readlines()), 2, "once at start, once after the 401")

    def test_redirects_are_refused(self) -> None:
        seen: list = []

        class Target(BaseHTTPRequestHandler):
            def do_POST(self):
                seen.append(self.headers.get("Authorization"))
                self.send_response(200)
                self.end_headers()

            def log_message(self, *a):
                pass

        target = ThreadingHTTPServer(("127.0.0.1", 0), Target)
        threading.Thread(target=target.serve_forever, daemon=True).start()
        to = f"http://127.0.0.1:{target.server_address[1]}"

        class Redirect(BaseHTTPRequestHandler):
            def do_POST(self):
                self.send_response(307)
                self.send_header("Location", to + self.path)
                self.send_header("Content-Length", "0")
                self.end_headers()

            do_PUT = do_POST

            def log_message(self, *a):
                pass

        redirect = ThreadingHTTPServer(("127.0.0.1", 0), Redirect)
        threading.Thread(target=redirect.serve_forever, daemon=True).start()
        try:
            b = self.bridge(url=f"http://127.0.0.1:{redirect.server_address[1]}")
            b.wait_for(lambda m: m["op"] == "status" and "307" in m["detail"])
            self.assertEqual(seen, [], "the token never followed the redirect")
        finally:
            for s in (target, redirect):
                s.shutdown()
                s.server_close()

    def test_https_required_off_loopback(self) -> None:
        b = self.bridge(url="http://example.com")
        self.assertNotEqual(b.p.wait(timeout=10), 0)

    def test_token_never_printed(self) -> None:
        self.serve()
        b = self.bridge(token_command=f"echo {TOKEN}")
        b.send({"op": "directory", "directory": DIRECTORY})
        self.published()
        b.send({"op": "post", "msg": {"id": "msg_x", "from": "kitchen/nope", "to": "agent/teammates", "kind": "turn", "body": {}}})
        b.wait_for(lambda m: m["op"] == "status" and m["dead"] == 1)
        b.close()
        self.assertNotIn(TOKEN, "".join(b.stdout) + "".join(b.stderr))


if __name__ == "__main__":
    unittest.main()
