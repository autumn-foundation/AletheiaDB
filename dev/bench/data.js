{
  "lastUpdate": 1796690296989,
  "repoUrl": "https://github.com/autumn-foundation/AletheiaDB",
  "entries": {
    "AletheiaDB Benchmarks": [
      {
        "commit": {
          "author": {
            "email": "markmasterson@gmail.com",
            "name": "Mark Masterson",
            "username": "madmax983"
          },
          "committer": {
            "email": "noreply@github.com",
            "name": "GitHub",
            "username": "web-flow"
          },
          "distinct": true,
          "id": "3b025942f49f2111fc125dbb9a6160049644b56c",
          "message": "feat(crypto): CNSA hygiene — SHA-384 and HKDF-SHA384 under cnsa2 (ADR-0073 Phase 3) (#3959)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_01L4vmsbMHqXqTthqGXt4B9Y?thread=cmsg_01L4vmsbMHqXqTthqGXt4B9YRAki5TWmwxfZ6Lktrx4J9n)_\n\n## Summary\n\nADR-0073 Phase 3, \"CNSA hygiene\". Under `crypto_profile = \"cnsa2\"`, new\nartifacts use SHA-384 and new encrypted databases derive their keys with\nHKDF-SHA384. Each artifact records its own algorithm and existing ones\nkeep theirs, so the `default` profile writes exactly what it did before\nand earlier releases can still read it.\n\n| Artifact | `default` | `cnsa2` | Where the choice is recorded |\n|---|---|---|---|\n| Audit export chain | `sha256-linked-v1` | `sha384-linked-v1` (96-hex\nroots) | `chain.algorithm`, folded into the root via\n`metadata.hash_algorithm` |\n| Erasure attestation root | SHA-256 | SHA-384 (`ml-dsa-87` only) | the\nscheme, inferred from signature length (keyring format unchanged) |\n| Provenance hash chain (new) | SHA-256, store format 1 | SHA-384, store\nformat 2 | `ALCHAIN1` / `ALCHEAD1` headers; `ChainDigest` length |\n| Data-key derivation (new encrypted DB) | HKDF-SHA256, no record |\nHKDF-SHA384 | `{persistence.data_dir}/key_derivation.state` |\n| `encryption.algorithm = \"auto\"` | CPU detection | AES-256-GCM on every\nhost | resolved at open |\n\n### Refusals lifted / kept under `cnsa2`\n\n- Lifted: encryption at rest and the provenance chain for **new**\ndatabases, and `auto`.\n- Kept: an existing HKDF-SHA256 database (the error says to open it\nunder `default`, disable encryption, and enable again under `cnsa2`;\ntested end to end), an existing SHA-256 chain (move it aside to start a\nSHA-384 one), ChaCha20-Poly1305, passphrase / KMS / Vault key providers.\nA database without index persistence has nowhere to record its KDF, so\nit stays HKDF-SHA256 and `cnsa2` refuses its encryption.\n- `verify_for_profile(.., Cnsa2)` and `aletheia audit-verify\n--crypto-profile cnsa2` refuse a SHA-256 audit chain\n(`AuditError::DigestNotPermitted`).\n\n### KDF record\n\n- Open resolves the KDF right after the encryption authority and before\nany key is derived: record present → use it; new database (index and WAL\ndirs missing or empty) → the profile's KDF, written when encryption is\non and it isn't HKDF-SHA256; otherwise HKDF-SHA256.\n- `enable_encryption` writes the record **before** its rotation ledger,\nso a crash-resumed enable derives the same keys. Rotation, disable,\nevery resume path, KCVs and the crypto-shred subject-wrap key take the\nrecorded KDF.\n\n### Breaking Rust API (in CHANGELOG)\n\n`KeyDerivation::new(mek, kdf)`; chain digests are `ChainDigest` instead\nof `[u8; 32]` (`version_leaf` / `tx_digest` / `genesis_digest` take a\n`ChainHashAlgorithm`, `ChainHead::genesis` and `ProvenanceChain::open`\ntake the new-chain hash); new `EncryptionConfig::key_derivation` field\n(serde-skipped, set by open).\n\n### Found along the way (not changed here)\n\nAn encrypted database opened with keys that don't match its data comes\nup **empty** instead of refusing: `load_indexes_startup` treats an index\ndecrypt failure as \"no snapshot\". I confirmed it on trunk behavior by\nswapping the key file. Losing `key_derivation.state` would have the same\neffect, so the ADR and encryption guide say to back it up with the\ndatabase. Worth its own issue/fix.\n\n## Test plan\n\n- [x] `cargo +1.100.1 clippy -p aletheiadb --all-targets --features\n\"config-toml,mcp-server,sharding-rpc,simulation\" -- -D warnings`\n- [x] `cargo check -p aletheiadb --no-default-features --tests`\n- [x] Full lib suite (5857 passed) plus `adr_documentation`,\n`audit_export`, `backup_restore`, `cli_encryption`, `cli_verify_audit`,\n`documentation_validation`, `encryption_state_authority`,\n`index_encryption`, `module_layout`, `provenance_chain_integration`\n- [x] New tests: HKDF known answers (independently computed, SHA-256\nvalue pins today's key schedule), KDF record\nread/write/corruption/resolution, fresh cnsa2 encrypted DB records\nHKDF-SHA384 and reopens under both profiles, default writes no record,\ncnsa2 refuses an HKDF-SHA256 DB without changing it, disable→enable\nmigration to HKDF-SHA384, cnsa2 enable crash-resume with the recorded\nKDF, `auto` → AES-256-GCM, SHA-384 audit/attestation/chain tests (FIPS\n180 \"abc\" vector, relabel and format-2 checks, cnsa2 refuses SHA-256\nchain)\n- [ ] CI\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-07T18:13:19-06:00",
          "tree_id": "3f6db9ef0599a5a5cb0fc12669ac5b6ca61789ba",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/3b025942f49f2111fc125dbb9a6160049644b56c"
        },
        "date": 1796690296989,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 154.77941243013979,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.810415717670306,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 213.2432163209701,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 174.17716049898053,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 240.7330756364582,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 347379.27572683076,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}