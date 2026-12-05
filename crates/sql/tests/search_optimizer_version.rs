//! Cloud Spanner refuses search functions in a large statement unless it names an optimizer
//! version. Boundaries measured against Cloud Spanner with query plans.

use std::sync::Arc;

use spanbolt_ddl::{Schema, parse_statement};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, SchemaExprs, Txn};
use spanbolt_storage::DbState;
use spanbolt_txn::{Clock, Database, ReadOnlyTxn};

const DDL: &[&str] = &[
    "CREATE TABLE Docs (Id INT64 NOT NULL, Name STRING(MAX), T TOKENLIST AS (TOKENIZE_FULLTEXT(Name)) HIDDEN) PRIMARY KEY (Id)",
    "CREATE SEARCH INDEX DocsSearch ON Docs(T)",
    "CREATE TABLE Grams (Id INT64 NOT NULL, Name STRING(MAX), G TOKENLIST AS (TOKENIZE_SUBSTRING(Name, ngram_size_min => 2, ngram_size_max => 3)) HIDDEN) PRIMARY KEY (Id)",
    "CREATE SEARCH INDEX GramsSearch ON Grams(G)",
    "CREATE TABLE Other (Id INT64 NOT NULL) PRIMARY KEY (Id)",
    "CREATE VIEW OtherView SQL SECURITY INVOKER AS SELECT Other.Id FROM Other",
    "CREATE TABLE Parts (Id INT64 NOT NULL, Kind STRING(MAX), Name STRING(MAX), T TOKENLIST AS (TOKENIZE_FULLTEXT(Name)) HIDDEN) PRIMARY KEY (Id)",
    "CREATE SEARCH INDEX PartsSearch ON Parts(T) PARTITION BY Kind",
];

fn setup() -> (Engine, Arc<Database>) {
    spanbolt_storage::expr::set_expr_evaluator(Some(Arc::new(SchemaExprs::new().expect("exprs"))));
    let mut schema = Schema::default();
    for s in DDL {
        schema
            .apply(&parse_statement(s).expect("parse"))
            .expect("apply");
    }
    let db = Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ));
    (
        Engine::new(spanbolt_sql::Options {
            emulator_compat: false,
        }),
        db,
    )
}

fn run(e: &Engine, db: &Arc<Database>, sql: &str) -> Result<(), String> {
    let req = pb::ExecuteSqlRequest {
        sql: sql.into(),
        ..Default::default()
    };
    let txn = ReadOnlyTxn::new(db.latest());
    e.execute_sql(db, Txn::ReadOnly(&txn), &req)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// `n` correlated NOT EXISTS subqueries on `Other`, one table scan each.
fn not_exists(n: usize) -> String {
    (0..n)
        .map(|i| format!(" AND NOT EXISTS (SELECT 1 FROM Other AS o{i} WHERE o{i}.Id = d.Id)"))
        .collect()
}

fn scored(subqueries: usize) -> String {
    format!(
        "SELECT SCORE(d.T, 'acme') AS s FROM Docs AS d WHERE SEARCH(d.T, 'acme'){}",
        not_exists(subqueries)
    )
}

fn assert_refused(result: Result<(), String>, function: &str) {
    let err = result.expect_err("Cloud Spanner refuses this statement");
    assert!(
        err.contains(&format!(
            "{function} is only supported in queries with query optimizer version 6 or above."
        )),
        "{err}"
    );
}

#[test]
fn six_scans_run_without_a_hint() {
    let (e, db) = setup();
    run(&e, &db, &scored(5)).expect("6 scans");
}

#[test]
fn seven_scans_need_an_optimizer_version() {
    let (e, db) = setup();
    assert_refused(run(&e, &db, &scored(6)), "SCORE");
    for hint in ["9", "latest_version"] {
        run(
            &e,
            &db,
            &format!("@{{OPTIMIZER_VERSION={hint}}} {}", scored(6)),
        )
        .expect(hint);
    }
}

#[test]
fn every_kind_of_scan_counts() {
    let (e, db) = setup();
    let branch = "(SELECT d.Id FROM Docs AS d WHERE SEARCH(d.T, 'acme'))";
    assert_refused(run(&e, &db, &[branch; 7].join(" UNION ALL ")), "SEARCH");
    run(&e, &db, &[branch; 6].join(" UNION ALL ")).expect("6 branches");

    let joins = |n: usize| -> String {
        (0..n)
            .map(|i| format!(" LEFT JOIN Other AS o{i} ON o{i}.Id = d.Id"))
            .collect()
    };
    let joined = |n: usize| {
        format!(
            "SELECT SNIPPET(d.Name, 'acme') FROM Docs AS d{} WHERE SEARCH(d.T, 'acme')",
            joins(n)
        )
    };
    assert_refused(run(&e, &db, &joined(6)), "SNIPPET");
    run(&e, &db, &joined(5)).expect("5 joins");
}

/// WITH query shapes as recorded in `sql/search_with_size.case`, measured on Cloud Spanner.
#[test]
fn with_queries_count_their_scans_and_references() {
    let (e, db) = setup();
    let joins = |table: &str, n: usize, from: usize| -> String {
        (from..from + n)
            .map(|i| format!(" JOIN {table} AS j{i} ON j{i}.Id = d.Id"))
            .collect()
    };
    // `n` references to `w` and `k` joins of `Other`, with `extra` in the WHERE clause.
    let query = |with: &str, n: usize, k: usize, extra: &str| {
        format!(
            "WITH {with} SELECT d.Id FROM Docs AS d{}{} WHERE SEARCH(d.T, 'acme'){extra}",
            joins("w", n, 0),
            joins("Other", k, n)
        )
    };
    let boundary = |with: &str, n: usize, k: usize, extra: &str| {
        let q = query(with, n, k, extra);
        run(&e, &db, &q).expect(&q);
        assert_refused(run(&e, &db, &query(with, n, k + 1, extra)), "SEARCH");
    };
    // A WITH query counts its table scans (`a JOIN a` is 2) and each reference: 1 + 2 + 2 + 1 under 7.
    let self_join = "w AS (SELECT o.Id FROM Other AS o JOIN Other AS p ON p.Id = o.Id)";
    boundary(self_join, 1, 2, "");
    boundary(self_join, 2, 1, "");
    // An unused WITH query counts its scans.
    boundary("w AS (SELECT Id FROM Other)", 0, 4, "");
    // With an expression subquery outside the WITH queries, references count nothing.
    boundary(self_join, 2, 2, " AND d.Id IN (SELECT Id FROM Other)");
    // A set operation counts the larger of its scans and its references plus one.
    let union = "w AS (SELECT Id FROM Other UNION ALL SELECT Id FROM Docs)";
    boundary(union, 1, 3, "");
    boundary(union, 2, 2, "");
    boundary(union, 3, 1, "");
    let union3 =
        "w AS (SELECT Id FROM Other UNION ALL SELECT Id FROM Docs UNION ALL SELECT Id FROM Other)";
    boundary(union3, 1, 2, "");
    boundary(union3, 2, 2, "");
    boundary(union, 1, 3, " AND d.Id IN (SELECT Id FROM w)");
    // A reference in another WITH query counts toward the one it reads.
    let chain =
        "u AS (SELECT Id FROM Other UNION ALL SELECT Id FROM Docs), w AS (SELECT Id FROM u)";
    boundary(chain, 1, 2, "");
}

#[test]
fn large_statements_without_search_functions_run() {
    let (e, db) = setup();
    run(
        &e,
        &db,
        &format!("SELECT d.Id FROM Docs AS d WHERE TRUE{}", not_exists(8)),
    )
    .expect("no search function");
}

#[test]
fn the_emulator_mode_accepts_them() {
    let (_, db) = setup();
    let e = Engine::new(spanbolt_sql::Options {
        emulator_compat: true,
    });
    run(&e, &db, &scored(8)).expect("the emulator has no such check");
}

#[test]
fn a_view_counts_the_scans_of_its_query() {
    let (e, db) = setup();
    let joined = |n: usize| {
        let joins: String = (0..n)
            .map(|i| format!(" JOIN OtherView AS v{i} ON v{i}.Id = d.Id"))
            .collect();
        format!("SELECT SCORE(d.T, 'acme') FROM Docs AS d{joins} WHERE SEARCH(d.T, 'acme')")
    };
    run(&e, &db, &joined(5)).expect("6 scans");
    assert_refused(run(&e, &db, &joined(6)), "SCORE");
}

#[test]
fn ngram_functions_count_too() {
    let (e, db) = setup();
    let ngrams = |select: &str, subqueries: usize| {
        format!(
            "SELECT {select} FROM Grams AS d WHERE SEARCH_NGRAMS(d.G, 'acme'){}",
            not_exists(subqueries)
        )
    };
    run(&e, &db, &ngrams("d.Id", 5)).expect("6 scans");
    assert_refused(run(&e, &db, &ngrams("d.Id", 6)), "SEARCH_NGRAMS");
    assert_refused(
        run(&e, &db, &ngrams("SCORE_NGRAMS(d.G, 'acme')", 6)),
        "SCORE_NGRAMS",
    );
}

#[test]
fn the_request_can_name_the_optimizer_version() {
    let (e, db) = setup();
    let with_option = |version: &str| {
        let req = pb::ExecuteSqlRequest {
            sql: scored(6),
            query_options: Some(pb::execute_sql_request::QueryOptions {
                optimizer_version: version.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let txn = ReadOnlyTxn::new(db.latest());
        e.execute_sql(&db, Txn::ReadOnly(&txn), &req)
            .map(|_| ())
            .map_err(|err| err.to_string())
    };
    for version in ["9", "latest"] {
        with_option(version).expect(version);
    }
    assert_refused(with_option(""), "SCORE");
    // The plan is cached by SQL text: a request without the option is still refused after one
    // with it.
    assert_refused(run(&e, &db, &scored(6)), "SCORE");
}

/// Cloud Spanner checks the size before it looks for a search index (#362).
#[test]
fn the_size_is_checked_before_the_search_index() {
    let (e, db) = setup();
    let unpartitioned = |subqueries: usize| {
        format!(
            "SELECT d.Id FROM Parts AS d WHERE SEARCH(d.T, 'acme'){}",
            not_exists(subqueries)
        )
    };
    let err = run(&e, &db, &unpartitioned(5)).expect_err("no usable search index");
    assert!(
        err.contains("SEARCH is not supported in this query."),
        "{err}"
    );
    assert_refused(run(&e, &db, &unpartitioned(6)), "SEARCH");
    let err = run(
        &e,
        &db,
        &format!("@{{OPTIMIZER_VERSION=9}} {}", unpartitioned(6)),
    )
    .expect_err("no usable search index");
    assert!(
        err.contains("SEARCH is not supported in this query."),
        "{err}"
    );
}
