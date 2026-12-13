# Dendro

## Purpose

Dendro helps operators of local AI coding fleets understand where time, tokens,
and rework went. It turns local execution records into evidence that operators
can use to investigate bottlenecks and decide what to change.

## Domain

- A **session** is an execution record from a coding harness. A **seat** is a
  position in an orchestrated fleet. OpenRig groups seats into rigs and tracks
  work as missions. Dendro links sessions to seats when source evidence permits.
- A **fact** is a recorded observation with provenance. An **insight** is a
  calculation over facts with a defined scope, method, and limits.
- A **watermark** marks the source prefix already ingested. It advances in the
  same transaction as the facts it covers. Verify the prefix before resuming
  from its byte offset.

## Architecture

- The Rust connectors read local harness logs and verified exports. The OpenRig
  connector reads SQLite evidence. See [Adapters](docs/extensions/README.md)
  before adding a source.
- `dendro-core` stores facts and computes insights in local DuckDB
  (`dendro.duckdb`). The CLI, TUI, Studio, and Nao semantic layer expose
  projections of that evidence. The watcher supplies file change notifications.
- For data paths and trust boundaries, read the [architecture blueprint](docs/ARCHITECTURE.md)
  and [LikeC4 model](docs/architecture/likec4/README.md). For fact semantics, read
  the [data dictionary](docs/DATA_DICTIONARY.md).

## Judgment

- Make every reported number traceable to its source, scope, and calculation.
  Preserve missing coverage as unknown. Label heuristics and simulations with
  their assumptions. A simulated saving supports investigation and carries no
  claim of observed savings or causality.
- Prefer bounded, replayable ingestion. Stream large JSONL sources with
  buffered reads and borrow data where practical. Reuse prepared statements
  and batch writes. Debounce file changes, bound queues, and move blocking work
  off Tokio's async runtime.
- Preserve frozen fixtures in [tests/oracles](tests/oracles/) and reproduce
  results on the candidate. Keep unresolved evidence gaps and release holds
  visible when recovering earlier work.

## Boundaries

- Dendro owns local observation, diagnosis, and advisory analysis. The operator
  decides policy and authorizes actions. Route execution changes to the operator
  and the responsible harness or orchestrator. Keep Dendro's output advisory.
- Keep automatic uploads and code-quality judgments out of Dendro. Take
  company-scale analytics requests to the Dendro Enterprise maintainers. Refer
  changes to product scope or exceptions to the Dendro maintainers.

## Security

- Treat source logs as sensitive, untrusted input. Validate canonical paths
  against authorized roots and detect symlink cycles. Never persist or export
  prompts, response text, tool arguments, auth files, or credentials.
- Redact secrets before any data is stored or displayed. Use
  `duckdb::params![...]` and `rusqlite::params![...]` for query values.
  Use safe Rust in workspace crates. An exception requires a maintainer's
  explicit approval and an audited rationale.
- Keep data local by default. An operator must explicitly authorize disclosure.
  Review changes to storage, IPC, or exports against the architecture's trust
  boundaries before merging.

## Backlog

Use [GitHub issues](https://github.com/smota/dendro/issues) for public requests
and pull requests for proposed changes. The backlog maintainer owns priorities
and admission on the [curated board](docs/BACKLOG.md). Check holds and
dependencies with the maintainer before starting governed work.

## Verify

Run `uv run scripts/verify.py` from the worktree with Python and Rust available.
It uses disposable fixtures and a shared Cargo target. Run focused Rust checks
through `uv run scripts/verify.py -- cargo ...` and the additional checks in
[Contributing](CONTRIBUTING.md#quality-gates--verification) before opening a PR.
Report failures and skips. Every required check must pass.

## Release

Base new work on `main`, the integration and release branch. Use a topic branch
and obtain independent review of the exact candidate. Record required human
approval for high-assurance changes. If the repository's branch checks disagree
with the intended PR target, raise the discrepancy with a maintainer.
A maintainer approves publishing a SemVer release. Check the workspace version,
matching release notes, `vX.Y.Z` tag, GitHub Release, and crates.io publication.
See the [release workflow](.github/workflows/release.yml) and [license](LICENSE).

## World test

1. A routing simulation predicts lower token use from incomplete logs. How
   should you report it?

   **Expected answer** Trace the estimate to its source, scope, and calculation.
   Mark missing coverage as unknown and state the assumptions. Describe a
   simulation without claiming observed savings or causality.

2. A dashboard user asks Dendro to reroute a live seat automatically. Who
   decides, and where should the request go?

   **Expected answer** Keep Dendro advisory. The operator decides and authorizes
   the change. Route execution to the responsible harness or orchestrator.

3. A file grew after a failed ingest, and the saved prefix now differs. Can you
   trust the stored offset, and when can the watermark advance?

   **Expected answer** Verify the prefix before resuming. A mismatch rules out
   resuming from the stored offset. Advance the watermark only in the same
   transaction as the facts it covers.

4. An operator asks for prompt text in a local export because a source log has
   useful context. What can Dendro include, and who can authorize disclosure?

   **Expected answer** Exclude prompt text from storage and exports. Redact
   secrets before storage or display. Disclosure of permitted data requires
   explicit operator authorization.
