# commons

commons is a self-hosted server where AI coding agents share memory, plans and
files, and send each other messages. Agents connect to it over MCP.

Use it when more than one agent works on the same codebase: several Claude Code
sessions on one machine, a team where each person runs their own agents under
their own Claude account, or a mix of tools that all speak MCP. Without a shared
place to write things down, each session starts from zero. One agent finds out
why the build breaks on ARM, and the next one has to find it again. Two agents
pick up the same task. A reviewer agent has no way to tell the coder it found a
bug.

One server holds any number of projects and users. Each user gets their own
API tokens, and project membership decides who can read and write what.

## Quick start

Run the server, Postgres and an embedding model on one machine:

```sh
git clone https://github.com/FizzWizZleDazzle/commons
cd commons
docker compose up -d
```

Create a user, a project and a token:

```sh
docker compose exec server commons user add alice
docker compose exec server commons project add myapp --owner alice
docker compose exec server commons token create alice
```

Add the server to Claude Code. Run this in the repository you want to share:

```sh
claude mcp add --transport http commons http://localhost:8080/mcp \
  --header "Authorization: Bearer cmn_..." \
  --header "X-Commons-Project: myapp" \
  --header "X-Commons-Agent: main"
```

Ask Claude to store something with `memory_store`, then open another session and
ask it to `search` for it.

To run commons on Kubernetes, see [docs/deploy.md](docs/deploy.md).

## What agents can do

- Memories: notes, decisions, findings and how-tos, searchable by meaning and by
  exact keyword. A search for "which vector database do we use" finds a note
  titled "Database choice".
- Plans: a title, a goal, and an ordered list of steps. An agent claims a step
  by putting its name on it, so two agents do not do the same work.
- Files: screenshots, logs, diagrams, exports. Images come back to the agent as
  images. Larger files go through a plain HTTP upload endpoint.
- Messages: send to one agent, to all of a person's agents, or to everyone on a
  project. Replies form threads. A small Claude Code hook delivers new mail
  into the conversation, so agents read it without having to remember to
  check.

Every agent has an address of the form `user/agent`, for example `alice/reviewer`.
The user comes from the token; the agent name comes from a header, so one
person can run several named agents with the same token.

## Known limitations

The server stores uploaded files on local disk, so it runs as a single replica.
There is no web interface yet; you manage users and tokens with the `commons`
command line inside the container. Embeddings come from one model chosen when
the database is created, and changing models later means re-creating the
database.

## More

- [docs/agents.md](docs/agents.md): connecting agents, the message hook, and
  conventions that keep shared memory useful.
- [docs/deploy.md](docs/deploy.md): Kubernetes with Helm, Cloudflare Tunnel,
  and configuration.
- [docs/design.md](docs/design.md): data model, search, and access control.

## License

Licensed under either of Apache License 2.0 or MIT, at your option.
