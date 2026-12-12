# Premise attestation: is the evidence behind this conclusion untampered?

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-12

## Spark

Two subsystems each answer half of "can I trust where this came from?":

- **derivation lineage** (`AletheiaDB::upstream_lineage`, Issue #3371) names
  every fact version a conclusion was derived from, transitively;
- the **provenance hash chain** (`AletheiaDB::verify_entity_chain`,
  Issue #3351) proves that one entity's stored history still matches what was
  sealed at commit.

They have never met. `verify_chain` answers "is the whole database intact?",
which is too coarse: one forged bystander fails it for every conclusion.
`verify_entity_chain` answers it for one entity, but an agent would have to
walk the lineage closure itself, verify each entity, check that the exact
pinned version (not just the entity) was sealed, and decide what "pending"
means. Nobody does that, so no conclusion can be cited with a proof that its
evidence was not edited after the fact.

## API

`src/experimental/reasoning/premise_attestation.rs`, behind
`semantic-reasoning` (next to the other lineage compositions).

```rust
let root = db.node_lineage_ref(summary).ok_or("no live version")?;
let report = db.attest_premises(&PremiseAttestationQuery::new(root).with_max_depth(8))?;
match report.verdict {
    AttestationVerdict::Intact => { /* cite report.chain_head as the anchor */ }
    AttestationVerdict::Incomplete => { /* report.unvouched(), report.lineage_truncated */ }
    AttestationVerdict::Tampered => { /* report.tampered() names the forged facts */ }
}
```

Nothing is written. Requires `ChainConfig::enabled`; otherwise
`FAILED_PRECONDITION` (the same error `verify_chain` returns).

## Rule (the spec)

1. **Facts.** The root version at depth 0, then its upstream lineage closure
   under the query's `LineageQueryOptions` (depth, limit, `AS OF`),
   breadth-first. The root must exist and belong to its entity, else
   `NOT_FOUND`.
2. **Seal.** For each fact version: `Sealed { seq }` if the chain holds a leaf
   for that exact `(kind, id, version)`; else `PredatesChain` if its commit
   wallclock is before the chain's genesis; else `Pending` (the background
   sealer has not reached it).
3. **Integrity.** Each distinct entity is checked once with the chain's
   entity-scoped verify: `Verified { transactions_checked }`, `NotInChain`
   (nothing sealed to recompute), or `Broken { earliest_broken_seq, reason }`.
4. **Verdict.** `Tampered` iff any check is `Broken`. Else `Intact` iff every
   fact is `Sealed` and `Verified` and the closure was not truncated. Else
   `Incomplete`.
5. **Anchor.** The chain head is read after every check, so every reported
   `seq <= chain_head.seq`, and `verify_chain_against(&chain_head)` later
   proves the chain still extends the attested state.

Properties pinned by tests:

- `verdict_of` equals its definition and is order-independent (proptest).
- Monotone: adding a broken fact always yields `Tampered`; adding a vouched
  fact never changes the verdict (proptest).
- End to end over random lineage DAGs (proptest): untouched, every root is
  `Intact` and attests exactly its ancestor set; after forging one stored
  version, exactly the roots whose closure contains it are `Tampered`, and
  `tampered()` names only the forged fact.
- A forged bystander outside the closure leaves it `Intact` even though
  `verify_chain` fails.
- A superseded or retracted premise is still vouched for at its pinned version.

## Core changes (additive)

- `EntityIndex::sealed_record(kind, id, version)` and
  `ProvenanceChain::sealed_seq(kind, id, version)`: which sealed transaction
  binds one exact version. O(versions of the entity), under the sealer's
  existing `inner` mutex.
- Two `pub(crate)` accessors on `AletheiaDB` in `src/db/chain.rs`
  (`chain_sealed_seq`, `chain_genesis`), compiled only with
  `semantic-reasoning`.

No new lock, no lock-order change, no on-disk format change. The
`historical` read guard used to read commit times is released before any chain
call, because the chain's entity check takes `historical` itself.

## Cost

One upstream closure, one `historical` read guard, one seal lookup per fact,
one entity-scoped chain check per distinct entity (each O(versions of that
entity)). No benchmark: this is an audit call, not a hot path.

## Not done (next)

- An MCP tool. Held back until #3995 (experimental tools listed but dead in
  shipped builds) is decided; the tool would be reader class.
- Attesting an `AS OF` *version* view (the closure already honors `as_of`;
  the integrity check is always against the current chain).
