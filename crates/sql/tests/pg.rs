//! PostgreSQL-dialect statements in process: key and index pushdown through the translated AST,
//! parameters, and the order of PostgreSQL keys.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use prost_types::value::Kind;
use spanbolt_ddl::{Dialect, Schema};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Txn};
use spanbolt_storage::{DbState, Mutation, WriteKind};
use spanbolt_txn::{Clock, Database, ReadOnlyTxn, ReadWriteTxn};

const DDL: &[&str] = &[
    "CREATE TABLE singers (id bigint NOT NULL, name varchar(100), score double precision, \
     PRIMARY KEY (id))",
    "CREATE TABLE albums (id bigint NOT NULL, album_id bigint NOT NULL, title text, \
     PRIMARY KEY (id, album_id)) INTERLEAVE IN PARENT singers ON DELETE CASCADE",
    "CREATE INDEX singers_by_name ON singers (name)",
];

fn s(x: &str) -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::StringValue(x.into())),
    }
}

fn null() -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::NullValue(0)),
    }
}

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
    let db = Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ));
    let txn = ReadWriteTxn::new(db.clone());
    let cat = txn.catalog();
    let lv = |values| prost_types::ListValue { values };
    let cols = |c: &[&str]| c.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let m = vec![
        Mutation::write(
            &cat,
            WriteKind::Insert,
            "singers",
            &cols(&["id", "name"]),
            &[
                lv(vec![s("1"), s("Ann")]),
                lv(vec![s("2"), null()]),
                lv(vec![s("3"), s("Bob")]),
            ],
        )
        .expect("mutation"),
        Mutation::write(
            &cat,
            WriteKind::Insert,
            "albums",
            &cols(&["id", "album_id", "title"]),
            &[
                lv(vec![s("1"), s("1"), s("A")]),
                lv(vec![s("3"), s("1"), s("B")]),
            ],
        )
        .expect("mutation"),
    ];
    txn.commit(&cat, &m).expect("commit");
    db
}

fn request(sql: &str, params: &[(&str, pb::TypeCode, &str)]) -> pb::ExecuteSqlRequest {
    let mut fields = BTreeMap::new();
    let mut types = HashMap::new();
    for (n, t, v) in params {
        fields.insert(n.to_string(), s(v));
        types.insert(
            n.to_string(),
            pb::Type {
                code: *t as i32,
                ..Default::default()
            },
        );
    }
    pb::ExecuteSqlRequest {
        sql: sql.into(),
        params: Some(prost_types::Struct { fields }),
        param_types: types,
        ..Default::default()
    }
}

fn text(v: &prost_types::Value) -> String {
    match &v.kind {
        Some(Kind::StringValue(s)) => s.clone(),
        Some(Kind::NumberValue(n)) => n.to_string(),
        _ => "NULL".into(),
    }
}

fn run(e: &Engine, db: &Arc<Database>, req: &pb::ExecuteSqlRequest) -> Vec<String> {
    let txn = ReadOnlyTxn::new(db.latest());
    let rs = e
        .execute_sql(db, Txn::ReadOnly(&txn), req)
        .unwrap_or_else(|err| panic!("{}: {err}", req.sql));
    rs.rows
        .iter()
        .map(|r| r.values.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect()
}

fn plan(e: &Engine, db: &Arc<Database>, req: &pb::ExecuteSqlRequest) -> String {
    e.explain(&db.latest().state, req).expect("plan")
}

#[test]
fn primary_key_equality_is_a_point_lookup() {
    let (e, db) = (Engine::default(), database());
    for req in [
        request("SELECT name FROM singers WHERE id = 3", &[]),
        request(
            "SELECT name FROM singers WHERE id = $1",
            &[("p1", pb::TypeCode::Int64, "3")],
        ),
        // An all-digit name binds `$1`, as in the emulator.
        request(
            "SELECT name FROM singers WHERE id = $1",
            &[("1", pb::TypeCode::Int64, "3")],
        ),
    ] {
        let p = plan(&e, &db, &req);
        assert!(p.contains("Scan Table(singers): key prefix 1"), "{p}");
        assert!(!p.contains("full scan"), "{p}");
        assert_eq!(run(&e, &db, &req), ["Bob"]);
    }
}

#[test]
fn key_prefix_range_and_index_lookups() {
    let (e, db) = (Engine::default(), database());
    let req = request(
        "SELECT title FROM albums WHERE id = 1 AND album_id >= 1",
        &[],
    );
    let p = plan(&e, &db, &req);
    assert!(
        p.contains("Scan Table(albums): key prefix 1 + range"),
        "{p}"
    );
    assert_eq!(run(&e, &db, &req), ["A"]);

    let req = request("SELECT id FROM singers WHERE name = 'Ann'", &[]);
    let p = plan(&e, &db, &req);
    assert!(p.contains("Scan Index(singers#"), "{p}");
    assert!(p.contains("key prefix 1"), "{p}");
    assert_eq!(run(&e, &db, &req), ["1"]);

    // NULLs are last in a PostgreSQL index: a range up to the end of the values leaves them out.
    let req = request(
        "SELECT id FROM singers /*@ FORCE_INDEX = singers_by_name */ WHERE name >= 'B'",
        &[],
    );
    let p = plan(&e, &db, &req);
    assert!(p.contains("key prefix 0 + range"), "{p}");
    assert_eq!(run(&e, &db, &req), ["3"]);
}
