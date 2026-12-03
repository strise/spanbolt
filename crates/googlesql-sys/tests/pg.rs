//! The PostgreSQL entry points: the Cloud Spanner emulator's translator, linked into the shim.

use googlesql_sys::ddl::{self, column_definition::Type};
use googlesql_sys::{Catalog, pg};

const CATALOG: &str = r#"{"tables":[
  {"name":"users","columns":[{"name":"id","type":"INT64"},
                             {"name":"name","type":"STRING"},
                             {"name":"score","type":"FLOAT64"}],
   "primary_key":[0]},
  {"name":"prices","columns":[{"name":"id","type":"INT64"},
                              {"name":"amount","type":"PG.NUMERIC"},
                              {"name":"doc","type":"PG.JSONB"},
                              {"name":"amounts","type":"ARRAY<PG.NUMERIC>"}],
   "primary_key":[0]}]}"#;

fn catalog() -> Catalog {
    Catalog::new(CATALOG).expect("catalog")
}

#[test]
fn query_translates_to_a_resolved_query() {
    let statement = catalog()
        .analyze_pg(
            "SELECT name, score FROM users WHERE id = $1 ORDER BY score DESC",
            r#"{"p1":"INT64"}"#,
        )
        .expect("translate");
    let Some(googlesql_sys::proto::any_resolved_statement_proto::Node::ResolvedQueryStmtNode(
        query,
    )) = statement.node
    else {
        panic!("not a query: {statement:?}");
    };
    let names: Vec<_> = query
        .output_column_list
        .iter()
        .map(|c| c.name().to_string())
        .collect();
    assert_eq!(names, ["name", "score"]);
}

#[test]
fn dml_translates_to_resolved_dml() {
    use googlesql_sys::proto::any_resolved_statement_proto::Node;
    let catalog = catalog();
    let insert = catalog
        .analyze_pg("INSERT INTO users (id, name) VALUES (1, 'a')", "")
        .expect("insert");
    assert!(matches!(insert.node, Some(Node::ResolvedInsertStmtNode(_))));
    let delete = catalog
        .analyze_pg("DELETE FROM users WHERE id = $1", r#"{"p1":"INT64"}"#)
        .expect("delete");
    assert!(matches!(delete.node, Some(Node::ResolvedDeleteStmtNode(_))));
}

#[test]
fn query_errors_are_the_emulators_status() {
    let catalog = catalog();
    let syntax = catalog.analyze_pg("SELEC 1", "").unwrap_err();
    assert_eq!(syntax.code, 3, "{syntax}");
    assert!(syntax.message.contains("syntax error"), "{syntax}");
    let missing = catalog.analyze_pg("SELECT * FROM nope", "").unwrap_err();
    assert!(missing.message.contains("nope"), "{missing}");
}

/// Literals of the extended types serialize as their normalized text; parameters of them (and of
/// PG.OID, which only exists as one) are declared by spanbolt's type names.
#[test]
fn pg_extended_types_translate() {
    let catalog = catalog();
    catalog
        .analyze_pg("SELECT amount, doc, amounts FROM prices", "")
        .expect("columns of extended types");
    let stmt = catalog
        .analyze_pg("SELECT amount FROM prices WHERE amount > 1.50", "")
        .expect("a NUMERIC literal serializes");
    let text = format!("{stmt:?}");
    assert!(text.contains("StringValue(\"1.50\")"), "{text}");
    assert!(
        text.contains("extended_type_name: Some(\"PG.NUMERIC\")"),
        "{text}"
    );
    catalog
        .analyze_pg(
            "SELECT $1::numeric, $2::jsonb, $3::oid, $4::jsonb[]",
            r#"{"p1":"PG.NUMERIC","p2":"PG.JSONB","p3":"PG.OID","p4":"ARRAY<PG.JSONB>"}"#,
        )
        .expect("parameters of extended types");
}

#[test]
fn ddl_translates_to_the_emulators_proto() {
    let statement = pg::translate_ddl(
        "CREATE TABLE singers (id bigint NOT NULL, name varchar(20), amount numeric, \
         PRIMARY KEY (id))",
    )
    .expect("translate");
    let Some(ddl::ddl_statement::Statement::CreateTable(table)) = &statement.statement else {
        panic!("not CREATE TABLE: {statement:?}");
    };
    assert_eq!(table.table_name(), "singers");
    let columns: Vec<_> = table
        .column
        .iter()
        .map(|c| (c.column_name(), c.r#type()))
        .collect();
    assert_eq!(
        columns,
        [
            ("id", Type::Int64),
            ("name", Type::String),
            ("amount", Type::PgNumeric)
        ]
    );
    assert!(table.column[0].not_null());
    assert_eq!(table.column[1].length(), 20);
    assert_eq!(table.primary_key[0].key_name(), "id");
}

#[test]
fn ddl_errors_are_the_emulators_status() {
    let syntax = pg::translate_ddl("CREATE TABLE (").unwrap_err();
    assert_eq!(syntax.code, 3, "{syntax}");
    assert!(syntax.message.contains("syntax error"), "{syntax}");
    assert!(
        syntax
            .message
            .contains("failed to parse the DDL statements."),
        "{syntax}"
    );
    let money = pg::translate_ddl("CREATE TABLE t (id bigint PRIMARY KEY, m money)").unwrap_err();
    assert_eq!(
        money.message,
        "Type <money> is not supported; use numeric or decimal instead."
    );
}

#[test]
fn translated_ddl_prints_back() {
    let statements = [
        "CREATE TABLE singers (id bigint NOT NULL, name character varying(20), PRIMARY KEY(id))",
        "CREATE INDEX singers_by_name ON singers (name)",
    ]
    .map(|sql| pg::translate_ddl(sql).expect("translate"));
    let printed = pg::print_ddl(&statements).expect("print");
    assert_eq!(printed.len(), 2, "{printed:?}");
    assert!(
        printed[0].contains("CREATE TABLE singers"),
        "{}",
        printed[0]
    );
    assert!(
        printed[0].contains("character varying(20)"),
        "{}",
        printed[0]
    );
    assert!(
        printed[1].contains("CREATE INDEX singers_by_name"),
        "{}",
        printed[1]
    );
    assert_eq!(
        pg::print_ddl(&[]).expect("print nothing"),
        Vec::<String>::new()
    );
}

/// `cargo test --release -p googlesql-sys --test pg -- --ignored --nocapture bench`
#[test]
#[ignore]
fn bench_pg_latency() {
    use std::time::Instant;
    let catalog = catalog();
    let sql = [
        "SELECT name, score FROM users WHERE id = $1 ORDER BY score DESC",
        "SELECT upper(name) || '!' FROM users WHERE name LIKE 'a%' LIMIT 10",
        "UPDATE users SET score = score + 1 WHERE id = $1",
    ];
    let params = r#"{"p1":"INT64"}"#;
    let t = Instant::now();
    catalog.analyze_pg_raw(sql[0], params).expect("first");
    println!("first translation: {:?}", t.elapsed());
    let mut v: Vec<_> = (0..2000)
        .map(|i| {
            let t = Instant::now();
            catalog
                .analyze_pg_raw(sql[i % sql.len()], params)
                .expect("warm");
            t.elapsed()
        })
        .collect();
    v.sort();
    println!(
        "warm p50 {:?} p99 {:?}",
        v[v.len() / 2],
        v[v.len() * 99 / 100]
    );
    for threads in [1usize, 2, 4, 8] {
        let n = 300;
        let t = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    for i in 0..n {
                        catalog
                            .analyze_pg_raw(sql[i % sql.len()], params)
                            .expect("bench");
                    }
                });
            }
        });
        println!(
            "{threads} threads: {:.0} translations/s",
            (threads * n) as f64 / t.elapsed().as_secs_f64()
        );
    }
}

#[test]
fn expressions_translate_as_the_emulator_keeps_them() {
    let catalog = catalog();
    let t = catalog
        .pg_translate_expression("users", "id > 0 and name <> ''")
        .expect("translate");
    assert_eq!(t.pg, "((id > '0'::bigint) AND (name <> ''::text))");
    assert!(!t.googlesql.is_empty(), "{t:?}");
    let missing = catalog
        .pg_translate_expression("users", "nope > 1")
        .unwrap_err();
    assert_eq!(missing.code, 3, "{missing}");
    assert!(missing.message.contains("nope"), "{missing}");
}

#[test]
fn views_translate_as_the_emulator_keeps_them() {
    let t = catalog()
        .pg_translate_view("SELECT id, upper(name) AS n FROM users WHERE score > 1")
        .expect("translate");
    assert_eq!(
        t.pg,
        "SELECT id, upper(name) AS n FROM users WHERE (score > ('1'::bigint)::double precision)"
    );
    assert!(t.googlesql.contains("users"), "{t:?}");
}
