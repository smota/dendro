# Dendro LikeC4 Architecture Model

This directory holds the canonical [LikeC4](https://likec4.dev/) architecture model for Dendro, maintained from `development`.

## Views

- `context`: System context showing shipped harnesses (Claude Code, Codex, Pi, Grok), opt-in exports (Cursor, Windsurf, Goose, Devin), optional OpenRig, stubbed sources (`agy`, `strace`, `etw`), and proposed seams (`fact-export-v1`, AgentFlow/Meshloop & `aob` connectors).
- `containers`: Container topology showing direct locked/read-only DuckDB access for `dendro-cli`/TUI (6-entry `evaluate` subset) and loopback Connected Web Studio (full `I01`–`I25` `evaluate_catalog`), Windows/Linux staged (or other-platform direct) semantic writes for Nao (`materialize`, or `ask` on an initialized store with supplied scope or missing/stale cache unless `--no-refresh`), the separate optional role-token-authenticated IPC daemon (`dendro serve`), `dendro-connectors`, `dendro-watcher` (feeding TUI file-change pulses), `dendro-core` (including `metrics::session_bindings` seat attribution), DuckDB Schema 5 (`dendro.duckdb`), platform private I/O, opt-in OTLP telemetry, and proposed `fact-export-v1`.
- `ingest_to_insight`: End-to-end pipeline from raw local JSONL logs (verified via `source_files` `byte_offset` + `prefix_sha256` and rescanned from offset 0 on replay) through secret redaction, local session sealing, and optional `link-id-v1` computation, plus private OpenRig SQLite snapshot ingestion, into single-transaction DuckDB commits (`commit_ingest_batch`), followed by query/report-time exact `(harness, native_session)` seat attribution (`dendro-core::metrics::session_bindings`) for CLI/TUI reports and Nao while `insight_v1` evaluates directly over stored facts.

## Status Tags

- `shipped` (green, solid): Implemented and active in the Rust workspace (including `dendro-watcher` TUI file-change pulses and `dendro-core::metrics::session_bindings`).
- `optional` (amber, solid): Shipped opt-in, separate, or library-level integration (e.g., OpenRig snapshot ingest, `dendro serve` typed IPC, Nao staged semantic layer, `retrieval_v1`/`duckpgq` helpers, OTLP telemetry, explicit export roots).
- `stubbed` (red, dashed): Reserved/unadmitted boundary (`agy` `ParserPending`, `syscall_v1`, `windows_events_v1`).
- `proposed` (muted, dashed): Planned or deferred in [BACKLOG.md](../../BACKLOG.md), not yet implemented in `crates/` (e.g., `fact-export-v1`, AgentFlow/Meshloop connector, `aob`).

## Local Validation & Preview (Pinned Tooling)

Use the pinned Node.js `26.14.0` runtime (upstream LikeC4 `1.61.1` compatibility minimum `>=22.23.3`) with the pinned LikeC4 `1.61.1` CLI, validate and build from a clean clone, and keep all generated build outputs outside Git:

```sh
# Validate the model with zero warnings from a clean clone
npx --yes likec4@1.61.1 validate docs/architecture/likec4 --max-warnings 0

# Build static output to a scratch directory outside the repo
npx --yes likec4@1.61.1 build docs/architecture/likec4 -o /tmp/dendro-likec4-dist

# Start a local loopback preview server
npx --yes likec4@1.61.1 start docs/architecture/likec4 --listen 127.0.0.1
```

## Public-Safe & Maintenance Policy

- **Public-safe views only:** Keep host names, user/account names, private local paths, and raw credentials out of all LikeC4 files and exported views.
- **Keep in sync with code and ADRs:** Any pull request that changes system boundaries, containers, runtime IPC/storage paths, or privacy boundaries must update `docs/architecture/likec4/` alongside its ADR and [ARCHITECTURE.md](../../ARCHITECTURE.md).
- **Guardrails:** See [ARCHITECTURE.md](../../ARCHITECTURE.md), [DATA_DICTIONARY.md](../../DATA_DICTIONARY.md), and [CONTRIBUTING.md](../../../CONTRIBUTING.md) for the underlying invariants and quality gates.
