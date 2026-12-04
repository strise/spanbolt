//! PostgreSQL-dialect statements in process: key and index pushdown through the translated AST,
//! parameters, and the order of PostgreSQL keys.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use prost_types::value::Kind;
use spanbolt_ddl::{Dialect, Schema};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Options, Txn};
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
        let st = spanbolt_sql::pg_ddl::statement(&schema, ddl, false).expect("ddl translates");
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

fn execute(
    e: &Engine,
    db: &Arc<Database>,
    req: &pb::ExecuteSqlRequest,
) -> Result<Vec<String>, String> {
    let txn = ReadOnlyTxn::new(db.latest());
    e.execute_sql(db, Txn::ReadOnly(&txn), req)
        .map(|rs| {
            rs.rows
                .iter()
                .map(|r| r.values.iter().map(text).collect::<Vec<_>>().join("|"))
                .collect()
        })
        .map_err(|err| err.to_string())
}

#[test]
fn parameter_names_follow_production_or_the_emulator() {
    let db = database();
    let prod = Engine::default();
    let emulator = Engine::new(Options {
        emulator_compat: true,
    });
    let digit = request(
        "SELECT name FROM singers WHERE id = $1",
        &[("1", pb::TypeCode::Int64, "3")],
    );
    // Production takes only `p1` .. `p65535`; the emulator binds `$1` from `1`.
    let err = execute(&prod, &db, &digit).expect_err("production refuses `1`");
    assert!(err.contains("Invalid parameter name: 1."), "{err}");
    assert_eq!(execute(&emulator, &db, &digit), Ok(vec!["Bob".to_string()]));
    let p = plan(&emulator, &db, &digit);
    assert!(p.contains("Scan Table(singers): key prefix 1"), "{p}");

    let other = request(
        "SELECT name FROM singers WHERE id = $1",
        &[
            ("p1", pb::TypeCode::Int64, "3"),
            ("foo", pb::TypeCode::Int64, "1"),
        ],
    );
    for e in [&prod, &emulator] {
        let err = execute(e, &db, &other).expect_err("`foo` is no parameter name");
        assert!(err.contains("Invalid parameter name: foo."), "{err}");
    }
}

#[test]
fn production_avg_does_not_overflow() {
    let db = database();
    let req = request(
        "SELECT avg(1.7e308::float8) FROM singers WHERE id IN (1, 2)",
        &[],
    );
    assert_eq!(
        execute(&Engine::default(), &db, &req),
        Ok(vec![1.7e308_f64.to_string()])
    );
    let emulator = Engine::new(Options {
        emulator_compat: true,
    });
    let err = execute(&emulator, &db, &req).expect_err("the emulator's sum overflows");
    assert!(err.contains("double overflow"), "{err}");
}

#[test]
fn production_escapes_a_message_that_spans_lines() {
    let db = database();
    let req = request("SELECT nope FROM singers", &[]);
    let prod = execute(&Engine::default(), &db, &req).expect_err("unknown column");
    let emulator = Engine::new(Options {
        emulator_compat: true,
    });
    let emu = execute(&emulator, &db, &req).expect_err("unknown column");
    assert!(
        prod.contains(r#"column \"nope\" does not exist\nHint: Perhaps"#),
        "{prod:?}"
    );
    assert!(
        emu.contains("column \"nope\" does not exist\nHint: Perhaps"),
        "{emu:?}"
    );
}

#[test]
fn search_over_an_indexed_tokenlist_uses_the_search_index() {
    spanbolt_storage::expr::set_expr_evaluator(Some(Arc::new(
        spanbolt_sql::SchemaExprs::new().expect("exprs"),
    )));
    spanbolt_storage::pg::set_pg_ddl(Some(Arc::new(spanbolt_sql::pg_ddl::PgDdl)));
    let mut schema = Schema {
        dialect: Dialect::PostgreSql,
        ..Schema::default()
    };
    for ddl in [
        "CREATE TABLE docs (id bigint NOT NULL, body text, \
         body_tokens spanner.tokenlist GENERATED ALWAYS AS (spanner.tokenize_fulltext(body)) \
         VIRTUAL HIDDEN, PRIMARY KEY (id))",
        "CREATE SEARCH INDEX docs_search ON docs(body_tokens)",
    ] {
        let st = spanbolt_sql::pg_ddl::statement(&schema, ddl, false).expect("ddl translates");
        schema.apply(&st).expect("ddl applies");
    }
    let db = Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ));
    let txn = ReadWriteTxn::new(db.clone());
    let cat = txn.catalog();
    let lv = |values| prost_types::ListValue { values };
    let m = Mutation::write(
        &cat,
        WriteKind::Insert,
        "docs",
        &["id".to_string(), "body".to_string()],
        &[
            lv(vec![s("1"), s("acme beta")]),
            lv(vec![s("2"), s("gamma")]),
            lv(vec![s("3"), s("Acme gamma")]),
        ],
    )
    .expect("mutation");
    txn.commit(&cat, &[m]).expect("commit");
    let e = Engine::default();
    let req = request(
        "SELECT id FROM docs WHERE spanner.search(body_tokens, $1) ORDER BY id",
        &[("p1", pb::TypeCode::String, "acme")],
    );
    let p = plan(&e, &db, &req);
    assert!(p.contains("search index"), "{p}");
    assert_eq!(run(&e, &db, &req), ["1", "3"]);
}
