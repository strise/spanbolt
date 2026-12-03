//! What schema expressions may use: non-deterministic functions, subqueries and column references.

use spanbolt_ddl::{ColumnType, Schema, parse_statement};
use spanbolt_sql::{Options, SchemaExprs};
use spanbolt_storage::expr::{ExprEvaluator, ExprKind};
use spanbolt_storage::{Catalog, Code};

const DDL: &str = "CREATE TABLE T (
    K INT64 NOT NULL,
    A INT64,
    G1 TIMESTAMP AS (CURRENT_TIMESTAMP()),
    G2 TIMESTAMP AS (TIMESTAMP_ADD(G1, INTERVAL 1 DAY)),
    G3 INT64 AS (A + 1),
) PRIMARY KEY (K)";

fn schema() -> Schema {
    let mut schema = Schema::default();
    schema
        .apply(&parse_statement(DDL).expect("parse"))
        .expect("apply");
    schema
}

fn exprs(emulator_compat: bool) -> SchemaExprs {
    SchemaExprs::with_options(Options { emulator_compat }).expect("exprs")
}

fn message(ev: &SchemaExprs, expr: &str, kind: ExprKind) -> Option<String> {
    let schema = schema();
    let cat = Catalog::build(&schema).expect("catalog");
    let t = cat.table(cat.table_id("T").expect("T"));
    ev.validate(expr, t, &kind, &schema).err().map(|e| {
        assert_eq!(e.code, Code::InvalidArgument, "{}", e.message);
        e.message
    })
}

fn generated(stored: bool) -> ExprKind {
    generated_as(stored, ColumnType::Timestamp)
}

fn generated_as(stored: bool, ty: ColumnType) -> ExprKind {
    ExprKind::Generated {
        column: "G".into(),
        ty,
        stored,
        parenthesized: true,
    }
}

fn check() -> ExprKind {
    ExprKind::Check { name: "C".into() }
}

fn default() -> ExprKind {
    ExprKind::Default {
        column: "E".into(),
        ty: ColumnType::Int64,
    }
}

#[test]
fn virtual_columns_may_be_non_deterministic_in_production_only() {
    let prod = exprs(false);
    assert_eq!(
        message(&prod, "CURRENT_TIMESTAMP()", generated(false)),
        None
    );
    let stored = message(&prod, "CURRENT_TIMESTAMP()", generated(true)).expect("stored");
    assert!(
        stored.contains("non-deterministic function `CURRENT_TIMESTAMP`"),
        "{stored}"
    );
    let compat = message(&exprs(true), "CURRENT_TIMESTAMP()", generated(false)).expect("compat");
    assert!(
        compat.contains("Expression of stored generated columns"),
        "{compat}"
    );
}

#[test]
fn checks_reject_non_deterministic_functions_and_subqueries() {
    let prod = exprs(false);
    let m = message(&prod, "A < (SELECT 5)", check()).expect("subquery");
    assert!(
        m.ends_with("Cannot use non-scalar expressions inside check constraints."),
        "{m}"
    );
    let m = message(&prod, "A > RAND()", check()).expect("rand");
    assert!(m.ends_with("Unsupported built-in function: rand."), "{m}");
    assert_eq!(message(&prod, "A > G3", check()), None);
}

#[test]
fn stored_values_reject_non_deterministic_generated_columns_they_read() {
    let prod = exprs(false);
    let m = message(&prod, "G2", generated(true)).expect("stored");
    assert!(
        m.starts_with("stored generated column `T`.`G` depends on non-deterministic generated column `T`.`G2`."),
        "{m}"
    );
    let m = message(&prod, "G1 IS NOT NULL", check()).expect("check");
    assert!(
        m.contains(
            "check constraint `T`.`C` depends on non-deterministic generated column `T`.`G1`."
        ),
        "{m}"
    );
    assert_eq!(
        message(&prod, "G3", generated_as(true, ColumnType::Int64)),
        None
    );

    let cat = Catalog::build(&schema()).expect("catalog");
    let t = cat.table(cat.table_id("T").expect("T"));
    assert!(prod.non_deterministic("TIMESTAMP_ADD(G1, INTERVAL 1 DAY)", t));
    assert!(!prod.non_deterministic("A + 1", t));
}

#[test]
fn defaults_reject_column_references() {
    let m = message(&exprs(false), "A", default()).expect("default");
    assert_eq!(
        m,
        "Default value expression of column `E` has a reference to another column. Default expressions referencing other columns are not supported."
    );
    assert_eq!(message(&exprs(false), "1 + 2", default()), None);
}
