# ADR-0073: Crypto Profile and the Post-Quantum Migration

**Status:** Accepted
**Date:** 2026-12-04
**Deciders:** AletheiaDB Core Team
**Categories:** security, crypto, configuration
**Related:** ADR-0028 (encryption at rest), autumn ADR 0056 (post-quantum TLS)

## Context

On 2026-12-02 NSA advised a move to post-quantum cryptography, with the CNSA
2.0 suite first: ML-KEM-1024, ML-DSA-87, AES-256 and SHA-384/512.

An audit of AletheiaDB found:

| Component | Uses | Quantum risk |
|-----------|------|--------------|
| Encryption at rest | AES-256-GCM or ChaCha20-Poly1305, 256-bit keys, HKDF-SHA256 | None. HKDF-SHA256 and ChaCha20 are outside CNSA 2.0 |
| Passphrase key file | Argon2id or PBKDF2-SHA256 | None. Outside CNSA 2.0 |
| AWS KMS client | rustls + aws-lc-rs, `X25519MLKEM768` first | None (hybrid) |
| Vault client, sharding RPC | reqwest + rustls `ring`: X25519 / ECDHE only | Record now, decrypt later |
| Replication feed | Plain TCP, token auth | No encryption at all |
| HTTP / MCP server | TLS at a reverse proxy | Depends on the proxy |
| Audit exports, erasure attestations | Ed25519 | Forgeable by a future quantum computer |
| Provenance chain | SHA-256 | None. Outside CNSA 2.0 |
| Cursors, API keys | HMAC-SHA256, SHA-256 | None |

autumn ADR 0056 moved every autumn-web TLS connection to the rustls
`aws-lc-rs` provider with `X25519MLKEM768` first (`autumn_web::tls_provider`,
after autumn-web 0.11).

## Decision

1. **A crypto profile.** `AletheiaDBConfig::crypto_profile`
   (`crypto_profile = "default" | "cnsa2"` in TOML) names the algorithms the
   database may use. The policy lives in `src/crypto_profile.rs`.
   - `default` permits everything AletheiaDB uses today and prefers hybrid
     post-quantum algorithms. TLS offers the groups of autumn's
     `tls_provider::KX_GROUPS`, in the same order: `X25519MLKEM768`,
     `MLKEM1024`, `SECP256R1MLKEM768`, then the classical groups. New signed
     artifacts use an Ed25519 + ML-DSA-87 composite.
   - `cnsa2` permits only ML-KEM-1024, ML-DSA-87, AES-256-GCM, SHA-384 and
     SHA-512, and no unencrypted transport.
2. **Fail closed at open.** `with_unified_config` runs
   `CryptoProfile::check_config` after the durable encryption authority is
   applied and before any key is read. Any violation is a
   `FailedPrecondition` that lists every component. A `cnsa2` database with
   no encryption, no chain and no replication opens today. Each later phase
   removes violations.
3. **Every TLS endpoint offers a post-quantum group.**
   `CryptoProfile::select_key_exchange` filters the profile's preference by
   what a provider supports, and fails when no post-quantum group is left.
   rustls with `ring` fails under both profiles, so it can't be used for a
   new endpoint.
4. **Phases.** One PR each.
   - Phase 0 (this ADR): the profile and the open-time check.
   - Phase 1, transport (done): the `pq-tls` feature and
     `src/crypto_profile/tls.rs` build every rustls config from the
     profile, on aws-lc-rs. The Vault client and the MCP daemon relay use
     the `default` groups. The sharding RPC client takes
     `RpcConfig::crypto_profile` and, under `cnsa2`, refuses an `http://`
     endpoint. The replication feed gets TLS (`[replication.tls]`) with the
     database's profile, and `cnsa2` permits replication only with it.
     `enable_encryption` and `rotate_index_keys` now run the profile check
     too, so a `cnsa2` database can't turn on at runtime what open refuses.
     The server takes autumn-web's `tls_provider` when the crate upgrades
     past 0.11.
   - Phase 2, signatures (done): audit exports (format 3) and erasure
     attestations are signed with the profile's preferred scheme,
     `ed25519+ml-dsa-87` under `default` and `ml-dsa-87` under `cnsa2`,
     using aws-lc-rs ML-DSA-87. Ed25519 alone is verify-only, so format-2
     artifacts and old attestations still verify. The audit seed stays the
     Ed25519 key; the ML-DSA-87 key comes from
     `SHA-512(domain || seed)[..32]`, so key files keep working. Each scheme
     signs `"aletheiadb-signature-v1" || 0 || scheme || 0 || root`, the
     export folds the scheme into its root, and a trusted key with an
     ML-DSA-87 part never anchors an artifact without one, so a stripped
     ML-DSA signature can't downgrade an artifact to Ed25519.
     `verify_for_profile` and `aletheia audit-verify --crypto-profile cnsa2`
     pass only ML-DSA-87.
   - Phase 3, CNSA hygiene (done): every new artifact records its own
     digest, and an existing one keeps its digest, so a reader never needs
     the profile.
     - Audit exports hash with `CryptoProfile::preferred_digest`:
       `sha256-linked-v1` under `default`, `sha384-linked-v1` under
       `cnsa2`. `metadata.hash_algorithm` is folded into the root and must
       equal `chain.algorithm`; format 2 stays SHA-256.
     - Erasure attestations under `ml-dsa-87` sign a SHA-384 root. The
       other schemes keep SHA-256, so the keyring format is unchanged.
     - A new provenance chain under `cnsa2` uses SHA-384 (store format
       version 2). An existing chain keeps its hash; `cnsa2` refuses a
       SHA-256 chain at open, and the operator moves it aside to start a
       new one.
     - A new encrypted database under `cnsa2` derives its keys with
       HKDF-SHA384 and records `kdf=hkdf-sha384` in
       `{persistence.data_dir}/key_derivation.state`. No record means
       HKDF-SHA256, so existing databases open unchanged. `enable_encryption`
       records the profile's KDF before its ledger. `cnsa2` refuses an
       HKDF-SHA256 database; disabling encryption under `default` and
       enabling it again under `cnsa2` moves it. A database without index
       persistence has nowhere to record a KDF, so it stays HKDF-SHA256.
     - Under `cnsa2`, `encryption.algorithm = "auto"` runs as AES-256-GCM
       on every host.
   - Phase 4, guardrails: a test that fails on a `ring` TLS provider, and
     benchmarks for ML-DSA and hybrid handshakes.

## Consequences

- `default` changes nothing. A config without `crypto_profile` behaves as
  before.
- `cnsa2` still refuses remote key providers (Vault, AWS KMS), the
  passphrase key file (Argon2id or PBKDF2-SHA256), and ChaCha20-Poly1305.
  The Vault client stays on the `default` groups, which offer classical
  groups too. The error names each one.
- `default` writes what earlier releases read: SHA-256 chains, HKDF-SHA256
  keys and no `key_derivation.state`. An earlier release can't read a
  `cnsa2` database: it rejects a format-2 chain and derives the wrong keys.
  Downgrading a `cnsa2` database is not supported.
- An encrypted database opened with keys that don't match its data comes
  up empty instead of refusing (the index snapshot load is lenient). Losing
  `key_derivation.state` has the same effect, so back it up with the
  database. This predates Phase 3.
- The crypto-shred keyring sidecar in an `.albk` backup is wrapped under
  the source database's KDF. Restore it into a database with the same KDF.
- Replication without TLS is still permitted under `default`.
- `cnsa2` uses pure ML-KEM-1024 and no hybrid. rustls 0.23 has no
  `SecP384r1MLKEM1024` (RFC 10024) yet. When it does, a CNSA hybrid can be
  added to `cnsa2` without a format change.
- Signed artifacts already written stay Ed25519 and keep verifying.
- `default` builds now compile aws-lc-sys (a C library) through the default
  `audit-export` feature, for ML-DSA-87. `--no-default-features` builds
  (wasm32, the Python bindings) don't.
- Under `default` the audit hash chain is still SHA-256
  (`sha256-linked-v1`).
