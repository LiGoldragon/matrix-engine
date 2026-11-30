//! Writes the legacy memory-engine store matrix-engine's upgrade tests read.
//!
//! The store beside this file, `history.memory`, is the output of
//! memory-engine 0.20.0 at revision 32610884907461dc58c6c143f6f9fec0f13695fc,
//! the engine that wrote `.memory` files, linked here as the dev-dependency
//! `legacy-memory-engine`. Regenerate it on the build host with
//!
//! ```text
//! cargo run --example write_memory_fixtures -- tests/fixtures/memory
//! ```
//!
//! The output is deterministic: two runs write byte-identical stores.
//!
//! `history.memory` holds a versioned history of ten entries: 1 assert
//! alpha, 2 assert beta, 3 assert gamma, 4 mutate alpha, 5 assert tally 1,
//! 6 retract beta, 7 assert delta, 8 mutate tally 1, 9 assert tally 2,
//! 10 mutate gamma. Its rows at the end are thoughts alpha (second), delta
//! (first) and gamma (second), and tallies "one again" and "two".

use std::path::Path;

use legacy_memory_engine::{
    Assertion, Engine, EngineOpen, EngineRecord, FamilyName, IdentifiedAssertion,
    IdentifiedMutation, IdentifiedTableDescriptor, Mutation, RecordKey, Retraction, SchemaHash,
    SchemaVersion, TableDescriptor, TableName, VersionedRecoveryTopology, VersionedStoreName,
    VersioningPolicy,
};
use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};

#[derive(Archive, RkyvSerialize, RkyvDeserialize, Debug, Clone, PartialEq, Eq)]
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
struct Tally {
    note: String,
}

impl Tally {
    fn new(note: &str) -> Self {
        Self {
            note: note.to_owned(),
        }
    }
}

struct Writer;

impl Writer {
    fn open(path: &Path, topology: VersionedRecoveryTopology) -> Engine {
        Engine::open(
            EngineOpen::new(path, SchemaVersion::new(1)).with_versioning(
                VersioningPolicy::new(VersionedStoreName::new("history"))
                    .with_recovery_topology(topology),
            ),
        )
        .expect("legacy engine opens")
    }

    fn thoughts() -> TableDescriptor<Thought> {
        TableDescriptor::new(
            TableName::new("thoughts"),
            FamilyName::new("thought"),
            SchemaHash::for_label("thought-v1"),
        )
    }

    fn tallies() -> IdentifiedTableDescriptor<Tally> {
        IdentifiedTableDescriptor::new(
            TableName::new("tallies"),
            FamilyName::new("tally"),
            SchemaHash::for_label("tally-v1"),
        )
    }

    /// Ten entries: 1 assert alpha, 2 assert beta, 3 assert gamma,
    /// 4 mutate alpha, 5 assert tally 1, 6 retract beta, 7 assert delta,
    /// 8 mutate tally 1, 9 assert tally 2, 10 mutate gamma.
    fn write_history(engine: &mut Engine) {
        let thoughts = engine.register_table(Self::thoughts()).expect("thoughts");
        let tallies = engine
            .register_identified_table(Self::tallies())
            .expect("tallies");
        engine
            .assert(Assertion::new(thoughts, Thought::new("alpha", "first")))
            .expect("1");
        engine
            .assert(Assertion::new(thoughts, Thought::new("beta", "first")))
            .expect("2");
        engine
            .assert(Assertion::new(thoughts, Thought::new("gamma", "first")))
            .expect("3");
        engine
            .mutate(Mutation::new(thoughts, Thought::new("alpha", "second")))
            .expect("4");
        let tally = engine
            .assert_identified(IdentifiedAssertion::new(tallies, Tally::new("one")))
            .expect("5")
            .identifier();
        engine
            .retract(Retraction::new(thoughts, RecordKey::new("beta")))
            .expect("6");
        engine
            .assert(Assertion::new(thoughts, Thought::new("delta", "first")))
            .expect("7");
        engine
            .mutate_identified(IdentifiedMutation::new(
                tallies,
                tally,
                Tally::new("one again"),
            ))
            .expect("8");
        engine
            .assert_identified(IdentifiedAssertion::new(tallies, Tally::new("two")))
            .expect("9");
        engine
            .mutate(Mutation::new(thoughts, Thought::new("gamma", "second")))
            .expect("10");
    }

    fn entries(path: &Path) {
        let mut engine = Self::open(path, VersionedRecoveryTopology::LocalCheckpoint);
        Self::write_history(&mut engine);
    }
}

fn main() {
    let directory = std::env::args().nth(1).expect("output directory");
    let directory = Path::new(&directory);
    std::fs::create_dir_all(directory).expect("output directory");
    Writer::entries(&directory.join("history.memory"));
}
