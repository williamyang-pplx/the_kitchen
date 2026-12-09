"""The stub broker: node API, MCP tools, delivery and auth (PROTOCOL.md)."""
from __future__ import annotations

import json
import sys
import threading
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "broker"))
import stub_broker  # noqa: E402

AUTH = {"agents": {"agent-t": "teammates", "agent-o": "other"}, "nodes": {"node-t": "mac", "node-b": "box"}}

DIRECTORY = {
    "node": "mac",
    "guide": {"version": "abc123def456", "text": "# guide"},
    "workspaces": [
        {"id": "ws_1", "name": "kitchen", "repo": "/r/kitchen", "host": "local",
         "sessions": [{"session": "t_tab1", "tab": "tab1", "title": "mine", "state": "idle", "access": "read"},
                      {"session": "t_tab2", "tab": "tab2", "title": "shared", "state": "idle", "access": "shared"}]},
        {"id": "ws_2", "name": "agi", "repo": "/r/agi", "host": "local", "sessions": []},
    ],
}


class BrokerCase(unittest.TestCase):
    def setUp(self) -> None:
        self.store = stub_broker.Store()
        self.server = stub_broker.make_server("127.0.0.1", 0, AUTH, self.store)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.rpc_id = 0

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def http(self, method: str, path: str, body=None, token: str = "node-t", timeout: float = 30):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.url + path, data=data, method=method)
        if token:
            req.add_header("Authorization", f"Bearer {token}")
        req.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                raw = r.read()
                return r.status, (json.loads(raw) if raw else None), r.headers
        except urllib.error.HTTPError as e:
            raw = e.read()
            return e.code, (json.loads(raw) if raw else None), e.headers

    def mcp(self, method: str, params=None, token: str = "agent-t"):
        self.rpc_id += 1
        status, body, _ = self.http("POST", "/mcp", {"jsonrpc": "2.0", "id": self.rpc_id, "method": method,
                                                     "params": params or {}}, token=token)
        self.assertEqual(status, 200, body)
        return body

    def tool(self, name: str, token: str = "agent-t", **args) -> dict:
        body = self.mcp("tools/call", {"name": name, "arguments": args}, token=token)
        result = body["result"]
        self.assertFalse(result.get("isError"), result)
        return result["structuredContent"]

    def tool_error(self, name: str, **args) -> str:
        result = self.mcp("tools/call", {"name": name, "arguments": args})["result"]
        self.assertTrue(result.get("isError"), result)
        return result["content"][0]["text"]

    def publish(self, token: str = "node-t", node: str = "mac", directory=None) -> None:
        status, _, _ = self.http("PUT", f"/v1/nodes/{node}/directory", directory or DIRECTORY, token=token)
        self.assertEqual(status, 200)

    def pull(self, ack=(), wait: float = 0, token: str = "node-t", node: str = "mac") -> list:
        status, body, _ = self.http("POST", f"/v1/nodes/{node}/pull", {"wait_s": wait, "ack": list(ack)}, token=token)
        self.assertEqual(status, 200, body)
        return body["messages"]

    def node_post(self, env: dict, token: str = "node-t"):
        return self.http("POST", "/v1/messages", env, token=token)


class NodeApi(BrokerCase):
    def test_pull_before_any_directory(self) -> None:
        self.assertEqual(self.pull(), [])

    def test_lease_ack_and_redelivery(self) -> None:
        self.publish()
        sid = self.tool("kitchen_session_start", workspace="ws_1", prompt="hi")["session"]
        first = self.pull()
        self.assertEqual([m["kind"] for m in first], ["start"])
        self.assertEqual(first[0]["body"]["session"], sid)
        self.assertEqual(self.pull(), [], "leased")
        for m in self.store.mailboxes["kitchen/mac"]:
            m["_lease"] = 0  # the lease ran out
        self.assertEqual([m["id"] for m in self.pull()], [first[0]["id"]], "redelivered")
        self.assertEqual(self.pull(ack=[first[0]["id"]]), [], "acked")
        self.assertEqual(self.store.mailboxes["kitchen/mac"], [])

    def test_unlease(self) -> None:
        self.publish()
        self.tool("kitchen_session_start", workspace="ws_1", prompt="hi")
        msgs = self.pull()
        self.store.unlease("mac", [m["id"] for m in msgs])
        self.assertEqual(len(self.pull()), 1)

    def test_a_pull_whose_client_hung_up_takes_nothing(self) -> None:
        import socket as sock
        self.publish()
        body = json.dumps({"wait_s": 10}).encode()
        c = sock.create_connection(("127.0.0.1", self.server.server_address[1]))
        c.sendall(b"POST /v1/nodes/mac/pull HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer node-t\r\n"
                  b"Content-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
        time.sleep(0.3)
        c.close()  # a killed bridge, mid long-poll
        time.sleep(0.2)
        self.tool("kitchen_session_start", workspace="ws_1", prompt="hi")
        time.sleep(0.3)
        self.assertEqual(len(self.pull()), 1, "not leased to the dead pull")

    def test_long_poll_wakes_on_post(self) -> None:
        self.publish()
        threading.Timer(0.3, lambda: self.tool("kitchen_session_start", workspace="ws_1", prompt="hi")).start()
        t = time.time()
        msgs = self.pull(wait=10)
        self.assertEqual(len(msgs), 1)
        self.assertLess(time.time() - t, 5)

    def test_duplicate_node_id_is_409_per_node(self) -> None:
        self.publish()
        sid = self.tool("kitchen_session_start", workspace="ws_1", prompt="hi")["session"]
        env = {"id": "msg_c1", "from": f"session/{sid}", "to": "agent/teammates", "kind": "started", "body": {}}
        self.assertEqual(self.node_post(env)[0], 200)
        self.assertEqual(self.node_post(env)[0], 409)
        self.assertEqual(len(self.store.mailboxes["agent/teammates"]), 1)

    def test_node_from_must_be_its_own(self) -> None:
        self.publish()
        sid = self.tool("kitchen_session_start", workspace="ws_1", prompt="hi")["session"]
        bad = {"id": "msg_x", "from": f"session/{sid}", "to": "agent/teammates", "kind": "turn", "body": {}}
        self.assertEqual(self.node_post(bad, token="node-b")[0], 403, "another node's session")
        self.assertEqual(self.node_post({**bad, "id": "msg_y", "from": "kitchen/box"}, token="node-t")[0], 403)
        self.assertEqual(self.node_post({**bad, "id": "msg_z", "from": "kitchen/mac/ws_1"})[0], 200)
        self.assertEqual(self.node_post({**bad, "id": "msg_w", "to": "session/" + sid})[0], 403, "nodes post to agents only")

    def test_node_reply_keeps_its_thread(self) -> None:
        self.publish()
        r = self.tool("kitchen_session_start", workspace="ws_1", prompt="hi")
        env = {"id": "msg_c2", "from": f"session/{r['session']}", "to": "agent/teammates", "thread": r["thread"],
               "kind": "started", "body": {"tab": "t9"}}
        self.assertEqual(self.node_post(env)[0], 200)
        got = self.tool("kitchen_inbox")["messages"][0]
        self.assertEqual((got["thread"], got["from"], got["id"]), (r["thread"], f"session/{r['session']}", "msg_c2"))

    def test_auth(self) -> None:
        status, _, headers = self.http("POST", "/v1/nodes/mac/pull", {"wait_s": 0}, token="agent-t")
        self.assertEqual(status, 401)
        self.assertEqual(headers.get("WWW-Authenticate"), "Bearer")
        self.assertEqual(self.http("POST", "/v1/nodes/mac/pull", {"wait_s": 0}, token="node-b")[0], 401, "other node")
        self.assertEqual(self.http("POST", "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "ping"}, token="node-t")[0], 401)
        self.assertEqual(self.http("POST", "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "ping"}, token="")[0], 401)


class Mcp(BrokerCase):
    def test_initialize_negotiates(self) -> None:
        r = self.mcp("initialize", {"protocolVersion": "2025-03-26"})["result"]
        self.assertEqual(r["protocolVersion"], "2025-03-26")
        self.assertEqual(r["serverInfo"]["name"], "kitchen-stub")
        r = self.mcp("initialize", {"protocolVersion": "1999-01-01"})["result"]
        self.assertEqual(r["protocolVersion"], stub_broker.PROTOCOL_VERSIONS[0])

    def test_notification_is_202_and_get_is_405(self) -> None:
        status, body, _ = self.http("POST", "/mcp", {"jsonrpc": "2.0", "method": "notifications/initialized"}, token="agent-t")
        self.assertEqual((status, body), (202, None))
        status, _, headers = self.http("GET", "/mcp", token="agent-t")
        self.assertEqual((status, headers.get("Allow")), (405, "POST"))
        self.assertEqual(self.http("DELETE", "/mcp", token="agent-t")[0], 405)
        self.assertEqual(self.http("GET", "/.well-known/oauth-protected-resource", token="")[0], 404)

    def test_batch(self) -> None:
        status, body, _ = self.http("POST", "/mcp", [{"jsonrpc": "2.0", "id": 1, "method": "ping"},
                                                     {"jsonrpc": "2.0", "method": "notifications/initialized"}], token="agent-t")
        self.assertEqual(status, 200)
        self.assertEqual([r["id"] for r in body], [1])

    def test_tools_list(self) -> None:
        tools = self.mcp("tools/list")["result"]["tools"]
        self.assertEqual(len(tools), 8)
        self.assertEqual({t["name"] for t in tools}, {"kitchen_" + n for n in stub_broker.Tools.NAMES})
        self.assertTrue(all("outputSchema" not in t for t in tools))

    def test_unknown_tool_and_bad_arguments(self) -> None:
        body = self.mcp("tools/call", {"name": "kitchen___init__", "arguments": {}})
        self.assertEqual(body["error"]["code"], -32602)
        self.assertIn("bad arguments", self.tool_error("kitchen_session_start", nope=1))
        self.assertIn("unknown session", self.tool_error("kitchen_session_ask", session="s_nope", question="?"))

    def test_guide_version_everywhere(self) -> None:
        fallback = self.tool("kitchen_guide")
        self.assertEqual(fallback["guide_version"], stub_broker.skill_guide()["version"], "the bundled skill before any node")
        self.publish()
        self.assertEqual(self.tool("kitchen_guide")["text"], "# guide")
        for name in ("kitchen_directory", "kitchen_inbox"):
            self.assertEqual(self.tool(name)["guide_version"], "abc123def456")

    def test_directory_online_and_access(self) -> None:
        self.publish()
        d = self.tool("kitchen_directory")["nodes"]
        self.assertEqual([(n["node"], n["online"]) for n in d], [("mac", True)])
        self.store.last_seen["mac"] = time.time() - 3600
        self.assertFalse(self.tool("kitchen_directory")["nodes"][0]["online"])
        owned = {**DIRECTORY, "workspaces": [{**DIRECTORY["workspaces"][0], "sessions": [
            {"session": "s_a", "tab": "x", "origin": "agent/teammates", "access": "owner"}]}]}
        self.publish(directory=owned)
        mine = self.tool("kitchen_directory")["nodes"][0]["workspaces"][0]["sessions"][0]["access"]
        theirs = self.tool("kitchen_directory", token="agent-o")["nodes"][0]["workspaces"][0]["sessions"][0]["access"]
        self.assertEqual((mine, theirs), ("owner", "read"))

    def test_start_resolves_workspaces(self) -> None:
        self.assertIn("unknown workspace", self.tool_error("kitchen_session_start", workspace="kitchen", prompt="x"),
                      "no directory yet")
        self.publish()
        self.tool("kitchen_session_start", workspace="kitchen", prompt="x")
        self.tool("kitchen_session_start", workspace="kitchen@local", prompt="x")
        self.publish("node-b", "box", {**DIRECTORY, "node": "box"})
        self.assertIn("ambiguous", self.tool_error("kitchen_session_start", workspace="kitchen", prompt="x"))
        self.assertIn("don't go together", self.tool_error("kitchen_session_start", workspace="ws_2", prompt="x",
                                                           branch="b", main_checkout=True))

    def test_idempotent_start_returns_the_same_session(self) -> None:
        self.publish()
        a = self.tool("kitchen_session_start", workspace="ws_1", prompt="x", idempotency_key="k1")
        b = self.tool("kitchen_session_start", workspace="ws_1", prompt="x", idempotency_key="k1")
        self.assertEqual((a["session"], a["thread"]), (b["session"], b["thread"]))
        self.assertEqual(len(self.pull()), 1)

    def test_send_access(self) -> None:
        self.publish()
        sid = self.tool("kitchen_session_start", workspace="ws_1", prompt="x")["session"]
        self.tool("kitchen_session_send", session=f"session/{sid}", text="more")
        self.assertIn("read-only", self.tool_error("kitchen_session_send", session="t_tab1", text="hi"))
        self.tool("kitchen_session_send", session="t_tab2", text="hi")
        self.tool("kitchen_session_ask", session="t_tab1", question="what are you doing?")
        self.tool("kitchen_session_read", session="t_tab1")
        body = self.mcp("tools/call", {"name": "kitchen_session_send", "arguments": {"session": sid, "text": "x"}},
                        token="agent-o")["result"]
        self.assertTrue(body["isError"], "another agent may not send to it")
        kinds = [m["kind"] for m in self.pull()]
        self.assertEqual(kinds, ["start", "send", "send", "ask", "read"])

    def test_inbox_cursor_and_session_filter(self) -> None:
        self.publish()
        a = self.tool("kitchen_session_start", workspace="ws_1", prompt="x")["session"]
        b = self.tool("kitchen_session_start", workspace="ws_1", prompt="y")["session"]
        for i, sid in enumerate([a, b, a]):
            self.node_post({"id": f"msg_{i}", "from": f"session/{sid}", "to": "agent/teammates", "kind": "state",
                            "body": {"state": "idle"}})
        only_b = self.tool("kitchen_inbox", session=b)
        self.assertEqual([m["id"] for m in only_b["messages"]], ["msg_1"])
        rest = self.tool("kitchen_inbox", after_seq=0)
        self.assertEqual([m["id"] for m in rest["messages"]], ["msg_0", "msg_1", "msg_2"])
        self.assertEqual(rest["next_seq"], rest["messages"][-1]["seq"])
        empty = self.tool("kitchen_inbox", after_seq=rest["next_seq"])
        self.assertEqual((empty["messages"], empty["next_seq"]), ([], rest["next_seq"]))

    def test_inbox_waits(self) -> None:
        self.publish()
        sid = self.tool("kitchen_session_start", workspace="ws_1", prompt="x")["session"]
        threading.Timer(0.3, lambda: self.node_post({"id": "msg_late", "from": f"session/{sid}", "to": "agent/teammates",
                                                     "kind": "turn", "body": {"text": "pong", "prs": []}})).start()
        got = self.tool("kitchen_inbox", wait_s=10)["messages"]
        self.assertEqual([m["id"] for m in got], ["msg_late"])

    def test_send_to_a_just_started_session(self) -> None:
        self.publish()
        sid = self.tool("kitchen_session_start", workspace="ws_1", prompt="x")["session"]
        self.tool("kitchen_session_cancel", session=sid)  # not yet in any directory


if __name__ == "__main__":
    unittest.main()
