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
| The restore enables an empty current-state index. Persistence then writes it to disk. | Enable and fill (`rebuild_vector_index_skip_bad`). Skip only a vector that the index refuses. |
| PITR enables the temporal index before the replay. Replayed changes are not in it. | In PITR, enable the indexes after the replay. |
| A durable restore drops before the worker saves the rebuilt index. A reopen has no current-state index. | Save the vector indexes before `restore_to_data_dir` returns. |
| A memory-mapped config points at the file of the source database. The restore writes an empty index over it. | Restore a memory-mapped config as in-memory, and warn. |
| A bad config entry stops the restore. The data is lost to the caller. | Warn and continue. The data is complete. The caller can enable the index again. |
| A config with a custom metric (a closure). | It cannot be stored. Skip it at backup, and warn. |
| The same property has a current-state and a temporal index. | Enable the current-state index first. The temporal enable then uses it. |
| A crafted archive has the property name `../x`. Persistence writes outside the data directory. | `enable_vector_index` refuses a name that is not one path part. |
| A crafted archive has a very large capacity. The restore uses all memory. | Reserve at most `max(1024, node count)`. The index grows when necessary. |
| A step after the file copy fails. The target is not empty, so a retry fails. | Remove `data_dir/indexes` on failure, as PITR does. |
| The backup reads an index that a concurrent enable then removes. | Read the configs under the `historical` read guard. |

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
- **Process (blue hat):** Write the tests first. Make sure that they fail.
  Make them pass. Then simplify the code. Then review from several angles.

## Decision

Do B. Payload format 7 -> 8 adds one field, `vector_indexes`, with the lists
`current` and `temporal`.

## Invariants (spec)

- **I1:** For each storable vector index of the source, the restored database
  has a vector index with the same config (memory-mapped becomes in-memory;
  the capacity can be lower).
- **I2:** For each storable temporal vector index of the source, the restored
  database has a temporal vector index with the same config.
- **I3:** After `restore_to_data_dir` and a reopen, I1 and I2 stay true. One
  exception is not new: `meta.idx` does not store the quantization and the
  capacity of a current-state index, so a reopen uses the defaults.
- **I4:** A v1-v7 archive restores as before, with no vector index.

## Steps

1. Failing tests: restore, durable restore + reopen, PITR, v7 archive,
   custom metric, memory-mapped config.
2. Make them pass: payload v8, capture in `backup`, one restore helper.
3. Clean up: share the HNSW encoding, update docs.
