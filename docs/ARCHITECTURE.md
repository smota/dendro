# Dendro System Architecture Blueprint

Status: **Canonical vNext Architecture Blueprint**  
Engine: **DuckDB 2.0.0 LTS (`~1.20000.0`, storage version 69)**  
Product Schema: **Schema 5 (`MIGRATION_V5_TARGET_SCHEMA_VERSION = 5`)**  
Reference Standard: `DESIGN.md`, `ADDENDUM-DUCKDB2-AND-INTELLIGENCE.md`
LikeC4 Model: [`docs/architecture/likec4/`](architecture/likec4/README.md) (keep in sync alongside ADRs when boundaries, runtime paths, or privacy controls change)

---

## 1. Design Principles

Dendro is a local-first AI Fleet Intelligence engine written in **Rust**.

- **Operational Intelligence is the evidence layer:** Dendro measures seats, handoffs, tool loops, token accounting, and delegation graphs across local agent runs.
- **Fleet Governance stays with the operator:** Dendro computes evidence, advisory diagnostics, and anomaly indicators. It never autonomously alters agent prompts, kills sessions, or modifies execution routing.
- **Strict Privacy Boundaries:** No user prompts, agent thoughts, response texts, arguments, or secrets (`sk-`, `ghp_`, Bearer tokens) are persisted to DuckDB or exported to dashboards.
- **Single-Owner Concurrency:** In the current runtime, `dendro run` and `dendro watch` acquire the database lock via `run_locked_with_manifest`, Studio (`connected_web.rs`) reads `dendro.duckdb` directly via `ReadRequest::open` / `AccessMode::ReadOnly`, and Nao (`extensions.rs`, `semantic.rs`) reads via `ReadRequest` and—when `materialize` runs or `ask` hits an initialized store with supplied scope or a missing/stale cache (unless `--no-refresh` is set)—publishes a replacement selection via staged writes on Windows/Linux (`semantic::refresh_request`) or refreshes directly on other platforms. The `dendro serve` daemon provides a separate, optional role-token-authenticated JSON IPC path over its configured DuckDB file; raw SQL injection and unauthenticated network exposure are rejected by design.

---

## 2. Four-Domain Architecture & Domain Topology

Dendro connects execution evidence across five domains. OpenRig integration correlates those records to the operator’s fleet topology (with standalone AgentFlow and Meshloop adapters proposed):

```
┌────────────────────────────────────────────────────────────────────────┐
│                        DENDRO FLEET INTELLIGENCE                       │
│                                                                        │
│   ┌─────────────────────┐               ┌───────────────────────────┐  │
│   │    Model Domain     │               │      Harness Domain       │  │
│   │  Invocations (I01)  │               │    Capabilities (I06)     │  │
│   │    Tokens (I02)     │               │  Context Pressure (I07)   │  │
│   │  Inclusive (I03)    │               │     Tool Loops (I08)      │  │
│   │     Cost (I04)      │               │   Trajectory Vortex (I22) │  │
│   │  Routing Sim (I25)  │               │    Schema Drift (I23)     │  │
│   └──────────┬──────────┘               └─────────────┬─────────────┘  │
│              │                                        │                │
│              └───────────────────┬────────────────────┘                │
│                                  │                                     │
│   ┌──────────────────────────────┴──────────────────────────────┐      │
│   │             Coordination & Lineage Domain                   │      │
│   │  Delegation Chains (I09) · Duration (I10) · Queue (I12)     │      │
│   │      Acceptance (I19) · Descriptive Comparison (I21)        │      │
│   └──────────────────────────────┬──────────────────────────────┘      │
│                                  │                                     │
│   ┌──────────────────────────────┴──────────────────────────────┐      │
│   │             Environment & Security Domain                   │      │
│   │  Placement (I13) · Resources (I14) · Effects (I15)          │      │
│   │  Isolation (I16) · Authority (I17) · Blast Radius (I24)     │      │
│   └──────────────────────────────┬──────────────────────────────┘      │
│                                  │                                     │
│   ┌──────────────────────────────┴──────────────────────────────┐      │
│   │  Platform Integration (OpenRig; AgentFlow/Meshloop proposed)│      │
│   │  Rig/Seat Binding, Queue Handoffs, AgentFlow-format Evidence│      │
│   └─────────────────────────────────────────────────────────────┘      │
└────────────────────────────────────────────────────────────────────────┘
```

1. **Model Domain:** Token accounting (`cache_read`, `cache_write`, `input_uncached`, `output_tokens`, `reasoning`), call frequency, provider pricing tiers, and counterfactual model routing simulation.
2. **Harness Domain:** Capabilities, tool invocations, loop detection, heterogeneous envelopes via `VARIANT`, and behavioral vortex trajectory analysis.
3. **Coordination & Lineage Domain:** Inter-agent delegation graphs, queue item lifecycles, wall-clock concurrency, and work acceptance yields.
4. **Environment & Security Domain:** Host resource footprint (CPU, RSS, disk I/O), sandboxing posture, permission boundaries, credential scrubbing, and security blast radius.
5. **Platform Integration (OpenRig shipped; AgentFlow, Meshloop proposed):** OpenRig SQLite integration correlates raw harness sessions with orchestrator roles, seats, missions, and queue items, and classifies AgentFlow-format seat evidence; standalone AgentFlow and Meshloop connectors remain proposed.

---

## 3. Storage Layer: Schema 5 & DuckDB 2.0.0 LTS

Dendro analytics uses **DuckDB 2.0.0 LTS** (`~1.20000.0`, storage version 69) with product schema target **Schema 5** (`MIGRATION_V5_TARGET_SCHEMA_VERSION = 5`).

### 3.1. Canonical Schema 5 Tables
The storage engine maintains the following authoritative canonical tables:

1. **`harness_envelope` (Schema 5 New):**
   Stores heterogeneous harness metadata using native DuckDB `VARIANT` sub-columns.
   Columns: `observation_id VARCHAR PRIMARY KEY`, `harness VARCHAR NOT NULL`, `harness_version VARCHAR NOT NULL`, `captured_at TIMESTAMP NOT NULL`, `envelope_shape VARIANT`.
   Unknown keys are dropped or HMAC-masked. Depths $> 8$ or sizes $> 4096$B are rejected.
2. **`_dendro_tripwire_outbox` (Schema 5 New):**
   Transactional outbox for active operational tripwires (`I22`).
   Columns: `id VARCHAR PRIMARY KEY`, `insight_id VARCHAR NOT NULL`, `subject_key VARCHAR NOT NULL`, `turn_k BIGINT NOT NULL`, `watermark BIGINT NOT NULL`, `payload_kind VARCHAR NOT NULL`, `created_at TIMESTAMP NOT NULL`, `dispatched_at TIMESTAMP`.
   Populated by an $O(1)$ statement trigger on write; processed asynchronously post-commit.
3. **`harness_trajectory` (Schema 5 New):**
   Vector sketches of capability and outcome state transitions.
   Columns: `observation_id VARCHAR PRIMARY KEY`, `harness VARCHAR NOT NULL`, `native_session VARCHAR NOT NULL`, `turn_k BIGINT NOT NULL`, `trajectory_vector FLOAT[32] NOT NULL`, `created_at TIMESTAMP NOT NULL`.
   Distance measured via exact `array_cosine_distance`.
4. **`_dendro_pricing_tiers` (Schema 5 New):**
   Operator-pinned model pricing profiles for counterfactual simulation (`I25`).
   Columns: `tier_id VARCHAR PRIMARY KEY`, `profile_pin VARCHAR NOT NULL`, `cohort_pin VARCHAR NOT NULL`, `currency VARCHAR NOT NULL`, `input_rate DOUBLE`, `output_rate DOUBLE`.
5. **`_dendro_redacted_diagnostics` (Schema 5 New):**
   Curated diagnostic taxonomy and remediation hints indexed for incremental full-text search.
   Columns: `diagnostic_id VARCHAR PRIMARY KEY`, `category VARCHAR NOT NULL`, `redacted_label VARCHAR NOT NULL`, `remediation_hint VARCHAR NOT NULL`, `updated_at TIMESTAMP NOT NULL`.
6. **`usage_facts`:**
   Atomic token consumption, reasoning output, cache efficiency, and source attribution per turn.
7. **`tool_facts`:**
   Tool execution records, category classification, failure tracking, and hashed input fingerprints.
8. **`message_facts`:**
   Message direction, role, turn sequences, and modality indicators (without prompt/response text).
9. **`identity_facts`:**
   Deterministic correlation between native harness session IDs and rig/seat identities.
10. **`activity_facts`:**
    Agent activity states (`active`, `idle_with_work`, `idle_without_work`, `waiting_on_human`).
11. **`queue_facts`:**
    Durable queue item lifecycles, handoff pairs, recovery events, and mission linkages.
12. **`skill_facts`:**
    Declared vs invoked skill evaluation per seat.
13. **`security_facts`:**
    Explicit security observations: tool authorizations, permission grants, and sandbox boundaries.
14. **`session_edges`:**
    Directed parent-child session relationships (`spawn`, `delegate`, `handoff`, `return`, `join`, `retry`).
15. **`process_identities`:**
    Operating system process metadata (PID, executable name, platform, isolation hint, start time).
16. **`process_samples`:**
    Periodic resource consumption snapshots (CPU time, RSS bytes, disk I/O).
17. **`file_source_baselines`:**
    Cryptographic and inode baselines for incremental ingestion and sealed replay verification.
18. **`warnings`:**
    Structured record of format anomalies, missing headers, or unrecognized logs.
19. **`dendro_meta`:**
    Database metadata storing the active `schema_version` and encryption/pseudonymization `key_id`.
20. **`dendro_semantic_state`:**
    Cache invalidation flag used to signal when Nao views require materialization.

### 3.2. Per-Batch Transactional Atomicity & Crash-Boundary Replay (`MTN-20 / D4a`)
Every per-file ingestion batch (streaming JSONL/Markdown harness logs in `crates/dendro-connectors/src/stream.rs` and verified export bundles in `crates/dendro-connectors/src/exports.rs`) and every per-snapshot OpenRig ingest (`ingest_openrig` in `crates/dendro-connectors/src/ingest.rs`) is persisted through `AnalyticsStore::commit_ingest_batch` inside **one** DuckDB transaction:
- **All-or-Nothing Batch Commit:** A single transaction writes the file baseline (`file_source_baselines`), cumulative counters (`codex_counters`), usage rows (`usage_facts`) and model overlays, tool rows (`tool_facts`) and categories/settlements, message rows (`message_facts`), skill rows (`skill_facts`), session lineage edges (`session_edges`), security events (`security_facts`), session link facts and fallback retirements (`session_facts`), warnings (`warnings`), and finally the file watermark (`source_files`) and incremental reader checkpoint (`dendro-internal:reader:<source_id>:<generation>`). For OpenRig snapshots, `store.with_openrig_fact_batch` wraps row-provenance updates (`openrig_row_records`), mutable-source disclosures (`mutable_source_disclosures`), OpenRig fact tables (`identity_facts`, `activity_facts`, `queue_facts`, `skill_facts`, `seat_roles`, `destination_snapshots`), and `commit_ingest_batch` (writing the `source_files` revision watermark last) in one transaction.
- **Watermark Ordering & Per-Batch Completeness Guarantee:** Whatever a committed watermark covers is already durable in that batch's transaction. The `source_files` watermark and reader state advance at the end of the same transaction as the facts they cover—never in a separate earlier or later transaction—and `source_files.native_session` plus the reader-marker session are written on every batch once known (from batch 1 onwards, never overwritten with `NULL` or `''` on single-session sources). Any failure or crash before `tx.commit()` rolls back every fact family, warning, and watermark mutation for that batch.
- **Per-Batch `session_facts` Persistence, Sticky Conflict Latch & Resume Seeding:** When `ReadLimits` split a file pass into multiple bounded batches, every batch persists all `session_facts` observed up to its committed watermark together with the sticky `header_conflict` latch, while the final batch recomputes the final link decision for the pass. Intermediate multi-batch states are safe because each committed state reflects the exact lines covered by its watermark: a later conflicting session header can only flip a session row from linked to `'unlinked'` (never `'unlinked'` to linked), and the D3 `session_facts` upsert (`ON CONFLICT (source_key) DO UPDATE`) enforces that sticky one-way transition. On a resumed pass (`!reset_generation && prefix_end > 0`), in-memory per-pass session state (`header_conflict` via `source_has_header_conflict` and existing session rows via `source_session_facts` / `source_native_session`) is seeded from the store before scanning so a resumed pass reaches the exact same final state as an uninterrupted pass.
- **Bounded-Memory Staging Appenders inside Transactions:** High-volume `usage_facts` and `tool_facts` batches use connection-scoped temporary staging tables (`CREATE TEMP TABLE usage_stage` / `tool_stage`) whose creation (`CREATE TEMP TABLE`) and drop (`DROP TABLE`) are transactional inside `tx`, populated via `tx.appender(...)`, followed by `INSERT INTO ... SELECT ... FROM *_stage ON CONFLICT (source_key) DO NOTHING; DROP TABLE *_stage;`. This preserves both the 1 GB refresh memory cap (`SET memory_limit='1GB'` on store open and bulk ingest) and full transactional rollback on abort.
- **Intentional Separate Writers:** Outside per-file and per-snapshot `commit_ingest_batch` transactions, four bounded operations intentionally commit in their own transactions: (1) staged root-discovery and unreadable-file warnings (`source <name> missing`, `native_entry_unreadable`, `native_file_unreadable`, `export_discovery_failed`) in `ingest.rs`; (2) export refusal warnings (`ExportRefused` and post-batch returned warning notes) in `ingest.rs` / `exports.rs` when an export file is refused without advancing a watermark; (3) live watch process resource sampling via `AnalyticsStore::commit_process_samples` (`process_identities` and `process_samples`); and (4) post-loop OpenRig seat-lifetime reconciliation via `AnalyticsStore::replace_seat_bounds`.
- **Crash-Boundary Replay Guarantee:** Re-running ingestion after an interrupted or failed batch resumes from the last committed `source_files` byte watermark and `ReaderState`, producing the exact same database state (identical row counts, primary keys, watermarks, and fact payloads, with zero lost or duplicated facts) as an uninterrupted pass.

---

## 4. Advanced Analytical Subsystems

### 4.1. Graph Engine (`lineage_graph_v1`)
Lineage analysis includes an optional library-level DuckDB SQL:2023 Property Graph helper (`duckpgq` in `lineage_graph_v1`):
- Enabled in the optional helper via `SET active_grammar_extensions = ['duckpgq'];`.
- Defines property graph projections over `session_edges` and `security_facts`.
- **Evidenced-Only Invariant:** Traversal filters strictly on `status = 'evidenced'`. Edges with status `absent`, `truncated`, or `conflict` are ineligible for reachability.
- **Fixed Traversal Directions:**
  - Parent $\to$ Child: `spawn`, `delegate`, `delegate_existing`, `handoff`.
  - Child $\to$ Parent: `return`, `join`.
  - Prior Attempt $\to$ Later Attempt: `retry`.
- **Hop Ceiling:** Graph walks are bounded by an 8-hop limit to ensure real-time response.
- **Active Rust Path (`I24`):** The shipped `I24` entry point (`crates/dendro-core/src/insight_v1/reference/i24_blast_radius.rs`) imports `lineage_graph_v1::i24_blast_radius`, which calls the in-memory Rust walker `lineage_graph_v1::blast_radius` rather than the optional `duckpgq` loader.
- **Non-Claim:** Structural reachability measures dependency exposure, not inherited security authority.

### 4.2. Retrieval Subsystem (`retrieval_v1`)
Consists of three complementary mechanisms:
1. **Exact Vector Cosine Distance:** Calculates exact cosine similarity on `FLOAT[32]` vectors stored in `harness_trajectory` using `array_cosine_distance`. Experimental on-disk HNSW is not used for canonical state.
2. **Incremental Full-Text Search (`fts`):** Indexes curated diagnostic classes in `_dendro_redacted_diagnostics` via `PRAGMA create_fts_index(..., incremental := 1)`. User text is never indexed.
3. **DuckLake 1.1 Local Partitions:** Enables exporting immutable, pseudonymized Parquet partitions to a local export directory for cross-fleet analysis without network exposure.

### 4.3. Typed IPC Daemon (`dendro serve`)
Dendro provides a separate, optional typed-IPC boundary via `dendro serve`:
- When running, `dendro serve` handles typed capability RPC queries as role-token-authenticated JSON over a Unix domain socket (`0700`) on Linux/macOS or a Windows Named Pipe (`\\.\pipe\LOCAL\dendro-quack`), opening its configured DuckDB file for typed reads and appends rather than using native selected storage.
- Normal CLI `run`/`watch` writes (`main.rs`) use `run_locked_with_manifest`, Studio (`connected_web.rs`) reads `dendro.duckdb` directly via `ReadRequest::open` / `AccessMode::ReadOnly`, and Nao (`extensions.rs`, `semantic.rs`) reads via `ReadRequest` and—when `materialize` runs or `ask` hits an initialized store with supplied scope or a missing/stale cache (unless `--no-refresh` is set)—publishes a replacement selection via staged writes on Windows/Linux (`semantic::refresh_request`) or refreshes directly on other platforms.
- Unauthenticated loopback TCP is strictly prohibited.
- Authorization is enforced by role-token checks (`Cli`, `Tui`, `Http`, `Nao`, `Hook` HMAC-SHA256 tokens) and Unix socket (`0700`) permissions on POSIX rather than OS peer identity. Client processes cannot execute raw SQL statements over IPC.

### 4.4. Advisory & Pre-flight Engine (`dendro advise`)
The advisory subsystem evaluates fleet operational health across four core questions:
1. `model_cohort_baseline`: Token and cost comparability across harness versions and models.
2. `skill_effectiveness_audit`: Verification of declared vs loaded vs verified effective skills.
3. `delegation_loop_risk`: Detection of cycles and excessive retry loops in subagent delegation.
4. `environment_readiness`: Assessment of process placement and isolation hints.
- **Warm Budget:** Answers are computed within a warm $p95 \le 15\text{ ms}$ budget. If the budget is exceeded, `advisory_budget_exceeded` is returned rather than partial advice.
- **Structured Uncertainty:** Encoded via the `AdviseUncertainty` enum (`sample_below_minimum`, `missing_denominator`, `noncomparable_mix`, `counterfactual_only`, `stale`).
- **Strictly Advisory:** Results are pull-only operator metadata; they are never injected into live agent context windows.

### 4.5. Connected Web Intelligence Studio

The browser studio presents the local evidence engine through a loopback server:

```sh
dendro dashboard --serve --site-dir ./site
```

The command serves the studio and typed JSON presentation endpoints on loopback only (`127.0.0.0/8`, `localhost`, or `[::1]`); wildcard and external binds are refused. Use `--serve` without an address, or `--serve auto`, to let Studio choose the bind address (port `8080`). On Linux and Windows, this default automatic selection draws a fresh random address in `127.0.0.0/8`, excluding `127.0.0.1`, from the OS CSPRNG and fails closed if randomness is unavailable. Explicit addresses are preserved; `localhost` resolves to `127.0.0.1`, and launch URLs use the numeric bound IP. Other platforms, including macOS, select `127.0.0.1` automatically because arbitrary loopback aliases may require setup. The native private-file layer currently refuses macOS launch-file creation (`macos_private_create_not_admitted`); the address fallback does not bypass that gate. This presentation interface is distinct from the trusted daemon's local IPC. Browser payloads follow the same zero-content privacy boundary as reports.

Each launch draws a fresh 256-bit key from the OS CSPRNG. Separate HMAC-SHA256 capabilities authenticate the one-time browser launch and subsequent session; verification uses the HMAC crate's constant-time tag comparison. The CLI prints only the path to an exclusively created owner-only launch HTML file beside the database (Linux mode `0600`, Windows private DACL, inside a verified private directory). Open that file in a browser and follow its link. A successful exchange consumes the launch capability, removes the file, and sets a host-only `HttpOnly; SameSite=Strict; Path=/` session cookie. A minimal same-origin interstitial replaces the capability URL with the studio URL. No secret is printed or logged. Restart the command to issue a new launch capability; prior session tokens no longer authenticate. A non-private database directory fails closed with an owner-only-directory error: use an owner-controlled directory with Unix mode `0700` or a private Windows DACL. Studio does not change existing directory permissions. Startup failures, Ctrl+C/shutdown, and server cancellation explicitly remove the launch file; Drop remains a fallback. Creating a new launch file removes stale regular `studio-launch-<16 hex digits>.html` files beside that database, preserving symlinks, directories, and unrelated names. Abrupt termination such as SIGKILL can leave an expired file until the next launch.

Every `/api/*` request, including SSE, requires that session cookie. All static files also require it because HTML may embed snapshot data. Requests must carry exactly the bound loopback IP authority and port in `Host`; a supplied `Origin` must exactly match `http://<bound-authority>`. Cross-site/same-site fetch metadata is refused outside the one-time launch exchange. Missing or incorrect credentials return `401`, an incorrect Host returns `421`, and a cross-origin Origin returns `403`, before any data query or file read. Responses disable caching, referrer disclosure, MIME sniffing, and framing; the server grants no cross-origin CORS access. At most 64 connections are handled concurrently, including long-lived SSE streams; excess connections wait in the operating system's listener backlog. Header reads remain bounded to 16 KiB and five seconds.

The cookie has no `Domain` attribute and expires with the browser session, but browsers scope cookies to an IP/host, **not a port**. The port in its name does not isolate it. Random automatic loopback selection on Linux and Windows prevents ordinary services reached at `127.0.0.1` from receiving this cookie; it is a mitigation, not an access-control boundary between local processes. A service reached by the browser on another port of the selected random IP (including a service listening on a wildcard address) can still receive the bearer cookie. With an explicit `127.0.0.1`, `localhost`, or `[::1]` bind, and with the macOS address fallback if native launch-file support is admitted, this cross-port exposure remains on the shared loopback host. If the operator visits another local user's service on that host, it can receive the session cookie and replay it to Studio for the rest of the server launch. `HttpOnly`, `SameSite`, Host/Origin checks, and the cookie name's port do not prevent receipt by that server or manual replay with matching headers. Restarting Studio invalidates the token; it does not retroactively protect disclosed data. An already-compromised same-user process is also outside this browser isolation boundary.

| Endpoint | Role |
| --- | --- |
| `/api/query` | Query projections for summaries, rows, insights, and groupings. |
| `/api/events` | Server-Sent Events invalidation stream that prompts a view refresh. |

The **Time Machine** resolves calendar presets and custom date ranges into UTC query bounds. Date-only custom end dates include the selected day; timestamp intervals remain half-open. The selected period travels across connected views. CLI relative windows retain their recorded-data anchoring and `window_resolution` disclosure.

| Surface | Representation | Operator use |
| --- | --- | --- |
| **Living Growth Rings** | `time_buckets` across Model, Harness, Coordination, and Environment. | Locate a change and follow Story Highlights into an investigation. |
| **4-Layer Stack X-Ray** | `xray_lanes` in swimlane or 3D isometric view (`⌘E`). | Trace relationships across execution layers. |
| **Dimension Explorer** | `groupings` over the selected view's available dimensions. | Pivot by harness, capability, date, workspace, or outcome. |
| **5-Layer Capability & Execution Intelligence** | `capability_intelligence`: `tool_families`, `primitives`, `skills`, `mcp`, `hooks`. | Compare available capabilities with observed execution. |

Capability intelligence spans **Tool Families**, **Harness Primitives**, **Skills**, **MCP Servers & Tools**, and **Lifecycle Hooks & Guardrails**. The behavioral families are Shell / Exec, Read / Inspect, Edit / Patch, Search / Grep, Subagent Spawn, MCP Call, Skill Load, Web / Fetch, Task / Queue, and Governance / Gate. Skill declarations and invocations remain distinct.

#### Analytical sources

Reference projections use `v_trajectory_vortex`, `v_schema_drift`, `v_authority_blast_radius`, and `v_counterfactual_routing`. These provide trajectory distance, versioned envelope drift, evidenced graph reachability, and operator-pinned routing simulations. The retrieval and graph sections above define their analytical contracts.

For live windows without materialized reference rows, connected projections can use labeled heuristics over tool, usage, message, and session-edge facts. A heuristic retains its own method and assumptions; it does not acquire the reference calculation's meaning. Dependency reachability describes exposure, and routing results remain simulations under operator control.

Offline semantic materialization has separate scope rules. The domain views `v_message_mix`, `v_subagent_lineage`, `v_security_posture`, and `v_process_resources` are all-time aggregates with snapshot window labels. The compatibility views `v_mission_token_burn`, `v_handoff_rework_analysis`, `v_seat_idle_ranking`, and `v_executive_governance` filter the materialized interval. See [Nao & Semantic Queries](NAO_SEMANTIC.md) for the complete contract.

---

## 5. Reference Insights Registry (`I01`–`I25`)

Dendro defines 25 catalog insights (`I01`–`I25`) across five domains (`Model`, `Harness`, `Coordination`, `Environment`, `Security`); Studio calls `evaluate_catalog` (`I01`–`I25`) while CLI/TUI `insights` calls `evaluate` (the 6-entry v0.8.0 reference set):

| ID | Identifier | Domain | Core Meaning |
|:---|:---|:---|:---|
| **I01** | `model.invocations` | Model | Distinct evidenced model invocations. |
| **I02** | `model.tokens` | Model | Cache reads, cache writes, fresh input, and output; reasoning is detail within output. |
| **I03** | `model.tokens.inclusive` | Model | Subgraph token consumption including downstream subagents. |
| **I04** | `model.cost` | Model | Verified financial expenditure from recorded currency or pinned tiers. |
| **I05** | `model.configuration_divergence` | Model | Divergence between declared and observed model parameters. |
| **I06** | `harness.capability_funnel` | Harness | Ratio of invoked capabilities to declared/loaded capabilities. |
| **I07** | `harness.context_pressure` | Harness | Ratio of active context window to declared context limits. |
| **I08** | `harness.tool_loops` | Harness | Repetitive failure episodes within bounded time windows. |
| **I09** | `harness.delegation_chains` | Harness | Multi-hop agent handoff chains and return friction. |
| **I10** | `work.duration` | Coordination | Wall-clock execution time and active concurrency. |
| **I11** | `work.shared_allocation` | Coordination | Resource consumption shared across concurrent missions. |
| **I12** | `coord.queue_wait` | Coordination | Time spent waiting in queue before processing begins. |
| **I13** | `environment.placement` | Environment | Host, container, or VM placement distribution. |
| **I14** | `environment.process_resources` | Environment | Operating system CPU, memory, and disk usage. |
| **I15** | `environment.effects` | Environment | System calls and side effects (requires privileged traces). |
| **I16** | `security.isolation` | Security | Process isolation and sandbox boundary enforcement. |
| **I17** | `security.authority` | Security | Authorization consistency across security boundaries. |
| **I18** | `security.redactions` | Security | Scrubbed credential tokens and sanitization events. |
| **I19** | `outcome.acceptance` | Coordination | Ratio of accepted work units to evaluated attempts. |
| **I20** | `outcome.resource_efficiency` | Coordination | Token and cost expenditure per accepted outcome. |
| **I21** | `comparison.descriptive` | Coordination | Stratified comparison across distinct cohorts or windows. |
| **I22** | `harness.trajectory_vortex` | Harness | Vector cosine distance divergence identifying behavioral loops. |
| **I23** | `harness.schema_drift` | Harness | Structural drift in metadata envelopes across harness versions. |
| **I24** | `security.authority_blast_radius` | Security | Downstream session reachability from failed/revoked permissions. |
| **I25** | `model.counterfactual_routing` | Model | Fast-tier counterfactual simulation based on cache bleed inflections. |

### Progressive Disclosure Contract (L0–L3)
All insight results are serialized into a standardized Answer structure:

- **L0:** Status, finding, practical meaning, scope, and missingness.
- **L1:** Assumptions, caveats, and alternative explanations.
- **L2:** Safe evidence keys ($\le 5$) and component version stamps.
- **L3:** Mathematical formula, population definition (`what`, `included`, `excluded`), exclusions, and cutoff timestamps.

Display status maps deterministically into 5 badge tokens: `ok`, `partial`, `insufficient_evidence`, `refused`, and `not_applicable`.
