# Deploying commons

commons needs three things: the server, Postgres with the
[pgvector](https://github.com/pgvector/pgvector) extension, and an embedding
model behind an OpenAI-compatible `/v1/embeddings` API. The Helm chart in
`charts/commons` runs all three; you can swap out either dependency for one you
already run.

## Kubernetes

Build and push the image to a registry your cluster can pull from:

```sh
docker build -t registry.example.com/commons:0.1.0 .
docker push registry.example.com/commons:0.1.0
```

Write a values file for your install. Keep it out of version control if it
names private hosts:

```yaml
image:
  repository: registry.example.com/commons
  tag: 0.1.0
publicUrl: https://commons.example.com
allowedHosts:
  - commons.example.com
```

Install:

```sh
helm install commons charts/commons -n commons --create-namespace -f my-values.yaml
```

The first start downloads the embedding model, which takes a few minutes. Then
create the first user:

```sh
kubectl -n commons exec deploy/commons -- commons user add alice --admin
kubectl -n commons exec -it deploy/commons -- commons user passwd alice
kubectl -n commons exec deploy/commons -- commons token create alice
```

The password is for the dashboard and for connecting the Claude app; the token
is for Claude Code and other clients that send headers. A user can mint more
tokens on the dashboard once signed in.

After the first admin exists, add the rest of the team from the dashboard's
Admin page, which generates each person's first password. Server admins can
read and manage every project. Other users only see projects
they belong to. Anyone can create a project with the `project_create` tool and
becomes its admin; project admins add other users with `project_grant`.

## Cloudflare Tunnel

A tunnel publishes the server on a public host name without opening a port on
the cluster.

1. In the Cloudflare dashboard, create a tunnel under Zero Trust, Networks,
   Tunnels. Choose the cloudflared connector and copy the token.
2. Add a public host name to the tunnel, for example `commons.example.com`,
   pointing at `http://commons.commons.svc.cluster.local:8080`. The
   service name is `<release>-commons` in the release namespace.
3. Store the token in the namespace:

   ```sh
   kubectl -n commons create secret generic cloudflare-tunnel --from-literal=token=<token>
   ```

4. Turn on the tunnel in your values and upgrade:

   ```yaml
   cloudflared:
     enabled: true
   publicUrl: https://commons.example.com
   allowedHosts:
     - commons.example.com
   ```

`allowedHosts` must list the public name. The server rejects MCP requests whose
`Host` header it does not recognise, which blocks DNS rebinding attacks.
`publicUrl` is the address put into share links and into the OAuth metadata
that the Claude app reads, so set it to exactly what people type.

The whole host goes through the tunnel: the dashboard, share links under
`/media/`, the OAuth endpoints, and `/mcp`. Share links and OAuth must stay
reachable without any extra sign-in in front of them.

Do not put Cloudflare Access in front of `/mcp` unless your MCP clients can
present Access credentials; the server already requires a bearer token.

## Using existing services

To use your own Postgres, create a Secret with the connection URL and point the
chart at it:

```yaml
postgres:
  enabled: false
externalDatabase:
  existingSecret: commons-database
  existingSecretKey: url
```

The database user needs permission to run `CREATE EXTENSION vector` on first
start, or the extension must already exist.

To use a hosted or existing embedding service:

```yaml
embedding:
  enabled: false
  url: https://api.openai.com
  model: text-embedding-3-small
  dim: 1536
  apiKeySecret: openai   # Secret with key "api-key"
```

`dim` must match what the model returns. It is recorded when the database is
created, and the server refuses to start if it later changes, because vectors
from different models cannot be compared.

## Configuration

The server reads its settings from the environment. The chart sets all of
them; these matter when you run the binary or container yourself.

| Variable | Default | Meaning |
| --- | --- | --- |
| `DATABASE_URL` | required | Postgres connection URL |
| `EMBED_URL` | required | Base URL of the embeddings API |
| `EMBED_MODEL` | `BAAI/bge-small-en-v1.5` | Model name sent with each request |
| `EMBED_DIM` | `384` | Vector size the model returns |
| `EMBED_API_KEY` | none | Bearer token for the embeddings API |
| `EMBED_MAX_CHARS` | `2000` | Longer text is cut before embedding |
| `LISTEN` | `0.0.0.0:8080` | Address to listen on |
| `MEDIA_DIR` | `./media` | Where uploaded files are stored |
| `MAX_MEDIA_BYTES` | 100 MiB | Largest accepted upload |
| `PUBLIC_URL` | from each request | Base URL for share links and OAuth metadata |
| `ALLOWED_HOSTS` | `localhost,127.0.0.1` | Accepted `Host` names for `/mcp`, comma separated. Empty accepts any host |

## Backups

Back up the Postgres database and the media volume together. Files on the
volume are named by id and are only reachable through rows in the database.
