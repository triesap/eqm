# ADR-0014: Pin the linked SQLite runtime

**Status:** Engineering decision and S077 allocation accepted on 2026-12-12.
**Requirement links:** R35, R36, R37, R38, R50 and R52.

[ADR-0006](ADR-0006-storage.md) selects an immutable object store and a local
transactional index. [Q10](../implementation/OPEN_QUESTIONS.md#q10--storage-implementation-allocation)
selects the exact wrapper, runtime and durability policy before the dependency
change. The S076 gate accepted `ff2fd6dbbaa617a2df2c35c5ef24bbfb47cfac88`.

## Dependency and linkage

`eqm_application` owns the dependency. Pin `rusqlite =0.44.0`, disable default
features and enable only `bundled`. Resolve and lock `libsqlite3-sys 0.41.0`.
This uses the bundled C amalgamation and pregenerated declarations with the
platform C compiler and links SQLite statically. The domain and engine keep
their pure dependency boundaries. The selected graph excludes the wrapper's
optional SQLCipher, extension-loading, build-time bindgen and Wasm features.
The C amalgamation includes SQLite's native extension-loading support.

The downloaded amalgamation identifies itself as SQLite 3.55.0,
`2026-12-07 14:18:39 c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985`.
Its SHA3-256 is
`0ec0baba5c3f7d2a1b50193495f90d4336bf218d7d10ee29af0c7dedf16d3156`,
equal to the published release checksum. The release includes the WAL-reset
fix introduced in 3.51.3 and exceeds the bundled version floors for both
recorded RustSec advisories. The crate manifests report MIT and SQLite
publishes the amalgamation as public domain. [Wrapper release](https://github.com/rusqlite/rusqlite/releases/tag/v0.44.0) · [SQLite release](https://www.sqlite.org/releaselog/3_55_0.html) · [WAL fix floor](https://www.sqlite.org/releaselog/3_51_3.html) · [RustSec package advisories](https://rustsec.org/packages/libsqlite3-sys.html) · [SQLite copyright](https://sqlite.org/copyright.html)

Qualified builds must use the bundled link path. The upstream build script can
replace it through `LIBSQLITE3_SYS_USE_PKG_CONFIG`. Qualification checks the
actual linked version, source ID and relevant compile options and inspects the
native link dependencies. Runtime verification at store admission is owned by
S090. S077 adds no runtime store opener.
The [S077 verification report](../implementation/reports/S077.md) records the
verified macOS linkage, scoped audit and pre-existing workspace findings.

## Durability and ownership

Use local storage for a database and its WAL and shared-memory files. Require
WAL mode, `synchronous=FULL` and `foreign_keys=ON`. Request full filesystem
synchronization on macOS through `fullfsync=ON`, and use the native SQLite VFS
sync path on Linux. Qualify actual filesystems and file and directory durability
on macOS arm64 and Linux x86_64 before recording host acceptance. [SQLite WAL](https://sqlite.org/wal.html) · [SQLite PRAGMA documentation](https://www.sqlite.org/pragma.html)

Use short `BEGIN IMMEDIATE` writer transactions and short consistent read
snapshots. Use an explicit per-operation busy budget with a one-second local
ceiling, honoring any smaller caller budget without stacked retries. The
index owner schedules checkpoints. Disable connection auto-checkpoint and
automatic checkpoint on close. Keep long acquisitions outside transactions.
The protected staging path installs and synchronizes immutable objects and
their parent directory before committing the referencing index rows.

Reopen checks must detect missing or corrupt immutable references. Backups
must capture a coherent index snapshot with the required objects and receipts,
and restore must validate them before reuse. S090 owns contention, runtime
admission and checkpoint implementation. S091 and S094–S096 qualify recovery,
rebuild, backup/restore and crash boundaries. Q02 and Q07 still own host evidence
and operator limits and retention. Protected index files remain outside
candidate-writable storage.
