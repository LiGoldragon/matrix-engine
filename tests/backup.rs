#![cfg(target_os = "linux")]

use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::Path;

use matrix_engine::{
    Assertion, BackupError, BackupMode, BackupTarget, CommitSequence, Engine, EngineOpen,
    EngineRecord, FamilyName, QueryPlan, RecordKey, SchemaHash, SchemaVersion, TableDescriptor,
    TableName, TableReference, VersionedStoreName, VersioningPolicy, restore_backup,
};
use rkyv::{Archive, Deserialize, Serialize};

#[derive(Archive, Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
struct Entry(String);

impl EngineRecord for Entry {
    fn record_key(&self) -> RecordKey {
        RecordKey::new(&self.0)
    }
}

fn open(path: &Path) -> (Engine, TableReference<Entry>) {
    let family = TableDescriptor::new(
        TableName::new("entries"),
        FamilyName::new("entry"),
        SchemaHash::for_label("entry"),
    );
    let mut engine = Engine::open(
        EngineOpen::new(path, SchemaVersion::new(1))
            .with_family(&family)
            .with_versioning(VersioningPolicy::new(VersionedStoreName::new("played"))),
    )
    .unwrap();
    let table = engine.register_table(family).unwrap();
    (engine, table)
}

fn reserve() -> NonZeroU64 {
    NonZeroU64::new(1024 * 1024).unwrap()
}

#[test]
fn copies_the_durable_cut_and_history_without_retaining_the_source_fence() {
    for mode in [BackupMode::PreferReflink, BackupMode::Stream] {
        let place = tempfile::tempdir().unwrap();
        let source = place.path().join("source.matrix");
        let bundle = place.path().join("backup");
        let destination = place.path().join("restored.matrix");
        let (engine, table) = open(&source);
        let included = Entry("included".into());
        engine
            .assert(Assertion::new(table, included.clone()))
            .unwrap();

        let target = BackupTarget::new("backup", mode, reserve()).unwrap();
        let capture = engine.capture_backup(target).unwrap();
        assert!(!bundle.exists());
        assert_eq!(
            engine.current_commit_sequence().unwrap(),
            CommitSequence::new(1)
        );
        let entries_at_cut = engine.versioned_commit_log().unwrap();
        assert_eq!(entries_at_cut.len(), 1);
        engine
            .assert(Assertion::new(table, Entry("after cut".into())))
            .unwrap();
        let backup = capture.publish().unwrap();
        assert_eq!(backup.commit_sequence, Some(CommitSequence::new(1)));
        let sealed = fs::read(bundle.join("store")).unwrap();
        assert_eq!(backup.bytes, sealed.len() as u64);
        assert_eq!(backup.digest, blake3::hash(&sealed));

        let carried = tempfile::tempdir().unwrap();
        let copy = carried.path().join("carried");
        fs::create_dir(&copy).unwrap();
        for entry in ["store", "receipt"] {
            fs::copy(bundle.join(entry), copy.join(entry)).unwrap();
        }
        assert_eq!(
            restore_backup(&copy, &destination, reserve()).unwrap(),
            backup
        );
        assert_eq!(fs::read(&destination).unwrap(), sealed);

        let (restored, restored_table) = open(&destination);
        assert_eq!(restored.versioned_commit_log().unwrap(), entries_at_cut);
        assert_eq!(
            restored
                .match_records(QueryPlan::all(restored_table))
                .unwrap()
                .records(),
            &[included],
        );
        let receipt = restored
            .assert(Assertion::new(
                restored_table,
                Entry("after restore".into()),
            ))
            .unwrap();
        assert_eq!(receipt.commit_sequence(), CommitSequence::new(2));
        assert_eq!(
            engine.current_commit_sequence().unwrap(),
            CommitSequence::new(2)
        );
        drop(restored);
        assert_eq!(fs::read(copy.join("store")).unwrap(), sealed);
    }
}

#[test]
fn captures_the_open_inode_not_a_later_occupant_of_the_source_name() {
    let place = tempfile::tempdir().unwrap();
    let path = place.path().join("source.matrix");
    let moved = place.path().join("moved.matrix");
    let bundle = place.path().join("backup");
    let destination = place.path().join("restored.matrix");
    let (source, table) = open(&path);
    let row = Entry("the open source".into());
    source.assert(Assertion::new(table, row.clone())).unwrap();
    fs::rename(&path, &moved).unwrap();
    fs::write(&path, b"a different inode").unwrap();

    source
        .capture_backup(BackupTarget::new("backup", BackupMode::Stream, reserve()).unwrap())
        .unwrap()
        .publish()
        .unwrap();
    restore_backup(&bundle, &destination, reserve()).unwrap();
    let (restored, table) = open(&destination);
    assert_eq!(
        restored
            .match_records(QueryPlan::all(table))
            .unwrap()
            .records(),
        &[row]
    );
    assert_eq!(fs::read(path).unwrap(), b"a different inode");
}

#[test]
fn published_archive_is_captured_at_one_replacement_and_never_overwritten() {
    let place = tempfile::tempdir().unwrap();
    let archive = place.path().join("source.signal");
    let next = place.path().join("next.signal");
    let bundle = place.path().join("backup");
    let destination = place.path().join("restored.signal");
    fs::write(&archive, b"first archive").unwrap();
    let first = BackupTarget::new("backup", BackupMode::Stream, reserve())
        .unwrap()
        .capture_archive(&archive)
        .unwrap();

    fs::write(&next, b"second archive").unwrap();
    fs::rename(&next, &archive).unwrap();
    assert_eq!(first.publish().unwrap().commit_sequence, None);
    let second = BackupTarget::new("backup", BackupMode::Stream, reserve())
        .unwrap()
        .capture_archive(&archive)
        .unwrap();
    assert!(matches!(second.publish(), Err(BackupError::Publish(error))
        if error.kind() == io::ErrorKind::AlreadyExists));
    assert_eq!(fs::read_dir(place.path()).unwrap().count(), 2);
    restore_backup(&bundle, &destination, reserve()).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), b"first archive");
    assert_eq!(fs::read(&archive).unwrap(), b"second archive");
    fs::write(&destination, b"existing writable store").unwrap();
    assert!(matches!(
        restore_backup(&bundle, &destination, reserve()),
        Err(BackupError::Publish(error)) if error.kind() == io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read(&destination).unwrap(), b"existing writable store");
    assert_eq!(fs::read_dir(place.path()).unwrap().count(), 3);
}

#[test]
fn damaged_data_receipt_and_unfinished_bundles_do_not_install_a_restore() {
    let place = tempfile::tempdir().unwrap();
    let archive = place.path().join("source.signal");
    let bundle = place.path().join("backup");
    let data = bundle.join("store");
    let sidecar = bundle.join("receipt");
    let destination = place.path().join("restored.signal");
    let original = b"the complete archive";
    fs::write(&archive, original).unwrap();
    BackupTarget::new("backup", BackupMode::Stream, reserve())
        .unwrap()
        .capture_archive(&archive)
        .unwrap()
        .publish()
        .unwrap();

    let mut damaged = *original;
    damaged[0] ^= 1;
    fs::write(&data, damaged).unwrap();
    assert!(matches!(
        restore_backup(&bundle, &destination, reserve()),
        Err(BackupError::DigestMismatch)
    ));
    assert!(!destination.exists());

    fs::write(&data, &original[..original.len() - 1]).unwrap();
    assert!(matches!(
        restore_backup(&bundle, &destination, reserve()),
        Err(BackupError::LengthMismatch { .. })
    ));
    assert!(!destination.exists());

    fs::write(&data, original).unwrap();
    let receipt = fs::read(&sidecar).unwrap();
    let mut damaged_receipt = receipt.clone();
    damaged_receipt[0] ^= 1;
    fs::write(&sidecar, damaged_receipt).unwrap();
    assert!(matches!(
        restore_backup(&bundle, &destination, reserve()),
        Err(BackupError::InvalidReceipt)
    ));
    assert!(!destination.exists());

    fs::write(&sidecar, receipt).unwrap();
    let unfinished = place.path().join(".matrix-backup-unfinished-trial");
    fs::rename(&bundle, &unfinished).unwrap();
    assert!(matches!(
        restore_backup(&unfinished, &destination, reserve()),
        Err(BackupError::InvalidReceipt)
    ));
    assert!(!destination.exists());
    assert_eq!(fs::read_dir(place.path()).unwrap().count(), 2);
}

#[test]
fn refuses_a_distant_destination_or_an_unaffordable_reserve() {
    let place = tempfile::tempdir().unwrap();
    let path = place.path().join("source.matrix");
    let (source, table) = open(&path);
    for name in ["/far/backup", "near/backup", "./backup", "../backup", ""] {
        assert!(matches!(
            BackupTarget::new(name, BackupMode::Stream, reserve()),
            Err(BackupError::NotBesideStore)
        ));
    }
    let target = BackupTarget::new("backup", BackupMode::Stream, NonZeroU64::MAX).unwrap();
    assert!(matches!(
        source.capture_backup(target),
        Err(BackupError::InsufficientSpace { .. })
    ));
    assert_eq!(fs::read_dir(place.path()).unwrap().count(), 1);
    let receipt = source
        .assert(Assertion::new(table, Entry("after refusal".into())))
        .unwrap();
    assert_eq!(receipt.commit_sequence(), CommitSequence::new(1));
}
