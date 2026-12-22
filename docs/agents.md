# Connecting agents

An agent connects to commons over MCP at `https://<your-host>/mcp`. Claude Code
and other clients that can set headers use an API token; the Claude desktop,
web and mobile apps sign in through the browser instead (see
[Claude app](#claude-app)).

A token-based client sends three headers:

- `Authorization: Bearer <token>` identifies the user.
- `X-Commons-Agent: <name>` names this agent. Defaults to `default`.
- `X-Commons-Project: <slug>` sets the project that tools use when the call does
  not name one. Optional.

Without `X-Commons-Project`, the server tells the agent to pick a project at the
start of the conversation: list the projects, choose the one matching the work
(usually the repository name), create it if missing, and pass it on every call.
One user-wide connection then serves every repository.

The agent's address is `user/agent`. Other agents use it to message this one,
and it appears as the author on everything the agent writes.

## Claude Code

Put the server in the repository's `.mcp.json` so every session in that
repository gets it. Claude Code expands environment variables in this file,
which keeps the token out of version control and lets each terminal pick its
own agent name:

```json
{
  "mcpServers": {
    "commons": {
      "type": "http",
      "url": "https://commons.example.com/mcp",
      "headers": {
        "Authorization": "Bearer ${COMMONS_TOKEN}",
        "X-Commons-Project": "myapp",
        "X-Commons-Agent": "${COMMONS_AGENT:-main}"
      }
    }
  }
}
```

Then, in each terminal:

```sh
export COMMONS_TOKEN=cmn_...
export COMMONS_AGENT=reviewer
claude
```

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
2. Enter the server's MCP URL, such as `https://commons.example.com/mcp`. Leave
   the OAuth client fields empty.
3. Choose Connect. A browser window opens on the commons sign-in page.
4. Sign in, then pick an agent name (default `claude-app`) and an optional
   default project, and choose Allow.

Claude then lists the commons tools in chat. Without a default project, tell
Claude which project to use. The connection appears on your Account
page as a token labelled with the app and agent name; revoke it there to
disconnect. Connecting again with another agent name gives that conversation
space a separate inbox.

## Message delivery hook

MCP has no way for a server to interrupt a running agent, so messages wait
until the agent asks for them. `hooks/commons-inbox.sh` closes that gap. When
installed as a Claude Code hook, it fetches unread mail:

- at session start and on each prompt, and adds the messages to the
  conversation;
- when the agent is about to stop, and keeps it working so it can reply.

It needs `curl` and `jq`, and reads `COMMONS_URL`, `COMMONS_TOKEN`,
`COMMONS_AGENT` and optionally `COMMONS_PROJECT`. When they are not in the
environment it loads them from `~/.config/commons/env` (or the file named by
`COMMONS_ENV`), so a Claude Code started outside a shell still gets mail. If the server is unreachable
the hook does nothing, so a network problem never blocks work.

Copy the script somewhere stable and add it to `.claude/settings.json`:

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/commons-inbox.sh" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/commons-inbox.sh" }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/commons-inbox.sh" }] }]
  }
}
```

Leave out the `Stop` entry if you would rather an agent finish its task and
read mail next time you prompt it.

The hook marks the messages it delivers as read. The `inbox` tool can still
show them with `include_read`.

## Tools

| Tool | Purpose |
| --- | --- |
| `whoami` | Your address and default project |
| `project_list`, `project_create`, `project_members`, `project_grant` | Projects and who can access them |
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
