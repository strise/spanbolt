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

/// Cloud Spanner's `#>` / `#>>` and WITH ORDINALITY on a function in FROM, only with the
/// production marker; the emulator refuses both.
#[test]
fn jsonb_path_and_ordinality_only_in_production() {
    let statements = [
        (
            "SELECT doc #> '{a,b}', doc #>> '{a}' FROM prices",
            "Postgres function jsonb_extract_path(jsonb, text[]) is not supported",
        ),
        (
            "SELECT e, n FROM jsonb_array_elements('[1, 2]') WITH ORDINALITY AS x(e, n)",
            "Column reference is unsupported in this context",
        ),
        (
            "SELECT p.id, n FROM prices p, jsonb_array_elements(p.doc) WITH ORDINALITY AS x(e, n)",
            "Column reference is unsupported in this context",
        ),
        (
            r#"SELECT k, n FROM jsonb_object_keys('{"a": 1}') WITH ORDINALITY AS x(k, n)"#,
            "Column reference is unsupported in this context",
        ),
    ];
    let mut doc: serde_json::Value = serde_json::from_str(CATALOG).unwrap();
    doc["extra_features"] = serde_json::json!(["SPANBOLT_PRODUCTION"]);
    let production = Catalog::new(&doc.to_string()).expect("catalog");
    let emulator = catalog();
    for (sql, refused) in statements {
        production
            .analyze_pg(sql, "")
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let err = emulator.analyze_pg(sql, "").unwrap_err();
        assert_eq!(err.message, refused, "{sql}");
    }
}

/// Casts to the extended types in a PostgreSQL schema expression's GoogleSQL analysis (a DEFAULT
/// of `'{"a":1}'::jsonb`), found through the catalog's PostgreSQL function catalog.
#[test]
fn casts_to_extended_types_in_googlesql_analysis() {
    let catalog = Catalog::new(r#"{"extra_features":["SPANBOLT_POSTGRESQL"]}"#).expect("catalog");
    catalog
        .analyze(
            r#"SELECT CAST('{"a": 1}' AS PG.JSONB), CAST('1.5' AS PG.NUMERIC)"#,
            "{}",
        )
        .expect("casts to PG.JSONB and PG.NUMERIC");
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

fn text(s: &str) -> googlesql_sys::proto::ValueProto {
    googlesql_sys::proto::ValueProto {
        value: Some(googlesql_sys::proto::value_proto::Value::StringValue(
            s.to_string(),
        )),
    }
}

fn int(i: i64) -> googlesql_sys::proto::ValueProto {
    googlesql_sys::proto::ValueProto {
        value: Some(googlesql_sys::proto::value_proto::Value::Int64Value(i)),
    }
}

fn string_of(v: &googlesql_sys::proto::ValueProto) -> Option<&str> {
    match &v.value {
        Some(googlesql_sys::proto::value_proto::Value::StringValue(s)) => Some(s),
        _ => None,
    }
}

fn function(name: &str, args: &[&str], ret: &str) -> pg::Function {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    pg::Function::new(name, &args, ret, "America/Los_Angeles").expect(name)
}

#[test]
fn functions_evaluate_with_the_emulators_evaluators() {
    // PostgreSQL's numeric.c: arbitrary precision.
    let add = function("$add", &["PG.NUMERIC", "PG.NUMERIC"], "PG.NUMERIC");
    let r = add
        .call(vec![text("99999999999999999999.5"), text("0.25")])
        .expect("add");
    assert_eq!(string_of(&r), Some("99999999999999999999.75"));

    // PostgreSQL's formatting.c.
    let to_char = function("pg.to_char", &["INT64", "STRING"], "STRING");
    let r = to_char
        .call(vec![int(1234), text("9,999")])
        .expect("to_char");
    assert_eq!(string_of(&r), Some(" 1,234"));

    // NULL in, NULL out.
    let r = add
        .call(vec![googlesql_sys::proto::ValueProto::default(), text("1")])
        .expect("null");
    assert_eq!(r.value, None);

    // An ereport comes back as the emulator's status, and the next call on the thread works.
    let to_number = function("pg.to_number", &["STRING", "STRING"], "PG.NUMERIC");
    let err = to_number
        .call(vec![text("12"), text("9.9.9")])
        .expect_err("bad format");
    assert_ne!(err.code, 0, "{err:?}");
    let r = to_number
        .call(vec![text("12.5"), text("99.9")])
        .expect("to_number");
    assert_eq!(string_of(&r), Some("12.5"));
}

#[test]
fn time_zone_functions_take_the_databases_time_zone() {
    let ts = googlesql_sys::proto::ValueProto {
        value: Some(googlesql_sys::proto::value_proto::Value::TimestampValue(
            prost_types::Timestamp {
                seconds: 0,
                nanos: 0,
            },
        )),
    };
    let args = vec!["TIMESTAMP".to_string(), "STRING".to_string()];
    for (tz, want) in [
        ("America/Los_Angeles", "1969-12-31 16"),
        ("Asia/Tokyo", "1970-01-01 09"),
    ] {
        let f = pg::Function::new("pg.to_char", &args, "STRING", tz).expect("to_char");
        let r = f
            .call(vec![ts.clone(), text("YYYY-MM-DD HH24")])
            .expect("call");
        assert_eq!(string_of(&r), Some(want), "{tz}");
    }
}

#[test]
fn functions_without_an_evaluator_are_unimplemented() {
    let err = pg::Function::new("pg.nope", &[], "INT64", "UTC")
        .err()
        .expect("no such function");
    assert_eq!(err.code, 12, "{err:?}");
}

#[test]
fn functions_evaluate_concurrently() {
    let f = std::sync::Arc::new(function(
        "$multiply",
        &["PG.NUMERIC", "PG.NUMERIC"],
        "PG.NUMERIC",
    ));
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let f = f.clone();
            std::thread::spawn(move || {
                for i in 0..500i64 {
                    let r = f
                        .call(vec![text(&format!("{t}.5")), text(&i.to_string())])
                        .expect("multiply");
                    let want = format!("{}", (t as f64 + 0.5) * i as f64);
                    let got: f64 = string_of(&r).unwrap().parse().unwrap();
                    assert_eq!(got.to_string(), want);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

#[test]
fn timestamp_literals_fold_in_the_catalog_time_zone() {
    let literal = |cat: &Catalog| {
        cat.pg_translate_expression("users", "'2024-03-10 01:02:03'::timestamptz")
            .expect("translate")
            .googlesql
    };
    let mut cat = catalog();
    assert_eq!(literal(&cat), r#"TIMESTAMP "2024-03-10 09:02:03+00""#);
    cat.set_time_zone("Asia/Tokyo").expect("zone");
    assert_eq!(literal(&cat), r#"TIMESTAMP "2024-03-09 16:02:03+00""#);
    let err = cat
        .set_time_zone("Nowhere/Nothing")
        .expect_err("unknown zone");
    assert!(err.message.contains("Nowhere/Nothing"), "{err:?}");
}

/// The shim's fmgr table keeps only the builtins spanner_pg can reach
/// (`native/googlesql/pg/fmgr_builtins.txt`); the rest of PostgreSQL's backend is linked out. A
/// query naming one of the builtins it cut is the translator's UNIMPLEMENTED, as on Cloud Spanner,
/// not a crash or an internal error. (`shim/pg_test.cc` calls cut builtins by OID.)
#[test]
fn builtins_linked_out_are_a_clean_error() {
    let catalog = catalog();
    for (sql, want) in [
        (
            "SELECT txid_current()",
            "Postgres function txid_current() is not supported",
        ),
        (
            "SELECT to_tsvector('a b')",
            "Postgres function to_tsvector(text) is not supported",
        ),
        (
            "SELECT pg_current_wal_lsn()",
            "Postgres function pg_current_wal_lsn() is not supported",
        ),
        (
            "SELECT pg_advisory_lock(1)",
            "Postgres function pg_advisory_lock(bigint) is not supported",
        ),
        (
            "SELECT pg_notify('c', 'p')",
            "Postgres function pg_notify(text, text) is not supported",
        ),
        (
            "SELECT pg_stat_get_numscans(1)",
            "Postgres function pg_stat_get_numscans(oid) is not supported",
        ),
        (
            "SELECT pg_get_viewdef(1)",
            "Postgres function pg_get_viewdef(oid) is not supported",
        ),
        (
            "SELECT ARRAY[1, 2] = ARRAY[1, 2]",
            "Postgres function array_eq(bigint[], bigint[]) is not supported",
        ),
        (
            "SELECT pg_relation_size('users')",
            "The Postgres Type is not supported: regclass",
        ),
        (
            "SELECT 'a'::tsvector",
            "The Postgres Type is not supported: tsvector",
        ),
        (
            "SELECT '(1,2)'::point",
            "The Postgres Type is not supported: point",
        ),
    ] {
        let err = catalog
            .analyze_pg(sql, "")
            .err()
            .unwrap_or_else(|| panic!("{sql} analysed"));
        assert_eq!(err.code, 12, "{sql}: {err}");
        assert!(err.message.contains(want), "{sql}: {err}");
    }
    catalog
        .analyze_pg("SELECT length('abc')", "")
        .expect("a kept builtin");
}
