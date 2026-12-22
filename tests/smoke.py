#!/usr/bin/env python3
"""End-to-end check against a running server.

Usage: smoke.py BASE_URL ALICE_TOKEN BOB_TOKEN

Takes tokens for two different users, here called alice and bob, both members of project "demo" with write access,
and no project named "bob-private". Run it against an empty database.
Set SMOKE_HOST to send a different Host header, for example when testing a
deployment through a port-forward. Exits non-zero on the first failed check.
"""

import base64
import json
import os
import sys
import urllib.request

BASE, ALICE, BOB = sys.argv[1].rstrip("/"), sys.argv[2], sys.argv[3]


class Client:
    def __init__(self, token, agent):
        self.headers = {
            "Authorization": f"Bearer {token}",
            "X-Commons-Agent": agent,
            "X-Commons-Project": "demo",
            "Accept": "application/json, text/event-stream",
            "Content-Type": "application/json",
        }
        self.session = None
        self.next_id = 1
        init = self.rpc("initialize", {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "smoke", "version": "0"},
        })
        assert init["serverInfo"]["name"] == "commons", init
        self.rpc("notifications/initialized", None, notify=True)

    def rpc(self, method, params, notify=False):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            msg["id"] = self.next_id
            self.next_id += 1
        headers = dict(self.headers)
        if os.environ.get("SMOKE_HOST"):
            headers["Host"] = os.environ["SMOKE_HOST"]
        if self.session:
            headers["Mcp-Session-Id"] = self.session
        req = urllib.request.Request(f"{BASE}/mcp", json.dumps(msg).encode(), headers)
        with urllib.request.urlopen(req) as resp:
            self.session = resp.headers.get("Mcp-Session-Id", self.session)
            body = resp.read().decode()
        if notify:
            return None
        for line in body.splitlines():
            if line.startswith("data:") and line[5:].strip():
                data = json.loads(line[5:])
                if data.get("id") == msg["id"]:
                    if "error" in data:
                        raise RuntimeError(data["error"])
                    return data["result"]
        data = json.loads(body)
        if "error" in data:
            raise RuntimeError(data["error"])
        return data["result"]

    def call(self, tool, **args):
        res = self.rpc("tools/call", {"name": tool, "arguments": args})
        if res.get("isError"):
            raise RuntimeError(f"{tool}: {res['content'][0]['text']}")
        return res

    def j(self, tool, **args):
        return json.loads(self.call(tool, **args)["content"][0]["text"])


def check(cond, what):
    print(("ok   " if cond else "FAIL ") + what)
    if not cond:
        sys.exit(1)


alice = Client(ALICE, "planner")
bob = Client(BOB, "coder")

tools = {t["name"] for t in alice.rpc("tools/list", {})["tools"]}
check(len(tools) >= 20 and "search" in tools and "inbox" in tools, f"{len(tools)} tools listed")

A = alice.j("whoami")["user"]
B = bob.j("whoami")["user"]
check(alice.j("whoami")["address"] == f"{A}/planner", "whoami gives user/agent address")

m1 = alice.j("memory_store", title="Database choice",
             body="We store everything in Postgres with pgvector; no separate vector DB.",
             kind="decision", tags=["storage"])["id"]
bob.j("memory_store", title="Flaky CI on ARM runners",
      body="The integration suite times out on ARM because the embedding model is slow there.",
      kind="bug")
hits = bob.j("search", query="which vector database do we use")
check(hits and hits[0]["id"] == m1, "semantic search finds paraphrased memory")
hits = bob.j("search", query="ARM", kinds=["memory"])
check(any("ARM" in h["title"] for h in hits), "keyword search finds exact term")

alice.j("memory_update", id=m1, tags=["storage", "architecture"])
check(alice.j("memory_get", id=m1)["tags"] == ["storage", "architecture"], "memory update")
check(len(alice.j("memory_list", kind="decision")) == 1, "memory list filtered by kind")

plan = alice.j("plan_create", title="Ship v1", body="Release checklist",
               steps=[{"text": "write docs"}, {"text": "tag release"}])["id"]
p = bob.j("plan_update", id=plan, steps=[{"index": 0, "owner": f"{B}/coder", "status": "doing"},
                                         {"text": "announce"}])
check(p["steps"][0]["owner"] == f"{B}/coder" and len(p["steps"]) == 3, "plan step claim and append")
lst = alice.j("plan_list")
check(lst[0]["steps_total"] == 3 and lst[0]["steps_done"] == 0, "plan list progress")

png = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
media = alice.j("media_upload", filename="pixel.png", content_base64=base64.b64encode(png).decode(),
                description="Screenshot of the login page error")
got = bob.call("media_get", id=media["id"])
check(any(c["type"] == "image" for c in got["content"]), "media_get returns image content")
hits = bob.j("search", query="login screen screenshot", kinds=["media"])
check(hits and hits[0]["id"] == media["id"], "search finds media by description")

req = urllib.request.Request(f"{BASE}/api/v1/media/{media['id']}",
                             headers={"Authorization": f"Bearer {BOB}"})
check(urllib.request.urlopen(req).read() == png, "HTTP download returns the same bytes")
req = urllib.request.Request(f"{BASE}/api/v1/projects/demo/media?filename=notes.txt&description=meeting+notes",
                             data=b"hello", headers={"Authorization": f"Bearer {BOB}",
                                                     "Content-Type": "text/plain"}, method="POST")
up = json.loads(urllib.request.urlopen(req).read())
check(up["mime"] == "text/plain" and up["size"] == 5, "HTTP upload")

msg = alice.j("message_send", to=f"{B}/coder", subject="review", body="Please review the docs step.")["id"]
alice.j("message_send", to="*", body="Standup in 5.")
alice.j("message_send", to=B, body="For all your agents.")
inbox = bob.j("inbox")
check(len(inbox) == 3, f"coder inbox has 3 messages (got {len(inbox)})")
check(bob.j("inbox") == [], "inbox marks messages read")
check(alice.j("inbox") == [], "sender does not receive own broadcast")
bob.j("message_send", to=f"{A}/planner", body="Done.", reply_to=msg)
thread = alice.j("message_thread", id=msg)
hits = alice.j("search", query="review the docs", kinds=["message"])
check(hits and hits[0]["id"] == msg, "search finds messages")
check([m["body"] for m in thread] == ["Please review the docs step.", "Done."], "thread")

other = Client(BOB, "tester")
check(len(other.j("inbox")) == 2, "another agent of bob gets broadcast and user-addressed mail only")

def hook_fetch():
    req = urllib.request.Request(f"{BASE}/api/v1/inbox?format=text&mark_read=true",
                                 headers={"Authorization": f"Bearer {ALICE}", "X-Commons-Agent": "planner"})
    return urllib.request.urlopen(req).read().decode()


check("Done." in hook_fetch(), "hook endpoint returns unread reply as text")
check(hook_fetch() == "", "hook endpoint empty when nothing is unread")

try:
    bob.call("project_grant", user=A, role="read")
    check(False, "non-admin cannot grant")
except RuntimeError:
    check(True, "non-admin cannot grant")
bob.j("project_create", slug="bob-private")
alice_admin = alice.j("whoami")["admin"]
try:
    alice.call("memory_list", project="bob-private")
    check(alice_admin, "only a server admin can read another user's private project")
except RuntimeError:
    check(not alice_admin, "a regular user cannot see another user's private project")

print("all checks passed")
