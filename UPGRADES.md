# Upgrades

## 0.20.2 — Caller-managed raw history

`EngineOpen::with_caller_managed_history()` leaves raw replay compaction to
explicit calls by this handle's owner, including after recovery. The owner must
enforce finite retention at its own safe boundary. Without opt-in, normal
writes and recovery still apply the configured policy automatically. Neither
the persisted policy nor the store format changes. Owners can check
`Engine::retained_versioned_entries()` without reading the replay payloads.

## 0.20.0 — Renamed from memory-engine to matrix-engine

The crate, repository and public names were renamed: crate
`memory-engine` is `matrix-engine` (library `memory_engine` is
`matrix_engine`), the dependency `memory` is `matrix` and `signal-sema` is
`signal-matrix`. Every public `Memory*` name is `Matrix*`: `MemoryVersion`,
`MemoryDefinition`, `MemoryChange`, `MemoryChanges`, `MemoryUpgrades` are
`MatrixVersion`, `MatrixDefinition`, `MatrixChange`, `MatrixChanges`,
`MatrixUpgrades`; the module `memory` is `matrix`; `Error::Memory` is
`Error::Matrix`; `memory_version()` is `matrix_version()`; the signal
vocabulary `SemaOperation`, `SemaOutcome`, `SemaObservation` is
`MatrixOperation`, `MatrixOutcome`, `MatrixObservation`. The version is
unchanged; this is a new repository, `matrix-engine`, and the old
`memory-engine` crate stays where it is.

The traits `Memorable` and `Memorizable` keep their names.

The names that belong to the stored format are deliberately kept: the
physical tables `__memory_engine_*` (and the kernel's `__memory_meta` and
`__memory_headers`), the five content-hash labels `memory-engine-…` that
the hashes mix in, and everything that names the former sema format: the
tables `__sema_engine_*`, `__sema_meta`, `__sema_headers`, the labels
`sema-engine-…`, `LegacySemaStore`, `SemaConversion`,
`Engine::sema_conversion`, `RefusedAfterSemaConversion`,
`SemaSchemaHashUnmatched`, `SemaStagingPending`, and the `.sema` fixtures.
They are the format's names, a compatibility boundary: changing one is a
format change, and a store written by `memory-engine` opens in
`matrix-engine` as it was.

## 0.20.1 — A `.memory` store is upgraded into `.matrix` on open

A revision: the stored format is unchanged (no table, label or layout
moves); only the file ending and the open change. matrix-engine 0.20.0
was carried only by the unpublished branch commits b93632f and d8aa4cd,
which already held this upgrade; 0.20.1 is the version consumers take.

The file ending of a component's store is now `.matrix`, where it was
`.memory`. A path not ending `.matrix` opens as given. `Engine::open` and
`Engine::open_recovering` on a path ending `.matrix`:

- take an exclusive lock on the file of the same stem ending `.memory`,
  if it is present, and hold it until the engine drops. The lock is the
  whole-file `flock` (`File::try_lock`) that the `.memory` file's own
  writer, memory-engine under redb, takes first when it opens the file, so
  an old writer is refused while the matrix engine serves, and a
  `.memory` file an old writer holds is refused rather than copied
  (`Error::LegacyStoreHeld`, naming the path);
- where the `.matrix` file does not exist, copy the `.memory` bytes to a
  temporary `<stem>.matrix.upgrading` in the same directory, sync it,
  rename it onto the `.matrix` path and sync the directory, then open the
  store; a temporary left by an interrupted attempt is removed and the
  copy redone. A `.matrix` file is never visible partly written;
- once the `.matrix` file exists, never read the `.memory` file again: an
  invalid `.matrix` file is refused with no fallback to the old file.

The `.memory` file is only opened read-only: its bytes, permissions and
times are not changed, and the engine writes only to the `.matrix` file
from then on. The copy has the `.memory` file's permissions.

`Engine::suffix_upgrade()` returns the receipt, a `SuffixUpgrade`
(`legacy_path()`, `matrix_path()`, `bytes()`), of the upgrade this open
made, and `None` on every later open, for a new store and for any other
path. `LegacyStore::beside(path)` names the `.memory` file a `.matrix`
path upgrades from. `OpenFault` gains `AfterUpgradeCopied` and
`AfterUpgradeRenamed`, and `Error` gains `LegacyStoreHeld`,
`SuffixUpgradeIo` and, with `SuffixUpgradeStep`, says where a failed
upgrade failed; exhaustive matches over them need the new arms.

A consumer repins and renames its store path to `.matrix`; its first open
upgrades the `.memory` file beside it. The `.memory` file stays, as the
upgrade left it; whoever deploys the consumer removes it when they are
satisfied.

## 0.20.0 — A sema store is upgraded on open

`Engine::open` (and `open_recovering`) now converts a store sema-engine
wrote when it finds one at its path, in place and in one write
transaction, before the open goes on as for any matrix store. A
consumer whose deployed store sema-engine wrote needs no conversion step
of its own: repin and open. The file is recognised by its content — the
kernel's `__sema_meta` and `__sema_headers` under this build's rkyv
header, engine storage layout 7, and a log and checkpoints that verify
under the sema labels — and keeps the schema version its writer stamped.

- `Engine::sema_conversion()` returns the `SemaConversion` receipt of a
  conversion this open made, and `None` for a new store, a matrix store,
  and every later open.
- `LegacySemaStore::convert` now refuses a store at any storage layout
  but 7 with `Error::StorageLayoutMismatch`, before any write.
- An unversioned file that is not a sema file is refused as before,
  with the kernel's `LegacyFileLacksSchema`.
- An open that converts a sema store and then refuses it, the kernel's
  schema version guard or any later check, answers
  `Error::RefusedAfterSemaConversion { conversion, refusal }`: the file
  is a matrix store from then on, and `Error::sema_conversion()` gives
  the opener the receipt whether or not the open succeeds. Such a
  refusal was, on its own, the error the check raised; a consumer that
  matches a specific open refusal reads it from `refusal`.
- The engine keeps no copy of the sema file; whoever deploys the
  upgrade keeps the rollback copy.

## 0.19.0 — Convert a store sema-engine wrote

A store written by sema-engine 0.15 (storage layout 7, over the sema
kernel) does not open on 0.18.0: its tables carry `__sema_` names and
its five content hashes carry `sema-engine-…` labels. 0.19.0 converts
it in place with one call, in one write transaction:

```rust
let conversion = LegacySemaStore::new(&copy).convert()?;
```

To move a consumer whose deployed store sema-engine wrote:

1. Copy the legacy file, convert the copy, and on `Ok` rename the copy
   to the store's matrix path; on `Err` the copy is as it was and the
   original stands. Then open with `Engine::open` as before.
2. Handle the refusals: `Error::SemaSchemaHashUnmatched` (an entry's
   store schema hash matches neither the catalog nor any checkpoint's
   family list), `Error::SemaStagingPending` (settle the parked staged
   group or compaction intent under the engine that wrote the store
   first), the store's own verification errors (`VersionedChainBroken`,
   `CheckpointDigestMismatch`, `SegmentDigestMismatch`,
   `ViewDigestMismatch`, `CheckpointSchemaMismatch`,
   `OutboxEntryMismatch`, `MirrorHeadForked`, `SegmentMissing`), and
   the kernel's `NotSemaFile` / `AlreadyMatrixFile` inside
   `Error::Matrix`.
3. The receipt `SemaConversion` names the entries, checkpoints and
   segments rewritten and the entry digests compaction had cut off,
   kept in sema form as chain origins; the next compaction replaces
   them.

`Error` gains `SemaSchemaHashUnmatched` and `SemaStagingPending`;
exhaustive matches over it need the new arms. The storage layout stays
7 and a store in the matrix format opens as before.

matrix-engine now pins matrix 0.2.0 (`e78519c`), which adds `SemaFile`
and `Table::rename_from`. A consumer that also depends on matrix
directly pins the same revision.

## 0.18.0 — Memorable: typed change and typed upgrade replace `with_prior`

`TableDescriptor::with_prior(SchemaHash, Fn(Prior) -> Current)` and
`EvolutionStep` are removed. A family's evolution is now the record's own
authored, fallible conversion across a declared manifest edge, and
`register_table` no longer migrates rows.

To move a consumer that declared a prior generation:

1. Implement `MatrixDefinition` (manifest version and per-family schema
   hash) on the predecessor record type and on the current one. The
   hashes are the ones the store's catalog already carries, so stored
   bytes do not change.
2. Implement `UpgradeFrom<Predecessor>` on the current type: the old
   closure's body, returning `Decision::Ready(current)` or
   `Decision::Refused(reason)` with a typed reason of the record's own.
   A byte-compatible predecessor needs its own type, since one type
   declares one version.
3. Replace `.with_prior::<Prior>(hash, convert)` with
   `.with_predecessor::<Prior>()`.
4. At startup, call `engine.upgrade_table::<Prior, Current>(descriptor)`
   (trait `MatrixUpgrades`) where the code called `register_table`, and
   handle its outcome: `Upgraded` or `AlreadyCurrent` carry the table
   reference; `Refused` names the refusing row's key and reason with the
   predecessor bytes and marker intact; `Failed` carries a
   `StorageFailure`. `register_table` against a store still holding a
   declared predecessor now refuses with `Error::UpgradePending`.

`Error` gains `StagedChangeUnsupported`, `UpgradePending`,
`PredecessorUndeclared`, `ManifestEdgeBackward`, `ManifestEdgeMismatch`
and `UpgradeInterrupted`; exhaustive matches over it need the new arms.

New, additive: `Memorable` and `MatrixChanges::change` /
`change_receipt` give a record a typed change with a three-branch
outcome and durable receipts under a caller-chosen `ChangeIdentifier`,
stored in the new internal table `__memory_engine_change_receipts`. The
engine storage layout number is unchanged; an existing store opens as is
and gains that table on its first typed change. No other repository in
the workspace used `with_prior`, so no dependent repository needs a
code change to repin.
