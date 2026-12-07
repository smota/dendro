# Dendro Documentation Hub

Read your fleet's history and turn it into better decisions with Dendro, the local-first AI Fleet Intelligence studio. Explore execution across models, harnesses, coordination, and environment—from the first signal to the evidence behind it.

Your AI coding clients—**Claude Code, OpenAI Codex, Grok, and Pi**—leave local session history Dendro can read (Codex tool calls are recorded coarsely under a constant name in `crates/dendro-connectors/src/stream.rs:451,621,1862`, and the Google Antigravity `agy` connector is registered as `pending` and not admitted, returning `source_not_admitted` in `crates/dendro-connectors/src/agy.rs:63`). Verified export adapters also support **Cursor, Windsurf, Goose, and Devin**. Fleet orchestration runtimes such as **OpenRig, AgentFlow, and Meshloop** coordinate teams and handoffs across those clients; OpenRig is the built-in runtime integration. The open, extensible architecture lets you bring another client, runtime, or capability mapper.

**[Take the Visual Product Tour →](VISUAL_PRODUCT_TOUR.md)** · **[Start locally: 60-Second Quickstart →](../README.md#quickstart)**

## Discover & Experience Dendro

See the product in action and understand the ideas behind it.

- [Visual Product Tour](VISUAL_PRODUCT_TOUR.md) — Explore the studio, from Living Growth Rings to focused intelligence consoles.
- [Connected Studio Walkthrough](VIDEO_WALKTHROUGH.md) — Watch the [animated preview](assets/dendro-preview.gif) or [full video](assets/dendro-demo.mp4).
- [Capabilities & Intelligence Layers](capabilities.md) — Find the tools for your next fleet decision.
- [Product Philosophy & Narrative](storytelling.md) — How Dendro turns operational evidence into a story you can act on.

## Operate Your Fleet

Bring in your local records, investigate a run, and compare your options.

- [Operator & Adoption Guide](adoption/README.md) — Go from first ingest to a useful investigation.
- [CLI Reference](CLI_R1.md) — Commands, flags, and examples.
- [Conversational Queries & Nao](NAO_SEMANTIC.md) — Ask questions of your recorded fleet history.
- [Counterfactual & Topology Simulation](SIMULATION.md) — Explore alternatives against recorded work.
- [Portfolio Intelligence](portfolio.md) — Compare work across your portfolio.
- [Run Operations](run-operations.md) — Manage ingestion, recovery, and repeatable runs.

## Architecture & Data Reference

Understand how the evidence is collected, organized, and explained.

- [System Architecture Blueprint](ARCHITECTURE.md) — The execution stack, analytical engine, and privacy design.
- [LikeC4 Architecture Model](architecture/likec4/README.md) — Context, container, and ingest-to-insight views with shipped/optional/proposed boundaries (maintained from `development`).
- [Data Flow & Live Sync](ARCHITECTURE_FLOWS.md) — Follow records from source to connected view.
- [Data Dictionary (Schema 5)](DATA_DICTIONARY.md) — Tables, fields, and metric definitions.
- [Offline Fleet Explorer Format](OFFLINE_FLEET_EXPLORER_FORMAT.md) — Standalone analytical report envelope and schema specification.
- [Product Specification](PRODUCT_SPECIFICATION.md) — Operator outcomes, product scope, and release decisions.

## Extend & Contribute

Bring your own stack or help improve Dendro.

- [Bring Your Own Client or Runtime](extensions/README.md) — Connect execution records or extend capability mappings.
- [Supported Export Formats](extensions/formats.md) — Verify schema support and coverage for Cursor, Windsurf, Goose, and Devin exports.
- [Contributing Guide](../CONTRIBUTING.md) — Help add the next component.
- [Maintainer Guide](maintainers/README.md) — Navigate the Rust workspace and quality checks.
- [Release Notes (`v0.9.0`)](RELEASE_NOTES_v0.9.0.md) — See what's new in the connected studio and 5-layer capability matrix.
- [Release Notes (`v0.8.0`)](RELEASE_NOTES_v0.8.0.md) — Storage privacy, lineage, process & security facts, and insights.
