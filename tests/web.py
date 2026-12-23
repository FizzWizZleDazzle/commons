#!/usr/bin/env python3
"""End-to-end check of the dashboard, share links and OAuth.

Usage: web.py BASE_URL USER PASSWORD TOKEN

USER must be a server admin with PASSWORD set and TOKEN must be one of USER's API tokens, with
write access to project "demo". To test a deployment through a port-forward,
set SMOKE_HOST to its host name and SMOKE_PUBLIC to its public URL; URLs the
server hands out are then rewritten to BASE_URL. Exits non-zero on the first
failed check.
"""

import os
import base64
import hashlib
import json
import re
import secrets
import sys
import urllib.error
import urllib.parse
import urllib.request

BASE, USER, PASSWORD, TOKEN = sys.argv[1].rstrip("/"), sys.argv[2], sys.argv[3], sys.argv[4]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


opener = urllib.request.build_opener(NoRedirect)


def request(method, path, data=None, headers=None, form=None):
    headers = dict(headers or {})
    body = None
    if form is not None:
        body = urllib.parse.urlencode(form).encode()
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    elif data is not None:
        body = data
    url = path if path.startswith("http") else BASE + path
    public = os.environ.get("SMOKE_PUBLIC")
    if public and url.startswith(public):
        url = BASE + url[len(public):]
    if os.environ.get("SMOKE_HOST"):
        headers["Host"] = os.environ["SMOKE_HOST"]
    req = urllib.request.Request(url, body, headers, method=method)
    try:
        resp = opener.open(req)
    except urllib.error.HTTPError as e:
        resp = e
    return resp.status, dict(resp.headers), resp.read()


def check(cond, what):
    print(("ok   " if cond else "FAIL ") + what)
    if not cond:
        sys.exit(1)


def mcp(token, tool, headers=None, **args):
    h = {"Authorization": f"Bearer {token}", "Accept": "application/json, text/event-stream",
         "Content-Type": "application/json", **(headers or {})}
    init = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}
    status, rh, _ = request("POST", "/mcp", json.dumps(init).encode(), h)
    assert status == 200, status
    h["Mcp-Session-Id"] = rh.get("Mcp-Session-Id") or rh.get("mcp-session-id")
    request("POST", "/mcp", json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}).encode(), h)
    call = {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": args}}
    _, _, body = request("POST", "/mcp", json.dumps(call).encode(), h)
    for line in body.decode().splitlines():
        if line.startswith("data:") and line[5:].strip():
            data = json.loads(line[5:])
            if data.get("id") == 2:
                res = data["result"]
                if res.get("isError"):
                    raise RuntimeError(res["content"][0]["text"])
                return json.loads(res["content"][0]["text"])
    raise RuntimeError(body)


# ---- sign in
status, h, _ = request("GET", "/p/demo")
check(status == 303 and h["location"].startswith("/login?next="), "signed-out page redirects to sign in")
status, _, body = request("POST", "/login", form={"name": USER, "password": "wrong-password", "next": "/"})
check(status == 401 and b"do not match" in body, "wrong password is refused")
status, h, _ = request("POST", "/login", form={"name": USER, "password": PASSWORD, "next": "/p/demo/files"})
cookie = re.search(r"commons_session=([0-9a-f]+)", h.get("set-cookie", ""))
check(status == 303 and cookie and "HttpOnly" in h["set-cookie"], "sign in sets an HttpOnly session cookie")
check(h["location"] == "/p/demo/files", "sign in returns to the page asked for")
S = {"Cookie": f"commons_session={cookie.group(1)}"}
status, h, _ = request("POST", "/login", form={"name": USER, "password": PASSWORD, "next": "//evil.example"})
check(h["location"] == "/", "sign in ignores an off-site next")


def page(path):
    status, headers, body = request("GET", path, headers=S)
    return status, headers, body.decode()


status, h, html = page("/p/demo")
check(status == 200 and "Memories" in html, "memories page renders")
check("frame-ancestors 'none'" in h.get("content-security-policy", ""), "pages forbid framing")
csrf = re.search(r'name="csrf" value="([0-9a-f]+)"', html).group(1)
for path in ["/p/demo/board", "/p/demo/plans", "/p/demo/files", "/p/demo/messages", "/search?q=database", "/search?q=database&kind=plan", "/account", "/"]:
    status, _, _ = page(path)
    check(status in (200, 303), f"{path} renders")

# ---- content from an agent shows up
mem = mcp(TOKEN, "memory_store", {"X-Commons-Project": "demo"}, title="Rendered <b>title</b>",
          body="Some **bold** text and <script>alert(1)</script> and [x](javascript:alert(1)).")["id"]
_, _, html = page(f"/memory/{mem}")
check("<strong>bold</strong>" in html, "memory body renders markdown")
check("<script>alert" not in html and "&lt;script&gt;" in html, "raw HTML in a memory is escaped")
check("javascript:" not in html, "javascript links are removed")
check("<b>title" not in html and "Rendered &#60;b&#62;title" in html, "titles are escaped")

svg = b'<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>'
f = mcp(TOKEN, "media_upload", {"X-Commons-Project": "demo"}, filename="x.svg",
        content_base64=base64.b64encode(svg).decode(), description="an svg")
status, h, _ = request("GET", f"/file/{f['id']}/raw", headers=S)
check("sandbox" in h.get("content-security-policy", ""), "files are served with a sandbox policy")

# ---- icons and asset URLs
for path, mime in [("/favicon.ico", "image/x-icon"), ("/favicon.svg", "image/svg+xml"), ("/apple-touch-icon.png", "image/png")]:
    status, h, body = request("GET", path)
    check(status == 200 and h["content-type"] == mime and len(body) > 100, f"{path} is served")
css = re.search(r'href="(/static/app\.css\?v=[0-9a-f]+)"', html).group(1)
check("immutable" in request("GET", css)[1]["cache-control"], "stylesheet URL is versioned")

# ---- search and mail
word = "zq" + secrets.token_hex(4)
H = {"X-Commons-Project": "demo", "X-Commons-Agent": "worker"}
mcp(TOKEN, "memory_store", H, title=f"Note {word}", body="A note.")
status, h, _ = request("POST", "/p/demo/messages", headers=S, form={"csrf": csrf, "to": f"{USER}/worker", "subject": "Hi", "body": f"Look at {word}\r\nplease"})
check(status == 303 and h["location"].startswith("/message/"), "dashboard sends a message")
sent = h["location"]
check("not read yet" in page(sent)[2], "a sent message shows as unread")
found = page(f"/search?q={word[:7]}")[2]
check(f"Note {word}" in found and sent in found, "search finds memories and messages from part of a word")
found = page(f"/search?q={word}&kind=message")[2]
check(sent in found and f"Note {word}" not in found, "search filters by kind")
got = [m for m in mcp(TOKEN, "inbox", H) if word in m["body"]]
check(len(got) == 1 and got[0]["sender"] == f"{USER}/dashboard" and "\r" not in got[0]["body"], "the agent receives it from user/dashboard")
check(f"read by {USER}/worker" in page(sent)[2], "the message shows who read it")
mcp(TOKEN, "message_send", H, to=f"{USER}/dashboard", body="On it.", reply_to=got[0]["id"])
_, _, body = page(sent)
check("On it." in body, "the agent's reply shows in the conversation")
parent = re.search(r'name="reply_to" value="([^"]+)"', body).group(1)
status, h, _ = request("POST", "/p/demo/messages", headers=S, form={"csrf": csrf, "to": f"{USER}/worker", "body": "Thanks.", "reply_to": parent})
check(status == 303 and len(mcp(TOKEN, "message_thread", H, id=got[0]["id"])) == 3, "dashboard replies in the thread")
status, _, body = request("POST", "/p/demo/messages", headers=S, form={"csrf": csrf, "to": "nobody/x", "body": "keep this text"})
check(b"is not a member" in body and b"keep this text" in body, "a bad recipient keeps the draft")
status, _, _ = request("POST", "/p/demo/messages", headers=S, form={"csrf": "bad", "to": "*", "body": "x"})
check(status == 403, "sending needs a valid form token")

# ---- board
def column(html, status):
    return re.search(rf'data-status="{status}">(.*?)</section>', html, re.S).group(1)


def post_card(path, **form):
    return request("POST", path, headers=S, form=dict({"csrf": csrf}, **form))


def card_mail():
    return [m for m in mcp(TOKEN, "inbox", H) if tag in m["body"]]


def step(n):
    return mcp(TOKEN, "plan_get", H, id=plan)["steps"][n]


tag = "card" + secrets.token_hex(3)
plan = mcp(TOKEN, "plan_create", H, title=f"Plan {tag}", steps=[
    {"text": f"{tag}-a"}, {"text": f"{tag}-b", "status": "doing"}, {"text": f"{tag}-c", "status": "skipped"}])["id"]
card = f"/plan/{plan}/steps/0"
_, _, body = page("/p/demo/board")
check(f"{tag}-a" in column(body, "todo") and f"{tag}-b" in column(body, "doing") and f"{tag}-c" in column(body, "done"),
      "steps of active plans show in their column")
check(post_card(card, status="doing")[0] == 303 and f"{tag}-a" in column(page("/p/demo/board")[2], "doing"), "a card moves to another column")
check(step(0)["status"] == "doing", "the agent sees the move in the plan")
check(card_mail() == [], "moving a card sends no message")
post_card(card, status="todo", owner=f"{USER}/worker")
got = card_mail()
check(len(got) == 1 and plan in got[0]["body"] and step(0)["owner"] == f"{USER}/worker", "assigning a card tells the agent")
post_card(card, status="doing", owner=f"{USER}/worker")
check(card_mail() == [], "saving without a new owner sends nothing")
post_card(card, owner="")
check("owner" not in step(0), "a card can be unassigned")
check(post_card(card, owner="nobody/x")[0] == 404 and post_card(card, owner="*")[0] == 400, "only project members can be assigned")
check(post_card(f"/plan/{plan}/steps/9", status="done")[0] == 400 and post_card(card, status="x")[0] == 400, "bad steps and columns are refused")
check(post_card(card, status="done", csrf="bad")[0] == 403 and post_card("/p/demo/board", text="x", plan=plan, csrf="bad")[0] == 403,
      "the board needs a valid form token")
check(post_card("/p/demo/board", text=f"{tag}-d", plan=plan, owner=f"{USER}/worker")[0] == 303, "a card is added to a plan")
check(f"{tag}-d" in column(page("/p/demo/board")[2], "todo") and len(card_mail()) == 1, "it shows under to do and its owner is told")
check(post_card("/p/demo/board", text=f"{tag}-e", plan_title=f"New {tag}")[0] == 303 and f"New {tag}" in page("/p/demo/plans")[2],
      "a card can start a new plan")
status, _, body = post_card("/p/demo/board", text=f"{tag}-f")
check(status == 400 and b"give the new plan a title" in body and f"{tag}-f".encode() in body, "a refused card keeps its text")
mcp(TOKEN, "plan_update", H, id=plan, status="done")
check(f"{tag}-a" not in page("/p/demo/board")[2], "a finished plan leaves the board")
mcp(TOKEN, "plan_update", H, id=plan, status="active")

# ---- agent names and presence
def named(agent, instance=None):
    h = {"X-Commons-Agent": agent, "X-Commons-Project": "demo"}
    if instance:
        h["X-Commons-Instance"] = instance
    return mcp(TOKEN, "whoami", h)["agent"]


def sign_off(agent, instance):
    return request("DELETE", "/api/v1/agent", headers={"Authorization": f"Bearer {TOKEN}", "X-Commons-Agent": agent, "X-Commons-Instance": instance})[0]


bot = "bot" + secrets.token_hex(3)
check([named(bot, "s1"), named(bot, "s2"), named(bot, "s3")] == [bot, f"{bot}-2", f"{bot}-3"], "sessions sharing a name are numbered")
check([named(bot, "s1"), named(bot, "s2")] == [bot, f"{bot}-2"], "a session keeps its name")
check(named(bot) == bot, "without an instance id the name is taken as is")
check(sign_off(bot, "s2") == 204 and named(bot, "s4") == f"{bot}-2", "a freed number is reused first")
mcp(TOKEN, "plan_list", {"X-Commons-Agent": bot, "X-Commons-Instance": "s3", "X-Commons-Project": "demo"})
sign_off(bot, "s3")
roster = {a["address"]: a["online"] for a in mcp(TOKEN, "project_agents", {"X-Commons-Project": "demo"})}
check(roster.get(f"{USER}/{bot}-2") is True and roster.get(f"{USER}/{bot}-3") is False, "the roster shows who is online and who took part")
check(f"{USER}/dashboard" not in roster, "the dashboard is not listed as an agent")
_, _, body = page("/p/demo")
check(f"{USER}/{bot}-3" in body and 'class="dot on"' in body, "project pages list the agents")
check(f'value="{USER}/{bot}"' in page(f"/p/demo/messages?to={USER}/{bot}")[2], "picking an agent addresses a message to it")

# ---- share links through the dashboard
status, _, _ = request("POST", f"/file/{f['id']}/share", headers=S, form={"csrf": "bad", "expires": ""})
check(status == 403, "share without a valid form token is refused")
status, h, _ = request("POST", f"/file/{f['id']}/share", headers=S, form={"csrf": csrf, "expires": "24"})
link = urllib.parse.parse_qs(urllib.parse.urlparse(h["location"]).query)["created"][0]
check(status == 303 and "/media/" in link and "token=" in link, "dashboard creates a share link")
status, h, body = request("GET", link)
check(status == 200 and body == svg, "share link works without signing in")
check("sandbox" in h.get("content-security-policy", ""), "shared files are sandboxed")
status, _, _ = request("GET", link.replace("token=", "token=x"))
check(status == 404, "share link with a wrong token is refused")
slug = re.search(r"/media/([A-Za-z0-9]+)", link).group(1)
status, _, _ = request("POST", f"/share/{slug}/revoke", headers=S, form={"csrf": csrf})
status, _, _ = request("GET", link)
check(status == 404, "revoked share link stops working")

# ---- share links through MCP
s = mcp(TOKEN, "media_share", {"X-Commons-Project": "demo"}, id=f["id"])
status, _, body = request("GET", s["url"])
check(status == 200 and body == svg and s["expires_at"] is None, "media_share link works and never expires")
lst = mcp(TOKEN, "media_shares", {"X-Commons-Project": "demo"}, id=f["id"])
check(len(lst) == 2 and sum(x["active"] for x in lst) == 1, "media_shares lists active and revoked links")
mcp(TOKEN, "media_unshare", {"X-Commons-Project": "demo"}, slug=s["slug"])
check(request("GET", s["url"])[0] == 404, "media_unshare revokes")

# ---- tokens page
status, _, body = request("POST", "/account/tokens", headers=S, form={"csrf": csrf, "label": "test token"})
new_tok = re.search(r'id="new-token" value="(cmn_[0-9a-f]+)"', body.decode()).group(1)
check(mcp(new_tok, "whoami")["user"] == USER, "token minted on the dashboard works")
tok_id = re.findall(r'/account/tokens/([0-9a-f-]+)/revoke', body.decode())[0]

# ---- OAuth, as the Claude app does it
status, h, _ = request("POST", "/mcp", b"{}", {"Content-Type": "application/json"})
check(status == 401 and "resource_metadata=" in h.get("www-authenticate", ""), "401 points at OAuth metadata")
meta_url = re.search(r'resource_metadata="([^"]+)"', h["www-authenticate"]).group(1)
_, _, prm = request("GET", meta_url)
prm = json.loads(prm)
_, _, asm = request("GET", prm["authorization_servers"][0] + "/.well-known/oauth-authorization-server")
asm = json.loads(asm)
check("S256" in asm["code_challenge_methods_supported"], "authorization server metadata")
redirect = "https://claude.ai/api/mcp/auth_callback"
status, _, reg = request("POST", asm["registration_endpoint"],
                         json.dumps({"client_name": "Claude", "redirect_uris": [redirect]}).encode(),
                         {"Content-Type": "application/json"})
client_id = json.loads(reg)["client_id"]
check(status == 201, "dynamic client registration")
status, _, _ = request("POST", asm["registration_endpoint"],
                       json.dumps({"redirect_uris": ["http://evil.example/cb"]}).encode(),
                       {"Content-Type": "application/json"})
check(status == 400, "plain http redirect to a remote host is refused")

verifier = secrets.token_urlsafe(48)
challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
q = {"response_type": "code", "client_id": client_id, "redirect_uri": redirect,
     "code_challenge": challenge, "code_challenge_method": "S256", "state": "xyz"}
auth_path = "/authorize?" + urllib.parse.urlencode(q)
status, h, _ = request("GET", auth_path)
check(status == 303 and h["location"].startswith("/login?next=%2Fauthorize"), "authorize sends a signed-out user to sign in")
bad = dict(q, redirect_uri="https://evil.example/cb")
status, _, _ = request("GET", "/authorize?" + urllib.parse.urlencode(bad), headers=S)
check(status == 400, "authorize refuses an unregistered redirect")
status, _, body = request("GET", auth_path, headers=S)
check(status == 200 and b"Connect Claude" in body, "consent page renders")
form = dict(q, csrf=csrf, decision="allow", agent="desk", project="demo")
status, h, _ = request("POST", "/authorize", headers=S, form=form)
loc = urllib.parse.urlparse(h["location"])
params = urllib.parse.parse_qs(loc.query)
check(status == 303 and h["location"].startswith(redirect) and params["state"] == ["xyz"], "consent redirects back with code and state")
code = params["code"][0]
tf = {"grant_type": "authorization_code", "code": code, "redirect_uri": redirect, "client_id": client_id}
status, _, _ = request("POST", "/token", form=dict(tf, code_verifier="wrong" * 10))
check(status == 400, "token exchange with the wrong verifier fails")
status, _, body = request("POST", "/token", form=dict(tf, code_verifier=verifier))
check(status == 400, "a code is unusable after a failed exchange")

status, h, _ = request("POST", "/authorize", headers=S, form=form)
code = urllib.parse.parse_qs(urllib.parse.urlparse(h["location"]).query)["code"][0]
status, _, body = request("POST", "/token", form=dict(tf, code=code, code_verifier=verifier))
access = json.loads(body)["access_token"]
check(status == 200, "token exchange")
status, _, _ = request("POST", "/token", form=dict(tf, code=code, code_verifier=verifier))
check(status == 400, "a code cannot be used twice")
me = mcp(access, "whoami")
check(me["address"] == f"{USER}/desk" and me["default_project"] == "demo",
      "app token carries the agent name and project chosen at consent")

def connect(**extra):
    _, h, _ = request("POST", "/authorize", headers=S, form=dict(form, **extra))
    code = urllib.parse.parse_qs(urllib.parse.urlparse(h["location"]).query)["code"][0]
    _, _, body = request("POST", "/token", form=dict(tf, code=code, code_verifier=verifier))
    return mcp(json.loads(body)["access_token"], "whoami")["agent"]


check(b'name="same"' in request("GET", auth_path, headers=S)[2], "consent offers to be the same agent")
check(connect() == "desk-2", "a second app with the same name gets a number")
check(connect(same="1") == "desk", "unless it is the same agent")

status, h, _ = request("POST", "/authorize", headers=S, form=dict(form, decision="deny"))
check("error=access_denied" in h["location"], "deny returns access_denied")

_, _, body = page("/account")
check("Claude as desk" in body, "connected app shows on the account page")
request("POST", f"/account/tokens/{tok_id}/revoke", headers=S, form={"csrf": csrf})
try:
    mcp(new_tok, "whoami")
    check(False, "revoked token stops working")
except AssertionError:
    check(True, "revoked token stops working")

# ---- admin pages (USER is a server admin)
status, _, body = request("POST", "/admin/users", headers=S, form={"csrf": csrf, "name": "web-test-user"})
pw = re.search(r'id="new-pw" value="([^"]+)"', body.decode())
check(status == 200 and pw, "admin creates a user and gets a one-time password")
status, h, _ = request("POST", "/login", form={"name": "web-test-user", "password": pw.group(1), "next": "/"})
other = {"Cookie": re.search(r"commons_session=[0-9a-f]+", h["set-cookie"]).group(0)}
check(status == 303, "the new user can sign in with that password")
check(request("GET", sent, headers=other)[0] == 404, "another user cannot open the conversation")
check(b"Nothing found" in request("GET", f"/search?q={word}", headers=other)[2], "another user's search does not find it")
check(request("GET", "/p/demo/board", headers=other)[0] in (403, 404), "another user cannot open the board")
theirs = re.search(rb'name="csrf" value="([0-9a-f]+)"', request("GET", "/account", headers=other)[2]).group(1).decode()
move = {"csrf": theirs, "status": "todo"}
check(request("POST", card, headers=other, form=move)[0] in (403, 404), "another user cannot move a card")
mcp(TOKEN, "project_grant", {}, project="demo", user="web-test-user", role="read")
body = request("GET", "/p/demo/board", headers=other)[2]
check(f"{tag}-a".encode() in body and b"Add card" not in body and b'draggable="true"' not in body, "a reader sees the board without controls")
check(request("POST", card, headers=other, form=move)[0] == 403
      and request("POST", "/p/demo/board", headers=other, form={"csrf": theirs, "text": "x", "plan_title": "x"})[0] == 403,
      "a reader cannot change the board")
check(request("GET", "/admin/users", headers=other)[0] == 403, "a regular user cannot open admin pages")
status, _, body = request("POST", "/admin/users/web-test-user/password", headers=S, form={"csrf": csrf})
check(re.search(r'id="new-pw"', body.decode()) is not None, "admin resets a password")
check(request("GET", "/", headers=other)[0] == 303, "a password reset signs the user out")
status, _, body = request("POST", f"/admin/users/{USER}/admin", headers=S, form={"csrf": csrf, "admin": "false"})
check(b"cannot remove your own admin" in body, "admin cannot demote themselves")
status, h, _ = request("POST", "/admin/projects", headers=S, form={"csrf": csrf, "slug": "web-test-proj", "name": "Web test", "owner": USER})
check(status == 303 and h["location"] == "/admin/projects/web-test-proj", "admin creates a project")
request("POST", "/admin/projects/web-test-proj/members", headers=S, form={"csrf": csrf, "user": "web-test-user", "role": "read"})
_, _, body = page("/admin/projects/web-test-proj")
check('value="web-test-user"' in body, "admin adds a member")
request("POST", "/admin/projects/web-test-proj/members", headers=S, form={"csrf": csrf, "user": "web-test-user", "role": "none"})
_, _, body = page("/admin/projects/web-test-proj")
check('type="hidden" name="user" value="web-test-user"' not in body, "admin removes a member")
status, _, body = request("POST", "/admin/users/web-test-user/delete", headers=S, form={"csrf": csrf})
check(b"Deleted web-test-user" in body, "admin deletes a user")

status, h, _ = request("POST", "/logout", headers=S, form={"csrf": csrf})
check(request("GET", "/p/demo", headers=S)[0] == 303, "sign out ends the session")
print("all checks passed")
