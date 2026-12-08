# Shared export contracts

Dendro pins the C1b `fact-export-v1` schema and replay vectors to the commit
`66144aff71d569f47592dfb5bb73320fd825dcec` merged in
[agent-otel-bridge PR #38](https://github.com/smota/agent-otel-bridge/pull/38).
The [snapshot specification](fact-export-v1/SNAPSHOT.md) retains its original
candidate status text. The merge commit and digests identify the adopted bytes.

| Pin | SHA-256 |
| --- | --- |
| Contract digest (`SHA256SUMS`) | `5ab107692556a5aea269ad531900a0901d70a84b514b11852af96cfe20586a5c` |
| Canonical schema | `ff9f783d4f96d405ebc26977854a126c96f33f06cf6c06ab41415b11e9225a7d` |

The [fact bundle](fact-export-v1/) contains the snapshot specification, seven
table schemas, 30 replay vectors, digest inventories, and the upstream Python
checker. The vendored `fact-export-v1/` files come from Git blobs at the pinned commit. The
[Apache-2.0 license](fact-export-v1/LICENSE) comes from the source repository
root at that commit. The separately pinned [C1a contract](link-id-v1/SPEC.md)
defines session link IDs, digests, and vectors.

## Verify the fact bundle offline

Run the upstream checker from the Dendro repository root.

```sh
python -I docs/contracts/fact-export-v1/check_fact_vectors.py
```

Expect 7 schemas, 30 vectors, 162 replay steps, and the two SHA-256 values
above. The checker verifies the file inventories and compares each vector's
status, cursor, coverage, and active tables. The vectors use
`canonical_json_rows` transport. D4b publication of Parquet snapshots and
interoperability with the Enterprise importer require a separate check.
