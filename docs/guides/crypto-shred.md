# GDPR Crypto-Shred — Right-to-Erasure over Bi-Temporal History (Issue #3359)

AletheiaDB is an append-only, bi-temporal store: you cannot physically delete
history without breaking temporal invariants and the tamper-evident provenance
hash chain. **Crypto-shred** reconciles that with the GDPR "right to erasure"
by encrypting the erasable payload under a **per-subject key** and erasing by
**destroying that key**. The ciphertext may remain across every storage tier,
but once the key is gone the payload is **permanently undecryptable** — a
recognized crypto-shredding approach to erasure.

This guide covers how to designate an erasure subject and erase it via the
`aletheia` CLI, the signed attestation you get back, and — importantly — the
**honest limits** of what crypto-shred does and does not erase.

> Admin-only operation. Designation and erasure are privileged, irreversible
> operations. On the CLI they run in a local-admin context (the same trust
> level as `backup` or `keys rotate`). On the MCP / HTTP server surfaces they
> are gated to the **admin** role (see [security-quickstart.md](security-quickstart.md)).

## Concepts

- **Erasure subject** — a caller-designated grouping of one or more entities
  and/or specific property keys under a single **subject id**. It is the unit
  of erasure. Crypto-shred is **caller-driven**: there is no automatic PII
  discovery — you decide what belongs to a subject.
- **Designation target** — one entry in a subject's designation:
  - a **whole node** or **whole edge** (seals all of its non-reserved property
    keys), or
  - **specific property keys** of a node or edge (seals only those keys).
- **Sealed envelope** — at the single write choke point, a designated value is
  replaced with a self-describing encrypted envelope. Every tier (hot RAM,
  WAL, cold storage, checkpoints, backups) then carries only ciphertext.
- **Erasure** — destroying the subject's key material. After erasure the sealed
  envelopes can never be decrypted again, even with the master key.
- **Attestation** — a signed, content-free proof that a subject was erased.

**Prerequisite: encryption must be configured.** Crypto-shred builds its
per-subject keys from the database's encryption key provider. A database opened
without encryption cannot designate a subject — the command fails cleanly.
Configure encryption with an `ALETHEIADB_CONFIG` TOML that enables a key
provider (see [security-quickstart.md](security-quickstart.md) and the
encryption guides).

## CLI

The `aletheia` CLI exposes two verbs, available when built with the
`audit-export` feature (on by default). Both open the database via
`ALETHEIADB_CONFIG` (a TOML that can enable encryption) or
`ALETHEIADB_DATA_DIR`.

### Designate a subject

```bash
# Group two whole nodes, a whole edge, and two specific properties of a node
# under the subject id "user-42".
ALETHEIADB_CONFIG=./aletheia.toml \
  aletheia designate-subject user-42 \
    --target node:100 \
    --target node:101 \
    --target edge:200 \
    --target node:101:ssn,email
```

`--target` is repeatable; at least one is required. Each target is
`<kind>:<id>` (whole entity) or `<kind>:<id>:key1,key2` (only the listed
property keys), where `<kind>` is `node` or `edge`.

Output (single JSON line):

```json
{"ok":true,"subject_id":"user-42","targets_designated":4}
```

Designating additional targets under an existing, still-active subject merges
them. A subject id must be non-empty, at most 256 bytes, and free of control
characters.

### Erase a subject

```bash
ALETHEIADB_CONFIG=./aletheia.toml aletheia erase-subject user-42
```

Output (single JSON line) — the signed **erasure attestation**:

```json
{
  "ok": true,
  "subject_id": "user-42",
  "entity_count": 3,
  "timestamp_micros": 1752768000000000,
  "timestamp": "2026-07-17T18:40:00+00:00",
  "signature": "…hex…",
  "signature_scheme": "ed25519+ml-dsa-87",
  "signer_public_key": "…hex…"
}
```

The attestation carries **only** the subject id, the number of designated
entities, a timestamp, and a signature over those fields — **never any
property content**. The `signer_public_key` lets an auditor verify the
signature independently. The scheme follows the database's `crypto_profile`
([ADR-0073](../adr/0073-post-quantum-crypto-profile.md)): `ed25519+ml-dsa-87`
(an Ed25519 and an ML-DSA-87 signature, both must verify) under `default`,
`ml-dsa-87` under `cnsa2`. An `ml-dsa-87` attestation signs a SHA-384 digest of
those fields; the other schemes sign a SHA-256 digest (ADR-0073 Phase 3).
Attestations recorded before this change are Ed25519 alone and still verify; the
keyring tells the schemes apart by signature length, so its format did not change. Re-erasing an already-erased subject is an idempotent
no-op that returns the same recorded attestation.

Errors are printed to stderr as `error: <message>` and exit non-zero. For
example, designating on a database without encryption configured:

```
error: encryption is not configured; crypto-shred requires an encryption key provider [FAILED_PRECONDITION]
```

## MCP / HTTP

Admin-gated `designate_subject` and `erase_subject` MCP tools (and their HTTP
equivalents) expose the same operations to server callers holding the **admin**
role. They are a follow-up to this CLI slice; see the access-control matrix and
[security-quickstart.md](security-quickstart.md) once they land.

## Honest limits

Crypto-shred is a strong, practical erasure mechanism, but it is **not** magic.
Understand these boundaries before relying on it for compliance.

1. **Forward-only sealing (late designation does not shred the past).**
   Designation seals **forward** from the moment it is applied. Property
   versions written **before** a subject was designated remain in plaintext in
   history and are **out of the erasure boundary** — crypto-shred cannot
   retroactively shred data already written in the clear without a
   history-rewriting migration. **Prefer designating a subject at creation
   time.**

2. **Pre-designation / pre-erasure backups and audit-exports are out of
   boundary (AC7).** A backup (`.albk`) or audit-export produced **before** a
   subject was designated (or before it was erased) still contains that
   subject's plaintext (or still-decryptable) payload. Erasing the live
   database does **not** reach into artifacts that were already exported.
   Operational procedure — tracking and destroying stale artifacts — is
   required for full compliance.

   **Keyring fold — v7 `.albk` (Issue #3665).** As of archive format v7 the
   `.albk` backup embeds the crypto-shred **subject keyring / designation
   registry** (designations, wrapped per-subject DEKs, erased-state,
   `erased_at`, attestations), so a backup→restore no longer over-erases:
   an **active** subject's designated properties are readable again after
   restore, while an **erased** subject stays erased — its wrapped DEK is
   `None` and therefore physically absent from the archive. Consequences:
   - A v7 archive carrying a keyring is **key-bearing** (the wrapped DEKs are
     MEK-encrypted; the MEK itself is never in the archive). **Protect `.albk`
     files like key material.**
   - A backup taken **before** an erase still carries that subject's
     recoverable wrapped DEK — the pre-erasure caveat above applies verbatim to
     v7 archives. Take a fresh backup **after** erasing, and destroy stale
     pre-erasure archives.
   - Restoring a **pre-v7** archive (v5/v6) that held designated properties
     recovers no keyring, so those properties come back **sealed-unreadable**;
     restore emits a loud one-time warning in that case.

3. **Topology and structure are not erased.** Which entities and edges exist,
   their labels, and their temporal coordinates persist after erasure. Only the
   designated **property payload** (and designated embeddings) become
   undecryptable. This is a deliberate v1 scope decision: erasing topology would
   break referential integrity and the temporal model.

4. **Designated embeddings are not semantically searchable (v1).** A designated
   vector/embedding is excluded from the shared plaintext HNSW index so that no
   plaintext floats exist to leak. The trade-off is that such embeddings are not
   returned by `find_similar` / ANN search. Per-subject index partitions to
   restore search are a future enhancement.

5. **Key-registry media erasure is the operator's responsibility.**
   Crypto-shred reduces the erasure problem to destroying one small secret and
   rewrites the key registry atomically without it. But the actual media-level
   destruction of the old bytes depends on your filesystem and hardware.
   Wear-leveled media (SSDs) may retain copies until overwritten; use
   secure-erase-capable storage for the key registry where regulation demands
   media-level guarantees.

6. **Threat model.** If the **master key is compromised *before* erasure** and
   an attacker also captured a copy of the key registry at that time, the
   subject is exposed — that is true of any at-rest encryption. **After**
   erasure the wrapped per-subject key blob is gone, so even the master key can
   no longer recover the payload. This is the standard crypto-shred model: the
   per-subject key is random and independent, never re-derivable from the master
   key.

7. **Warm-cache visibility caveat (read-cache-eviction-bounded).** Erasure
   destroys the key and updates the durable stored envelopes immediately, and a
   fresh reopen (`verify_chain`) gives a definitive tamper/erasure verdict over
   the at-rest bytes. However, a warm **in-process** reconstruction cache built
   under the version-immutability assumption can continue to serve an
   already-materialized pre-erasure view of a cached version until that cache
   entry is evicted or the process restarts. Equivalently, an at-rest byte
   mutation of an *already-cached* version can be masked by the warm cache until
   eviction/restart. Treat erasure visibility as **read-cache-eviction-bounded**:
   for a definitive post-erasure verdict, rely on a fresh reopen rather than a
   long-lived warm process.

8. **Archive integrity is assumed out-of-band (the CRC is not a MAC).** A
   `.albk` backup's keyring sidecar is guarded by a CRC-32 checksum, which
   detects accidental corruption but is **not** a message authentication code:
   it does not prove authenticity. An attacker who can rewrite an archive at
   rest could therefore delete an erasure's audit record (or otherwise alter the
   archive) without detection. Integrity and authenticity of the archive are
   assumed to be provided out-of-band by the filesystem or transport layer;
   whole-archive signing is a possible future slice.

9. **Unique constraints release erased values.** A unique constraint checks
   a designated value in plaintext, before it is sealed, and holds a
   reservation for it in memory. Erasing the subject drops the reservations
   of every value its key sealed, so a later write may take an erased value,
   and no write is refused as a duplicate of it (a refusal would name the
   erased node). A value written **before** the designation is still stored
   in clear (limit 1) and stays unique.

## Writes after an erasure

An erased subject cannot seal a value, because its key is gone. So a write that
gives a **new value** to a designated property of an erased subject is refused
with `FAILED_PRECONDITION`, on every surface. If the subject was designated as a
whole node or edge, this covers all its properties, also new ones. Tell the jobs
that sync personal data about the erasure, or they get this error.

These writes still work:

- An update of a property outside the designation. The erased property keeps its
  sealed value and its erased marker.
- A write that keeps a value as it is stored.
- A replace that leaves the designated property out, and a delete.

If `erase_subject` fails with an I/O error, call it again. It returns an
attestation only when the key is gone from the disk.

## Master-key rotation & the subject keyring (Slice 5)

Each active subject's random DEK is stored **wrapped** in
`subject_keyring.dat` under a `subject-wrap` cipher derived from the master
encryption key (`HKDF(MEK, "subject-wrap")`, with the database's KDF:
HKDF-SHA256, or HKDF-SHA384 for a database encrypted under `cnsa2`; see the
[encryption guide](encryption.md#key-derivation)). A **full-MEK rotation**
(`keys rotate` / `rotate_index_keys`) re-derives every per-component cipher,
so those wrapped DEKs — the only durable copies of an active subject's key —
must be **re-wrapped** under the new MEK, or the subjects (and every value
sealed under them) become undecryptable once the old key is dropped.

The rotation driver handles this automatically as the **last** layer of a
full-MEK rotation, after the index / WAL / cold layers:

- Every **active** subject's wrapped DEK is unwrapped under the old
  `subject-wrap` cipher and re-wrapped under the new one, advancing its
  `key_version`. The random per-subject DEK, designation, lifecycle state,
  attestation, and timestamps are untouched.
- **Erased** subjects are skipped — their wrapped DEK is already physically
  gone (`None`) and is **never** re-introduced (the erasure invariant holds
  across rotation).
- A keyring with no subjects, or whose subjects are all already at the target
  generation, records the layer **skipped** — no re-wrap, no write.
- The step is crash-resumable: it is a named layer in the rotation ledger
  (`layer.subject_keyring`), and an interrupted re-wrap is finished
  idempotently on the next resume (entries already at the new generation are
  skipped). An **absent** `layer.subject_keyring` in a pre-Slice-5 ledger
  reads as **skipped** (never a fabricated pending pass).

**Operational contract — keep the OLD MEK available until rotation *fully*
completes.** As with the WAL and **cold** layers, while a rotation is in
flight the **old** MEK must remain the configured key source: the resume
re-derives the old `subject-wrap` cipher from it to unwrap the still-old-
generation per-subject DEKs. This contract now explicitly covers the
**subject-keyring** layer too. Reopening under the **new** key alone while a
re-wrap crashed mid-pass surfaces a **loud** AEAD authentication failure (never
silent wrong data); recovery is lossless — reopen once under the old key so the
resume finishes re-wrapping every entry, after which the new key alone unwraps
everything.

**Live cache is refreshed — no reopen needed for correctness.** When the
re-wrap pass completes it **refreshes** the in-process memoized `subject-wrap`
cipher to the **new** one (it does not merely drop it). So the *running*
process immediately serves reads for a subject whose DEK was not already cached
— and seals *new* values for existing subjects — under the **new** MEK, with no
reopen required. (Before this, the memo was cleared and the next seal/unseal
rebuilt the cipher from the still-old `encryption` config, so an uncached read
or a post-rotation write would transiently fail closed / seal under the stale
key until a reopen.) A reopen is still **recommended** operationally, but only
to complete the key-provider **config swap** (point the running config at the
new key and drop the old one per the crash contract above), not for read/write
correctness.

**v1 durability bound (save-once).** The re-wrap persists the keyring a single
time after re-wrapping **all** entries (one atomic, durable write), not per
entry. For very large subject counts this means a crash mid-pass redoes the
whole pass on resume (bounded by the subject count, and always idempotent). A
**per-entry durable cursor** that bounds the redo window is a named follow-up.

## See also

- [security-quickstart.md](security-quickstart.md) — authentication, RBAC
  roles, and the admin gating for crypto-shred on the server surfaces.
- [access-control-matrix.md](access-control-matrix.md) — the canonical
  role/operation authorization matrix.
- [../plans/2026-07-16-gdpr-crypto-shred.md](../plans/2026-07-16-gdpr-crypto-shred.md) —
  the full design, six-hats analysis, and the risk/test matrix.
