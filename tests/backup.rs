use std::fs;
use std::io;
use std::path::Path;

use matrix_engine::{
    Assertion, BackupError, BackupMode, BackupTarget, CommitSequence, Engine, EngineOpen,
    EngineRecord, FamilyName, QueryPlan, RecordKey, SchemaHash, SchemaVersion, TableDescriptor,
    TableName, TableReference, VersionedStoreName, VersioningPolicy,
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

#[test]
fn copies_the_durable_cut_and_history_without_retaining_the_source_fence() {
    for mode in [BackupMode::PreferReflink, BackupMode::Stream] {
        let place = tempfile::tempdir().unwrap();
        let source = place.path().join("source.matrix");
        let destination = place.path().join("backup.matrix");
        let (engine, table) = open(&source);
        let included = Entry("included".into());
        engine
            .assert(Assertion::new(table, included.clone()))
            .unwrap();

        let target = BackupTarget::new(&destination, mode).unwrap();
        let capture = engine.capture_backup(target).unwrap();
        assert!(!destination.exists());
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
        assert_eq!(backup.bytes, fs::metadata(&destination).unwrap().len());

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
    }
}

#[test]
fn captures_the_open_inode_not_a_later_occupant_of_the_source_name() {
    let place = tempfile::tempdir().unwrap();
    let path = place.path().join("source.matrix");
    let moved = place.path().join("moved.matrix");
    let destination = place.path().join("backup.matrix");
    let (source, table) = open(&path);
    let row = Entry("the open source".into());
    source.assert(Assertion::new(table, row.clone())).unwrap();
    fs::rename(&path, &moved).unwrap();
    fs::write(&path, b"a different inode").unwrap();

    source
        .capture_backup(BackupTarget::new(&destination, BackupMode::Stream).unwrap())
        .unwrap()
        .publish()
        .unwrap();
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
    let destination = place.path().join("backup.signal");
    fs::write(&archive, b"first archive").unwrap();
    let first = BackupTarget::new(&destination, BackupMode::Stream)
        .unwrap()
        .capture_archive(&archive)
        .unwrap();

    fs::write(&next, b"second archive").unwrap();
    fs::rename(&next, &archive).unwrap();
    assert_eq!(first.publish().unwrap().commit_sequence, None);
    let second = BackupTarget::new(&destination, BackupMode::Stream)
        .unwrap()
        .capture_archive(&archive)
        .unwrap();
    assert!(matches!(second.publish(), Err(BackupError::Publish(error))
        if error.kind() == io::ErrorKind::AlreadyExists));
    assert_eq!(fs::read(&destination).unwrap(), b"first archive");
    assert_eq!(fs::read(&archive).unwrap(), b"second archive");
    assert_eq!(fs::read_dir(place.path()).unwrap().count(), 2);
}
