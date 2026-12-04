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

/// The WITH query shapes recorded in `sql/search_with_size.case`, measured on Cloud Spanner.
#[test]
fn with_queries_count_their_reads_and_references() {
    let (e, db) = setup();
    let refs = |n: usize, subqueries: usize| {
        let joins: String = (0..n)
            .map(|i| format!(" JOIN w AS w{i} ON w{i}.Id = d.Id"))
            .collect();
        format!(
            "WITH w AS (SELECT o.Id FROM Other AS o JOIN Other AS p ON p.Id = o.Id) SELECT SCORE(d.T, 'acme') FROM Docs AS d{joins} WHERE SEARCH(d.T, 'acme'){}",
            not_exists(subqueries)
        )
    };
    // The WITH query (one table, however often joined), its references and the rest.
    run(&e, &db, &refs(1, 3)).expect("6");
    assert_refused(run(&e, &db, &refs(1, 4)), "SCORE");
    // Cloud Spanner accepts a second reference here; spanbolt counts each WITH query once (and
    // so accepts 8 references, which Cloud Spanner refuses).
    run(&e, &db, &refs(2, 3)).expect("a second reference");
    assert_refused(run(&e, &db, &refs(2, 4)), "SCORE");

    let search = |with: &str, from: &str, subqueries: usize| {
        format!(
            "WITH {with} SELECT d.Id FROM Docs AS d{from} WHERE SEARCH(d.T, 'acme'){}",
            not_exists(subqueries)
        )
    };
    // An unused WITH query counts its reads.
    let unused = "w AS (SELECT Id FROM Other)";
    run(&e, &db, &search(unused, "", 4)).expect("6");
    assert_refused(run(&e, &db, &search(unused, "", 5)), "SEARCH");
    // References in expression subqueries count nothing.
    let in_exists =
        " AND NOT EXISTS (SELECT 1 FROM w WHERE w.Id = d.Id) AND d.Id IN (SELECT Id FROM w)";
    run(&e, &db, &(search(unused, "", 4) + in_exists)).expect("6");
    // A set operation counts its branches less one.
    let union = "w AS (SELECT Id FROM Other UNION ALL SELECT Id FROM Docs)";
    let join = " JOIN w ON w.Id = d.Id";
    run(&e, &db, &search(union, join, 3)).expect("6");
    assert_refused(run(&e, &db, &search(union, join, 4)), "SEARCH");
    // Two tables in a join count 2; WITH queries reading each other count their references.
    let two = "w AS (SELECT o.Id FROM Other AS o JOIN Docs AS p ON p.Id = o.Id)";
    run(&e, &db, &search(two, join, 2)).expect("6");
    assert_refused(run(&e, &db, &search(two, join, 3)), "SEARCH");
    let chain = "v AS (SELECT Id FROM Other), w AS (SELECT Id FROM v)";
    run(&e, &db, &search(chain, join, 2)).expect("6");
    assert_refused(run(&e, &db, &search(chain, join, 3)), "SEARCH");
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
