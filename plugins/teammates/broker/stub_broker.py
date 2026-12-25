#!/usr/bin/env python3
"""Local stub of the teammates broker (PROTOCOL.md), for tests and local runs.

    python3 stub_broker.py --port 8787 --auth auth.json [--host 127.0.0.1]

auth.json: {"agents": {"<token>": "teammates"}, "nodes": {"<token>": "mac"}}.
Not for production: one process, plain HTTP on loopback, state in memory.
"""
from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import secrets
import socket
import threading
import time
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

LEASE_S = 120
NODE_MAX_WAIT_S = 25
AGENT_MAX_WAIT_S = 20
ONLINE_S = 60
MAX_BODY = 1 << 20
AGENT_MAILBOX_KEEP = 10_000
PROTOCOL_VERSIONS = ("2025-06-18", "2025-03-26", "2024-11-05")
SKILL = Path(__file__).resolve().parent.parent / "skill" / "SKILL.md"


class Duplicate(Exception):
    """A node posted an id it posted before (409)."""


class Forbidden(Exception):
    """A node posted from an address it doesn't own (403)."""


def new_id(prefix: str) -> str:
    return f"{prefix}_{secrets.token_hex(6)}"


def now_ts() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def agent_root(addr: str) -> str:
    """"agent/teammates/task_1" → "agent/teammates"."""
    parts = addr.split("/")
    return "/".join(parts[:2])


def bare_sid(session: str) -> str:
    """"session/s_1" or "s_1" → "s_1"."""
    return session[len("session/"):] if session.startswith("session/") else session


def skill_guide() -> dict:
    try:
        text = SKILL.read_text()
    except OSError:
        text = ""
    return {"version": hashlib.sha256(text.encode()).hexdigest()[:12], "text": text}


@dataclass
class Store:
    """All broker state, in memory. One instance per process, owned by main(); methods hold `lock`."""

    lock: threading.Condition = field(default_factory=threading.Condition)
    mailboxes: dict[str, list[dict]] = field(default_factory=dict)
    sessions: dict[str, dict] = field(default_factory=dict)  # sid → {"node", "owner", "access"}
    directories: dict[str, dict] = field(default_factory=dict)
    last_seen: dict[str, float] = field(default_factory=dict)
    posted: set[tuple[str, str]] = field(default_factory=set)
    idempotent: dict[tuple[str, str], dict] = field(default_factory=dict)
    seq: int = 0

    def post(self, sender: str, env: dict) -> dict:
        """Check, stamp and route one envelope; returns {id, thread, seq}.

        `sender` is "agent/<name>" or "kitchen/<node>" (from the token)."""
        with self.lock:
            env = dict(env)
            if sender.startswith("agent/"):
                key = env.get("idempotency_key")
                if key and (sender, key) in self.idempotent:
                    return self.idempotent[(sender, key)]
                env["from"] = sender
                env["id"] = new_id("msg")
            else:
                node = sender.split("/", 1)[1]
                frm = env.get("from") or ""
                sid = bare_sid(frm) if frm.startswith("session/") else None
                if not (frm == sender or frm.startswith(sender + "/") or (sid and self.sessions.get(sid, {}).get("node") == node)):
                    raise Forbidden(f"{sender} may not post from {frm!r}")
                if not env.get("id"):
                    raise ValueError("a node's envelope needs an id")
                if (node, env["id"]) in self.posted:
                    raise Duplicate(env["id"])
                if not str(env.get("to", "")).startswith("agent/"):
                    raise Forbidden("a node may only post to agent/*")
            box = self._route(env)
            self.seq += 1
            env["seq"] = self.seq
            env["ts"] = now_ts()
            env["thread"] = env.get("thread") or new_id("thr")
            if sender.startswith("kitchen/"):
                self.posted.add((sender.split("/", 1)[1], env["id"]))
            if env.get("kind") == "start":
                sid = env["body"]["session"]
                self.sessions[sid] = {"node": box.split("/", 1)[1], "owner": sender, "access": "owner"}
            mailbox = self.mailboxes.setdefault(box, [])
            mailbox.append(env)
            if box.startswith("agent/") and len(mailbox) > AGENT_MAILBOX_KEEP:
                del mailbox[: len(mailbox) - AGENT_MAILBOX_KEEP]
            result = {"id": env["id"], "thread": env["thread"], "seq": env["seq"]}
            if sender.startswith("agent/") and env.get("idempotency_key"):
                self.idempotent[(sender, env["idempotency_key"])] = result
            self.lock.notify_all()
            return result

    def _route(self, env: dict) -> str:
        to = str(env.get("to", ""))
        if to.startswith("agent/"):
            return agent_root(to)
        if to.startswith("session/"):
            sid = bare_sid(to)
            if sid not in self.sessions:
                raise KeyError(f"unknown session {sid}")
            return "kitchen/" + self.sessions[sid]["node"]
        if to.startswith("kitchen/"):
            return "/".join(to.split("/")[:2])
        raise ValueError(f"bad address {to!r}")

    def pull(self, node: str, wait_s: float, max_n: int, acked: list[str], alive=lambda: True) -> list[dict]:
        """Drop `acked`, then return unleased messages for kitchen/<node>, waiting up to wait_s; leases them.
        `alive()` false (the client hung up mid-wait, e.g. a killed bridge) returns [] without leasing."""
        deadline = time.time() + max(0.0, min(wait_s, NODE_MAX_WAIT_S))
        with self.lock:
            self.last_seen[node] = time.time()
            box = self.mailboxes.setdefault(f"kitchen/{node}", [])
            if acked:
                gone = set(acked)
                box[:] = [m for m in box if m["id"] not in gone]
            while True:
                now = time.time()
                ready = [m for m in box if m.get("_lease", 0) < now][: max(1, max_n)]
                if ready and not alive():
                    return []
                if ready:
                    for m in ready:
                        m["_lease"] = now + LEASE_S
                    return [{k: v for k, v in m.items() if k != "_lease"} for m in ready]
                if now >= deadline:
                    return []
                self.lock.wait(deadline - now)

    def unlease(self, node: str, ids: list[str]) -> None:
        """The pull response couldn't be written: make those messages pullable again now."""
        with self.lock:
            for m in self.mailboxes.get(f"kitchen/{node}", []):
                if m["id"] in ids:
                    m.pop("_lease", None)
            self.lock.notify_all()

    def put_directory(self, node: str, directory: dict) -> None:
        """Replace a node's directory, touch last_seen, register its sessions."""
        with self.lock:
            self.directories[node] = directory
            self.last_seen[node] = time.time()
            for ws in directory.get("workspaces") or []:
                for s in ws.get("sessions") or []:
                    sid = s.get("session")
                    if not sid:
                        continue
                    known = self.sessions.get(sid, {})
                    owner = s.get("origin") or known.get("owner")
                    self.sessions[sid] = {"node": node, "owner": owner, "access": s.get("access", "read")}

    def inbox(self, agent: str, after_seq: int, wait_s: float, session: str | None) -> tuple[list[dict], int]:
        """agent/<agent>'s messages with seq > after_seq (only `session`'s if given), waiting up to wait_s."""
        deadline = time.time() + max(0.0, min(wait_s, AGENT_MAX_WAIT_S))
        want = f"session/{bare_sid(session)}" if session else None
        with self.lock:
            while True:
                msgs = [m for m in self.mailboxes.get(f"agent/{agent}", [])
                        if m["seq"] > after_seq and (want is None or m.get("from") == want)]
                now = time.time()
                if msgs or now >= deadline:
                    return msgs, max([m["seq"] for m in msgs], default=after_seq)
                self.lock.wait(deadline - now)

    def guide(self) -> dict:
        with self.lock:
            nodes = sorted(self.directories, key=lambda n: self.last_seen.get(n, 0), reverse=True)
            for n in nodes:
                g = self.directories[n].get("guide")
                if g and g.get("text"):
                    return g
        return skill_guide()


class Tools:
    """The 8 MCP tools (PROTOCOL.md "Agent API"); `agent` is the caller's name from its token."""

    NAMES = ("guide", "directory", "session_start", "session_send", "session_ask",
             "session_read", "session_cancel", "inbox")

    def __init__(self, store: Store, agent: str) -> None:
        self.store = store
        self.agent = agent
        self.addr = f"agent/{agent}"

    def guide(self) -> dict:
        return self.store.guide()

    def directory(self) -> dict:
        s = self.store
        with s.lock:
            nodes = []
            for node, d in s.directories.items():
                seen = s.last_seen.get(node, 0)
                workspaces = []
                for ws in d.get("workspaces") or []:
                    sessions = []
                    for sess in ws.get("sessions") or []:
                        sess = dict(sess)
                        if sess.get("access") == "owner" and sess.get("origin") != self.addr:
                            sess["access"] = "read"
                        sessions.append(sess)
                    workspaces.append({**ws, "sessions": sessions})
                nodes.append({"node": node, "online": time.time() - seen < ONLINE_S,
                              "last_seen": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(seen)),
                              "workspaces": workspaces})
        return {"nodes": nodes}

    def _workspace(self, workspace: str) -> tuple[str, dict]:
        s = self.store
        with s.lock:
            all_ws = [(node, ws) for node, d in s.directories.items() for ws in d.get("workspaces") or []]
        hits = [(n, w) for n, w in all_ws if w.get("id") == workspace]
        if not hits:
            hits = [(n, w) for n, w in all_ws if w.get("name") == workspace or f"{w.get('name')}@{w.get('host')}" == workspace]
        if not hits:
            raise ValueError(f"unknown workspace {workspace!r}; see kitchen_directory")
        if len(hits) > 1:
            names = ", ".join(f"{w.get('name')}@{w.get('host')} ({w.get('id')})" for _, w in hits)
            raise ValueError(f"workspace {workspace!r} is ambiguous: {names}")
        return hits[0]

    def _session(self, session: str, write: bool) -> str:
        sid = bare_sid(session)
        info = self.store.sessions.get(sid)
        if not info:
            raise ValueError(f"unknown session {sid}; see kitchen_directory")
        if write and info.get("owner") != self.addr and info.get("access") != "shared":
            raise ValueError(f"session {sid} is read-only for {self.addr}")
        return sid

    def session_start(self, workspace: str, prompt: str, title: str | None = None, branch: str | None = None,
                      main_checkout: bool = False, idempotency_key: str | None = None) -> dict:
        if branch and main_checkout:
            raise ValueError("branch and main_checkout don't go together")
        s = self.store
        with s.lock:
            if idempotency_key and (self.addr, idempotency_key) in s.idempotent:
                r = s.idempotent[(self.addr, idempotency_key)]
                return {"session": r["session"], "thread": r["thread"], "status": "queued"}
            node, ws = self._workspace(workspace)
            sid = new_id("s")
            body = {"session": sid, "prompt": prompt}
            if title:
                body["title"] = title
            if branch:
                body["branch"] = branch
            if main_checkout:
                body["main_checkout"] = True
            r = s.post(self.addr, {"to": f"kitchen/{node}/{ws['id']}", "kind": "start", "body": body,
                                   "reply_to": self.addr})
            if idempotency_key:
                s.idempotent[(self.addr, idempotency_key)] = {**r, "session": sid}
        return {"session": sid, "thread": r["thread"], "status": "queued"}

    def _post(self, sid: str, kind: str, body: dict, thread: str | None = None, key: str | None = None) -> dict:
        env = {"to": f"session/{sid}", "kind": kind, "body": body, "reply_to": self.addr}
        if thread:
            env["thread"] = thread
        if key:
            env["idempotency_key"] = key
        return self.store.post(self.addr, env)

    def session_send(self, session: str, text: str, thread: str | None = None, interrupt: bool = False,
                     idempotency_key: str | None = None) -> dict:
        sid = self._session(session, write=True)
        body = {"text": text}
        if interrupt:
            body["interrupt"] = True
        r = self._post(sid, "send", body, thread, idempotency_key)
        return {"id": r["id"], "thread": r["thread"]}

    def session_ask(self, session: str, question: str) -> dict:
        r = self._post(self._session(session, write=False), "ask", {"question": question})
        return {"request": r["id"], "thread": r["thread"]}

    def session_read(self, session: str, scrollback: int = 200) -> dict:
        r = self._post(self._session(session, write=False), "read", {"scrollback": int(scrollback)})
        return {"request": r["id"], "thread": r["thread"]}

    def session_cancel(self, session: str) -> dict:
        r = self._post(self._session(session, write=True), "cancel", {})
        return {"request": r["id"], "thread": r["thread"]}

    def inbox(self, after_seq: int = 0, wait_s: float = 0, session: str | None = None) -> dict:
        msgs, nxt = self.store.inbox(self.agent, int(after_seq), float(wait_s), session)
        return {"messages": msgs, "next_seq": nxt}


def _schema(props: dict, required: list[str]) -> dict:
    return {"type": "object", "properties": props, "required": required}


_S = {"type": "string"}
TOOL_SCHEMAS: list[dict] = [
    {"name": "kitchen_guide", "description": "The kitchen skill: how to use these tools and watch for replies. Read it first and again when guide_version changes.",
     "inputSchema": _schema({}, [])},
    {"name": "kitchen_directory", "description": "Kitchens, their workspaces and sessions, and whether each kitchen is online.",
     "inputSchema": _schema({}, [])},
    {"name": "kitchen_session_start", "description": "Queue a session with the workspace host's default agent. Check kitchen_inbox for started or error. Transcript replies require Claude Code.",
     "inputSchema": _schema({"workspace": {**_S, "description": "workspace id or name"}, "prompt": _S, "title": _S,
                             "branch": {**_S, "description": "an existing branch to check out"},
                             "main_checkout": {"type": "boolean"}, "idempotency_key": _S}, ["workspace", "prompt"])},
    {"name": "kitchen_session_send", "description": "Send a message to a session. It waits until the agent finishes its turn unless interrupt is true.",
     "inputSchema": _schema({"session": _S, "text": _S, "thread": _S, "interrupt": {"type": "boolean"},
                             "idempotency_key": _S}, ["session", "text"])},
    {"name": "kitchen_session_ask", "description": "Ask a separate Claude Code fork one question. The answer arrives in kitchen_inbox.",
     "inputSchema": _schema({"session": _S, "question": _S}, ["session", "question"])},
    {"name": "kitchen_session_read", "description": "Read a session's terminal screen; the text arrives in kitchen_inbox.",
     "inputSchema": _schema({"session": _S, "scrollback": {"type": "integer"}}, ["session"])},
    {"name": "kitchen_session_cancel", "description": "Stop a session's current turn (the tab stays).",
     "inputSchema": _schema({"session": _S}, ["session"])},
    {"name": "kitchen_inbox", "description": "Messages for you (replies, events, questions) after after_seq, waiting up to wait_s (≤ 20) for one.",
     "inputSchema": _schema({"after_seq": {"type": "integer"}, "wait_s": {"type": "number"}, "session": _S}, [])},
]


def _err(rid, code: int, message: str) -> dict:
    return {"jsonrpc": "2.0", "id": rid, "error": {"code": code, "message": message}}


def _text_error(message: str) -> dict:
    return {"isError": True, "content": [{"type": "text", "text": message}]}


def mcp_dispatch(store: Store, agent: str, request: dict) -> dict | None:
    """Answer one JSON-RPC message; None for notifications and client responses (the handler sends 202)."""
    if not isinstance(request, dict) or "method" not in request:
        return None  # a client response
    rid = request.get("id")
    if rid is None:
        return None  # a notification
    method = request["method"]
    params = request.get("params") or {}
    if method == "initialize":
        asked = params.get("protocolVersion")
        version = asked if asked in PROTOCOL_VERSIONS else PROTOCOL_VERSIONS[0]
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": version, "capabilities": {"tools": {}},
            "serverInfo": {"name": "kitchen-stub", "version": "0.1.0"},
            "instructions": "Call kitchen_guide first: it explains these tools and how to watch for replies."}}
    if method == "ping":
        return {"jsonrpc": "2.0", "id": rid, "result": {}}
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": rid, "result": {"tools": TOOL_SCHEMAS}}
    if method == "tools/call":
        name = str(params.get("name", ""))
        short = name[len("kitchen_"):] if name.startswith("kitchen_") else ""
        if short not in Tools.NAMES:
            return _err(rid, -32602, f"unknown tool {name!r}")
        args = params.get("arguments") or {}
        try:
            result = getattr(Tools(store, agent), short)(**args)
        except TypeError as e:
            return {"jsonrpc": "2.0", "id": rid, "result": _text_error(f"bad arguments for {name}: {e}")}
        except KeyError as e:
            return {"jsonrpc": "2.0", "id": rid, "result": _text_error(str(e.args[0]) if e.args else "not found")}
        except ValueError as e:
            return {"jsonrpc": "2.0", "id": rid, "result": _text_error(str(e))}
        result["guide_version"] = store.guide()["version"]
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "content": [{"type": "text", "text": json.dumps(result)}], "structuredContent": result}}
    return _err(rid, -32601, f"unknown method {method!r}")


class Handler(BaseHTTPRequestHandler):
    """Routes the node API and /mcp. Tokens compared with hmac.compare_digest; request lines not logged."""

    store: Store
    auth: dict
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args) -> None:
        pass

    def _who(self, kind: str) -> str | None:
        header = self.headers.get("Authorization", "")
        if not header.startswith("Bearer "):
            return None
        token = header[len("Bearer "):].strip()
        for t, name in (self.auth.get(kind) or {}).items():
            if hmac.compare_digest(t.encode(), token.encode()):
                return name
        return None

    def _json(self, status: int, body) -> None:
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        if status == 401:
            self.send_header("WWW-Authenticate", "Bearer")
        if status == 405:
            self.send_header("Allow", "POST")
        if body is not None:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _body(self) -> tuple[bool, object]:
        """(True, parsed JSON) or (False, None) after answering 413 / 400."""
        n = int(self.headers.get("Content-Length") or 0)
        if n > MAX_BODY:
            self.close_connection = True
            self._json(413, {"error": "body too large"})
            return False, None
        try:
            return True, json.loads(self.rfile.read(n) or b"null")
        except json.JSONDecodeError:
            self._json(400, {"error": "bad json"})
            return False, None

    def _node_path(self, suffix: str) -> str | None:
        parts = self.path.split("?")[0].strip("/").split("/")
        if len(parts) == 4 and parts[:2] == ["v1", "nodes"] and parts[3] == suffix:
            return parts[2]
        return None

    def do_POST(self) -> None:
        path = self.path.split("?")[0]
        if path == "/mcp":
            agent = self._who("agents")
            if not agent:
                return self._json(401, {"error": "unauthorized"})
            ok, req = self._body()
            if not ok:
                return
            if isinstance(req, list):
                out = [r for r in (mcp_dispatch(self.store, agent, m) for m in req) if r is not None]
                return self._json(200, out) if out else self._json(202, None)
            out = mcp_dispatch(self.store, agent, req)
            return self._json(202, None) if out is None else self._json(200, out)
        node = self._who("nodes")
        if path == "/v1/messages":
            if not node:
                return self._json(401, {"error": "unauthorized"})
            ok, env = self._body()
            if not ok:
                return
            if not isinstance(env, dict):
                return self._json(400, {"error": "envelope expected"})
            try:
                return self._json(200, self.store.post(f"kitchen/{node}", env))
            except Duplicate:
                return self._json(409, {"error": "duplicate id"})
            except Forbidden as e:
                return self._json(403, {"error": str(e)})
            except (KeyError, ValueError) as e:
                return self._json(400, {"error": str(e.args[0]) if e.args else "bad envelope"})
        want = self._node_path("pull")
        if want is not None:
            if not node or node != want:
                return self._json(401, {"error": "unauthorized"})
            ok, body = self._body()
            if not ok:
                return
            if not isinstance(body, dict):
                return self._json(400, {"error": "object expected"})
            msgs = self.store.pull(node, float(body.get("wait_s", 0)), int(body.get("max", 50)),
                                   list(body.get("ack") or []), alive=self._peer_open)
            try:
                return self._json(200, {"messages": msgs})
            except OSError:
                self.store.unlease(node, [m["id"] for m in msgs])
                return
        return self._json(404, {"error": "not found"})

    def _peer_open(self) -> bool:
        """Whether the client is still connected (a closed socket reads as EOF)."""
        try:
            return self.connection.recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT) != b""
        except BlockingIOError:
            return True
        except OSError:
            return False

    def do_PUT(self) -> None:
        want = self._node_path("directory")
        if want is None:
            return self._json(404, {"error": "not found"})
        node = self._who("nodes")
        if not node or node != want:
            return self._json(401, {"error": "unauthorized"})
        ok, body = self._body()
        if not ok:
            return
        if not isinstance(body, dict):
            return self._json(400, {"error": "object expected"})
        self.store.put_directory(node, body)
        return self._json(200, {})

    def do_GET(self) -> None:
        self._json(405 if self.path.split("?")[0] == "/mcp" else 404, {"error": "use POST"})

    def do_DELETE(self) -> None:
        self._json(405 if self.path.split("?")[0] == "/mcp" else 404, {"error": "use POST"})


def make_server(host: str, port: int, auth: dict, store: Store | None = None) -> ThreadingHTTPServer:
    """A ready server (call serve_forever); port 0 picks a free one."""
    handler = type("BoundHandler", (Handler,), {"store": store or Store(), "auth": auth})
    server = ThreadingHTTPServer((host, port), handler)
    server.daemon_threads = True
    return server


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--port", type=int, default=8787)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--auth", required=True, help="JSON file: {agents: {token: name}, nodes: {token: name}}")
    a = ap.parse_args()
    server = make_server(a.host, a.port, json.loads(Path(a.auth).read_text()))
    print(f"stub broker on http://{a.host}:{server.server_address[1]}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
