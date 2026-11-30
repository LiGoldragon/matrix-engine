//! A store written under the file ending `.memory` is upgraded into the file
//! ending `.matrix` when the engine opens the `.matrix` path.
//!
//! The existing-store fixture, `fixtures/memory/history.memory`, was written
//! by memory-engine 0.20.0, the engine that wrote `.memory` files, through
//! `fixtures/memory/write_legacy_fixtures.rs`. The same old engine is the
//! dev-dependency `legacy-memory-engine`: the old writer these witnesses set
//! against the upgrade, to prove that the fence on the legacy file is a lock
//! an old writer honours, and that a legacy file an old writer holds is not
//! copied.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use matrix_engine::{
    Engine, EngineOpen, EngineRecord, Error, FamilyName, IdentifiedQueryPlan,
    IdentifiedTableDescriptor, IdentifiedTableReference, LegacyStore, OpenFault, QueryPlan,
    RecordKey, SchemaHash, SchemaVersion, TableDescriptor, TableName, TableReference,
    VersionedCommitLogEntry, VersionedRecoveryTopology, VersionedStoreName, VersioningPolicy,
};
use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};
use tempfile::TempDir;

const HISTORY: &[u8] = include_bytes!("fixtures/memory/history.memory");

#[derive(Archive, RkyvSerialize, RkyvDeserialize, Debug, Clone, PartialEq, Eq)]
#[rkyv(derive(Debug))]
struct Thought {
    key: String,
    body: String,
}

impl Thought {
    fn new(key: &str, body: &str) -> Self {
        Self {
            key: key.to_owned(),
            body: body.to_owned(),
        }
    }
}

impl EngineRecord for Thought {
    fn record_key(&self) -> RecordKey {
        RecordKey::new(self.key.clone())
    }
}

#[derive(Archive, RkyvSerialize, RkyvDeserialize, Debug, Clone, PartialEq, Eq)]
#[rkyv(derive(Debug))]
struct Tally {
    note: String,
}

/// What a file is, to the byte and to the metadata a reader could change.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Condition {
    digest: [u8; 32],
    length: u64,
    mode: u32,
    modified: SystemTime,
    accessed: SystemTime,
}

impl Condition {
    /// The metadata is read after the bytes are: reading them may move the
    /// access time, and the witnesses compare what a later open leaves.
    fn of(path: &Path) -> Self {
        let bytes = fs::read(path).expect("file reads");
        let metadata = fs::metadata(path).expect("file has metadata");
        Self {
            digest: *blake3::hash(&bytes).as_bytes(),
            length: metadata.len(),
            mode: metadata.permissions().mode(),
            modified: metadata.modified().expect("modified time"),
            accessed: metadata.accessed().expect("access time"),
        }
    }

    /// Only the metadata, for a file read by the caller afterwards.
    fn metadata_of(path: &Path) -> (u32, SystemTime, SystemTime) {
        let metadata = fs::metadata(path).expect("file has metadata");
        (
            metadata.permissions().mode(),
            metadata.modified().expect("modified time"),
            metadata.accessed().expect("access time"),
        )
    }

    fn digest_of(bytes: &[u8]) -> [u8; 32] {
        *blake3::hash(bytes).as_bytes()
    }
}

/// A directory holding the fixture at its legacy name, `store.memory`.
struct Site {
    directory: TempDir,
}

impl Site {
    fn with_legacy_store() -> Self {
        let site = Self {
            directory: tempfile::tempdir().expect("temp directory"),
        };
        fs::write(site.legacy_path(), HISTORY).expect("fixture copies");
        fs::set_permissions(site.legacy_path(), fs::Permissions::from_mode(0o640))
            .expect("legacy permissions");
        site
    }

    fn legacy_path(&self) -> PathBuf {
        self.directory.path().join("store.memory")
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("store.matrix")
    }

    fn temporary_path(&self) -> PathBuf {
        self.directory.path().join("store.matrix.upgrading")
    }

    fn request(&self) -> EngineOpen {
        EngineOpen::new(self.path(), SchemaVersion::new(1)).with_versioning(
            VersioningPolicy::new(VersionedStoreName::new("history"))
                .with_recovery_topology(VersionedRecoveryTopology::LocalCheckpoint),
        )
    }

    fn open(&self) -> Store {
        Store::open(self.request())
    }

    /// The old engine, memory-engine 0.20.0, opening the legacy path as
    /// the writer it is.
    fn old_writer(&self) -> Result<legacy_memory_engine::Engine, legacy_memory_engine::Error> {
        legacy_memory_engine::Engine::open(
            legacy_memory_engine::EngineOpen::new(
                self.legacy_path(),
                legacy_memory_engine::SchemaVersion::new(1),
            )
            .with_versioning(
                legacy_memory_engine::VersioningPolicy::new(
                    legacy_memory_engine::VersionedStoreName::new("history"),
                )
                .with_recovery_topology(
                    legacy_memory_engine::VersionedRecoveryTopology::LocalCheckpoint,
                ),
            ),
        )
    }

    fn names_in_directory(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.directory.path())
            .expect("directory reads")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }
}

/// The matrix store opened with its two families registered.
struct Store {
    engine: Engine,
    thoughts: TableReference<Thought>,
    tallies: IdentifiedTableReference<Tally>,
}

impl Store {
    fn open(request: EngineOpen) -> Self {
        Self::registered(Engine::open(request).expect("the store opens"))
    }

    fn registered(mut engine: Engine) -> Self {
        let thoughts = engine
            .register_table(TableDescriptor::new(
                TableName::new("thoughts"),
                FamilyName::new("thought"),
                SchemaHash::for_label("thought-v1"),
            ))
            .expect("thoughts register");
        let tallies = engine
            .register_identified_table(IdentifiedTableDescriptor::new(
                TableName::new("tallies"),
                FamilyName::new("tally"),
                SchemaHash::for_label("tally-v1"),
            ))
            .expect("tallies register");
        Self {
            engine,
            thoughts,
            tallies,
        }
    }

    /// The rows the fixture's ten-entry history leaves.
    fn assert_fixture_rows(&self) {
        let thoughts = self
            .engine
            .match_records(QueryPlan::all(self.thoughts))
            .expect("thoughts read");
        assert_eq!(
            thoughts.records(),
            &[
                Thought::new("alpha", "second"),
                Thought::new("delta", "first"),
                Thought::new("gamma", "second"),
            ]
        );
        let tallies = self
            .engine
            .match_identified(IdentifiedQueryPlan::all(self.tallies))
            .expect("tallies read");
        let notes: Vec<&str> = tallies
            .records()
            .iter()
            .map(|record| record.value().note.as_str())
            .collect();
        assert_eq!(notes, ["one again", "two"]);
        let log = self.engine.versioned_commit_log().expect("log reads");
        assert_eq!(log.len(), 10);
        for pair in log.windows(2) {
            assert_eq!(
                pair[1].previous_entry_digest(),
                Some(pair[0].entry_digest())
            );
        }
        assert_eq!(
            self.engine.versioned_chain_head().expect("head reads"),
            log.last().map(VersionedCommitLogEntry::entry_digest)
        );
    }
}

fn is_already_open(refusal: &legacy_memory_engine::Error) -> bool {
    refusal.to_string().to_lowercase().contains("already open")
}

#[test]
fn the_legacy_store_of_a_matrix_path_is_the_memory_file_of_the_same_stem() {
    let legacy = LegacyStore::beside(Path::new("/data/engine.matrix")).expect("a matrix path");
    assert_eq!(legacy.path(), Path::new("/data/engine.memory"));
    assert!(LegacyStore::beside(Path::new("/data/engine.memory")).is_none());
    assert!(LegacyStore::beside(Path::new("/data/engine")).is_none());
    assert!(LegacyStore::beside(Path::new("/data/engine.db")).is_none());
}

#[test]
fn an_open_upgrades_a_memory_store_and_serves_the_rows_the_old_engine_wrote() {
    let site = Site::with_legacy_store();
    let before = Condition::of(&site.legacy_path());
    assert_eq!(before.digest, Condition::digest_of(HISTORY));

    let store = site.open();
    let upgrade = store.engine.suffix_upgrade().expect("the open upgraded");
    assert_eq!(upgrade.legacy_path(), site.legacy_path());
    assert_eq!(upgrade.matrix_path(), site.path());
    assert_eq!(upgrade.bytes(), HISTORY.len() as u64);
    assert!(store.engine.sema_conversion().is_none());
    store.assert_fixture_rows();

    // The legacy file is as it was, to the byte, the mode and the times.
    let (mode, modified, accessed) = Condition::metadata_of(&site.legacy_path());
    assert_eq!(
        (mode, modified, accessed),
        (before.mode, before.modified, before.accessed)
    );
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);
    // The matrix file is the legacy bytes (the open stamped nothing: the
    // fixture's layout and versioning policy are the engine's own), with
    // the legacy file's permissions.
    assert_eq!(
        fs::metadata(site.path())
            .expect("matrix file")
            .permissions()
            .mode(),
        before.mode
    );
    assert_eq!(site.names_in_directory(), ["store.matrix", "store.memory"]);
}

#[test]
fn an_upgraded_store_takes_its_writes_in_the_matrix_file_only() {
    let site = Site::with_legacy_store();
    let before = Condition::of(&site.legacy_path());
    {
        let store = site.open();
        store
            .engine
            .assert(matrix_engine::Assertion::new(
                store.thoughts,
                Thought::new("epsilon", "written after the upgrade"),
            ))
            .expect("the upgraded store takes a write");
    }
    // The legacy file did not take the write.
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);
    assert_ne!(Condition::of(&site.path()).digest, before.digest);
    // The write is in the matrix file.
    let store = site.open();
    assert!(store.engine.suffix_upgrade().is_none());
    let thoughts = store
        .engine
        .match_records(QueryPlan::all(store.thoughts))
        .expect("thoughts read");
    assert!(
        thoughts
            .records()
            .contains(&Thought::new("epsilon", "written after the upgrade"))
    );
    drop(store);
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);
}

#[test]
fn a_reopen_upgrades_nothing_and_reads_the_same_rows() {
    let site = Site::with_legacy_store();
    let before = Condition::of(&site.legacy_path());
    let first = site.open();
    assert!(first.engine.suffix_upgrade().is_some());
    drop(first);

    let second = site.open();
    assert!(second.engine.suffix_upgrade().is_none());
    second.assert_fixture_rows();
    drop(second);
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);
    assert_eq!(site.names_in_directory(), ["store.matrix", "store.memory"]);
}

#[test]
fn an_old_writer_is_refused_the_legacy_file_while_the_matrix_engine_is_open() {
    let site = Site::with_legacy_store();
    let store = site.open();

    let refusal = site
        .old_writer()
        .err()
        .expect("the old writer is refused while the fence is held");
    assert!(is_already_open(&refusal), "unexpected refusal: {refusal}");
    store.assert_fixture_rows();
    drop(store);

    // The fence is released with the engine: the old writer opens again.
    let writer = site
        .old_writer()
        .expect("the old writer opens after the engine drops");
    drop(writer);
}

#[test]
fn an_old_writer_holding_the_legacy_file_makes_the_upgrade_refuse_rather_than_copy() {
    let site = Site::with_legacy_store();
    let writer = site
        .old_writer()
        .expect("the old writer opens the legacy file");
    let before = Condition::of(&site.legacy_path());

    let refusal = Engine::open(site.request())
        .err()
        .expect("the upgrade is refused");
    assert!(
        matches!(&refusal, Error::LegacyStoreHeld { path } if path == &site.legacy_path()),
        "unexpected refusal: {refusal}"
    );
    // Nothing was copied: no matrix file, no temporary.
    assert_eq!(site.names_in_directory(), ["store.memory"]);
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);

    // Once the old writer lets go, the same open upgrades.
    drop(writer);
    let store = site.open();
    assert!(store.engine.suffix_upgrade().is_some());
    store.assert_fixture_rows();
}

#[test]
fn an_old_writer_holding_the_legacy_file_refuses_even_an_open_of_an_existing_matrix_file() {
    let site = Site::with_legacy_store();
    drop(site.open());
    let writer = site
        .old_writer()
        .expect("the old writer opens the legacy file");

    let refusal = Engine::open(site.request())
        .err()
        .expect("the open is refused while an old writer serves the legacy file");
    assert!(matches!(refusal, Error::LegacyStoreHeld { .. }));
    drop(writer);
    site.open().assert_fixture_rows();
}

#[test]
fn an_upgrade_interrupted_after_the_copy_leaves_no_matrix_file_and_the_reopen_completes_it() {
    let site = Site::with_legacy_store();
    let before = Condition::of(&site.legacy_path());

    let refusal = Engine::open(site.request().interrupted_at(OpenFault::AfterUpgradeCopied))
        .err()
        .expect("the interrupted open fails");
    assert!(matches!(
        refusal,
        Error::OpenInterrupted {
            fault: OpenFault::AfterUpgradeCopied
        }
    ));
    // No partial .matrix file is visible: only the temporary copy exists.
    assert_eq!(
        site.names_in_directory(),
        ["store.matrix.upgrading", "store.memory"]
    );
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);

    let store = site.open();
    assert!(store.engine.suffix_upgrade().is_some());
    store.assert_fixture_rows();
    drop(store);
    assert_eq!(site.names_in_directory(), ["store.matrix", "store.memory"]);
    // It ends as an uninterrupted upgrade ends.
    let uninterrupted = Site::with_legacy_store();
    drop(uninterrupted.open());
    assert_eq!(
        Condition::of(&site.path()).digest,
        Condition::of(&uninterrupted.path()).digest
    );
}

#[test]
fn a_failed_open_releases_the_fence_with_the_engine_it_never_became() {
    let site = Site::with_legacy_store();
    let refusal = Engine::open(
        site.request()
            .interrupted_at(OpenFault::AfterUpgradeRenamed),
    );
    assert!(refusal.is_err());
    drop(refusal);
    drop(
        site.old_writer()
            .expect("the old writer opens after the failed open"),
    );
}

#[test]
fn an_upgrade_interrupted_after_the_rename_leaves_the_complete_store_and_the_reopen_serves_it() {
    let site = Site::with_legacy_store();
    let before = Condition::of(&site.legacy_path());

    let refusal = Engine::open(
        site.request()
            .interrupted_at(OpenFault::AfterUpgradeRenamed),
    )
    .err()
    .expect("the interrupted open fails");
    assert!(matches!(
        refusal,
        Error::OpenInterrupted {
            fault: OpenFault::AfterUpgradeRenamed
        }
    ));
    // The matrix file is whole: the rename put the complete copy in place.
    assert_eq!(site.names_in_directory(), ["store.matrix", "store.memory"]);
    assert_eq!(Condition::of(&site.path()).digest, before.digest);
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);

    let store = site.open();
    assert!(store.engine.suffix_upgrade().is_none());
    store.assert_fixture_rows();
    drop(store);
    let uninterrupted = Site::with_legacy_store();
    drop(uninterrupted.open());
    assert_eq!(
        Condition::of(&site.path()).digest,
        Condition::of(&uninterrupted.path()).digest
    );
}

#[test]
fn a_stale_temporary_from_an_interrupted_attempt_is_removed_and_the_copy_redone() {
    let site = Site::with_legacy_store();
    fs::write(site.temporary_path(), b"half a copy").expect("stale temporary");

    let store = site.open();
    assert!(store.engine.suffix_upgrade().is_some());
    store.assert_fixture_rows();
    drop(store);
    assert_eq!(site.names_in_directory(), ["store.matrix", "store.memory"]);
}

#[test]
fn a_corrupt_matrix_file_beside_a_good_memory_file_is_refused_without_a_fallback() {
    let site = Site::with_legacy_store();
    let corrupt = vec![0x5a_u8; 8192];
    fs::write(site.path(), &corrupt).expect("corrupt matrix file");
    let before = Condition::of(&site.legacy_path());

    let refusal = Engine::open(site.request())
        .err()
        .expect("the corrupt matrix file is refused");
    assert!(!matches!(refusal, Error::LegacyStoreHeld { .. }));
    // No fallback: the legacy file was not read into place, and the corrupt
    // file is as it was; the legacy file is untouched.
    assert_eq!(fs::read(site.path()).expect("matrix file"), corrupt);
    assert_eq!(Condition::of(&site.legacy_path()), before);
    assert_eq!(site.names_in_directory(), ["store.matrix", "store.memory"]);
}

#[test]
fn a_path_that_does_not_end_matrix_opens_as_given() {
    let site = Site::with_legacy_store();
    let other = site.directory.path().join("store.db");
    let engine = Engine::open(EngineOpen::new(&other, SchemaVersion::new(1)))
        .expect("a new store opens at the given path");
    assert!(engine.suffix_upgrade().is_none());
    // The legacy file is not fenced: an old writer opens it meanwhile.
    drop(site.old_writer().expect("the old writer is not fenced"));
    drop(engine);
    assert!(other.exists());
}

#[test]
fn a_matrix_path_with_no_memory_file_beside_it_opens_a_new_store() {
    let directory = tempfile::tempdir().expect("temp directory");
    let path = directory.path().join("fresh.matrix");
    let engine =
        Engine::open(EngineOpen::new(&path, SchemaVersion::new(1))).expect("a new store opens");
    assert!(engine.suffix_upgrade().is_none());
    drop(engine);
    assert!(path.exists());
}

#[test]
fn an_old_writer_is_refused_the_legacy_file_while_a_reopened_matrix_engine_is_open() {
    let site = Site::with_legacy_store();
    drop(site.open());

    // The reopen upgrades nothing, and still holds the legacy file.
    let store = site.open();
    assert!(store.engine.suffix_upgrade().is_none());
    let refusal = site
        .old_writer()
        .err()
        .expect("the old writer is refused while the reopened engine serves");
    assert!(is_already_open(&refusal), "unexpected refusal: {refusal}");
    store.assert_fixture_rows();
    drop(store);
    drop(
        site.old_writer()
            .expect("the old writer opens after the engine drops"),
    );
}

#[test]
fn a_second_matrix_engine_is_refused_while_the_first_serves_the_upgraded_store() {
    let site = Site::with_legacy_store();
    let upgrading = site.open();
    assert!(Engine::open(site.request()).is_err());
    drop(upgrading);

    let reopened = site.open();
    assert!(Engine::open(site.request()).is_err());
    reopened.assert_fixture_rows();
}

#[test]
fn a_promotion_failed_after_the_copy_leaves_the_legacy_store_alone_authoritative() {
    let site = Site::with_legacy_store();
    let before = Condition::of(&site.legacy_path());
    assert!(Engine::open(site.request().interrupted_at(OpenFault::AfterUpgradeCopied)).is_err());
    // No matrix file exists to be written: the legacy file stays the one store,
    // unchanged, and its fence went with the failed open.
    assert!(!site.path().exists());
    assert_eq!(Condition::of(&site.legacy_path()).digest, before.digest);
    let writer = site
        .old_writer()
        .expect("the legacy store is open to one writer");
    assert!(matches!(
        Engine::open(site.request()),
        Err(Error::LegacyStoreHeld { .. })
    ));
    assert!(!site.path().exists());
    drop(writer);
}

#[test]
fn a_promotion_failed_after_the_rename_leaves_the_matrix_store_alone_authoritative() {
    let site = Site::with_legacy_store();
    assert!(
        Engine::open(
            site.request()
                .interrupted_at(OpenFault::AfterUpgradeRenamed)
        )
        .is_err()
    );
    assert!(site.path().exists());
    // The next open serves the matrix file, fenced against the legacy writer.
    let store = site.open();
    assert!(store.engine.suffix_upgrade().is_none());
    assert!(is_already_open(
        &site.old_writer().err().expect("the old writer is refused")
    ));
    assert!(Engine::open(site.request()).is_err());
    store.assert_fixture_rows();
}

/// The evidence coordination asked for, printed: the old engine's exact
/// refusal, the retained file read back, and the receipts of the first
/// open and of the reopen.
#[test]
fn the_evidence_of_one_upgrade() {
    let site = Site::with_legacy_store();
    let before = Condition::of(&site.legacy_path());
    let store = site.open();
    eprintln!(
        "evidence: first open receipt: {:?}",
        store.engine.suffix_upgrade()
    );
    let refusal = site.old_writer().err().expect("refused");
    eprintln!("evidence: old engine refusal: {refusal}");
    eprintln!("evidence: old engine refusal, debug: {refusal:?}");
    drop(store);
    let reopened = site.open();
    eprintln!(
        "evidence: reopen receipt: {:?}",
        reopened.engine.suffix_upgrade()
    );
    let refusal = site.old_writer().err().expect("refused");
    eprintln!("evidence: old engine refusal on reopen: {refusal}");
    drop(reopened);
    let after = Condition::of(&site.legacy_path());
    eprintln!("evidence: retained file before: {before:?}");
    eprintln!("evidence: retained file after:  {after:?}");
    assert_eq!(before, after);
}
