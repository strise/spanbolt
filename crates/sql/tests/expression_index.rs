//! Filters on an expression index key narrow the forced index's key range (#316), in both
//! dialects, with the same rows as a full scan of the index.

use std::sync::Arc;

use prost_types::value::Kind;
use spanbolt_ddl::{ColumnType, Dialect, Schema, Statement, parse_statement};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Txn};
use spanbolt_storage::{DbState, Mutation, WriteKind};
use spanbolt_txn::{Clock, Database, ReadOnlyTxn, ReadWriteTxn};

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

fn database(dialect: Dialect, ddl: &[&str], table: &str, cols: &[&str]) -> Arc<Database> {
    spanbolt_storage::expr::set_expr_evaluator(Some(Arc::new(
        spanbolt_sql::SchemaExprs::new().expect("exprs"),
    )));
    spanbolt_storage::pg::set_pg_ddl(Some(Arc::new(spanbolt_sql::pg_ddl::PgDdl)));
    let mut schema = Schema {
        dialect,
        ..Schema::default()
    };
    for d in ddl {
        let mut st = match dialect {
            Dialect::PostgreSql => {
                spanbolt_sql::pg_ddl::statement(&schema, d, false).expect("ddl translates")
            }
            _ => parse_statement(d).expect("ddl parses"),
        };
        // The server types expression keys with the SQL engine before applying the statement
        // (`type_index_expressions`); these keys are STRING (`lower`) or INT64.
        if let Statement::CreateIndex { expressions, .. } = &mut st {
            for e in expressions {
                e.ty = Some(if e.expr.to_ascii_lowercase().contains("lower") {
                    ColumnType::String(None)
                } else {
                    ColumnType::Int64
                });
            }
        }
        schema.apply(&st).expect("ddl applies");
    }
    let db = Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ));
    let txn = ReadWriteTxn::new(db.clone());
    let cat = txn.catalog();
    let names = ["Ann", "bob", "BOB", "carl", "Dora", "eve"];
    let mut rows: Vec<prost_types::ListValue> = names
        .iter()
        .enumerate()
        .map(|(i, n)| prost_types::ListValue {
            values: vec![s(&(i + 1).to_string()), s(n), s(&(i * 10).to_string())],
        })
        .collect();
    rows.push(prost_types::ListValue {
        values: vec![s("7"), null(), null()],
    });
    let cols: Vec<String> = cols.iter().map(|c| c.to_string()).collect();
    let m = Mutation::write(&cat, WriteKind::Insert, table, &cols, &rows).expect("mutation");
    txn.commit(&cat, &[m]).expect("commit");
    db
}

fn request(sql: &str) -> pb::ExecuteSqlRequest {
    pb::ExecuteSqlRequest {
        sql: sql.into(),
        ..Default::default()
    }
}

fn run(e: &Engine, db: &Arc<Database>, sql: &str) -> Vec<String> {
    let txn = ReadOnlyTxn::new(db.latest());
    let rs = e
        .execute_sql(db, Txn::ReadOnly(&txn), &request(sql))
        .unwrap_or_else(|err| panic!("{sql}: {err}"));
    rs.rows
        .iter()
        .map(|r| {
            r.values
                .iter()
                .map(|v| match &v.kind {
                    Some(Kind::StringValue(s)) => s.clone(),
                    _ => "NULL".into(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn plan(e: &Engine, db: &Arc<Database>, sql: &str) -> String {
    e.explain(&db.latest().state, &request(sql)).expect("plan")
}

/// `narrowed` must bind a key prefix or range on the index; `full` (the same rows, filtered by
/// something the index can't use) scans it whole. Both answer the same.
fn check(e: &Engine, db: &Arc<Database>, narrowed: &str, full: &str, scan: &str, want: &[&str]) {
    let p = plan(e, db, narrowed);
    assert!(p.contains(scan), "{narrowed}\n{p}");
    let f = plan(e, db, full);
    assert!(f.contains("full scan"), "{full}\n{f}");
    let rows = run(e, db, narrowed);
    assert_eq!(rows, want, "{narrowed}");
    assert_eq!(run(e, db, full), want, "{full}");
}

#[test]
fn googlesql_expression_keys_narrow_the_index() {
    let db = database(
        Dialect::GoogleSql,
        &[
            "CREATE TABLE T (K INT64 NOT NULL, S STRING(MAX), V INT64) PRIMARY KEY (K)",
            "CREATE INDEX ByLower ON T(LOWER(S))",
            "CREATE INDEX ByVPlusOne ON T((V + 1), K)",
        ],
        "T",
        &["K", "S", "V"],
    );
    let e = Engine::default();
    let lower = "SELECT K FROM T@{FORCE_INDEX=ByLower} WHERE";
    check(
        &e,
        &db,
        &format!("{lower} LOWER(S) = 'bob' ORDER BY K"),
        &format!("{lower} LOWER(S) || '' = 'bob' ORDER BY K"),
        "key prefix 1",
        &["2", "3"],
    );
    check(
        &e,
        &db,
        &format!("{lower} LOWER(S) IN ('ann', 'eve') ORDER BY K"),
        &format!("{lower} LOWER(S) || '' IN ('ann', 'eve') ORDER BY K"),
        "key prefix 1",
        &["1", "6"],
    );
    check(
        &e,
        &db,
        &format!("{lower} LOWER(S) >= 'c' AND 'dz' > LOWER(S) ORDER BY K"),
        &format!("{lower} LOWER(S) || '' >= 'c' AND 'dz' > LOWER(S) || '' ORDER BY K"),
        "key prefix 0 + range",
        &["4", "5"],
    );
    check(
        &e,
        &db,
        &format!("{lower} LOWER(S) IS NULL"),
        &format!("{lower} (LOWER(S) || '') IS NULL"),
        "key prefix 1",
        &["7"],
    );
    // A different expression or function doesn't match the key.
    for other in [
        "UPPER(S) = 'BOB'",
        "S = 'bob'",
        "LOWER(CONCAT(S, '')) = 'bob'",
    ] {
        let q = format!("{lower} {other}");
        assert!(plan(&e, &db, &q).contains("full scan"), "{q}");
    }
    let plus = "SELECT K FROM T@{FORCE_INDEX=ByVPlusOne} WHERE";
    check(
        &e,
        &db,
        &format!("{plus} V + 1 = 21 AND K = 3"),
        &format!("{plus} V + 2 = 22 AND K = 3"),
        "key prefix 2",
        &["3"],
    );
    check(
        &e,
        &db,
        &format!("{plus} V + 1 BETWEEN 10 AND 31 ORDER BY K"),
        &format!("{plus} V + 2 BETWEEN 11 AND 32 ORDER BY K"),
        "key prefix 0 + range",
        &["2", "3", "4"],
    );
    // `1 + V` is another expression than the key `V + 1`.
    assert!(plan(&e, &db, &format!("{plus} 1 + V = 21")).contains("full scan"));
}

#[test]
fn postgresql_expression_keys_narrow_the_index() {
    let db = database(
        Dialect::PostgreSql,
        &[
            "CREATE TABLE t (k bigint NOT NULL, s varchar, v bigint, PRIMARY KEY (k))",
            "CREATE INDEX by_lower ON t ((lower(s)))",
            "CREATE INDEX by_v_plus_one ON t ((v + 1), k)",
        ],
        "t",
        &["k", "s", "v"],
    );
    let e = Engine::default();
    let lower = "SELECT k FROM t /*@ FORCE_INDEX = by_lower */ WHERE";
    check(
        &e,
        &db,
        &format!("{lower} lower(s) = 'bob' ORDER BY k"),
        &format!("{lower} lower(s) || '' = 'bob' ORDER BY k"),
        "key prefix 1",
        &["2", "3"],
    );
    check(
        &e,
        &db,
        &format!("{lower} lower(s) >= 'c' AND lower(s) < 'dz' ORDER BY k"),
        &format!("{lower} lower(s) || '' >= 'c' AND lower(s) || '' < 'dz' ORDER BY k"),
        "key prefix 0 + range",
        &["4", "5"],
    );
    let plus = "SELECT k FROM t /*@ FORCE_INDEX = by_v_plus_one */ WHERE";
    check(
        &e,
        &db,
        &format!("{plus} v + 1 = 21 AND k = 3"),
        &format!("{plus} v + 2 = 22 AND k = 3"),
        "key prefix 2",
        &["3"],
    );
}
