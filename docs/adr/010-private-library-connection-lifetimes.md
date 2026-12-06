# ADR 010: Private library connection lifetimes

- Status: Accepted
- Issue: [#166](https://github.com/smota/dendro/issues/166)

## Context

Private DuckDB scratch directories outlive normal database closes. Removing
them requires an owner that survives every connection, including a clone
returned from a private SQL callback. Generic `PrivateRoot` also represents
persistent user data and cannot delete directories on drop.

## Decision

Private SQL callbacks receive `PrivateConnection`, a restricted SQL view with
no conversion to a raw DuckDB connection. Its `try_clone` returns a
`RetainedPrivateConnection`. Each clone retains the library runtime and any
selected-file custody. SQL on an owned clone uses `with_private_connection`
and the same native verification as the original store.

Migration helpers retain their runtime until their engine connection closes.
Only freshly created library scratch directories get automatic cleanup.
Cleanup releases native pins, removes empty directories without recursion,
and preserves unexpected nonempty contents. It does not sweep previous roots.

## Alternatives

Retaining a raw callback plus documentation cannot enforce clone ownership.
Deleting through generic `PrivateRoot` risks persistent data. Recursive
scratch deletion could remove unexpected contents. These options are rejected.

## Consequences

Callers that require a raw DuckDB reference must use the restricted query
methods instead. Existing internal migration readers keep their private
connection interface. Constructor failures and the final normal close release
owned empty scratch. Hard process termination can still leave scratch behind.
An escaped clone also keeps the database open until that clone closes.
