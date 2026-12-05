//! A PostgreSQL database's `information_schema` and `pg_catalog` in process: the database id in the
//! catalog columns, the relations each mode serves and each mode's oids. The rows themselves are
//! covered by `conformance/cases/pg/information_schema.case` and `pg_catalog.case`.

use std::sync::Arc;

use prost_types::value::Kind;
use spanbolt_ddl::{Dialect, Schema};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Options, Txn};
use spanbolt_storage::pg::PgDdl;
use spanbolt_storage::{Code, DbState, Error};
use spanbolt_txn::{Clock, Database, ReadOnlyTxn};

const DDL: &[&str] = &[
    "CREATE TABLE singers (id bigint NOT NULL, name varchar(100), PRIMARY KEY (id))",
    "CREATE INDEX singers_by_name ON singers (name)",
    "ALTER TABLE singers ADD COLUMN label varchar DEFAULT 'x'",
];

/// A database from `batches` of DDL statements, each applied as one `UpdateDatabaseDdl`.
fn database_of(batches: &[&[&str]]) -> Arc<Database> {
    spanbolt_storage::pg::set_pg_ddl(Some(Arc::new(spanbolt_sql::pg_ddl::PgDdl)));
    let mut schema = Schema {
        dialect: Dialect::PostgreSql,
        ..Schema::default()
    };
    for batch in batches {
        for ddl in *batch {
            let st = spanbolt_sql::pg_ddl::statement(&schema, ddl, false).expect("ddl translates");
            schema.apply(&st).expect("ddl applies");
            PgDdl::after_apply(&spanbolt_sql::pg_ddl::PgDdl, &mut schema, &st);
        }
        PgDdl::after_batch(&spanbolt_sql::pg_ddl::PgDdl, &mut schema);
    }
    Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ))
}

fn database() -> Arc<Database> {
    let batches: Vec<&[&str]> = DDL.iter().map(std::slice::from_ref).collect();
    database_of(&batches)
}

fn engine(emulator_compat: bool) -> Engine {
    Engine::new(Options { emulator_compat })
}

fn run(e: &Engine, db: &Arc<Database>, sql: &str) -> Result<Vec<String>, Error> {
    let req = pb::ExecuteSqlRequest {
        session: "projects/p/instances/i/databases/db7/sessions/s1".into(),
        sql: sql.into(),
        ..Default::default()
    };
    let txn = ReadOnlyTxn::new(db.latest());
    let rs = e.execute_sql(db, Txn::ReadOnly(&txn), &req)?;
    Ok(rs
        .rows
        .iter()
        .map(|r| {
            r.values
                .iter()
                .map(|v| match &v.kind {
                    Some(Kind::StringValue(s)) => s.clone(),
                    Some(Kind::BoolValue(b)) => b.to_string(),
                    _ => "NULL".into(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect())
}

#[test]
fn catalog_columns_hold_the_session_database() {
    let db = database();
    for compat in [false, true] {
        let e = engine(compat);
        let rows = run(
            &e,
            &db,
            "SELECT table_catalog, table_name FROM information_schema.tables \
             WHERE table_schema = 'public'",
        )
        .expect("tables");
        assert_eq!(rows, ["db7|singers"], "compat {compat}");
        let rows = run(
            &e,
            &db,
            "SELECT tablename, hasindexes FROM pg_catalog.pg_tables WHERE schemaname = 'public'",
        )
        .expect("pg_tables");
        assert_eq!(rows, ["singers|true"], "compat {compat}");
    }
}

#[test]
fn each_mode_serves_its_own_relations() {
    let db = database();
    let sql = "SELECT count(*) FROM information_schema.routines";
    // Cloud Spanner has information_schema.routines; the emulator doesn't.
    run(&engine(false), &db, sql).expect("production serves routines");
    let err = run(&engine(true), &db, sql).expect_err("the emulator has no routines");
    assert_eq!(err.code, Code::InvalidArgument);
    assert!(err.message.contains("does not exist"), "{}", err.message);
}

#[test]
fn oids_follow_each_modes_order() {
    let db = database();
    let sql = "SELECT oid, relname FROM pg_catalog.pg_class WHERE oid >= 100000 ORDER BY oid";
    // The emulator: the table, its primary key constraint, then the key's index.
    let rows = run(&engine(true), &db, sql).expect("pg_class");
    assert_eq!(
        rows,
        [
            "100000|singers",
            "100002|PK_singers",
            "100003|singers_by_name"
        ]
    );
    // Cloud Spanner: the table, then the key's index before its constraint.
    let rows = run(&engine(false), &db, sql).expect("pg_class");
    assert_eq!(
        rows,
        [
            "100000|singers",
            "100001|PK_singers",
            "100003|singers_by_name"
        ]
    );
    // The column default added later takes the next oid in both.
    let sql = "SELECT oid, adnum, adbin FROM pg_catalog.pg_attrdef";
    for compat in [false, true] {
        let rows = run(&engine(compat), &db, sql).expect("pg_attrdef");
        assert_eq!(rows, ["100004|3|'x'::text"], "compat {compat}");
    }
}

#[test]
fn cloud_spanner_numbers_a_batch_once_it_is_done() {
    let db = database_of(&[&[
        "CREATE TABLE p (a bigint PRIMARY KEY)",
        "CREATE INDEX p_by_a ON p (a)",
        "CREATE TABLE q (a bigint PRIMARY KEY)",
    ]]);
    let sql = "SELECT oid, relname FROM pg_catalog.pg_class WHERE oid >= 100000 ORDER BY oid";
    // The emulator numbers each statement as it applies.
    let rows = run(&engine(true), &db, sql).expect("pg_class");
    assert_eq!(
        rows,
        [
            "100000|p",
            "100002|PK_p",
            "100003|p_by_a",
            "100004|q",
            "100006|PK_q"
        ]
    );
    // Cloud Spanner: the tables, then the indexes.
    let rows = run(&engine(false), &db, sql).expect("pg_class");
    assert_eq!(
        rows,
        [
            "100000|p",
            "100001|PK_p",
            "100003|q",
            "100004|PK_q",
            "100006|p_by_a"
        ]
    );
}

#[test]
fn an_interleaved_child_advances_cloud_spanners_column_numbers() {
    let db = database_of(&[
        &[
            "CREATE TABLE p (a bigint PRIMARY KEY, b bigint)",
            "CREATE TABLE c (a bigint, d bigint, PRIMARY KEY (a, d)) INTERLEAVE IN PARENT p",
        ],
        &["ALTER TABLE p ADD COLUMN x bigint"],
    ]);
    let sql = "SELECT a.attname, a.attnum FROM pg_catalog.pg_attribute a \
               JOIN pg_catalog.pg_class t ON t.oid = a.attrelid \
               WHERE t.relname = 'p' ORDER BY a.attnum";
    let rows = run(&engine(true), &db, sql).expect("pg_attribute");
    assert_eq!(rows, ["a|1", "b|2", "x|3"]);
    let rows = run(&engine(false), &db, sql).expect("pg_attribute");
    assert_eq!(rows, ["a|1", "b|2", "x|4"]);
    let sql = "SELECT ordinal_position FROM information_schema.columns \
               WHERE table_name = 'p' AND column_name = 'x'";
    assert_eq!(run(&engine(false), &db, sql).expect("columns"), ["4"]);
}

/// A snapshot keeps the oids: replaying its DDL one statement at a time would number a batch
/// differently (here the sequence before the table, where Cloud Spanner numbers the table first).
#[test]
fn oids_survive_a_snapshot() {
    use spanbolt_storage::snapshot;
    let db = database_of(&[&[
        "CREATE SEQUENCE sq BIT_REVERSED_POSITIVE",
        "CREATE TABLE a (id bigint PRIMARY KEY, v bigint)",
        "CREATE INDEX a_by_v ON a (v)",
        "CREATE CHANGE STREAM cs FOR a",
    ]]);
    let state = db.latest().state.clone();
    let img = snapshot::InstanceImage {
        name: "projects/p/instances/i".into(),
        databases: vec![snapshot::DatabaseImage {
            name: "db".into(),
            commit_ts: Default::default(),
            state: state.clone(),
            sequences: Vec::new(),
            changes: None,
        }],
        ..Default::default()
    };
    let mut buf = Vec::new();
    snapshot::write_to(&mut buf, std::slice::from_ref(&img)).expect("save");
    let loaded = snapshot::read_from(&buf[..]).expect("load");
    let restored = &loaded[0].databases[0].state.schema.pg_oids;
    assert_eq!(restored, &state.schema.pg_oids);
    let oids = &restored.spanner.oids;
    assert!(oids["t:a"] < oids["s:sq"], "{oids:?}");
}
