# ADR-0077: Every Open Takes a Single-Writer File Lock

**Status:** Accepted
**Date:** 2026-12-22
**Deciders:** AletheiaDB Core Team
**Categories:** durability, wal, persistence
**Related:** Issue #4030, Issue #2905 (daemon mode)

## Context

AletheiaDB is a single-writer store, but nothing enforced it. Two live handles
on one data directory each kept their own id generators and LSN allocator. Both
acknowledged a commit with the same id, and the next open kept one of them. The
other commit was lost with no error (Issue #4030).

`daemon.lock` (Issue #2905) does not cover this. Only `aletheia-daemon` writes
it, and only the CLI and the servers read it. Two library handles, two notebooks
or two `aletheia-mcp` processes never see it.

## Decision

1. **The library takes the lock at open**, before it reads any state. All
   constructors do this, so every binary and SDK gets it. The code is
   `src/storage/dir_lock.rs`.
2. **It is an OS lock** on a file named `writer.lock`: `flock` on Unix, and on
   Windows an open that does not share write access. The OS releases it when
   the process ends, so a crash leaves no stale lock.
3. **It covers the WAL directory and the index persistence directory.** Two
   configs can share one of them and not the other.
4. **A second open is refused** with `StorageError::DatabaseLocked`
   (`FAILED_PRECONDITION`, not retriable). There is no wait and no read-only
   fallback.
5. **The WAL shares the claim with the database handle.** A write transaction
   can outlive the handle and still commit, so the claim lasts until it drops.
6. **A restore takes the claim before it writes to its target.**
7. **A filesystem with no lock support opens without the lock** and logs a
   diagnostic. A refusal would make AletheiaDB unusable there.

`daemon.lock` stays. It tells clients that the owner is a daemon that they can
connect to.

## Alternatives considered

- **Write `daemon.lock` from the library.** It relies on pid liveness, which
  pid reuse and containers with separate pid namespaces can defeat.
- **Read-only fallback for the second handle.** Its view would be frozen at its
  open. A user who expects to write finds out late. A replica is the supported
  way to read from a second process.
- **`std::fs::File::try_lock` on Windows too.** `LockFileEx` locks are
  mandatory, so nobody else can read the file. A copy of the WAL directory of
  a live database, the source of a point-in-time restore, would fail.
- **Wait for the lock.** The other handle can stay open for days. An immediate
  error that names the pid is more useful.

## Consequences

### Positive

- The lost-commit setup is now an error at open that names the owner and the fix.

### Negative

- Setups that opened one directory twice and never wrote from both now fail,
  for example a CLI command against the directory of a running server. They
  must close the other handle or use the daemon.
- In a notebook, a second run of `db = AletheiaDB()` on a durable directory is
  refused until the old handle is gone (`del db`).
- Each open database holds one or two more file descriptors.
- A crash test in one process cannot use `std::mem::forget` alone, because the
  leaked handle keeps the lock. It uses `AletheiaDB::simulate_crash`.

### Neutral

- `writer.lock` stays in the directory after close. It is safe to delete only
  when no process has the database open.
