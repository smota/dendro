# Dendro v0.10.0

Dendro v0.10.0 updates local ingest and replay, Windows storage recovery, and access controls for the Connected Web Studio.

## OpenRig 0.7 contract

Dendro classifies an OpenRig SQLite source before it writes facts. The classes are supported, additive, drifted, and unsupported. A missing required table or column, or a required column with the wrong type, causes a refusal before facts are written. Additive sources still ingest. Drifted sources still ingest with a warning unless you set `DENDRO_OPENRIG_CONTRACT=strict`.

Dendro counts a handoff once when both an event and a transition describe it. Stateless seat activity pings remain distinct from unknown event types. The operator status line reports the contract class, rig version, migration, unknown events, dropped records, and a short reason.

## Local ingest, Studio, and Windows recovery

- Improve Codex tool discovery and connector field fidelity. Seal session links before publishing facts, and commit an ingest batch and its state in one transaction.
- Add access controls to the local Connected Web Studio. Open the private launch file printed by the CLI to start an authenticated Studio session. See the [Studio launch instructions](ARCHITECTURE.md#45-connected-web-intelligence-studio) and the [optional native telemetry guide](native-product-telemetry.md).
- Improve Windows schema-5 staging, publication, and rollback diagnostics. Dendro cleans up its own empty spill and extension directories on normal close. Unexpected nonempty directories remain available for inspection.
- Restore the [Dendro goal board](BACKLOG.md) and [LikeC4 architecture model](architecture/likec4/README.md).

## Release validation

The recovery and documentation changes passed Windows verification. The optimized Overview check exceeded its 50 ms limit on both the tested feature branch and untouched development. The maintainer waived that timing gate for v0.10.0. The maintainer also waived native Windows cross-volume proof for this release. The hosted cross-volume fixture refused the runner volume with an ancestor ownership error. The benchmark threshold and filesystem admission checks still apply in the code.

## Source basis

The candidate uses development commit 49354a26c353daa36df9bde5fc51a2411d351103 plus the release notes. The previous published release is v0.9.1.
