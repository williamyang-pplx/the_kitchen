#!/usr/bin/env python3
"""The teammates plugin's link to its broker (PROTOCOL.md "Node API").

Started by plugins/teammates/init.lua with kitchen.spawn. stdin and stdout
carry JSON lines:

    plugin → bridge  {"op":"post","msg":Envelope}  {"op":"ack","id":…}  {"op":"directory","directory":…}
    bridge → plugin  {"op":"deliver","msg":Envelope}  {"op":"posted","id":…}
                     {"op":"status","connected":…,"detail":…,"spooled":…,"dead":…}

Two worker threads: pull (long-poll, with the acks so far) and send (the
spool, then the directory). Outgoing envelopes are spooled to disk first, so
a restart or a dead network loses nothing. Python 3.9 stdlib only. Exits when
stdin closes (the plugin stopped or reloaded).
"""
from __future__ import annotations

import argparse
import hashlib
import ipaddress
import json
import os
import random
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

EMPTY_LISTS = ("workspaces", "sessions", "prs", "messages")  # kitchen.json.encode writes {} for an empty list


class AuthError(Exception):
    """401, or the token command failed."""


class TransientError(Exception):
    """Network, timeout or 5xx: retry later."""


class Rejected(Exception):
    """Another 4xx: retrying won't help."""


def log(msg: str) -> None:
    print(f"teammates bridge: {msg}", file=sys.stderr, flush=True)


class Out:
    """stdout lines shared by the threads. Never writes the token."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.last_status: tuple | None = None

    def send(self, msg: dict) -> None:
        line = json.dumps(msg, separators=(",", ":"))
        with self.lock:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()

    def status(self, connected: bool, detail: str, spooled: int, dead: int) -> None:
        now = (connected, detail, spooled, dead)
        if now != self.last_status:
            self.last_status = now
            self.send({"op": "status", "connected": connected, "detail": detail, "spooled": spooled, "dead": dead})


class Token:
    """The node token from --token-command, cached. Never printed or logged."""

    def __init__(self, command: str) -> None:
        self.command = command
        self.value: str | None = None
        self.lock = threading.Lock()

    def get(self) -> str:
        with self.lock:
            if self.value is None:
                self.value = self._run()
            return self.value

    def refresh(self) -> str:
        with self.lock:
            self.value = self._run()
            return self.value

    def _run(self) -> str:
        try:
            r = subprocess.run(["sh", "-c", self.command], capture_output=True, text=True, timeout=30)
        except (OSError, subprocess.TimeoutExpired) as e:
            raise AuthError(f"auth: token command failed ({type(e).__name__})") from None
        token = r.stdout.strip()
        if r.returncode != 0 or not token:
            raise AuthError(f"auth: token command failed (exit {r.returncode})")
        return token


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: D401 - urllib API
        return None  # never follow: a redirect would carry the token elsewhere


def _loopback(host: str) -> bool:
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


class Broker:
    """HTTP client for the node API: https only (http for loopback), redirects refused."""

    def __init__(self, base: str, node: str, token: Token) -> None:
        url = urllib.parse.urlparse(base)
        if url.scheme != "https" and not (url.scheme == "http" and _loopback(url.hostname or "")):
            raise SystemExit(f"teammates bridge: broker_url must be https (http only for loopback): {base}")
        self.base = base.rstrip("/")
        self.node = node
        self.token = token
        self.opener = urllib.request.build_opener(_NoRedirect)

    def request(self, method: str, path: str, body: dict | None, timeout: float) -> dict:
        """One call. 401 → AuthError, 409 → {} (duplicate), other 4xx and 3xx → Rejected,
        5xx / network / timeout → TransientError."""
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method=method)
        req.add_header("Content-Type", "application/json")
        req.add_header("Authorization", "Bearer " + self.token.get())
        try:
            with self.opener.open(req, timeout=timeout) as r:
                raw = r.read()
                return json.loads(raw) if raw else {}
        except urllib.error.HTTPError as e:
            if e.code == 401:
                raise AuthError("auth: the broker refused the token (401)") from None
            if e.code == 409:
                return {}
            if 300 <= e.code < 500:
                raise Rejected(f"{method} {path}: HTTP {e.code}") from None
            raise TransientError(f"{method} {path}: HTTP {e.code}") from None
        except (urllib.error.URLError, OSError, ValueError) as e:
            raise TransientError(f"{method} {path}: {type(e).__name__}: {getattr(e, 'reason', e)}") from None


class Spool:
    """Outgoing envelopes on disk: <spool>/<12-digit counter>-<id>.json, written tmp + rename.
    Rejected ones move to <spool>/dead/."""

    def __init__(self, path: str) -> None:
        self.path = path
        self.dead = os.path.join(path, "dead")
        os.makedirs(self.dead, exist_ok=True)
        self.lock = threading.Lock()
        names = self._names()
        self.counter = int(names[-1].split("-", 1)[0]) if names else 0

    def _names(self) -> list[str]:
        return sorted(n for n in os.listdir(self.path) if n.endswith(".json") and n[:12].isdigit())

    def add(self, env: dict) -> None:
        with self.lock:
            self.counter += 1
            name = f"{self.counter:012d}-{''.join(c for c in env['id'] if c.isalnum() or c in '_-')}.json"
            tmp = os.path.join(self.path, name + ".tmp")
            with open(tmp, "w") as f:
                json.dump(env, f)
                f.flush()
                os.fsync(f.fileno())
            os.rename(tmp, os.path.join(self.path, name))

    def oldest(self) -> list[tuple[str, dict]]:
        out = []
        for name in self._names():
            try:
                with open(os.path.join(self.path, name)) as f:
                    out.append((name, json.load(f)))
            except (OSError, ValueError):
                self.bury(name)
        return out

    def remove(self, name: str) -> None:
        try:
            os.remove(os.path.join(self.path, name))
        except FileNotFoundError:
            pass

    def bury(self, name: str) -> None:
        try:
            os.replace(os.path.join(self.path, name), os.path.join(self.dead, name))
        except FileNotFoundError:
            pass

    def counts(self) -> tuple[int, int]:
        return len(self._names()), len([n for n in os.listdir(self.dead) if n.endswith(".json")])


def backoff(attempt: int) -> float:
    """1 s doubling to 60 s, ±20 % jitter."""
    base = min(60.0, 2.0 ** max(0, attempt - 1))
    return base * random.uniform(0.8, 1.2)


def normalize(value):
    """{} → [] under EMPTY_LISTS keys, recursively."""
    if isinstance(value, dict):
        return {k: ([] if k in EMPTY_LISTS and v == {} else normalize(v)) for k, v in value.items()}
    if isinstance(value, list):
        return [normalize(v) for v in value]
    return value


def with_guide(directory: dict, skill: str) -> dict:
    """The directory plus guide {version: sha256(text)[:12], text}, read from --skill now."""
    try:
        with open(skill) as f:
            text = f.read()
    except OSError:
        text = ""
    return {**directory, "guide": {"version": hashlib.sha256(text.encode()).hexdigest()[:12], "text": text}}


class Bridge:
    """The bridge's shared state; one per process."""

    def __init__(self, broker: Broker, spool: Spool, out: Out, skill: str, wait: float) -> None:
        self.broker, self.spool, self.out, self.skill, self.wait = broker, spool, out, skill, wait
        self.lock = threading.Lock()
        self.acks: list[str] = []
        self.directory: dict | None = None
        self.directory_sent: dict | None = None
        self.wake = threading.Event()
        self.stop = threading.Event()
        self.connected = False
        self.detail = "connecting"

    def status(self) -> None:
        spooled, dead = self.spool.counts()
        self.out.status(self.connected, self.detail, spooled, dead)

    def pull_loop(self) -> None:
        """Long-poll /pull with the acks collected so far; forward each message as a deliver line."""
        attempt, refreshed = 0, False
        while not self.stop.is_set():
            with self.lock:
                acks = list(self.acks)
            wait = self.wait if self.connected else 0  # the first answer comes at once: "connected" shows now
            try:
                got = self.broker.request("POST", f"/v1/nodes/{urllib.parse.quote(self.broker.node)}/pull",
                                          {"wait_s": wait, "max": 50, "ack": acks}, timeout=wait + 10)
            except AuthError as e:
                if not refreshed:
                    refreshed = True
                    try:
                        self.broker.token.refresh()
                        continue
                    except AuthError as e2:
                        e = e2
                attempt += 1
                self.connected, self.detail = False, str(e)
                self.status()
                self.stop.wait(backoff(attempt))
                continue
            except (TransientError, Rejected) as e:
                attempt += 1
                self.connected, self.detail = False, str(e)
                self.status()
                self.stop.wait(backoff(attempt))
                continue
            attempt, refreshed = 0, False
            with self.lock:
                self.acks = [a for a in self.acks if a not in acks]
            self.connected, self.detail = True, "connected"
            self.status()
            for msg in got.get("messages") or []:
                self.out.send({"op": "deliver", "msg": msg})

    def send_loop(self) -> None:
        """Post spooled envelopes oldest first, then the newest directory; sleep until woken."""
        attempt = 0
        while not self.stop.is_set():
            try:
                for name, env in self.spool.oldest():
                    try:
                        self.broker.request("POST", "/v1/messages", env, timeout=30)
                        self.spool.remove(name)
                    except Rejected as e:
                        log(f"dropped {env.get('kind')} {env.get('id')}: {e}")
                        self.spool.bury(name)
                with self.lock:
                    d = self.directory
                if d is not None and d is not self.directory_sent:
                    self.broker.request("PUT", f"/v1/nodes/{urllib.parse.quote(self.broker.node)}/directory",
                                        with_guide(d, self.skill), timeout=30)
                    self.directory_sent = d
                attempt = 0
                self.status()
                self.wake.wait(30)
                self.wake.clear()
            except (AuthError, TransientError, Rejected) as e:
                attempt += 1
                self.detail = str(e)
                self.status()
                self.stop.wait(backoff(attempt))

    def handle(self, line: str) -> None:
        """One line from the plugin."""
        try:
            m = json.loads(line)
        except ValueError:
            log("ignored a line that isn't JSON")
            return
        op = m.get("op") if isinstance(m, dict) else None
        if op == "post" and isinstance(m.get("msg"), dict) and m["msg"].get("id"):
            env = normalize(m["msg"])
            self.spool.add(env)
            self.out.send({"op": "posted", "id": env["id"]})
            self.wake.set()
        elif op == "ack" and m.get("id"):
            with self.lock:
                self.acks.append(str(m["id"]))
        elif op == "directory" and isinstance(m.get("directory"), dict):
            with self.lock:
                self.directory = normalize(m["directory"])
            self.wake.set()
        else:
            log(f"ignored op {op!r}")


def main() -> None:
    ap = argparse.ArgumentParser(description="teammates plugin ↔ broker bridge")
    ap.add_argument("--broker", required=True)
    ap.add_argument("--node", required=True)
    ap.add_argument("--spool", required=True)
    ap.add_argument("--token-command", required=True)
    ap.add_argument("--wait", type=float, default=25)
    ap.add_argument("--skill", required=True)
    a = ap.parse_args()
    out = Out()
    b = Bridge(Broker(a.broker, a.node, Token(a.token_command)), Spool(a.spool), out, a.skill, min(a.wait, 25))
    b.status()
    for target in (b.pull_loop, b.send_loop):
        threading.Thread(target=target, daemon=True).start()
    for line in sys.stdin:
        if line.strip():
            b.handle(line)
    b.stop.set()
    b.wake.set()


if __name__ == "__main__":
    main()
