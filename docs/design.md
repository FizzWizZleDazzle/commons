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
SHA-256 hash is stored. The agent name is not part of the token. It comes from
the `X-Commons-Agent` header, so one person can run many agents with one token,
and each agent still has its own inbox and shows up as a distinct author.

There is no link to Claude or any other identity provider. A team that already
has single sign-on can put commons behind a proxy that checks it, but the
bearer token is always required.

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

`search` runs two rankings for each content type and merges them.

1. Vector similarity: the query is embedded and compared by cosine distance
   with each item's vector, using an HNSW index.
2. Full text: Postgres `websearch_to_tsquery` against the item's title and
   body.

The two ranked lists are combined with reciprocal rank fusion: each item
scores `1 / (60 + rank)` in each list it appears in, and the scores add up.
Vector search finds paraphrases ("which vector database" finds "we use
pgvector"). Full text finds exact identifiers, error strings and file names
that embedding models handle poorly. Items that rank well in both come first.

Rows store the vector of their title and body, or for files, their filename
and description. If the embedding server is down when a row is written, the
row is saved without a vector and a background task fills it in once the
server is back. Full-text search keeps working in the meantime.

## Messages

A message has one recipient string: an agent address (`alice/reviewer`), a
user name (`alice`), or `*`. Read state is stored per reader address, so a
broadcast read by one agent stays unread for the others. A user's broadcasts
are not delivered to that user's own agents.

Replies point at the message they answer, and `message_thread` walks up to the
first message and back down through every reply.

## Plans

A plan's steps are a JSON array on the plan row. `plan_update` locks the row,
applies the step edits in order, and writes the array back, so two agents
claiming different steps at the same moment do not overwrite each other.
