//! Stress for #401: PostgreSQL DDL translation (with expression index keys) from many threads.
//! `cargo run --release -p spanbolt-sql --example pg_ddl_stress -- [threads] [rounds] [compat]`

use std::sync::Arc;

use spanbolt_ddl::{Dialect, Schema, Statement};

const DDL: &[&str] = &[
    "CREATE TABLE t (a bigint PRIMARY KEY, s varchar, v bigint)",
    "CREATE INDEX by_lower ON t ((lower(s)))",
    "CREATE INDEX by_v_plus_one ON t ((v + 1), a)",
];

fn main() {
    spanbolt_storage::expr::set_expr_evaluator(Some(Arc::new(
        spanbolt_sql::SchemaExprs::new().expect("exprs"),
    )));
    spanbolt_storage::pg::set_pg_ddl(Some(Arc::new(spanbolt_sql::pg_ddl::PgDdl)));
    let args: Vec<String> = std::env::args().collect();
    let threads: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(32);
    let rounds: usize = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(2000);
    let compat = args.get(3).map_or(true, |a| a != "prod");
    let pool: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                for _ in 0..rounds {
                    let mut schema = Schema {
                        dialect: Dialect::PostgreSql,
                        ..Schema::default()
                    };
                    for ddl in DDL {
                        let mut st = spanbolt_sql::pg_ddl::statement(&schema, ddl, compat)
                            .expect("ddl translates");
                        type_index_expressions(&schema, &mut st);
                        schema.apply(&st).expect("ddl applies");
                    }
                    spanbolt_storage::DbState::new(schema.clone()).expect("state");
                    let ddl = spanbolt_sql::pg_ddl::get_ddl(&schema, compat, "db").expect("prints");
                    assert_eq!(ddl.len(), 3);
                    let bytes = spanbolt_sql::pg_ddl::encode_schema(&schema);
                    spanbolt_sql::pg_ddl::decode_schema(&bytes).expect("decodes");
                }
            })
        })
        .collect();
    for t in pool {
        t.join().expect("thread");
    }
    println!("ok: {threads} threads x {rounds} rounds");
}

/// The server's `type_index_expressions` (crates/server/src/services/database_admin.rs).
fn type_index_expressions(schema: &Schema, stmt: &mut Statement) {
    let Statement::CreateIndex {
        index, expressions, ..
    } = stmt
    else {
        return;
    };
    let ev = spanbolt_storage::expr::expr_evaluator().expect("evaluator");
    let t = schema.table(&index.table).expect("table");
    let catalog = spanbolt_storage::Catalog::build(schema).expect("catalog");
    let tm = catalog.table(catalog.table_id(&t.name).expect("id"));
    for e in expressions.iter_mut() {
        let written = e.origin.clone().unwrap_or_else(|| e.expr.clone());
        let ty = ev
            .expression_index_type(&e.expr, tm, &index.name, &written, schema)
            .expect("types");
        e.ty = Some(ty);
    }
}
