-- Applied on every start. Every statement is idempotent.
-- {dim} is replaced with the embedding dimension from the configuration.

CREATE EXTENSION IF NOT EXISTS vector;

CREATE TABLE IF NOT EXISTS meta (
    key   text PRIMARY KEY,
    value text NOT NULL
);

CREATE TABLE IF NOT EXISTS users (
    id         uuid PRIMARY KEY,
    name       text NOT NULL UNIQUE,
    is_admin   boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS tokens (
    id           uuid PRIMARY KEY,
    user_id      uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    hash         bytea NOT NULL UNIQUE,
    label        text NOT NULL DEFAULT '',
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz,
    revoked_at   timestamptz
);

CREATE TABLE IF NOT EXISTS projects (
    id         uuid PRIMARY KEY,
    slug       text NOT NULL UNIQUE,
    name       text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS members (
    project_id uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    user_id    uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role       text NOT NULL CHECK (role IN ('read', 'write', 'admin')),
    PRIMARY KEY (project_id, user_id)
);

CREATE TABLE IF NOT EXISTS memories (
    id           uuid PRIMARY KEY,
    project_id   uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    author       text NOT NULL,
    kind         text NOT NULL DEFAULT 'note',
    title        text NOT NULL,
    body         text NOT NULL,
    tags         text[] NOT NULL DEFAULT '{}',
    embedding    vector({dim}),
    fts          tsvector GENERATED ALWAYS AS (
                     to_tsvector('english', title || ' ' || body)) STORED,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS memories_project ON memories (project_id, updated_at DESC);
CREATE INDEX IF NOT EXISTS memories_fts ON memories USING gin (fts);
CREATE INDEX IF NOT EXISTS memories_tags ON memories USING gin (tags);
CREATE INDEX IF NOT EXISTS memories_embedding ON memories USING hnsw (embedding vector_cosine_ops);

CREATE TABLE IF NOT EXISTS plans (
    id           uuid PRIMARY KEY,
    project_id   uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    author       text NOT NULL,
    title        text NOT NULL,
    body         text NOT NULL DEFAULT '',
    status       text NOT NULL DEFAULT 'active'
                     CHECK (status IN ('draft', 'active', 'done', 'abandoned')),
    steps        jsonb NOT NULL DEFAULT '[]',
    embedding    vector({dim}),
    fts          tsvector GENERATED ALWAYS AS (
                     to_tsvector('english', title || ' ' || body)) STORED,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS plans_project ON plans (project_id, updated_at DESC);
CREATE INDEX IF NOT EXISTS plans_fts ON plans USING gin (fts);
CREATE INDEX IF NOT EXISTS plans_embedding ON plans USING hnsw (embedding vector_cosine_ops);

CREATE TABLE IF NOT EXISTS media (
    id           uuid PRIMARY KEY,
    project_id   uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    author       text NOT NULL,
    filename     text NOT NULL,
    mime         text NOT NULL,
    size         bigint NOT NULL,
    sha256       text NOT NULL,
    description  text NOT NULL DEFAULT '',
    embedding    vector({dim}),
    fts          tsvector GENERATED ALWAYS AS (
                     to_tsvector('english', filename || ' ' || description)) STORED,
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS media_project ON media (project_id, created_at DESC);
CREATE INDEX IF NOT EXISTS media_fts ON media USING gin (fts);
CREATE INDEX IF NOT EXISTS media_embedding ON media USING hnsw (embedding vector_cosine_ops);

-- recipient is an agent address ("user/agent"), a user name (all of that
-- user's agents), or '*' (everyone in the project).
CREATE TABLE IF NOT EXISTS messages (
    id         uuid PRIMARY KEY,
    project_id uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    sender     text NOT NULL,
    recipient  text NOT NULL,
    subject    text NOT NULL DEFAULT '',
    body       text NOT NULL,
    reply_to   uuid REFERENCES messages(id) ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS messages_project ON messages (project_id, created_at DESC);
CREATE INDEX IF NOT EXISTS messages_recipient ON messages (project_id, recipient);

CREATE TABLE IF NOT EXISTS message_reads (
    message_id uuid NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    reader     text NOT NULL,
    read_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (message_id, reader)
);

-- Dashboard sign-in. Users without a password can only use API tokens.
ALTER TABLE users ADD COLUMN IF NOT EXISTS password_hash text;

CREATE TABLE IF NOT EXISTS sessions (
    hash       bytea PRIMARY KEY,
    user_id    uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    csrf       text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_user ON sessions (user_id);

-- Public links to one file. Anyone with the slug and token can download it.
CREATE TABLE IF NOT EXISTS shares (
    id         uuid PRIMARY KEY,
    slug       text NOT NULL UNIQUE,
    token_hash bytea NOT NULL,
    media_id   uuid NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz,
    revoked_at timestamptz
);
CREATE INDEX IF NOT EXISTS shares_media ON shares (media_id);

-- Tokens issued to connected apps through OAuth carry the agent name and
-- default project chosen at consent, since those apps cannot send headers.
ALTER TABLE tokens ADD COLUMN IF NOT EXISTS agent text;
ALTER TABLE tokens ADD COLUMN IF NOT EXISTS default_project text;
ALTER TABLE tokens ADD COLUMN IF NOT EXISTS client_id text;

CREATE TABLE IF NOT EXISTS oauth_clients (
    client_id     text PRIMARY KEY,
    client_name   text NOT NULL,
    redirect_uris text[] NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS oauth_codes (
    hash           bytea PRIMARY KEY,
    client_id      text NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    user_id        uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    redirect_uri   text NOT NULL,
    code_challenge text NOT NULL,
    agent          text NOT NULL,
    project        text,
    expires_at     timestamptz NOT NULL
);

-- Messages are searchable like everything else.
ALTER TABLE messages ADD COLUMN IF NOT EXISTS embedding vector({dim});
ALTER TABLE messages ADD COLUMN IF NOT EXISTS fts tsvector GENERATED ALWAYS AS (
    to_tsvector('english', subject || ' ' || body)) STORED;
CREATE INDEX IF NOT EXISTS messages_fts ON messages USING gin (fts);
CREATE INDEX IF NOT EXISTS messages_embedding ON messages USING hnsw (embedding vector_cosine_ops);

-- One row per agent name a user has used. `instance` identifies the running
-- session that holds the name; see src/agents.rs.
CREATE TABLE IF NOT EXISTS agents (
    user_id    uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name       text NOT NULL,
    base       text NOT NULL,
    instance   text,
    released   boolean NOT NULL DEFAULT false,
    last_seen  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, name)
);
CREATE INDEX IF NOT EXISTS agents_instance ON agents (user_id, instance);

-- Which projects an agent has opened, whether or not it wrote anything.
CREATE TABLE IF NOT EXISTS agent_projects (
    project_id uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    address    text NOT NULL,
    last_seen  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, address)
);

ALTER TABLE oauth_codes ADD COLUMN IF NOT EXISTS same_agent boolean NOT NULL DEFAULT false;
