# Plan: `.albk` Carries the Vector Index Configs (Issue #3890)

## Problem

`backup` does not record the vector index configs. A restore gives a
database with no vector index and no temporal vector index. This occurs for
`restore`, `restore_to_data_dir`, PITR, replica bootstrap, and
`restore_tenant`.

## Brainstorming (options)

| # | Option | Note |
|---|--------|------|
| A | Put the HNSW graph files (`current.usearch`) in `.albk` | Large. The vectors are in the node properties, so the files are not necessary. |
| B | Record the configs. After the restore opens the database, enable each index and fill it from the restored data | Small. Uses `rebuild_vector_index` and the #3888 enable, which rebuilds from history. |
| C | Write `temporal_vector_indexes.dat` and `vector/{prop}/meta.idx` before the open | `meta.idx` alone gives an empty index. PITR replays after the open, so the temporal index misses the replayed changes. |
| D | Record the configs as opaque sidecar bytes | No type check. A bad entry is found late. |

## Reverse brainstorming (how can the fix fail?)

| Way to fail | Control |
|-------------|---------|
| A v7 archive does not decode. | Keep a frozen `BackupPayloadV7`. Its configs are empty. |
| The restore enables an empty current-state index. Persistence then writes it to disk. | Use `rebuild_vector_index` (enable + fill). |
| PITR enables the temporal index before the replay. Replayed changes are not in it. | In PITR, enable the indexes after the replay. |
| A durable restore drops before the worker saves the rebuilt index. A reopen has no current-state index. | Save the vector indexes before `restore_to_data_dir` returns. |
| A memory-mapped config points at the file of the source database. The restore writes an empty index over it. | Restore a memory-mapped config as in-memory, and warn. |
| A bad config entry stops the restore. The data is lost to the caller. | Warn and continue. The data is complete. The caller can enable the index again. |
| A config with a custom metric (a closure). | It cannot be stored. Skip it at backup, and warn. |
| The same property has a current-state and a temporal index. | Enable the current-state index first. The temporal enable then uses it. |

## Six thinking hats

- **Facts (white hat):** The `.albk` payload holds all nodes and all history.
  `rebuild_vector_index` fills an index from current nodes. The #3888 enable
  fills a temporal index from hot history and writes the sidecar.
- **Feelings (red hat):** A user expects a restore to give the same database,
  with the same indexes.
- **Risks (black hat):** A restore takes longer: each index is rebuilt. A
  memory-mapped path is not safe to use again on a different host.
- **Benefits (yellow hat):** No new file format. The restore paths share one
  helper. Index files cannot be out of step with the data.
- **Ideas (green hat):** Later, put the HNSW files in `.albk` (option A) to
  make a large restore faster.
- **Process (blue hat):** Write failing tests first. Then make them pass.
  Then clean up. Then review from several angles.

## Decision

Do B. Payload format 7 -> 8 adds `vector_indexes` and
`temporal_vector_indexes`.

## Invariants (spec)

- **I1:** For each storable vector index of the source, the restored database
  has a vector index with the same config (memory-mapped becomes in-memory).
- **I2:** For each storable temporal vector index of the source, the restored
  database has a temporal vector index with the same config.
- **I3:** After `restore_to_data_dir` and a reopen, I1 and I2 stay true.
- **I4:** A v1-v7 archive restores as before, with no vector index.

## Steps

1. Failing tests: restore, durable restore + reopen, PITR, v7 archive,
   custom metric, memory-mapped config.
2. Make them pass: payload v8, capture in `backup`, one restore helper.
3. Clean up: share the HNSW encoding, update docs.
