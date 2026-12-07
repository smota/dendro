# Dendro CLI

Dendro is an AI Fleet Intelligence tool. Reports are Operational Intelligence. Fleet Governance decisions stay with the operator.

The sealed acceptance contract is Amendment 1. This page only describes the commands.

```text
dendro run
dendro report <links|activity|handoffs|tokens|decisions> --rig <rig> --from <utc> --to <utc>
dendro trace --metric-id <id>
```

Omitting `--db` and `--storage-root` uses `dendro.duckdb` in the private default folder (`%LOCALAPPDATA%\Dendro` on Windows, `$XDG_DATA_HOME/dendro` or `~/.local/share/dendro` on Linux). A database outside a private folder, including a legacy `./dendro.duckdb` when that folder has no database yet and an explicit `--db`, is refused before it is opened. Dendro prints one OS copy command into `<folder>/dendro.duckdb` (PowerShell `Copy-Item -LiteralPath` on Windows, `cp --` on Linux) and, only when `<db>.wal` is already beside the source, a second command for that WAL. It does not copy or move the file. `dendro migrate` does not move a database. When the current directory is already a private folder, `./dendro.duckdb` is opened there with no extra message.

`report` and `trace` print JSON. A missing M1 denominator is JSON null, which means no data, not zero. M4 impact stays insufficient data. Nao and watch are outside this R1 proof.

A first-ingest timing result does not by itself prove AC1. AC1 also requires the first report.

## Private staging and snapshots

`dendro run` holds a lock file, `.dendro-output.lock`, next to the analytics database for the whole run. A second run in the same directory is refused while the lock is held. The run works in one private stage directory in that same directory, `.dendro-stage-<16 hex>`. The stage has mode 0700 and a fixed marker file, `.dendro-stage`. Every run, with or without `--frozen`, reads OpenRig from a private copy and never opens a SQLite connection on the original database (AC12). The flag is kept for compatibility and changes nothing. Dendro copies the `-wal` and then the main file into the stage's `snapshot/` directory with read-only handles. It never opens the original `-shm`. The copy is accepted only if the original's identity, size, mtime and WAL header did not change during the copy and the copy passes `PRAGMA quick_check`. Otherwise Dendro retries. After 5 changed attempts the run fails and ingests nothing. The run output reports the accepted source revision, the number of attempts and the measured copy and check times, and reports show the original path and revision under `openrig_sources`. Dendro creates those copies, the marker and the staged copy of an existing analytics database with mode 0600. Files DuckDB creates in the stage follow the process umask; the 0700 stage keeps other users out. Raw snapshots never go to `TMPDIR`.

- A run removes its stage when it ends normally or with an error. If removal fails, the run exits nonzero and names the stage.
- On SIGINT or SIGTERM the run stops at the next line, row or copy chunk, closes its databases, removes its stage and exits with 130 or 143. If it cannot stop within 30 seconds, or a second signal arrives, it exits without deleting files that may still be written and says that cleanup failed.
- After SIGKILL or a host crash, the next run in that directory removes the old stage while it holds the lock. It removes only real directories owned by the user with a valid marker and expected contents. It keeps and lists everything else, including look-alike names, symlinks and directories without a marker. The `staging` field of the run's JSON output lists what was removed or kept.

## Missing key

An existing analytics database without its `.key` sidecar refuses ingest and stays unchanged. `report` and `trace` still read it. They create no key, compute no new fingerprint and print no key material. A first run with no database creates the key, as before (K8).

## Pi and Codex session ids

A Pi or Codex session file is one native session, named by the id on its first line: the Pi `session` header id or the Codex `session_meta` id (K10). Every usage line in the file counts under that id, so two sessions that reuse a local message id never merge. A later header, or a Codex line `session_id`, that names a different session does not move tokens; the run records the warning "conflicting session header". A file without a valid first-line header counts under its own id `pi-file:<source>` or `codex-file:<source>`, stays unlinked, and records "missing session header". A later id never rescues it.

Analytics databases written before this change counted every Pi or Codex file under one shared session. Dendro refuses them as an older schema version. Ingest again into a new analytics database; source files are never changed.

## Source summary (AC1)

The `sources` field of `dendro run` lists each configured root. Default configured roots for Pi include both OpenRig-managed sessions (`$OPENRIG_HOME/state/pi`) and standalone user sessions (`$HOME/.pi/agent/sessions`). A Claude, Codex or Pi root reads `<harness> files=<n> records_read=<r> usage_records=<u>`. A record is one complete, non-blank JSONL line read by this run. Lines below the stored watermark were read by an earlier run and are not counted again, and a trailing line without its newline is not a record yet. `usage_records` counts the usage facts stored by this run after duplicate messages are skipped, so it can be lower than `records_read`. The OpenRig root reads `openrig events=<n> ...`, where `events` counts the rows of the `events` table read from the private copy. The queue tables are read too, for chain and destination evidence, and are not counted. The same root prints `dendro: openrig contract=<supported|additive|drifted|unsupported> rig=<version|unknown> migration=<name|none> unknown_events=<n> dropped=<n> reason=<short>`. `supported` matches the pinned columns and migration tail. `additive` is an unknown column or a newer migration name; ingest continues. `drifted` means the migration table is unreadable or a non-required table is missing; ingest continues and the line is the warning. `unsupported` means `events` or `queue_transitions` is missing, or a required column is missing or has the wrong type; that source stops before facts are written. `DENDRO_OPENRIG_CONTRACT=strict` treats `drifted` the same way. Any other value, including an unset variable, keeps the warning. `unknown_events` counts event kinds this reader does not store. `dropped` stays 0. A root that does not exist is listed as `<harness> missing`, records the warning `source <harness> missing`, and the other roots still run.

## Token totals per session and seat (AC6)

`report tokens` and `trace --metric-id tokens` carry the same token fields. Every figure uses the half-open window `[from, to)`.

- `token_categories`: the four categories (`input_uncached`, `output`, `cache_read`, `cache_write`) and their sum `tokens`, for all usage in scope.
- `seat_token_categories`: the same per linked seat. A seat's `tokens` equals its `m1_by_seat` tokens and its `mission_by_seat` total.
- `unlinked_tokens`: usage from sessions with no seat. `unlinked_token_categories` splits it into `unlinked` (no identity event) and `collision` (identity events name different seats).
- `sessions`: one row per discovered session, with `harness`, the sealed `session` id, `status` (`linked`, `unlinked` or `collision`), `rig` and `seat` when linked, the four categories, `tokens`, `period_records`, `discovered_by` (`usage`, `zero-usage file`, `identity`) and `untimestamped`.
- `untimestamped`: the session's records with no time. They are counted per session only and never enter a period figure. `untimestamped_count` and `untimestamped_tokens_all_time` give the in-scope totals.

A session is linked only when every identity event for its exact harness and native id names the same rig and seat. Links, token totals, missions, intake and `--rig` all use this one rule. With `--rig`, the report keeps only sessions linked to that rig, with their untimestamped records, so a collision never enters through one of its candidate seats.

Reasoning is part of output. It is shown as `reasoning` and never added to the four categories again. Claude does not record it, so Claude sessions show `not recorded`.

## Tool-loop source evidence (#33, local candidate)

Every metric trace adds `tool_loops`, `outcome_coverage`,
`outcome_coverage_exclusions` and `tool_loop_trace` under `inputs`. The report
payload and existing trace fields retain their definitions. `tool_loop_trace`
uses formula version `k11-tool-loop-trace-v1`: observations carry actual stored
source keys, source ids, generations, keyed input fingerprints and captured
input/detector ranks. Each episode lists its entire maximal failure run and the
first consecutive qualifying triple. Its `span_seconds` is an exact signed
decimal string. Native Claude/Pi spans may be negative; Codex spans must also be
nonnegative. The fixed rule remains three failures within 600 seconds.

Report and trace inputs come from one read transaction. A trace replays its
captured evaluation; separate queries with fully tied native rows can enumerate
those ties differently. This does not establish a new persistent tie order.
The half-open time filter runs before detector ordering and retains untimed
observations, including breakers and middle members.

File-source tool entries distinguish each retained row generation from the latest
committed prefix's own generation. Latest file-prefix metadata does not establish a
row's producing revision: that revision remains `null` / `not_recorded`.
Current source state is `not_checked`. Trace opens neither source files nor
keys and performs no backfill. Missing latest metadata alone does not prevent
replaying surviving stored evidence. Missing essential evidence produces
`insufficient_evidence` and explicit limitations; unsupported episodes are
omitted with their original report indices while report counts remain visible.
Coverage counts sources once using their persisted file-session linkage;
Codex tool-call coverage remains `not read`.

## Sealed replay (#13)

Record the exact complete JSONL prefixes and OpenRig table cutoffs consumed by a run:

```bash
dendro run --db fleet.duckdb --root claude=/data/claude --root openrig=/data/openrig.sqlite --write-manifest cutoff.json
dendro run --db fleet.duckdb --root claude=/data/claude --root openrig=/data/openrig.sqlite --sealed cutoff.json
```

`--manifest-out` is an alias for `--write-manifest`. Capture and replay flags are
mutually exclusive. Manifest paths follow the secret-path policy; capture refuses
analytics files, key/lock sidecars, source files, and paths inside source roots.
The JSON contains content-free source identifiers, byte lengths, high-water keys,
row counts, and SHA-256 digests. It contains no transcript or raw source path.

Replay reads only named files, through their complete-line byte cutoffs, and only
OpenRig events, transitions, and snapshots through the recorded keys. New files,
rows, queue items, and partial tails are excluded. A missing, truncated, or changed
named prefix produces `mismatch`, identifying the source and reason, before the
analytics database is published. Unsealed runs continue ingesting new data.

When capture includes history from earlier ingests, it also preserves the accepted
analytics snapshot as `.dendro-sealed-<digest>.duckdb` beside the manifest. This
companion contains the same sanitized derived evidence as the analytics database;
its SHA-256 digest is recorded in the JSON. Keep it with the manifest.
Missing or changed companions refuse replay. Fresh captures without prior history
need no analytics companion. Replay into another database should retain the original
analytics key sidecar: sealed secret-shaped item/session identifiers use that key,
and historical companions require its key id. Source validation still runs before
any historical analytics snapshot is restored.

Mutable queue-item fields are reconstructed from creation events where supported.
Otherwise report and trace mark affected metrics `not reproducible: mutable source`
with the item and reason. OpenRig facts carry their producing `generation` (starting
at 1) and `producing_revision`. Appended rows get a new producing generation;
unchanged rows retain theirs. Reset/replacement retains superseded history under
new fact keys. Retention-deleted rows retain their totals and trace as `gone` /
`no longer available`. In-place changes issue an `openrig source changed` warning
and replace the affected evidence in current recomputation. Trace also marks a
missing OpenRig file without changing accepted totals.

Source access remains read-only: SQLite is read from a validated private main/WAL
copy, and the original `-shm` is untouched. Live producers may continue changing
source hashes, sizes, and modification times throughout a run.

## v0.6.0 Operator Usability & Smart Window Extensions

In `v0.6.0`, Dendro adds zero-ceremony operator entry points and rig-scoped smart window resolution while preserving all R1/v0.5.0 contracts and flags:

```bash
dendro                                              # defaults to `dendro status`
dendro status [--db <path>] [--rig <rig>] [--format text|json]
dendro dashboard [--db <path>] [--rig <rig>] [--window 1h|24h|7d|30d|all] [--once] [--html [path]] [--auto-ingest]
dendro ui [--db <path>] [--rig <rig>] [--window 1h|24h|7d|30d|all] [--once] [--auto-ingest]
dendro ask [--db <path>] ["<question>"] [--window 1h|24h|7d|30d|all] [--list-intents] [--no-refresh]
dendro simulate topology [--db <path>] [--rig <rig>] [--window 1h|24h|7d|30d|all] [options]
```

- **Status preflight (`dendro` / `dendro status`):** Opens the database read-only and reports `status` (`ready`, `empty`, or `not_initialized`), rig-scoped `min_timestamp` and `max_timestamp`, redacted `rigs` and `seats`, `usage_rows`, `activity_rows`, `queue_rows`, `semantic_fresh`, discovered local harness roots, and copy-pasteable next commands.
- **Rig-scoped smart `--window` (`1h|24h|7d|30d|all`):** Supported across `dashboard`, `ui`, `report`, `trace`, `materialize`, `export`, `ask`, and `simulate topology`. (`report` and `trace` preserve their v0.5.0 `--from`/`--to` defaults when `--window` is omitted.) When `--window` is resolved against a populated database, `resolve_window` scopes timestamp bounds to `--rig` (when supplied), floors `min_timestamp` to whole seconds, sets the half-open `[from, to)` upper bound to `max_timestamp + 1s` so events at `max_timestamp` (including sub-second timestamps) are included, and discloses `"window_resolution"` (`"recorded_bounds"`, `"anchored_to_recorded_data"`, `"explicit"`, or `"trailing_utc"`).
- **Conditional `--auto-ingest`:** When `--auto-ingest` is passed to `dendro dashboard` or `dendro ui` and the target database does not exist or is not `ready`, Dendro runs a read-only local ingest over default harness roots before opening the dashboard.
- **In-app TUI help (`?` / `h`):** Pressing `?` or `h` inside `dendro dashboard` or `dendro ui` opens the interactive keyboard navigation guide.

## v0.7.0 Fleet brief, cockpit, and Pi coverage

`v0.7.0` keeps the commands above and changes how the operator reads them.

### Status brief

Bare `dendro` and `dendro status` print a sectioned text report. `dendro status --format json` still prints the status document. The text report always contains:

- `=== DENDRO FLEET INTELLIGENCE ===`
- `DATABASE & COVERAGE`, including `State: NOT INITIALIZED` when the database file is absent, or one line `State: READY · usage=<n> · activity=<n> · queue=<n>` (or `State: EMPTY`) when it exists
- `DISCOVERED HARNESS SOURCES` when the CLI attached default roots (`name`, `present`/`missing`, redacted path)
- `FLEET TOPOLOGY (RIGS & AGENT SEATS)`
- `QUICKSTART & COMMANDS`, including `Usage: dendro <COMMAND> [OPTIONS]`, a command table (`status`, `dashboard`, `ui`, `ask`, `run`, `report`, `trace`, `simulate`), and `Next commands:`

Agent seats are grouped by rig (`- dendro-dev (8): dev-build, dev-qa, ...`). A long seat list is wrapped per rig. A short list also keeps the compact `Agent Seats (N): role@rig, ...` line. The hygiene summary is:

`Entity hygiene: <total> total IDs (<agent> agent seats · <queue> queue endpoints · <gates> system/gates · <unlinked> unlinked)`

Classification, shared with the cockpit filter:

| Kind | Rule |
| --- | --- |
| Agent seat | `<role>@<rig>` when `rig` is not a raw ULID |
| Queue endpoint | id starts with `qitem-` |
| System or gate | `external:…`, `system:…`, `…@system`, or exactly `system`, `steerer`, `steer-lead` |
| Unlinked id | anything else, including a 26-character Crockford ULID (`01` + 24 uppercase/digit characters) |

Named rigs are listed. Ephemeral ULID rigs are counted (`Rigs (N named, +M ephemeral ULID): ...`) and are not treated as operator rig names.

When Pi usage or Pi source files exist, the coverage section includes:

`Pi sources: openrig_files=<n> · standalone_files=<n> · linked_usage=<n> · standalone_usage=<n>`

`openrig_files` counts Pi `source_files` whose path is not under `.pi/agent/sessions`. `standalone_files` counts the complementary Pi files. `linked_usage` counts Pi `usage_facts` whose `native_session` is present in `identity_facts` for harness `pi`. `standalone_usage` counts the rest. The same object is `pi_breakdown` and `harnesses.pi` in the JSON status.

### Help

`dendro --help` lists commands in operator order and prints an `after_help` block: Quickstart Examples, Interactive TUI Shortcuts, Report Kinds (`links`, `activity`, `handoffs`, `tokens`, `decisions`, plus `advisory`, `anomalies`, `spotlights`), and command groups. Subcommand options use section headings (`Database & Scope`, `Ingest`, `Scope`, `Cockpit`, `Question`, `Report`, `Friction Thresholds`, `Advisory & Spotlights`, `Scenario`, `Governance`).

`dendro ask --format text|json` selects the answer rendering. On a terminal the default is `text`. When stdout is not a terminal the default stays `json`, so pipes and the existing JSON contract keep working. `--list-intents` still prints the JSON intent catalog.

### Cockpit

`dendro dashboard` and `dendro ui` render six screens with Ratatui, TachyonFX transitions, and a Porter-Duff RGBA backdrop (OpenTUI-style) behind modals:

1. Pulse
2. Seats & Timeline
3. Handoffs & Flow
4. Tokens & Cache
5. Topology Simulator
6. Trace & Spotlights

| Key | Action |
| --- | --- |
| `1`–`6`, Tab | Select a screen |
| `/` | Filter canonical seats |
| `x` | Show or hide `qitem-*` queue endpoints and system gates |
| `m` | On Seats, toggle the 5-band ribbon and the shared-axis timeline |
| `v` | On Handoffs, cycle the heatmap metric (return rate, count, wait median, exec median) |
| `r` | Cycle named rigs, then all rigs |
| `w` | Cycle `1h`, `24h`, `7d`, `30d`, `all` |
| `:` or `a` | Ask Nao, with intent suggestions |
| `i` | Preview a redacted issue draft |
| `?` or `h` | Help |
| `q` | Quit |

### Dual-root Pi ingest

With no `--root`, `dendro run` configures two Pi roots: `$OPENRIG_HOME/state/pi` (default `~/.openrig/state/pi`) and `~/.pi/agent/sessions`. Distinct Pi roots are both kept. Identical paths are deduplicated. A session file is still one native session (K10). Linkage to a seat still requires identity facts; standalone Pi usage stays in `standalone_usage` until it links.

## Connected Web Intelligence Studio (`vNext`)

### `dashboard` — live connected web, TUI, or offline HTML

```sh
dendro dashboard --serve <HOST:PORT> [--site-dir <DIR>]

# Live browser studio; open http://127.0.0.1:4242
dendro dashboard --serve 127.0.0.1:4242 --site-dir ./site

# Six-screen Ratatui cockpit, with conditional ingest
dendro dashboard --auto-ingest

# Portable offline snapshot
dendro dashboard --html ./dendro-dashboard.html
```

`--serve` starts a foreground connected HTTP presentation server. `--site-dir` selects the local asset directory containing the studio and dashboard pages. Only loopback addresses are accepted; wildcard and external binds are refused. Stop the server with Ctrl-C. The browser reads `/api/live-summary` and `/api/live-view`; these presentation endpoints do not accept raw SQL.

The web studio includes Living Growth Rings, a Tactile Time Machine Scrubber, Apple Health Story Highlights, the four-layer Stack X-Ray, five-layer capability intelligence, group-by rollups, and the `I22`–`I25` consoles. Browser calendar selections include `today`, `24h`, `7d`, `30d`, `this_month`, `last_month`, `all`, and custom `YYYY-MM-DD..YYYY-MM-DD`. Exact UTC bounds accompany readable labels such as **Oct 20 – Oct 27, 2026**. Date-only custom ranges include the selected end day. These calendar selections do not extend the CLI's existing `--window 1h|24h|7d|30d|all` vocabulary or change its recorded-bounds semantics.

### `serve` — optional typed-IPC daemon

```sh
dendro serve [--db <path>] [--socket <path>] [--once]
```

`dendro serve` is a separate, optional server speaking role-token-authenticated JSON over a private Unix socket (`0700`) or Windows Named Pipe (`\\.\pipe\LOCAL\dendro-quack`), opening its configured `--db` DuckDB file for typed reads and appends rather than using native selected storage. Normal CLI `run`/`watch` writes use `run_locked_with_manifest`, while Studio and Nao access DuckDB directly. It is a separate command and interface from `dendro dashboard --serve`, which presents the browser studio. No raw SQL interface is exposed to browser or IPC clients.

### `advise` — operator pre-flight advice

```sh
dendro advise --question environment_readiness
dendro advise --question delegation_loop_risk --json
dendro advise --mcp-schema
```

`dendro advise` evaluates `model_cohort_baseline`, `skill_effectiveness_audit`, `delegation_loop_risk`, or `environment_readiness`. Use `--db`, `--harness`, `--skill`, and `--session` to select the relevant evidence; `--json` returns structured output and `--mcp-schema` prints the advisory tool schema. `--budget-ms` sets the evaluation budget. The warm p95 target is **<=15ms**; an exceeded budget returns `advisory_budget_exceeded` rather than partial advice. This is not a cold-start guarantee. Advice remains operator-facing and pull-only.

### Release-profile latency SLA enforcement

Wall-clock latency SLAs are enforced in release-profile test gates (`cfg!(not(debug_assertions))`), while debug-profile test runs retain all functional, schema, conservation, and zero-write assertions without failing on unoptimized wall-clock variance under load:

- **Direct Overview (`<50ms` max across 20 warm iterations on the 5,500-fact census):**
  ```sh
  cargo test --release -p dendro-core --lib --locked overview::tests::test_direct_overview_performance_5500_facts
  ```
- **`dendro advise` (`<=15ms` warm p95 across 30 runs on the frozen fixture, `A11`):**
  ```sh
  cargo test --release -p dendro-cli --test advise --locked test_warm_p95_under_15ms_and_zero_writes
  ```

`dendro ask` remains the supported-intent entry point over Nao semantic projections. Use `dendro ask --list-intents` for the catalog; materialization and missing-evidence rules remain unchanged.

## Canonical CLI Subcommand Reference (`A15` Parity)

The table below catalogs every subcommand declared in `crates/dendro-cli/src/main.rs` and `crates/dendro-cli/src/extensions.rs`. Every command adheres to the local-first private filesystem and single-owner DuckDB 2.0 concurrency contract.

| Subcommand | Origin | Category | Description | Primary Flags & Options |
|:---|:---|:---|:---|:---|
| `storage-init` | `main.rs` | Storage | Create or verify the private default data folder and print its canonical path. | `--storage-root <path>` |
| `recover-selection` | `main.rs` | Storage | Reconcile a prepared selection under its recorded writer/publisher locks. Returns JSON status. | `--db <path>`, `--cutoff <path>` |
| `migrate` | `main.rs` | Storage | Explicitly select a validated schema migration (v4 / v5) while retaining previous custody. | `--db <path>` |
| `rollback` | `main.rs` | Storage | Select retained schema preimage (`dendro.duckdb.pre-v200.bak`) and preserve loss receipt. | `--db <path>` |
| `status` | `main.rs` | Ingest/Scope | Inspect coverage, discovered harness roots, fleet topology, and next commands. | `--db <path>`, `--rig <rig>`, `--format <text\|json>` |
| `watch` | `main.rs` | Ingest | Sample agent processes (CPU, memory, disk, exit) into the analytics database. | `--db <path>`, `--interval <dur>`, `--duration <dur>`, `--once`, `--harness <name>`, `--flush-every <dur>` |
| `run-agent` | `main.rs` | Ingest | Launch an agent process and sample that process tree from its exact PID. | `--db <path>`, `--harness <name>`, `--interval <dur>`, `--flush-every <dur>`, `-- <command>` |
| `run` | `main.rs` | Ingest | Ingest local harness roots into the analytics DuckDB database with private staging. | `--db <path>`, `--root <spec>`, `--frozen`, `--write-manifest`/`--manifest-out <path>`, `--sealed <path>` |
| `serve` | `main.rs` | Engine | Start optional role-token-authenticated JSON IPC daemon over its configured DuckDB file (`0700` Unix socket / Named Pipe). | `--db <path>`, `--socket <path>`, `--once` |
| `advise` | `main.rs` | Advisory | Operator pre-flight advisor with MCP tool schema for 4 canonical questions and a warm $\le 15\text{ms}$ budget. | `--db <path>`, `--question <id>`, `--harness <name>`, `--skill <name>`, `--session <id>`, `--json`, `--mcp-schema`, `--budget-ms <n>` |
| `insights` | `main.rs` | Report | Run the six compiled v0.8.0 reference insights (`evaluate`) against the selected database. | `--db <path>`, `--json`, `--harness <name>`, `--session <id>` |
| `report` | `main.rs` | Report | Print an Operational Intelligence report (`links`, `activity`, `handoffs`, `tokens`, `decisions`). | `<kind>`, `--format <fmt>`, `--viz`, `--anomaly <kind>`, `--friction`, `--db <path>`, `--rig <rig>`, `--window <w>`, `--from <utc>`, `--to <utc>` |
| `trace` | `main.rs` | Trace | Print trace inputs, source keys, and intermediate calculations for one metric ID. | `--metric-id <id>`, `--db <path>`, `--rig <rig>`, `--window <w>`, `--from <utc>`, `--to <utc>` |
| `assert` | `main.rs` | Governance | Emit an advisory CI verdict: 0 pass, 2 breach, 3 insufficient evidence. | `--db <path>`, `--rig <rig>`, `--window <w>`, `--max-rework-rate <r>`, `--max-idle-rate <r>` |
| `issue-draft` | `main.rs` | Governance | Draft local Markdown issue describing observed fleet operational debt. | `--db <path>`, `--metric <m>`, `--usd-per-million <val>`, `--publish`, `--repo <owner/repo>` |
| `dashboard` | `extensions.rs` | Cockpit | Open the connected web studio, 6-screen interactive terminal cockpit, or export offline HTML. | `--db <path>`, `--rig <rig>`, `--window <w>`, `--serve <HOST:PORT>`, `--site-dir <DIR>`, `--html [path]`, `--once`, `--auto-ingest` |
| `ui` | `extensions.rs` | Cockpit | Open the interactive terminal cockpit for an explicit window. | `--db <path>`, `--rig <rig>`, `--window <w>`, `--once`, `--auto-ingest` |
| `ask` | `extensions.rs` | Question | Answer a supported natural language fleet question via semantic intent matching. | `[query]`, `--question <q>`, `--db <path>`, `--baseline <path>`, `--window <w>`, `--format <text\|json>`, `--list-intents`, `--no-refresh` |
| `simulate` | `extensions.rs` | Analysis | Run deterministic historical what-ifs over a canonical decisions report (`simulate topology`). | `topology`, `--db <path>`, `--rig <rig>`, `--window <w>`, `--scenario <path>`, `--remove <seats>`, `--replacement-seat <seat>`, `--direct-handoffs` |
| `portfolio` | `extensions.rs` | Analysis | Aggregate explicitly mapped, independently ingested analytics databases across rigs. | `--sources <path>`, `--source-dir <dirs>`, `--from <utc>`, `--to <utc>`, `--format <fmt>`, `--pending-threshold-secs <sec>` |
| `materialize` | `extensions.rs` | Cache | Refresh the canonical, explicitly scoped Nao projection cache. | `--db <path>`, `--rig <rig>`, `--window <w>`, `--from <utc>`, `--to <utc>` |
| `export` | `extensions.rs` | Cache | Export a scrubbed, self-contained offline visualization. | `--db <path>`, `--rig <rig>`, `--window <w>`, `--format <fmt>`, `--output <path>` |
| `init-nao` | `extensions.rs` | Cache | Create a Nao snapshot scaffold and report integration status. Existing directories are preserved. | `--db <path>`, `--output`/`--target <path>` |


