# Conclave

Symbol-level source control built natively as an **Alakir App** — zero separate DB server, zero custom VM manager, zero separate auth layer.

## Architecture (Built on Alakir Primitives)

| Concern | Alakir Primitive |
|---|---|
| Immutable symbol versions, raw files, trees, `ALSB\x01` env layers | **S3 CAS** (`/v1/cas` on `ALAKIR_SOCK`) |
| Branches, commits, event-sourced merges, check history, per-branch DBs | **Mini-Neon Postgres + O(1) CoW Branches** (`/v1/db/conclave/{sql,branches}`) |
| Incremental checks, env layer capture (`capture_layer: true`), live previews | **Ephemeral Sandboxes** (`/v1/sandbox/{exec,start,<id>,<id>/http}`) |
| Deployment & capability graph | **`flake.nix` (`alakir.lib.alakir.mkApp`)** |

## Quickstart

```sh
# Local dev (in-memory store)
cargo run -- serve --port 8080

# Push a local TS/JS directory onto `main`
cargo run -- push ./my-app --branch main --message "initial import"

# Query symbols via CLI or MCP (`http://127.0.0.1:8080/mcp`)
cargo run -- call symbol_query '{"branch":"main","query":"kind:function callers-of:checkout"}'

# Import from or push to GitHub (uses GITHUB_TOKEN for private repos)
cargo run -- call github_import '{"url":"owner/repo","ref":"main","branch":"main"}'
cargo run -- call github_push '{"url":"owner/repo","branch":"feat","pr":"main"}'

# Review a merge in your editor with `conclave lsp`
cargo run -- checkout merge:<merge-id> /tmp/conclave-merge
# Register `conclave lsp` as the LSP server in Neovim / VS Code

# Open server-rendered web UI
open http://127.0.0.1:8080/ui
```

## Deploy to Alakir

```sh
alakir deploy .
```
