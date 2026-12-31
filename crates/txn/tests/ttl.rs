//! Row deletion policies (TTL, #333): `Database::delete_expired` and its schedule.

use std::sync::Arc;
use std::time::Duration;

use prost_types::{ListValue, value::Kind};
use spanbolt_ddl::{Dialect, Schema, parse_statement};
use spanbolt_storage::{DbState, KeySet, Mutation, Target, Timestamp, WriteKind, scan};
use spanbolt_txn::{Clock, Database};

const DAY: i64 = 86_400_000_000;
/// The frozen clock: 2026-12-04T12:00:00Z.
const NOW: i64 = 1_796_385_600_000_000;

fn database(ddl: &[&str]) -> Arc<Database> {
    let mut schema = Schema {
        dialect: Dialect::GoogleSql,
        ..Schema::default()
    };
    for s in ddl {
        schema
            .apply(&parse_statement(s).expect("parse"))
            .expect("ddl applies");
    }
    let clock = Arc::new(Clock::default());
    clock.set(Some(Timestamp::from_micros(NOW)));
    Arc::new(Database::new(clock, DbState::new(schema).expect("state")))
}

fn v(s: Option<String>) -> prost_types::Value {
    prost_types::Value {
        kind: Some(match s {
            Some(s) => Kind::StringValue(s),
            None => Kind::NullValue(0),
        }),
    }
}

fn ts(micros: i64) -> Option<String> {
    Some(Timestamp::from_micros(micros).to_rfc3339())
}

fn write(db: &Database, table: &str, cols: &[&str], rows: Vec<Vec<Option<String>>>) {
    let cat = db.latest().state.catalog.clone();
    let cols: Vec<String> = cols.iter().map(|c| c.to_string()).collect();
    let rows: Vec<ListValue> = rows
        .into_iter()
        .map(|r| ListValue {
            values: r.into_iter().map(v).collect(),
        })
        .collect();
    let m = Mutation::write(&cat, WriteKind::Insert, table, &cols, &rows).expect("mutation");
    db_commit(db, &[m]);
}

/// Commits blind mutations.
fn db_commit(db: &Database, ms: &[Mutation]) {
    let reads = Default::default();
    db.commit(spanbolt_txn::CommitInput {
        read_ts: None,
        reads: &reads,
        catalog: &db.latest().state.catalog,
        mutations: ms,
        dml_ops: 0,
        drawn: &[],
        dml_now: &[],
        marks: Default::default(),
        age: 0,
    })
    .expect("commit");
}

fn n(i: i64) -> Option<String> {
    Some(i.to_string())
}

fn keys(db: &Database, table: &str) -> Vec<i64> {
    let state = db.latest().state.clone();
    let t = state.catalog.table_id(table).expect("table");
    let spans = state
        .spans(Target::Table(t), &KeySet::all())
        .expect("spans");
    scan(&state.tables[t], &spans)
        .map(|(_, row)| match &row[0] {
            spanbolt_storage::Value::Int64(k) => *k,
            other => panic!("{other:?}"),
        })
        .collect()
}

fn index_len(db: &Database, index: &str) -> usize {
    let state = db.latest().state.clone();
    let ix = state.catalog.index_id(index).expect("index");
    state.indexes[ix].len()
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE Events (Id INT64 NOT NULL, Ts TIMESTAMP, Note STRING(MAX)) PRIMARY KEY (Id), \
     ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 1 DAY))",
    "CREATE TABLE Children (Id INT64 NOT NULL, C INT64 NOT NULL) PRIMARY KEY (Id, C), \
     INTERLEAVE IN PARENT Events ON DELETE CASCADE",
    "CREATE INDEX EventsByNote ON Events(Note)",
    "CREATE TABLE Plain (Id INT64 NOT NULL, Ts TIMESTAMP) PRIMARY KEY (Id)",
];

fn seeded(extra: &[&str]) -> Arc<Database> {
    let ddl: Vec<&str> = SCHEMA.iter().chain(extra).copied().collect();
    let db = database(&ddl);
    write(
        &db,
        "Events",
        &["Id", "Ts", "Note"],
        vec![
            vec![n(1), ts(NOW - 2 * DAY), Some("a".into())],
            vec![n(2), ts(NOW - DAY / 2), Some("b".into())],
            vec![n(3), None, Some("c".into())],
            vec![n(4), ts(NOW + DAY), Some("d".into())],
            vec![n(5), ts(0), Some("e".into())],
            // A millisecond short of a day old. (Commits move the commit clock a microsecond
            // past the frozen time each.)
            vec![n(6), ts(NOW - DAY + 1000), Some("f".into())],
        ],
    );
    write(
        &db,
        "Children",
        &["Id", "C"],
        vec![vec![n(1), n(1)], vec![n(1), n(2)], vec![n(2), n(1)]],
    );
    write(&db, "Plain", &["Id", "Ts"], vec![vec![n(1), ts(0)]]);
    db
}

#[test]
fn deletes_expired_rows_with_their_children_and_index_entries() {
    let db = seeded(&[]);
    assert_eq!(db.delete_expired().expect("ttl"), 2);
    assert_eq!(keys(&db, "Events"), [2, 3, 4, 6]);
    assert_eq!(keys(&db, "Children"), [2]);
    assert_eq!(index_len(&db, "EventsByNote"), 4);
    // A table without a policy keeps its rows, however old.
    assert_eq!(keys(&db, "Plain"), [1]);
}

#[test]
fn nothing_expired_commits_nothing() {
    let db = seeded(&[]);
    db.delete_expired().expect("ttl");
    let before = db.latest().ts;
    assert_eq!(db.delete_expired().expect("ttl"), 0);
    assert_eq!(db.latest().ts, before);
}

#[test]
fn now_is_the_commit_clock() {
    let db = seeded(&[]);
    db.delete_expired().expect("ttl");
    // Two milliseconds later row 6 expires, and half a day later row 2.
    db.clock().set(Some(Timestamp::from_micros(NOW + 2000)));
    assert_eq!(db.delete_expired().expect("ttl"), 1);
    assert_eq!(keys(&db, "Events"), [2, 3, 4]);
    db.clock()
        .set(Some(Timestamp::from_micros(NOW + DAY / 2 + 2000)));
    assert_eq!(db.delete_expired().expect("ttl"), 1);
    assert_eq!(keys(&db, "Events"), [3, 4]);
    assert_eq!(keys(&db, "Children"), Vec::<i64>::new());
}

#[test]
fn change_log_marks_the_transaction_as_ttl() {
    let db = seeded(&["CREATE CHANGE STREAM cs FOR ALL"]);
    let start = db.latest().ts;
    db.delete_expired().expect("ttl");
    let log = db.changes().read();
    let commits = log.between(start, db.latest().ts);
    let ttl: Vec<_> = commits.iter().filter(|c| c.marks.ttl).collect();
    assert_eq!(ttl.len(), 1);
    // Both deleted events and the cascaded children.
    let deletes = ttl[0].rows.iter().filter(|r| r.new.is_none()).count();
    assert_eq!(deletes, 4);
    assert!(
        commits
            .iter()
            .filter(|c| !c.marks.ttl)
            .all(|c| c.ts <= start)
    );
}

#[test]
fn schedule_counts_from_creation_and_last_run() {
    let db = seeded(&[]);
    let hour = Duration::from_secs(3600);
    let at = |m: i64| Timestamp::from_micros(m);
    let created = db.changes().read().since().as_micros();
    assert!(!db.row_deletion_due(at(created + 1), hour));
    assert!(db.row_deletion_due(at(created + 3_600_000_000), hour));
    // Marked run: not due again until another interval passes.
    assert!(!db.row_deletion_due(at(created + 3_600_000_001), hour));
    assert!(db.row_deletion_due(at(created + 7_200_000_000), hour));
}
