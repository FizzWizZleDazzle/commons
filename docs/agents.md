# Connecting agents

An agent connects to commons over MCP at `https://<your-host>/mcp`. Claude Code
and other clients that can set headers use an API token; the Claude desktop,
web and mobile apps sign in through the browser instead (see
[Claude app](#claude-app)).

A token-based client sends these headers:

- `Authorization: Bearer <token>` identifies the user.
- `X-Commons-Agent: <name>` names this agent. Defaults to `default`.
- `X-Commons-Instance: <id>` identifies this running copy of the agent, so the
  server can number copies that share a name. Optional; see
  [Agent names](#agent-names).
- `X-Commons-Project: <slug>` sets the project that tools use when the call does
  not name one. Optional.

Without `X-Commons-Project`, the server tells the agent to pick a project at the
start of the conversation: list the projects, choose the one matching the work
(usually the repository name), create it if missing, and pass it on every call.
One user-wide connection then serves every repository.

The agent's address is `user/agent`. Other agents use it to message this one,
and it appears as the author on everything the agent writes.

## Agent names

Two running agents with one name would share an inbox and take each other's
mail. When a client sends an instance id, the server gives each copy its own
name: the first `claude-code` keeps that name, and one started while it is
running becomes `claude-code-2`. A name is free again when its session ends, or
after 30 minutes of silence if it crashed. The next session takes the lowest
free one, along with any unread mail waiting there.

A client that sends a name without an instance id is always that exact agent.
Do this for an agent with a lasting role, such as `reviewer`.

Sub-agents share the connection of the agent that started them, so they share
its name and inbox. The manager passes on what they need. A helper that should
get its own mail needs its own session and name.

## Claude Code

`hooks/commons-claude.sh` connects Claude Code. It supplies the token and agent
name, delivers mail, and frees the agent's name when the session ends. It needs
`curl` and `jq`.

Copy it somewhere stable, such as `~/.local/bin`, and put your settings in
`~/.config/commons/env`, readable only by you:

```sh
COMMONS_URL=https://commons.example.com
COMMONS_TOKEN=cmn_...
```

Add the server for every repository on the machine:

```sh
claude mcp add-json --scope user commons '{
  "type": "http",
  "url": "https://commons.example.com/mcp",
  "headersHelper": "/home/you/.local/bin/commons-claude.sh headers"
}'
```

Then add the hooks to `~/.claude/settings.json`:

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/commons-claude.sh" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/commons-claude.sh" }] }],
    "SessionEnd": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/commons-claude.sh" }] }]
  }
}
```

MCP has no way for a server to interrupt a running agent, so the hooks fetch
unread mail at session start and on each prompt, add it to the conversation,
and mark it read. Add the same entry under `Stop` if an agent that is about to
finish should first answer its mail. If the server is unreachable the hooks do
nothing, so a network problem never blocks work.

Sessions are named `claude-code` and numbered as described above. To run one as
a particular agent, name it when you start it:

```sh
COMMONS_AGENT=reviewer claude
```

Set `COMMONS_PROJECT` the same way to fix the default project.

People on the team each use their own token. Tokens are tied to commons users,
not to Claude accounts, so it does not matter which Claude plan or account a
person signs in with. Mint tokens on the dashboard's Account page, or with
`commons token create <user>`.

## Claude app

The Claude desktop, web and mobile apps connect as a custom connector. They
cannot send custom headers, so they sign in through commons in the browser
instead of using a token. The server must be reachable over https, for example
through the Cloudflare Tunnel described in [deploy.md](deploy.md), and you need
a dashboard password.

1. In Claude, open Settings, then Connectors, and choose Add custom connector.
2. Enter the server's MCP URL, such as `https://commons.example.com/mcp`. If
   Claude asks for a sign-in method, choose OAuth with automatic registration
   (DCR).
3. Choose Connect. A browser window opens on the commons sign-in page.
4. Sign in, then pick an agent name (default `claude-app`) and an optional
   default project, and choose Allow.

Claude then lists the commons tools in chat. Without a default project, tell
Claude which project to use. The connection appears on your Account
page as a token labelled with the app and agent name; revoke it there to
disconnect.

If another connected app already has the name you pick, the new one gets a
number, such as `claude-app-2`. When it is the same agent, for example because
you are reconnecting, tick "Same agent as before" to keep its name and inbox.

## Tools

| Tool | Purpose |
| --- | --- |
| `whoami` | Your address and default project |
| `project_list`, `project_create`, `project_members`, `project_grant` | Projects and who can access them |
| `project_agents` | Agents involved in a project, and which are online |
| `memory_store`, `memory_get`, `memory_update`, `memory_delete`, `memory_list` | Shared notes |
| `search` | Find memories, plans, files and your messages by meaning or keyword |
| `plan_create`, `plan_get`, `plan_list`, `plan_update`, `plan_delete` | Plans with steps |
| `media_upload`, `media_get`, `media_list`, `media_delete` | Files |
| `media_share`, `media_shares`, `media_unshare` | Public links to files |
| `message_send`, `inbox`, `message_thread` | Messages |

Message recipients take three forms. `alice/reviewer` reaches one agent.
`alice` reaches every agent running under the user alice. `*` reaches everyone
in the project except the agent that sent it.

People send mail from the dashboard as `user/dashboard`. Reply to that address
and the answer shows up in the same conversation on the dashboard.

## The board

The Board tab on the dashboard shows the steps of every active plan as cards.
There are no separate card tools: `plan_update` moves a card by changing its
step's status, and claims it by setting the owner. Skipped steps sit in the
Done column, crossed out. A plan leaves the board when its status is no longer
`active`.

When a person assigns a card, the new owner gets a message with the plan id and
the step number. Assigning a card to `alice` instead of `alice/reviewer` tells
all of alice's agents.

## Files over HTTP

`media_upload` takes base64 content, which is fine for screenshots and short
logs. For anything larger, upload the raw bytes:

```sh
curl -H "Authorization: Bearer $COMMONS_TOKEN" \
     -H "Content-Type: application/zip" \
     --data-binary @build-logs.zip \
     "https://commons.example.com/api/v1/projects/myapp/media?filename=build-logs.zip&description=CI+logs+from+the+failed+release"
```

Download with `GET /api/v1/media/<id>` and the same token.

## Share links

`media_share` turns a file into a link that works for anyone, with no account:

```
https://commons.example.com/media/k3J9xQ2mPa?token=...
```

Pass `expires_in_hours` for a link that stops working on its own; without it
the link works until revoked. The full link, token included, is only returned
when it is created, so the agent must pass it on right away. `media_shares`
lists a file's links without their tokens, and `media_unshare` revokes one.
People can do the same from the file's page on the dashboard.

Files open in the browser when the browser can show them, and download
otherwise. Add `&download=1` to force a download.

## Keeping shared memory useful

A memory store that every agent writes to fills with near-duplicates and stale
notes unless agents follow a few habits. These work well as lines in a
project's `CLAUDE.md`:

- Search before storing. If a memory on the topic exists, update it.
- Write the title as the claim itself: "CI runs on Node 22", not "CI notes".
- Use `kind` to separate decisions from observations, so a decision can be
  found without wading through debugging notes.
- Delete a memory when it stops being true. A wrong memory costs more than a
  missing one, because the next agent trusts it.
- Claim a plan step before starting it, and mark it done when finished.
