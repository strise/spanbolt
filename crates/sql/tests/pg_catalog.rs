//! A PostgreSQL database's `information_schema` and `pg_catalog` in process: the database id in the
//! catalog columns and the relations each mode serves.
//! The rows themselves are covered by `conformance/cases/pg/information_schema.case`.

use std::sync::Arc;

use prost_types::value::Kind;
use spanbolt_ddl::{Dialect, Schema};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Options, Txn};
use spanbolt_storage::{Code, DbState, Error};
use spanbolt_txn::{Clock, Database, ReadOnlyTxn};

const DDL: &[&str] = &[
    "CREATE TABLE singers (id bigint NOT NULL, name varchar(100), PRIMARY KEY (id))",
    "CREATE INDEX singers_by_name ON singers (name)",
];

fn database() -> Arc<Database> {
    spanbolt_storage::pg::set_pg_ddl(Some(Arc::new(spanbolt_sql::pg_ddl::PgDdl)));
    let mut schema = Schema {
        dialect: Dialect::PostgreSql,
        ..Schema::default()
    };
    for ddl in DDL {
        let st = spanbolt_sql::pg_ddl::statement(&schema, ddl).expect("ddl translates");
        schema.apply(&st).expect("ddl applies");
    }
    Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ))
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
