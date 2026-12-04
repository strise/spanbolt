//! Timestamps that are compared with commit timestamps come from the commit clock (#330).
//!
//! The clock is frozen, so every read of the time lands in one microsecond, as consecutive calls
//! can on Linux's clock: a value read from the wall clock then equals a commit timestamp, or falls
//! behind commits that ran ahead of wall time.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost_types::value::Kind;
use spanbolt_ddl::{Schema, parse_statement};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, SchemaExprs, Txn};
use spanbolt_storage::{DbState, Mutation, Timestamp, Value, WriteKind};
use spanbolt_txn::{Clock, Database, ReadWriteTxn, TimestampBound};

const DDL: &str = "CREATE TABLE T (K INT64 NOT NULL, D TIMESTAMP DEFAULT (CURRENT_TIMESTAMP()), \
     X TIMESTAMP, C TIMESTAMP OPTIONS (allow_commit_timestamp = true)) PRIMARY KEY (K)";

fn frozen_database() -> Arc<Database> {
    spanbolt_storage::expr::set_expr_evaluator(Some(Arc::new(SchemaExprs::new().expect("exprs"))));
    let mut schema = Schema::default();
    schema
        .apply(&parse_statement(DDL).expect("parse"))
        .expect("apply");
    let clock = Arc::new(Clock::default());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_micros();
    clock.set(Some(Timestamp::from_micros(now as i64)));
    Arc::new(Database::new(clock, DbState::new(schema).expect("state")))
}

fn bools(rs: &pb::ResultSet) -> Vec<Vec<bool>> {
    rs.rows
        .iter()
        .map(|r| {
            r.values
                .iter()
                .map(|v| match &v.kind {
                    Some(Kind::BoolValue(b)) => *b,
                    other => panic!("not a BOOL: {other:?}"),
                })
                .collect()
        })
        .collect()
}

fn query(e: &Engine, db: &Arc<Database>, sql: &str) -> Vec<Vec<bool>> {
    let txn = db.read_only(TimestampBound::Strong).expect("snapshot");
    let req = pb::ExecuteSqlRequest {
        sql: sql.into(),
        ..Default::default()
    };
    bools(&e.execute_sql(db, Txn::ReadOnly(&txn), &req).expect("query"))
}

fn dml(e: &Engine, db: &Arc<Database>, sql: &str) -> Timestamp {
    let txn = Arc::new(ReadWriteTxn::new(db.clone()));
    let req = pb::ExecuteSqlRequest {
        sql: sql.into(),
        ..Default::default()
    };
    e.execute_sql(db, Txn::ReadWrite(&txn), &req).expect("dml");
    txn.commit(&txn.catalog(), &[]).expect("commit").ts
}

/// Inserts `k` with a mutation, C the commit timestamp and D left to its DEFAULT.
fn insert(db: &Arc<Database>, k: i64) -> Timestamp {
    let txn = ReadWriteTxn::new(db.clone());
    let catalog = txn.catalog();
    let table = catalog.table_id("T").expect("table");
    let m = Mutation::Write {
        kind: WriteKind::Insert,
        table,
        columns: vec![0, 3],
        rows: vec![vec![Value::Int64(k), Value::Null]],
        commit_ts_cells: vec![(0, 1)],
    };
    txn.commit(&catalog, &[m]).expect("commit").ts
}

#[test]
fn dml_default_is_the_statement_time_between_commits() {
    let (e, db) = (Engine::default(), frozen_database());
    insert(&db, 1);
    dml(
        &e,
        &db,
        "INSERT INTO T (K, X, C) VALUES (2, CURRENT_TIMESTAMP(), PENDING_COMMIT_TIMESTAMP())",
    );
    assert_eq!(
        query(
            &e,
            &db,
            "SELECT D = X, D < C, D > (SELECT C FROM T WHERE K = 1) FROM T WHERE K = 2"
        ),
        [[true, true, true]]
    );
}

#[test]
fn mutation_default_is_between_commits() {
    let (e, db) = (Engine::default(), frozen_database());
    insert(&db, 1);
    insert(&db, 2);
    assert_eq!(
        query(
            &e,
            &db,
            "SELECT D < C, D > (SELECT C FROM T WHERE K = 1) FROM T WHERE K = 2"
        ),
        [[true, true]]
    );
    assert_eq!(query(&e, &db, "SELECT D < C FROM T WHERE K = 1"), [[true]]);
}

#[test]
fn read_only_current_timestamp_is_after_the_commits_it_reads() {
    let (e, db) = (Engine::default(), frozen_database());
    insert(&db, 1);
    insert(&db, 2);
    assert_eq!(
        query(&e, &db, "SELECT CURRENT_TIMESTAMP() > C FROM T ORDER BY K"),
        [[true], [true]]
    );
}

#[test]
fn exact_staleness_counts_back_from_the_commit_clock() {
    let db = frozen_database();
    insert(&db, 1);
    let c = insert(&db, 2);
    let ro = db
        .read_only(TimestampBound::ExactStaleness(Duration::ZERO))
        .expect("snapshot");
    assert!(
        ro.read_ts >= c,
        "read at {:?} before commit {c:?}",
        ro.read_ts
    );
    assert!(
        db.snapshot(TimestampBound::ExactStaleness(Duration::ZERO))
            .expect("version")
            .ts
            >= c
    );
}

#[test]
fn ddl_default_backfill_is_between_commits() {
    let (e, db) = (Engine::default(), frozen_database());
    insert(&db, 1);
    db.update_schema(|s| {
        let mut schema = (*s.schema).clone();
        let add = "ALTER TABLE T ADD COLUMN E TIMESTAMP DEFAULT (CURRENT_TIMESTAMP())";
        schema
            .apply(&parse_statement(add).expect("parse"))
            .expect("apply");
        Ok(schema)
    })
    .expect("ddl");
    insert(&db, 2);
    assert_eq!(
        query(
            &e,
            &db,
            "SELECT E > (SELECT C FROM T WHERE K = 1), E < (SELECT C FROM T WHERE K = 2) \
             FROM T WHERE K = 1"
        ),
        [[true, true]]
    );
}
