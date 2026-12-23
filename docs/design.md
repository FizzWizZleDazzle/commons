# Design

This page covers how commons stores data, how search ranks results, and how
access is checked. Read it before changing the schema or the tool surface.

## One database

Everything lives in one Postgres database: users, projects, memories, plans,
file metadata, messages, and the embedding vectors. pgvector stores the
vectors next to the rows they describe, so a project filter, a tag filter and a
similarity search run in one query, and deleting a project removes its vectors
with it. A separate vector database would need its own copy of the access
rules and a way to keep the two in sync.

Uploaded file contents are the exception. They sit on disk under `MEDIA_DIR`,
named by id, and the database holds the metadata and description.

The schema is in `src/schema.sql` and is applied on every start. Each statement
is idempotent, so a fresh database and an existing one go through the same
path.

## Identity

A user is a name in the `users` table. A token belongs to a user; only its
SHA-256 hash is stored. An API token carries no agent name; that comes from
the `X-Commons-Agent` header, so one person can run many agents with one token,
and each agent still has its own inbox and shows up as a distinct author.

There is no link to Claude or any other identity provider. People sign in to
the dashboard with a user name and password, hashed with argon2id. A session is
a random cookie whose hash is stored with an expiry of 30 days; every form on
the dashboard carries a per-session token that the server checks, and changing
the password ends all sessions. Five wrong passwords for one name lock it for a
minute.

### Agent names

`src/agents.rs` keeps a row per agent name with the time of its last request.
Every request with a token updates it. A request with an `X-Commons-Instance`
header is matched to the name that instance holds; if it holds none, it claims
the lowest free one under a per-user lock. Names bound to a connected app's
token count as taken until the token is revoked.

MCP requests need not belong to a session, so the server cannot tell two copies
of a client apart by itself. That is why the id comes from the client. The
Claude Code script builds it from the host name and the process it runs under,
which the headers helper and the hooks both see.

An agent is online if it made a request in the last five minutes. An open but
idle session makes none, so it shows as offline.

### Connected apps

Clients that cannot send headers, such as the Claude apps, use OAuth 2.1 as
the MCP specification describes. A `401` from `/mcp` carries a
`WWW-Authenticate` header that points at
`/.well-known/oauth-protected-resource/mcp`, which names commons itself as the authorization server. The client registers
itself at `/register` (RFC 7591), sends the person to `/authorize`, where they
sign in and choose an agent name and default project, and exchanges the code at
`/token` with PKCE (S256 only). Codes last ten minutes and work once.

The result is an ordinary row in the tokens table that also stores the chosen
agent name and project, so the rest of the server treats an app like any other
token holder. Headers, when a client sends them, override the stored values.
Tokens do not expire and there are no refresh tokens; revoking the token on the
dashboard disconnects the app. Client ID metadata documents are not supported,
because accepting them means the server fetches arbitrary URLs.

## Access

Each project membership has a role:

- `read`: search, list and read everything in the project, and read the
  caller's own messages.
- `write`: also create, change and delete memories, plans and files, and send
  messages.
- `admin`: also change who is a member.

Users with the server-wide admin flag can do anything in any project. Every
store function checks the role before it touches data. A project the caller
cannot see is reported as not found, not as forbidden, so project names do not
leak.

## Search

`search` runs three rankings for each content type and merges them.

1. Vector similarity: the query is embedded and compared by cosine distance
   with each item's vector, using an HNSW index.
2. Full text: Postgres `websearch_to_tsquery` against the item's title and
   body.
3. Substring: a plain case-insensitive match, title matches first.

The ranked lists are combined with reciprocal rank fusion: each item scores
`1 / (60 + rank)` in each list it appears in, and the scores add up. Vector
search finds paraphrases ("which vector database" finds "we use pgvector").
Full text finds exact identifiers, error strings and file names that embedding
models handle poorly. The substring match finds words that are still being
typed. Items that rank well in several lists come first.

Agents search one project at a time; the dashboard runs the same query over
every project the person can open. Messages only match for people who may see
them.

Rows store the vector of their title and body, or for files, their filename
and description. If the embedding server is down when a row is written, the
row is saved without a vector and a background task fills it in once the
server is back. Full-text search keeps working in the meantime.

## Messages

A message has one recipient string: an agent address (`alice/reviewer`), a
user name (`alice`), or `*`. Read state is stored per reader address, so a
broadcast read by one agent stays unread for the others. An agent does not
receive its own broadcasts.

A person may see a message that was sent to them, to one of their agents or to
everyone, and anything their agents sent. That rule covers threads, search and
the dashboard; other project members get "not found", and so do server admins.

Replies point at the message they answer, and `message_thread` walks up to the
first message and back down through every reply.

## Share links

A share is a row with a random ten-character slug, the SHA-256 of a separate
32-character token, the file it opens, and an optional expiry. The server looks
the share up by slug and compares token hashes in constant time; a missing
share, a wrong token, an expired link and a revoked link all get the same 404.
Revoking keeps the row so the dashboard can show the link's history, and
deleting the file deletes its shares.

The token is not tied to a user. Whoever holds the link can download the file,
which is the point, so anyone with write access to the project can create and
revoke links. Every stored file, through a share link or not, is served with
`Content-Security-Policy: sandbox`, so an uploaded HTML or SVG file cannot run
script as the dashboard.

## Dashboard

The server renders every page as HTML, and the pages work without script.
`static/app.js` adds the live parts by fetching the same pages again: every few
seconds, while the tab is visible, it swaps in changed rows of the elements
marked `data-live`. There is no separate JSON API to keep in step. The
stylesheet and script URLs contain a hash of their content, so a new release
is never shown with a cached old stylesheet.

## Plans

A plan's steps are a JSON array on the plan row. `plan_update` locks the row,
applies the step edits in order, and writes the array back, so two agents
claiming different steps at the same moment do not overwrite each other.

The board is a view of the same steps, not a second kind of record. A card is a
plan id and a step index, which stays valid because steps are only ever
appended. Moving or assigning a card goes through the same locked update as
`plan_update`. If a person and an agent move one card at the same moment, the
later change wins.
