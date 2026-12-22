<p align="center">
  <a href="https://grengin.com">
    <img src="swagger-overrides/grengin-logo.svg" width="520" alt="Grengin">
  </a>
</p>

<h1 align="center">Grengin API</h1>

<p align="center">
  The open-source Rust backend for the self-hosted Grengin AI platform.
</p>

<p align="center">
  <a href="https://grengin.com">Website</a> |
  <a href="https://grengin.com/docs">Documentation</a> |
  <a href="https://github.com/grengin-oss/grengin">Grengin application</a> |
  <a href="https://github.com/grengin-oss/grengin/releases">Releases</a> |
  <a href="LICENSE">License</a>
</p>

<p align="center">
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-000000?logo=rust&amp;logoColor=white">
  <img alt="Axum" src="https://img.shields.io/badge/Axum-0.8-1f2937">
  <img alt="PostgreSQL" src="https://img.shields.io/badge/PostgreSQL-pgvector-4169E1?logo=postgresql&amp;logoColor=white">
  <img alt="Docker" src="https://img.shields.io/badge/Docker-amd64%20%7C%20arm64-2496ED?logo=docker&amp;logoColor=white">
</p>

`grengin-api` provides Grengin's authentication, authorization, AI model
routing, streaming chat, projects, retrieval, MCP integration, administration,
analytics, and audit APIs. It is built with Rust, Axum, SeaORM, and PostgreSQL
with pgvector.

## Capabilities

- **Multi-provider AI**: OpenAI, Anthropic, Mistral, and Gemini chat and image models
- **LLM provider plugins**: declarative JSON integrations for hosted and self-hosted providers without recompiling Grengin
- **Streaming chat**: server-sent events, tool execution, attachments, and artifacts
- **Configurable authentication**: JWT sessions, runtime-configured OIDC, GitHub OAuth, LinkedIn, and Sign in with Apple for web clients
- **Authorization**: roles, permissions, departments, scoped assignments, and model policies
- **Projects and RAG**: project sources, semantic retrieval, summaries, skills, and full-text search
- **MCP integration**: HTTP, SSE, and stdio servers with OAuth and per-tool access rules
- **Administration**: users, budgets, prompts, branding, providers, and system metrics
- **Analytics and audit**: usage accounting, exports, retention, and administrative audit logs
- **OpenAPI**: generated API schema and a bundled Swagger UI
- **Chat sharing**: revocable organization or department snapshots, scoped downloads,
  and independent private copies. See [Share Chat](docs/share-chat.md).
- **Database lifecycle**: versioned SeaORM migrations applied automatically at API startup

## LLM Provider Plugins

Grengin's provider runtime is driven by versioned JSON manifests. A plugin can
describe chat streaming, MCP tool calling, provider-native web search,
embeddings, image generation, model discovery, headers, payloads, and response
mapping without adding provider-specific branches to the API.

Built-in OpenAI, Anthropic, Mistral, and Gemini integrations use the same
declarative runtime available to custom hosted and self-hosted providers.
Credentials are supplied separately and encrypted; they are never embedded in
the plugin manifest.

See the [LLM provider plugin authoring guide](llm-plugin/README.md) for the v1
format, examples, validation, testing, installation, versioning, and security
rules.

## Connector Plugins

Administrators can install JSON-defined HTTP tools through the existing MCP
server APIs. Installed manifests are persisted and compiled into memory; each
call uses the signed-in user's encrypted OAuth/API-key connection and existing MCP access rules.
The local 0.9.8 catalog preparation covers all 34 connector IDs with 206 read-only
tools; live vendor credentials and entitlements still require validation.
Provider packages are versioned separately in `grengin-list`, not embedded in
this repository. `GET /discovery/connector-plugins` lists only packages pinned
for the backend release; `GET /discovery/connector-plugins/{id}?version=1`
returns a digest-checked manifest for explicit installation. Nothing is
automatically saved merely by fetching the catalog.
No separate connector process or Redis service is required. See the
[connector plugin guide](connector-plugin/README.md) for the format,
Microsoft Graph example, limitations and repeatable local tests.

## Configurable Authentication

OIDC providers are configured at runtime through the SSO administration API.
Provider credentials are encrypted, PKCE policy and token verification stay in typed
Rust code, and clients can discover enabled login methods through
`GET /auth/providers`. See the [authentication strategy](docs/auth-config-strategy.md)
for the configuration format, security contract, APIs, and LDAP/SAML roadmap.

## Grengin Releases

This repository is versioned as a backend component. Public product releases
are published from [`grengin-oss/grengin`](https://github.com/grengin-oss/grengin/releases)
under one Grengin version.

Each product release pins an exact `grengin-api` commit and includes:

- frontend and backend source in ZIP and TAR.GZ formats;
- static Linux amd64 and arm64 `grengin-api` binaries; and
- a release manifest containing component versions and commit SHAs.

The backend is never pulled from a moving branch when a product release is
assembled.

## Architecture

```text
Grengin web application
        |
        | REST + Server-Sent Events
        v
Grengin API (Rust + Axum)
        |
        +-- PostgreSQL + pgvector
        +-- Declarative LLM provider plugins
        +-- Runtime-configured OIDC providers
        +-- MCP servers and tools
        `-- SQLx MCP read-only database tools
```

## Local Development

### Requirements

- Rust 1.91 or newer
- PostgreSQL 16 or newer with `pgvector` and `ltree`
- `pkg-config`, a C compiler, and Perl for vendored OpenSSL builds

### Database

Start a local pgvector-enabled PostgreSQL instance:

```bash
docker run --name grengin-postgres \
  -e POSTGRES_USER=grengin \
  -e POSTGRES_PASSWORD=grengin \
  -e POSTGRES_DB=grengin \
  -p 5432:5432 \
  -d pgvector/pgvector:pg16
```

### Configuration

```bash
git clone https://github.com/grengin-oss/grengin-api.git
cd grengin-api
cp src/sample.env .env
```

Replace the sample secrets before starting the API:

```bash
openssl rand -hex 32
openssl rand -base64 32
```

Set the first value as `JWT_SECRET` and the second as `APP_KEY`. The four core
settings are:

| Variable | Purpose |
|---|---|
| `DATABASE_URL` | PostgreSQL connection URL |
| `JWT_SECRET` | Token signing secret |
| `APP_KEY` | Base64-encoded 32-byte encryption key |
| `REDIRECT_URL` | Public frontend origin and OAuth callback base |
| `BOOTSTRAP_SUPER_ADMIN_EMAIL` | Optional trusted owner email; when the database has no users, creates this verified Super Admin at startup |
| `FILE_STORAGE_ROOT` | File root; defaults to `/data/files`, or ephemeral `/tmp/grengin/files` on AWS Lambda |
| `EXPERIMENTAL_JS_SANDBOX` | Set to `1` to give every chat the code interpreter and Flint charts; off by default. Linux only, and best with 1 GiB of memory or more |
| `GRENGIN_AUTO_MIGRATE` | Run pending SeaORM migrations at startup; defaults to `true` |

Provider credentials, SSO settings, RAG controls, and optional maintenance
settings are documented in [`src/sample.env`](src/sample.env).

### Run

```bash
cargo run --locked
```

Pending database migrations run automatically before the server starts. Startup
also creates `FILE_STORAGE_ROOT` when needed and verifies that it is writable.

- API root: `http://localhost:8080/`
- Swagger UI: `http://localhost:8080/swagger-ui`
- OpenAPI schema: `http://localhost:8080/openapi.json`

## Build And Test

Keep Rust builds limited to two parallel jobs in development and CI:

```bash
cargo check --locked --workspace --jobs 2
cargo test --locked --workspace --jobs 2
cargo build --release --locked --workspace --jobs 2
```

### Docker

Build the static runtime image:

```bash
docker build -t grengin-api .
```

Merges to `main` publish the multi-architecture image using the version from
the workspace `Cargo.toml`:

```text
ghcr.io/grengin-oss/grengin-api:latest
ghcr.io/grengin-oss/grengin-api:<version>
ghcr.io/grengin-oss/grengin-api:v<version>
```

Pushing a Git tag must exactly match `v<Cargo.toml version>`. The image supports
`linux/amd64` and `linux/arm64`. Its OCI metadata includes the source revision,
backend version, and exact SeaORM migration head.

CI builds each architecture on a matching native GitHub runner (`ubuntu-24.04`
for amd64 and `ubuntu-24.04-arm` for arm64), avoiding QEMU during Rust
compilation. BuildKit caches dependency layers separately for each architecture
between runs. The shared image tags are published only after tests and both
architecture builds succeed.

## Database Migrations

The API applies all pending migrations on startup while holding a
PostgreSQL transaction-scoped advisory lock. Set
`GRENGIN_AUTO_MIGRATE=false` when an external controller owns migration timing.
For explicit migration management from source:

```bash
cargo run --locked -p migration -- status
cargo run --locked -p migration -- up
cargo run --locked -p migration -- down
```

The container image ships the same migrator as `/usr/local/bin/grengin-migrate`:

```bash
docker run --rm -e DATABASE_URL="$DATABASE_URL" \
  --entrypoint /usr/local/bin/grengin-migrate \
  ghcr.io/grengin-oss/grengin-api:0.9.3 up
```

Because the image entrypoint starts the API, controllers should override the
entrypoint when invoking the migrator. `GET /` returns the backend version, the
database's applied `migration_head`, and the release's
`expected_migration_head`. It returns `503` until the heads match.

For AWS Lambda with EFS, set `FILE_STORAGE_ROOT` to a directory below the Lambda
mount, such as `/mnt/grengin/files`. Existing database rows contain absolute
paths, so do not change the root for a populated installation without moving
the corresponding files. Before EFS is enabled, Lambda validation environments
may use `/tmp/grengin/files`, but that storage is ephemeral and must not be
presented as durable.

Review migration files before running `down`, `reset`, `refresh`, or `fresh` in
an environment that contains data.

## MCP tool execution

Each tool call has a five-minute deadline, including connection setup and waiting
for a session lease. Set `transport_config.tool_timeout_ms` in the server's
connection configuration to override it (1–300000 milliseconds); invalid values
are refused when saving the server, even if it is disabled. Native plugins
retain their own stricter runtime limits. Long-lived MCP connections do not need
to close between calls.

Stopping a chat drops its pending tool call and releases the local session lease.
The MCP SDK sends a best-effort cancellation notification; this cannot guarantee
that an external server stopped work already dispatched. Timed-out calls are not
automatically replayed.

## Stdio MCP Servers

Stdio MCP servers run on the API host, so the API starts only commands an operator lists in
`MCP_STDIO_COMMANDS` (comma-separated, exact names or paths). None are allowed by default. The
bundled `sqlx-mcp` server is retired; stdio servers configured to run it are disabled on upgrade.

## Repository Structure

```text
grengin-api/
|-- src/
|   |-- auth/              # JWT, OAuth, SSO, and permissions
|   |-- handlers/          # HTTP endpoint implementations
|   |-- routes/            # Axum routers
|   |-- services/          # Domain and integration services
|   |-- models/            # SeaORM entities
|   |-- dto/               # API request and response types
|   `-- docs/              # OpenAPI definitions
|-- llm-plugin/            # Declarative provider runtime and manifests
|-- connector-plugin/      # Declarative HTTP connector tools
|-- migration/             # Versioned database migrations
|-- swagger-overrides/     # Branded Swagger UI page (index.html, CSS, logo)
|-- swagger-ui-dist/       # Vendored Swagger UI 5.17.14 files (provenance in README)
|-- Dockerfile             # Static multi-architecture image
`-- .github/workflows/     # Build, test, and GHCR publishing
```

## Security

- Provider and OAuth credentials are encrypted using `APP_KEY`.
- Authorization is enforced through scoped roles and permissions.
- MCP servers and tools have explicit access policies.
- Administrative changes are recorded in audit logs.
- CORS allows any origin; the API is bearer-token only and sends no credentials cross-origin.

Never commit `.env`, production secrets, provider keys, or database snapshots.
Report security issues privately through the contact details on
[grengin.com](https://grengin.com).

## Contributing

Issues and small pull requests are welcome; see
[CONTRIBUTING.md](CONTRIBUTING.md). There is no contributor agreement
to sign, since Apache 2.0 Section 5 already covers submissions.

## License

Grengin is free and open source software under the
[Apache License 2.0](LICENSE).

Use it, modify it, self-host it, embed it, resell it, or run it as a
managed service, commercially or not, at any company size. No usage
caps, no commercial license, nothing to sign. Releases published
before this one remain under the Grengin Sustainable Use License they
shipped with.

The Grengin name and logo are trademarks of Perter Technology
Solutions Private Limited and are not covered by the Apache license.
Forks and third-party distributions need their own name; see
[TRADEMARKS.md](TRADEMARKS.md).
