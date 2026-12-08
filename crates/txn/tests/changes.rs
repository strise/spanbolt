//! Data changes kept per commit for change stream reads.

use std::sync::Arc;

use prost_types::{ListValue, value::Kind};
use spanbolt_ddl::{ColumnType, OpaqueObject};
use spanbolt_storage::testing::*;
use spanbolt_storage::{DbState, KeySet, Mutation, Timestamp, Value, WriteKind};
use spanbolt_txn::{Clock, CommitChanges, Database, ReadWriteTxn};

fn sv(s: &str) -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::StringValue(s.into())),
    }
}

/// Tables T(K, V, N) and U(A), with the change streams `streams` (their DDL).
fn db(streams: &[&str], budget: Option<usize>) -> Arc<Database> {
    let mut sch = schema(
        vec![
            table(
                "T",
                vec![
                    not_null(col("K", ColumnType::Int64)),
                    col("V", ColumnType::String(None)),
                    col("N", ColumnType::Int64),
                ],
                vec![asc("K")],
            ),
            table(
                "U",
                vec![not_null(col("A", ColumnType::Int64))],
                vec![asc("A")],
            ),
        ],
        vec![],
    );
    for (i, ddl) in streams.iter().enumerate() {
        sch.opaque.push(OpaqueObject {
            kind: "CHANGE STREAM".into(),
            name: format!("cs{i}"),
            ddl: (*ddl).into(),
            printed: None,
        });
    }
    let state = DbState::new(sch).unwrap_or_else(|e| panic!("{e}"));
    let db = Database::new(Arc::new(Clock::default()), state);
    Arc::new(match budget {
        Some(b) => db.with_change_log_budget(b),
        None => db,
    })
}

fn write(db: &Database, kind: WriteKind, table: &str, cols: &[&str], row: &[&str]) -> Mutation {
    let cat = db.latest().state.catalog.clone();
    let cols: Vec<String> = cols.iter().map(|c| (*c).into()).collect();
    Mutation::write(
        &cat,
        kind,
        table,
        &cols,
        &[ListValue {
            values: row.iter().map(|v| sv(v)).collect(),
        }],
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn delete(db: &Database, k: i64) -> Mutation {
    let cat = db.latest().state.catalog.clone();
    Mutation::delete(&cat, "T", KeySet::keys(vec![vec![Value::Int64(k)]]))
        .unwrap_or_else(|e| panic!("{e}"))
}

fn commit(db: &Arc<Database>, muts: &[Mutation]) -> Timestamp {
    let txn = ReadWriteTxn::new(db.clone());
    txn.commit(&txn.catalog(), muts)
        .unwrap_or_else(|e| panic!("{e}"))
        .ts
}

fn all(db: &Database) -> Vec<Arc<CommitChanges>> {
    db.changes().read().between(
        Timestamp::from_nanos(0),
        Timestamp::from_nanos(4_000_000_000_000_000_000),
    )
}

fn n(row: &Option<spanbolt_storage::Row>) -> Option<Value> {
    row.as_ref().map(|r| r[2].clone())
}

const ALL: &str = "CREATE CHANGE STREAM cs0 FOR ALL";

#[test]
fn without_change_streams_nothing_is_kept() {
    let db = db(&[], None);
    commit(
        &db,
        &[write(
            &db,
            WriteKind::Insert,
            "T",
            &["K", "N"],
            &["1", "10"],
        )],
    );
    assert!(db.changes().read().is_empty());
}

#[test]
fn keeps_each_commits_rows_before_and_after() {
    let db = db(&[ALL], None);
    let t1 = commit(
        &db,
        &[write(
            &db,
            WriteKind::Insert,
            "T",
            &["K", "N"],
            &["1", "10"],
        )],
    );
    let t2 = commit(
        &db,
        &[write(
            &db,
            WriteKind::Update,
            "T",
            &["K", "N"],
            &["1", "11"],
        )],
    );
    let t3 = commit(&db, &[delete(&db, 1)]);
    let log = all(&db);
    assert_eq!(
        log.iter().map(|c| (c.ts, c.txn)).collect::<Vec<_>>(),
        vec![(t1, 1), (t2, 2), (t3, 3)]
    );
    let r = |i: usize| &log[i].rows[0];
    assert_eq!((n(&r(0).old), n(&r(0).new)), (None, Some(Value::Int64(10))));
    assert_eq!(
        (n(&r(1).old), n(&r(1).new)),
        (Some(Value::Int64(10)), Some(Value::Int64(11)))
    );
    assert_eq!(r(1).note.columns, vec![0, 2]);
    assert_eq!((n(&r(2).old), n(&r(2).new)), (Some(Value::Int64(11)), None));
}

#[test]
fn old_values_are_the_last_committed_not_the_transactions_snapshot() {
    let db = db(&[ALL], None);
    commit(
        &db,
        &[write(
            &db,
            WriteKind::Insert,
            "T",
            &["K", "N"],
            &["1", "10"],
        )],
    );
    let w = ReadWriteTxn::new(db.clone());
    commit(
        &db,
        &[write(
            &db,
            WriteKind::Update,
            "T",
            &["K", "N"],
            &["1", "11"],
        )],
    );
    let blind = write(&db, WriteKind::Update, "T", &["K", "N"], &["1", "12"]);
    w.commit(&w.catalog(), &[blind])
        .unwrap_or_else(|e| panic!("{e}"));
    let last = all(&db).pop().unwrap_or_else(|| panic!("no changes"));
    assert_eq!(
        (n(&last.rows[0].old), n(&last.rows[0].new)),
        (Some(Value::Int64(11)), Some(Value::Int64(12)))
    );
}

#[test]
fn net_effect_per_row_and_replace_is_noted() {
    let db = db(&[ALL], None);
    commit(
        &db,
        &[write(
            &db,
            WriteKind::Insert,
            "T",
            &["K", "N"],
            &["1", "10"],
        )],
    );
    commit(
        &db,
        &[
            write(&db, WriteKind::Replace, "T", &["K", "V"], &["1", "a"]),
            write(&db, WriteKind::Insert, "T", &["K"], &["2"]),
            delete(&db, 2),
            write(&db, WriteKind::Insert, "U", &["A"], &["5"]),
        ],
    );
    let last = all(&db).pop().unwrap_or_else(|| panic!("no changes"));
    // Row 2 was inserted and deleted: nothing. Rows by table id, then key.
    assert_eq!(last.rows.len(), 2);
    assert_eq!(last.rows[0].table, 0);
    assert!(last.rows[0].note.replaced);
    assert_eq!(n(&last.rows[0].old), Some(Value::Int64(10)));
    assert_eq!(n(&last.rows[0].new), Some(Value::Null));
    assert_eq!(last.rows[1].table, 1);
}

#[test]
fn only_tracked_tables_are_kept() {
    let db = db(&["CREATE CHANGE STREAM cs0 FOR U"], None);
    commit(&db, &[write(&db, WriteKind::Insert, "T", &["K"], &["1"])]);
    assert!(db.changes().read().is_empty());
    commit(&db, &[write(&db, WriteKind::Insert, "U", &["A"], &["1"])]);
    assert_eq!(all(&db).len(), 1);
}

#[test]
fn the_budget_drops_the_oldest_and_says_how_far() {
    let db = db(&[ALL], Some(2000));
    let mut ts = Vec::new();
    for k in 0..50 {
        let k = k.to_string();
        ts.push(commit(
            &db,
            &[write(
                &db,
                WriteKind::Insert,
                "T",
                &["K", "V"],
                &[&k, "some text"],
            )],
        ));
    }
    let log = db.changes().read();
    assert!(log.bytes() <= 2000, "{} bytes kept", log.bytes());
    let kept = log.between(
        Timestamp::from_nanos(0),
        Timestamp::from_nanos(4_000_000_000_000_000_000),
    );
    assert!(!kept.is_empty() && kept.len() < 50);
    assert_eq!(kept.last().map(|c| c.ts), ts.last().copied());
    let first = kept[0].ts;
    assert!(log.pruned_until().is_some_and(|p| p < first));
}

/// A snapshot load restores the change log and its start, less what passed the retention period
/// while the database was saved.
#[test]
fn a_load_restores_the_log_within_retention() {
    let db = db(
        &["CREATE CHANGE STREAM cs0 FOR ALL OPTIONS (retention_period = '1d')"],
        None,
    );
    let t1 = commit(&db, &[write(&db, WriteKind::Insert, "T", &["K"], &["1"])]);
    let t2 = commit(&db, &[write(&db, WriteKind::Insert, "T", &["K"], &["2"])]);
    let since = db.changes().read().since();
    let load_at = |now: Timestamp| {
        let (v, image) = db.image();
        let clock = Arc::new(Clock::default());
        clock.set(Some(now));
        let loaded = Database::at_version(clock, v).with_change_log(image);
        let log = loaded.changes().read();
        assert_eq!(log.since(), since);
        log.between(since, t2)
            .iter()
            .map(|c| c.ts)
            .collect::<Vec<_>>()
    };
    let day = 86_400_000_000_000i128;
    assert_eq!(load_at(t2), [t1, t2]);
    // A day after t1 but not after t2: t1's changes are gone.
    let mid = Timestamp::from_nanos(t1.as_nanos() + day + (t2.as_nanos() - t1.as_nanos()) / 2);
    assert_eq!(load_at(mid), [t2]);
    assert!(load_at(Timestamp::from_nanos(t2.as_nanos() + day + 1_000)).is_empty());
}
