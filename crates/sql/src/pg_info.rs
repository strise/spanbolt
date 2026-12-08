//! A PostgreSQL database's system relations: `information_schema` and the `pg_catalog` views
//! without `oid` columns. Production's relations and columns (`pg_columns_spanner.tsv`) by default,
//! the emulator's (1.5.59, `pg_columns.tsv`) with `--emulator-compat`. Production also lists its
//! `spanner_sys` views and their columns (`pg_spanner_sys_columns.tsv`) in information_schema.
//!
//! The emulator builds both dialects' INFORMATION_SCHEMA in one pass with spelling switches
//! (`backend/query/information_schema_catalog.cc`), so most relations reuse the GoogleSQL rows
//! ([`crate::info_schema`]) and respell them by column name ([`respell`]): lowercase names, the
//! database id as catalog, `public` as the default schema, booleans as `YES`/`NO`, PostgreSQL type
//! names. Rows are built by column name. A column a row doesn't set is NULL in production and its
//! type's default (`''`, `0`) in the emulator, which fills every column it doesn't set that way.
//!
//! Rows hold [`DATABASE`] where the database id goes: catalogs are cached per schema, which
//! clones share, so the scan puts the id in (`ops::Generated`).

use std::sync::{Arc, LazyLock};

use spanbolt_ddl::{ColumnType, Schema, Table};
use spanbolt_storage::{Date, Result, Value};

use crate::catalog::{InfoSchema, InfoTable, SqlCatalog, pg_info_tables};
use crate::exec::Row;
use crate::info_schema;

/// Stands for the database id in cached rows; the scan replaces it.
pub(crate) const DATABASE: &str = "\u{1}spanbolt-database\u{1}";

type Named = Vec<(String, Value)>;

fn s(v: &str) -> Value {
    Value::String(Arc::from(v))
}

fn opt(v: Option<&str>) -> Value {
    v.map_or(Value::Null, s)
}

fn yes_no(v: bool) -> Value {
    s(if v { "YES" } else { "NO" })
}

fn int(v: i64) -> Value {
    Value::Int64(v)
}

/// A row from `(column, value)` pairs.
fn named<const N: usize>(cols: [(&str, Value); N]) -> Named {
    cols.into_iter().map(|(n, v)| (n.to_string(), v)).collect()
}

/// `schema.name` → (`schema`, `name`), `public` for the default schema.
fn split(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("public", name))
}

/// The rows of the system relation `key` ([`InfoTable::key`]), in its columns.
pub fn rows(cat: &SqlCatalog, key: &str) -> Result<Vec<Row>> {
    let Some(it) = cat.info_table(key) else {
        return Ok(Vec::new());
    };
    let named = match it.schema {
        InfoSchema::PgCatalog => pg_catalog(cat, &it.name),
        InfoSchema::PgSpannerSys => spanner_sys_rows(&it.name, cat.emulator_compat),
        _ => information_schema(cat, it)?,
    };
    // The emulator's pg_catalog rows set every column.
    let defaults = cat.emulator_compat && it.schema == InfoSchema::PgInformationSchema;
    Ok(named
        .into_iter()
        .map(|r| {
            it.columns
                .iter()
                .map(|(n, ty, _)| match r.iter().find(|(k, _)| k == n) {
                    Some((_, v)) => v.clone(),
                    None if defaults => default_value(ty),
                    None => Value::Null,
                })
                .collect()
        })
        .collect())
}

/// What the emulator puts in a column a row doesn't set (`GetRowFromRowKVs`).
fn default_value(ty: &ColumnType) -> Value {
    match ty {
        ColumnType::String(_) => s(""),
        ColumnType::Int64 => int(0),
        ColumnType::Bool => Value::Bool(false),
        ColumnType::Float64 => Value::Float64(0.0),
        ColumnType::Timestamp => Value::Timestamp(spanbolt_storage::Timestamp::default()),
        ColumnType::Array(_) => Value::Array(Arc::from(Vec::new())),
        _ => Value::Null,
    }
}

/// A user column type as PostgreSQL spells it: `character varying(10)`, `bigint[]`.
pub fn pg_type(t: &ColumnType) -> String {
    let len = |n: &Option<u64>| n.map_or(String::new(), |n| format!("({n})"));
    match t {
        ColumnType::Bool => "boolean".into(),
        ColumnType::Int64 => "bigint".into(),
        ColumnType::Float32 => "real".into(),
        ColumnType::Float64 => "double precision".into(),
        ColumnType::Numeric | ColumnType::PgNumeric => "numeric".into(),
        ColumnType::String(n) => format!("character varying{}", len(n)),
        ColumnType::Bytes(_) => "bytea".into(),
        ColumnType::Date => "date".into(),
        ColumnType::Timestamp => "timestamp with time zone".into(),
        ColumnType::Json | ColumnType::PgJsonb => "jsonb".into(),
        ColumnType::Interval => "interval".into(),
        ColumnType::Uuid => "uuid".into(),
        ColumnType::TokenList => "spanner.tokenlist".into(),
        ColumnType::Array(e) => format!("{}[]", pg_type(e)),
        other => crate::types::spanner_name(other),
    }
}

/// A type in GoogleSQL DDL spelling (`STRING(MAX)`, `ARRAY<INT64>`, `BOOL`) as PostgreSQL spells
/// it.
fn pg_type_of_ddl(t: &str) -> String {
    if let Some(e) = t.strip_prefix("ARRAY<").and_then(|e| e.strip_suffix('>')) {
        return format!("{}[]", pg_type_of_ddl(e));
    }
    let (base, len) = match t.split_once('(') {
        Some((b, rest)) => (b, rest.trim_end_matches(')').parse::<u64>().ok()),
        None => (t, None),
    };
    let ty = match base {
        "BOOL" => ColumnType::Bool,
        "INT64" => ColumnType::Int64,
        "FLOAT32" => ColumnType::Float32,
        "FLOAT64" => ColumnType::Float64,
        "NUMERIC" => ColumnType::Numeric,
        "PG.NUMERIC" => ColumnType::PgNumeric,
        "PG.JSONB" => ColumnType::PgJsonb,
        "STRING" => ColumnType::String(len),
        "BYTES" => ColumnType::Bytes(len),
        "DATE" => ColumnType::Date,
        "TIMESTAMP" => ColumnType::Timestamp,
        "JSON" => ColumnType::Json,
        "INTERVAL" => ColumnType::Interval,
        "UUID" => ColumnType::Uuid,
        "TOKENLIST" => ColumnType::TokenList,
        _ => return t.to_string(),
    };
    pg_type(&ty)
}

/// A system column's `information_schema.columns` facts that depend on its type:
/// `numeric_precision`, `numeric_precision_radix`, `numeric_scale`.
fn numeric_facts(t: &ColumnType) -> [(&'static str, Value); 3] {
    let (precision, radix) = match t {
        ColumnType::Float64 => (int(53), int(2)),
        ColumnType::Int64 => (int(64), int(2)),
        ColumnType::Float32 => (int(24), int(2)),
        ColumnType::Numeric | ColumnType::PgNumeric => (Value::Null, int(10)),
        _ => (Value::Null, Value::Null),
    };
    let scale = if *t == ColumnType::Int64 {
        int(0)
    } else {
        Value::Null
    };
    [
        ("numeric_precision", precision),
        ("numeric_precision_radix", radix),
        ("numeric_scale", scale),
    ]
}

/// A system column type (`pg_columns*.tsv`) as a [`ColumnType`], for [`numeric_facts`].
fn system_type(pg: &str) -> ColumnType {
    match pg {
        "bigint" => ColumnType::Int64,
        "double precision" => ColumnType::Float64,
        "boolean" => ColumnType::Bool,
        _ => ColumnType::String(None),
    }
}

/// A GoogleSQL INFORMATION_SCHEMA value in the PostgreSQL column `col` of type `pg_ty`.
fn respell(col: &str, pg_ty: &str, v: Value) -> Value {
    let Value::String(text) = &v else {
        return match v {
            Value::Bool(b) if pg_ty == "character varying" => yes_no(b),
            v => v,
        };
    };
    if (col.ends_with("_catalog") || col == "catalog_name") && text.is_empty() {
        return s(DATABASE);
    }
    if col.ends_with("_schema") || col == "schema_name" {
        return match &**text {
            "" => s("public"),
            "INFORMATION_SCHEMA" => s("information_schema"),
            "SPANNER_SYS" => s("spanner_sys"),
            _ => v,
        };
    }
    match col {
        "option_type" | "spanner_type" => s(&pg_type_of_ddl(text)),
        "match_option" if &**text == "SIMPLE" => s("NONE"),
        _ => v,
    }
}

/// The GoogleSQL rows of `INFORMATION_SCHEMA.<table>`, respelled for the PostgreSQL relation
/// `it`. GoogleSQL columns the relation doesn't have are dropped.
fn from_googlesql(cat: &SqlCatalog, it: &InfoTable) -> Result<Vec<Named>> {
    let table = it.name.to_ascii_uppercase();
    let layout = info_schema::layout(&table);
    let rows = info_schema::layout_rows(cat, &table)?;
    Ok(rows
        .into_iter()
        .map(|r| {
            layout
                .iter()
                .enumerate()
                .filter_map(|(k, gcol)| {
                    let col = gcol.to_ascii_lowercase();
                    let p = it.columns.iter().position(|(n, ..)| *n == col)?;
                    let v = r.get(k).cloned().unwrap_or(Value::Null);
                    let v = respell(&col, &it.pg_types[p], v);
                    Some((col, v))
                })
                .collect()
        })
        .collect())
}

/// The `information_schema` relations this mode has, served or not.
fn info_schema_relations(compat: bool) -> impl Iterator<Item = &'static Arc<InfoTable>> {
    pg_info_tables(compat)
        .iter()
        .filter(|t| t.schema == InfoSchema::PgInformationSchema)
}

fn information_schema(cat: &SqlCatalog, it: &InfoTable) -> Result<Vec<Named>> {
    let schema = &cat.schema;
    let compat = cat.emulator_compat;
    let db = || s(DATABASE);
    let mut out: Vec<Named> = Vec::new();
    match it.name.as_str() {
        "tables" => tables(cat, &mut out),
        "columns" => columns(cat, &mut out),
        // A table's options: its locality group.
        "table_options" => {
            for t in schema.tables.values() {
                let Some(g) = &t.locality_group else {
                    continue;
                };
                let (sch, name) = split(&t.name);
                out.push(named([
                    ("table_catalog", db()),
                    ("table_schema", s(sch)),
                    ("table_name", s(name)),
                    ("option_name", s("locality_group")),
                    ("option_type", s("character varying")),
                    ("option_value", s(g)),
                ]));
            }
        }
        "schemata" => {
            let mut names = vec!["public", "information_schema", "spanner_sys", "pg_catalog"];
            names.extend(schema.schemas.values().map(String::as_str));
            // Production's effective_timestamp: the commit time of the latest schema change,
            // on the user's schemas (`info_schema`'s SCHEMATA).
            let effective = int(schema.ddl_timestamp.unwrap_or(0));
            for n in names {
                let mut r = named([("catalog_name", db()), ("schema_name", s(n))]);
                if !compat {
                    let system = matches!(n, "information_schema" | "spanner_sys" | "pg_catalog");
                    r.push((
                        "schema_owner".into(),
                        s(if system {
                            "spanner_system"
                        } else {
                            "spanner_admin"
                        }),
                    ));
                    if !system {
                        r.push(("effective_timestamp".into(), effective.clone()));
                    }
                }
                out.push(r);
            }
        }
        "database_options" => {
            out.push(named([
                ("catalog_name", db()),
                ("schema_name", s("public")),
                ("option_name", s("database_dialect")),
                ("option_type", s("character varying")),
                ("option_value", s("POSTGRESQL")),
            ]));
            out.extend(from_googlesql(cat, it)?.into_iter().skip(1));
            // Production reports the key visualizer on, unless the database sets it.
            let set = schema
                .options
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("enable_key_visualizer"));
            if !compat && !set {
                out.push(named([
                    ("catalog_name", db()),
                    ("schema_name", s("public")),
                    ("option_name", s("enable_key_visualizer")),
                    ("option_type", s("boolean")),
                    ("option_value", s("TRUE")),
                ]));
            }
        }
        "views" => {
            for v in schema.views.values() {
                let (sch, name) = split(&v.name);
                out.push(named([
                    ("table_catalog", db()),
                    ("table_schema", s(sch)),
                    ("table_name", s(name)),
                    ("view_definition", s(v.origin.as_deref().unwrap_or(&v.sql))),
                    (
                        "security_type",
                        s(if v.sql_security_invoker {
                            "INVOKER"
                        } else {
                            "DEFINER"
                        }),
                    ),
                ]));
            }
        }
        "sequences" => {
            for q in schema.sequences.values() {
                let (sch, name) = split(&q.name);
                let num = |k: &str| {
                    q.options
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(k))
                        .and_then(|(_, v)| v.trim().parse::<i64>().ok())
                        .map_or(Value::Null, int)
                };
                let kind = q
                    .options
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("sequence_kind"))
                    .map(|(_, v)| v.trim_matches(|c| c == '\'' || c == '"').to_lowercase())
                    .unwrap_or_else(|| "bit_reversed_positive".into());
                out.push(named([
                    ("sequence_catalog", db()),
                    ("sequence_schema", s(sch)),
                    ("sequence_name", s(name)),
                    // Cloud Spanner spells the type PostgreSQL's way since 2026-12 (the emulator
                    // and earlier Cloud Spanner recordings: `INT64`).
                    ("data_type", s(if compat { "INT64" } else { "bigint" })),
                    ("numeric_precision", Value::Null),
                    ("numeric_precision_radix", Value::Null),
                    ("numeric_scale", Value::Null),
                    ("start_value", Value::Null),
                    ("minimum_value", Value::Null),
                    ("maximum_value", Value::Null),
                    ("increment", Value::Null),
                    ("cycle_option", s("NO")),
                    ("sequence_kind", s(&kind)),
                    ("counter_start_value", num("start_with_counter")),
                    ("skip_range_min", num("skip_range_min")),
                    ("skip_range_max", num("skip_range_max")),
                ]));
            }
        }
        "indexes" if !compat => {
            let filters = info_schema::managed_index_filters(schema, cat.emulator_compat);
            for mut r in from_googlesql(cat, it)? {
                let get = |r: &Named, col: &str| match r.iter().find(|(n, _)| n == col) {
                    Some((_, Value::String(v))) => v.to_string(),
                    _ => String::new(),
                };
                let (sch, table, name) = (
                    get(&r, "table_schema"),
                    get(&r, "table_name"),
                    get(&r, "index_name"),
                );
                let qualified = if sch == "public" {
                    table
                } else {
                    format!("{sch}.{table}")
                };
                if get(&r, "spanner_is_managed") == "YES"
                    && let Some((.., f)) = filters
                        .iter()
                        .find(|(n, t, _)| *n == name && *t == qualified)
                {
                    set(&mut r, "filter", s(f));
                }
                out.push(r);
            }
        }
        "check_constraints" => {
            // CHECK clauses as written in PostgreSQL; NOT NULL checks read the same in both.
            let origin = |name: &Value| {
                let Value::String(name) = name else {
                    return None;
                };
                schema
                    .tables
                    .values()
                    .flat_map(|t| &t.checks)
                    .find(|ck| *ck.name == **name)
                    .and_then(|ck| ck.origin.clone())
            };
            for mut r in from_googlesql(cat, it)? {
                let name = r
                    .iter()
                    .find(|(n, _)| n == "constraint_name")
                    .map(|(_, v)| v.clone());
                if let Some(o) = name.as_ref().and_then(origin) {
                    for (n, v) in &mut r {
                        if n == "check_clause" {
                            *v = s(&o);
                        }
                    }
                }
                out.push(r);
            }
        }
        "constraint_table_usage" => {
            // Production leaves CHECK constraints out here, and so does the emulator.
            let checks = check_names(cat)?;
            out = from_googlesql(cat, it)?
                .into_iter()
                .filter(|r| {
                    !r.iter().any(|(n, v)| {
                        n == "constraint_name"
                            && matches!(v, Value::String(name) if checks.contains(&name.to_string()))
                    })
                })
                .collect();
        }
        "column_column_usage" => {
            for t in schema.tables.values() {
                let (sch, name) = split(&t.name);
                for c in &t.columns {
                    if !compat && c.is_expression_index_key() {
                        continue;
                    }
                    let Some((expr, _)) = c.generated.as_ref().and_then(|g| g.expr()) else {
                        continue;
                    };
                    for used in info_schema::check_columns(t, expr) {
                        out.push(named([
                            ("table_catalog", db()),
                            ("table_schema", s(sch)),
                            ("table_name", s(name)),
                            ("column_name", s(used)),
                            ("dependent_column", s(&c.name)),
                        ]));
                    }
                }
            }
        }
        "locality_group_options" => {
            // Production's implicit `default` group inherits its storage.
            let declared = schema.locality_groups.iter().any(|g| {
                g.name
                    .eq_ignore_ascii_case(spanbolt_ddl::DEFAULT_LOCALITY_GROUP)
            });
            out = from_googlesql(cat, it)?;
            if !compat && !declared {
                for r in &mut out {
                    let is = |col: &str, want: &str| {
                        r.iter()
                            .any(|(n, v)| n == col && matches!(v, Value::String(x) if &**x == want))
                    };
                    if is("locality_group_name", spanbolt_ddl::DEFAULT_LOCALITY_GROUP)
                        && is("option_name", "storage")
                    {
                        set(r, "is_inherited", s("YES"));
                    }
                }
            }
        }
        "information_schema_catalog_name" => out.push(named([("catalog_name", db())])),
        "enabled_roles" => {
            for r in spanbolt_ddl::SYSTEM_ROLES
                .iter()
                .filter(|r| **r != "public")
            {
                out.push(named([
                    ("role_name", s(r)),
                    ("spanner_is_system", s("YES")),
                ]));
            }
        }
        _ => out = from_googlesql(cat, it)?,
    }
    if !compat {
        spanner_sys_constraints(&it.name, &mut out);
    }
    Ok(out)
}

/// The rows `spanner_sys`'s view `view` shows in a database spanbolt serves: the optimizer
/// versions, and no statistics, tasks or row deletion policies. The emulator lists one made-up
/// version (`conformance/cases/pg/spanner_sys_constraints.case`).
fn spanner_sys_rows(view: &str, compat: bool) -> Vec<Named> {
    if view != "supported_optimizer_versions" {
        return Vec::new();
    }
    let date = |d: &str| Value::Date(Date::parse(d).expect("a date"));
    if compat {
        return vec![named([
            ("is_default", Value::Bool(true)),
            ("release_date", date("2023-09-19")),
            ("version", int(42)),
        ])];
    }
    SUPPORTED_OPTIMIZER_VERSIONS
        .iter()
        .map(|&(version, release, default)| {
            named([
                ("version", int(version)),
                ("release_date", date(release)),
                ("is_default", Value::Bool(default)),
            ])
        })
        .collect()
}

/// Cloud Spanner's optimizer versions (2026-12): version, release date, whether it is the default.
const SUPPORTED_OPTIMIZER_VERSIONS: [(i64, &str, bool); 9] = [
    (1, "2019-06-18", false),
    (2, "2020-03-01", false),
    (3, "2021-08-01", false),
    (4, "2022-03-01", false),
    (5, "2022-07-15", false),
    (6, "2023-09-05", false),
    (7, "2024-05-03", false),
    (8, "2024-09-23", false),
    (9, "2026-04-09", true),
];

/// Production's `spanner_sys` tables with a primary key, its column and their NOT NULL columns
/// (`conformance/cases/pg/spanner_sys_constraints.case`).
const SPANNER_SYS_KEYS: [(&str, &str, &[&str]); 3] = [
    (
        "row_deletion_policies",
        "table_name",
        &["table_name", "undeletable_rows"],
    ),
    (
        "supported_optimizer_versions",
        "version",
        &["version", "release_date", "is_default"],
    ),
    ("tasks", "task_name", &["task_name", "undeletable_rows"]),
];

/// The constraints of production's `spanner_sys` tables in information_schema's view `view`: a
/// primary key and NOT NULL checks on each of [`SPANNER_SYS_KEYS`]. `constraint_table_usage` lists
/// the primary keys only, in capitals.
fn spanner_sys_constraints(view: &str, out: &mut Vec<Named>) {
    let sch = || s("spanner_sys");
    let db = || s(DATABASE);
    for (table, key, not_null) in SPANNER_SYS_KEYS {
        let pk = format!("PK_{table}");
        let checks = not_null
            .iter()
            .map(|c| (format!("CK_IS_NOT_NULL_{table}_{c}"), *c));
        match view {
            "table_constraints" => {
                let row = |name: &str, kind: &str| {
                    named([
                        ("constraint_catalog", db()),
                        ("constraint_schema", sch()),
                        ("constraint_name", s(name)),
                        ("table_catalog", db()),
                        ("table_schema", sch()),
                        ("table_name", s(table)),
                        ("constraint_type", s(kind)),
                        ("is_deferrable", s("NO")),
                        ("initially_deferred", s("NO")),
                        ("enforced", s("YES")),
                    ])
                };
                out.push(row(&pk, "PRIMARY KEY"));
                out.extend(checks.map(|(name, _)| row(&name, "CHECK")));
            }
            "check_constraints" => out.extend(checks.map(|(name, c)| {
                named([
                    ("constraint_catalog", db()),
                    ("constraint_schema", sch()),
                    ("constraint_name", s(&name)),
                    ("check_clause", s(&format!("{c} IS NOT NULL"))),
                    ("spanner_state", s("COMMITTED")),
                ])
            })),
            "key_column_usage" => out.push(named([
                ("constraint_catalog", db()),
                ("constraint_schema", sch()),
                ("constraint_name", s(&pk)),
                ("table_catalog", db()),
                ("table_schema", sch()),
                ("table_name", s(table)),
                ("column_name", s(key)),
                ("ordinal_position", int(1)),
            ])),
            "constraint_column_usage" => {
                let row = |name: &str, column: &str| {
                    named([
                        ("table_catalog", db()),
                        ("table_schema", sch()),
                        ("table_name", s(table)),
                        ("column_name", s(column)),
                        ("constraint_catalog", db()),
                        ("constraint_schema", sch()),
                        ("constraint_name", s(name)),
                    ])
                };
                out.push(row(&pk, key));
                out.extend(checks.map(|(name, c)| row(&name, c)));
            }
            "constraint_table_usage" => out.push(named([
                ("table_catalog", db()),
                ("table_schema", sch()),
                ("table_name", s(table)),
                ("constraint_catalog", db()),
                ("constraint_schema", sch()),
                ("constraint_name", s(&pk.to_uppercase())),
            ])),
            _ => return,
        }
    }
}

/// The names of the CHECK constraints, NOT NULL ones included.
fn check_names(cat: &SqlCatalog) -> Result<Vec<String>> {
    let layout = info_schema::layout("CHECK_CONSTRAINTS");
    let Some(k) = layout.iter().position(|c| *c == "CONSTRAINT_NAME") else {
        return Ok(Vec::new());
    };
    Ok(info_schema::layout_rows(cat, "CHECK_CONSTRAINTS")?
        .into_iter()
        .filter_map(|r| match r.get(k) {
            Some(Value::String(n)) => Some(n.to_string()),
            _ => None,
        })
        .collect())
}

/// `information_schema.tables`: user tables and views, then the system views.
fn tables(cat: &SqlCatalog, out: &mut Vec<Named>) {
    let schema = &cat.schema;
    let db = || s(DATABASE);
    for t in schema.tables.values() {
        let (sch, name) = split(&t.name);
        let (parent, on_delete, kind) = match &t.interleave {
            Some(il) => (
                Some(split(&il.parent).1),
                il.in_parent.then_some(match il.on_delete {
                    spanbolt_ddl::OnDelete::Cascade => "CASCADE",
                    spanbolt_ddl::OnDelete::NoAction => "NO ACTION",
                }),
                Some(if il.in_parent { "IN PARENT" } else { "IN" }),
            ),
            None => (None, None, None),
        };
        let rdp = t
            .row_deletion_policy
            .as_ref()
            .map(|p| format!("INTERVAL '{} DAYS' ON {}", p.days, p.column));
        let queue = t.is_queue();
        out.push(named([
            ("table_catalog", db()),
            ("table_schema", s(sch)),
            ("table_name", s(name)),
            ("table_type", s(if queue { "QUEUE" } else { "BASE TABLE" })),
            ("parent_table_name", opt(parent)),
            ("on_delete_action", opt(on_delete)),
            (
                "spanner_state",
                if queue { Value::Null } else { s("COMMITTED") },
            ),
            ("interleave_type", opt(kind)),
            ("row_deletion_policy_expression", opt(rdp.as_deref())),
        ]));
    }
    for v in schema.views.values() {
        let (sch, name) = split(&v.name);
        out.push(view_row(sch, name, true));
    }
    if cat.emulator_compat {
        out.push(view_row(
            "spanner_sys",
            "SUPPORTED_OPTIMIZER_VERSIONS",
            false,
        ));
    } else {
        let mut last = "";
        for (table, ..) in spanner_sys_columns() {
            if *table != last {
                out.push(view_row("spanner_sys", table, false));
                last = table;
            }
        }
    }
    for t in info_schema_relations(cat.emulator_compat) {
        out.push(view_row("information_schema", &t.name, false));
    }
}

/// Production's `spanner_sys` views and their columns (`pg_spanner_sys_columns.tsv`): table,
/// column, type, nullable, in column order.
fn spanner_sys_columns() -> &'static [(&'static str, &'static str, &'static str, bool)] {
    static COLUMNS: LazyLock<Vec<(&'static str, &'static str, &'static str, bool)>> =
        LazyLock::new(|| {
            include_str!("pg_spanner_sys_columns.tsv")
                .lines()
                .filter(|l| !l.starts_with('#') && !l.is_empty())
                .filter_map(|l| {
                    let mut p = l.split('\t');
                    Some((p.next()?, p.next()?, p.next()?, p.next()? == "YES"))
                })
                .collect()
        });
    &COLUMNS
}

/// A view's `information_schema.tables` row. The emulator leaves `interleave_type` unset on
/// system views.
fn view_row(sch: &str, name: &str, user: bool) -> Named {
    let mut r = named([
        ("table_catalog", s(DATABASE)),
        ("table_schema", s(sch)),
        ("table_name", s(name)),
        ("table_type", s("VIEW")),
        ("parent_table_name", Value::Null),
        ("on_delete_action", Value::Null),
        ("spanner_state", Value::Null),
        ("row_deletion_policy_expression", Value::Null),
    ]);
    if user {
        r.push(("interleave_type".into(), Value::Null));
    }
    r
}

/// The columns every `information_schema.columns` row sets the same way, before its own.
fn column_base(sch: &str, table: &str, col: &str, pos: usize) -> Named {
    named([
        ("table_catalog", s(DATABASE)),
        ("table_schema", s(sch)),
        ("table_name", s(table)),
        ("column_name", s(col)),
        ("ordinal_position", int(pos as i64 + 1)),
        ("column_default", Value::Null),
        ("is_generated", s("NEVER")),
        ("generation_expression", Value::Null),
        ("is_stored", Value::Null),
        ("is_hidden", s("NO")),
        ("is_identity", s("NO")),
        ("identity_generation", Value::Null),
        ("identity_kind", Value::Null),
        ("identity_start_with_counter", Value::Null),
        ("identity_skip_range_min", Value::Null),
        ("identity_skip_range_max", Value::Null),
        ("on_update_expression", Value::Null),
        ("character_maximum_length", Value::Null),
    ])
}

fn set(r: &mut Named, col: &str, v: Value) {
    match r.iter_mut().find(|(n, _)| n == col) {
        Some((_, old)) => *old = v,
        None => r.push((col.to_string(), v)),
    }
}

/// `data_type` and `spanner_type` of a column of type `t`.
fn type_names(t: &ColumnType) -> (String, String) {
    let spanner = pg_type(t);
    let data = match t {
        ColumnType::Array(_) => "ARRAY".to_string(),
        ColumnType::String(_) => "character varying".to_string(),
        _ => spanner.clone(),
    };
    (data, spanner)
}

/// `information_schema.columns`: user tables, views, then the system relations.
fn columns(cat: &SqlCatalog, out: &mut Vec<Named>) {
    let schema = &cat.schema;
    for t in schema.tables.values() {
        table_columns(cat, t, out);
    }
    for rel in cat.relations() {
        let crate::catalog::Relation::View(v) = rel else {
            continue;
        };
        let (sch, name) = split(&v.name);
        for (pos, oc) in v.query.output_column_list.iter().enumerate() {
            let ty = oc
                .column
                .as_ref()
                .and_then(|c| c.r#type.as_ref())
                .and_then(|t| crate::types::from_proto(t).ok())
                .map(|t| match t {
                    // A view doesn't keep lengths.
                    ColumnType::String(_) => ColumnType::String(None),
                    t => t,
                });
            let mut r = column_base(sch, name, oc.name.as_deref().unwrap_or(""), pos);
            set(&mut r, "is_nullable", s("YES"));
            set(&mut r, "spanner_state", s("COMMITTED"));
            if let Some(ty) = ty {
                let (data, spanner) = type_names(&ty);
                set(&mut r, "data_type", s(&data));
                set(&mut r, "spanner_type", s(&spanner));
                for (n, v) in numeric_facts(&ty) {
                    set(&mut r, n, v);
                }
            }
            out.push(r);
        }
    }
    // The emulator lists its information_schema columns; production its pg_catalog and
    // spanner_sys ones too.
    let system_column = |sch: &str, table: &str, c: &str, pos: usize, pg: &str, nullable: bool| {
        let mut r = column_base(sch, table, c, pos);
        set(&mut r, "is_nullable", yes_no(nullable));
        set(&mut r, "spanner_state", Value::Null);
        let data = if pg.ends_with("[]") { "ARRAY" } else { pg };
        set(&mut r, "data_type", s(data));
        set(&mut r, "spanner_type", s(pg));
        for (n, v) in numeric_facts(&system_type(pg)) {
            set(&mut r, n, v);
        }
        r
    };
    for t in pg_info_tables(cat.emulator_compat) {
        if t.schema == InfoSchema::PgCatalog && cat.emulator_compat {
            continue;
        }
        let sch = if t.schema == InfoSchema::PgCatalog {
            "pg_catalog"
        } else {
            "information_schema"
        };
        for (pos, ((c, _, nullable), pg)) in t.columns.iter().zip(&t.pg_types).enumerate() {
            out.push(system_column(sch, &t.name, c, pos, pg, *nullable));
        }
    }
    if !cat.emulator_compat {
        let mut pos = 0;
        let mut last = "";
        for (table, c, pg, nullable) in spanner_sys_columns() {
            pos = if *table == last { pos + 1 } else { 0 };
            last = table;
            out.push(system_column("spanner_sys", table, c, pos, pg, *nullable));
        }
    }
}

fn table_columns(cat: &SqlCatalog, t: &Table, out: &mut Vec<Named>) {
    let (sch, name) = split(&t.name);
    for (pos, c) in t.columns.iter().enumerate() {
        // Cloud Spanner doesn't list the hidden column of an expression index key.
        if !cat.emulator_compat && c.is_expression_index_key() {
            continue;
        }
        let num = crate::pg_oids::column_number(&cat.schema, cat.emulator_compat, t, &c.name);
        let pos = num.map_or(pos, |n| n as usize - 1);
        let mut r = column_base(sch, name, &c.name, pos);
        let identity = matches!(c.generated, Some(spanbolt_ddl::Generated::Identity { .. }));
        if c.default.is_some() && !identity && !t.is_deliver_time(c) {
            set(&mut r, "column_default", opt(c.origin.as_deref()));
        }
        let (data, mut spanner) = if c.allow_commit_timestamp {
            let ct = "spanner.commit_timestamp".to_string();
            (ct.clone(), ct)
        } else {
            type_names(&c.ty)
        };
        if let Some(n) = c.vector_length {
            spanner = format!("{}(vector_length=>{n})", info_schema::ddl_type(&c.ty));
        }
        set(&mut r, "data_type", s(&data));
        set(&mut r, "spanner_type", s(&spanner));
        if let ColumnType::String(Some(n)) | ColumnType::Bytes(Some(n)) = c.ty {
            set(&mut r, "character_maximum_length", int(n as i64));
        }
        for (n, v) in numeric_facts(&c.ty) {
            set(&mut r, n, v);
        }
        if let Some((_, stored)) = c.generated.as_ref().and_then(|g| g.expr()) {
            set(&mut r, "is_generated", s("ALWAYS"));
            set(&mut r, "generation_expression", opt(c.origin.as_deref()));
            set(&mut r, "is_stored", yes_no(stored));
        }
        if let Some(u) = &c.on_update {
            // Production shows the PostgreSQL text, the emulator its translation.
            let u = if cat.emulator_compat {
                u.as_str()
            } else {
                "spanner.pending_commit_timestamp()"
            };
            set(&mut r, "on_update_expression", s(u));
        }
        set(&mut r, "is_nullable", yes_no(!c.not_null));
        set(&mut r, "is_hidden", yes_no(c.hidden));
        set(&mut r, "spanner_state", s("COMMITTED"));
        if identity {
            set(&mut r, "is_identity", s("YES"));
            set(&mut r, "identity_generation", s("BY DEFAULT"));
            if c.generated.as_ref().is_some_and(|g| g.identity_has_kind()) {
                set(&mut r, "identity_kind", s("BIT_REVERSED_POSITIVE_SEQUENCE"));
            }
            if let Some(spanbolt_ddl::Generated::Identity { options }) = &c.generated {
                let id = crate::pg_ddl::identity_definition(options.as_deref());
                let text = |n: Option<i64>| n.map_or(Value::Null, |n| s(&n.to_string()));
                set(
                    &mut r,
                    "identity_start_with_counter",
                    text(id.start_with_counter),
                );
                set(&mut r, "identity_skip_range_min", text(id.skip_range_min));
                set(&mut r, "identity_skip_range_max", text(id.skip_range_max));
            }
        }
        out.push(r);
    }
}

/// The system views of `pg_catalog.pg_views` in this mode: (schema, view).
fn system_views(compat: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
    static VIEWS: LazyLock<Vec<(bool, &'static str, &'static str)>> = LazyLock::new(|| {
        include_str!("pg_system_views.tsv")
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .filter_map(|l| {
                let mut p = l.split('\t');
                Some((p.next()? == "emulator", p.next()?, p.next()?))
            })
            .collect()
    });
    VIEWS
        .iter()
        .filter(move |(e, ..)| *e == compat)
        .map(|(_, sch, name)| (*sch, *name))
}

/// The `pg_catalog` views spanbolt serves. Each sets every column, in both modes.
fn pg_catalog(cat: &SqlCatalog, view: &str) -> Vec<Named> {
    if let Some(rows) = crate::pg_catalog::rows(cat, view) {
        return rows;
    }
    let schema: &Schema = &cat.schema;
    let compat = cat.emulator_compat;
    let mut out = Vec::new();
    match view {
        "pg_indexes" => {
            let managed = info_schema::managed_index_names(schema, cat.emulator_compat);
            for t in schema.tables.values().filter(|t| !t.is_queue()) {
                let (sch, name) = split(&t.name);
                let row = |index: &str| {
                    named([
                        ("schemaname", s(sch)),
                        ("tablename", s(name)),
                        ("indexname", s(index)),
                        ("tablespace", Value::Null),
                        ("indexdef", Value::Null),
                    ])
                };
                for ix in schema.indexes.values() {
                    if ix.table.eq_ignore_ascii_case(&t.name) {
                        out.push(row(split(&ix.name).1));
                    }
                }
                for (table, ix) in &managed {
                    if table.eq_ignore_ascii_case(&t.name) {
                        out.push(row(split(ix).1));
                    }
                }
                out.push(row(&format!("PK_{name}")));
            }
        }
        "pg_sequences" => {
            for q in schema.sequences.values() {
                let (sch, name) = split(&q.name);
                let start = q
                    .options
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("start_with_counter"))
                    .and_then(|(_, v)| v.trim().parse::<i64>().ok())
                    .map_or(Value::Null, int);
                out.push(named([
                    ("schemaname", s(sch)),
                    ("sequencename", s(name)),
                    ("sequenceowner", Value::Null),
                    ("start_value", start),
                    ("min_value", Value::Null),
                    ("max_value", Value::Null),
                    ("increment_by", Value::Null),
                    ("cycle", Value::Bool(false)),
                    ("cache_size", int(1000)),
                    ("last_value", Value::Null),
                ]));
            }
        }
        "pg_settings" => out.push(named([
            ("name", s("max_index_keys")),
            ("setting", s("16")),
            ("unit", Value::Null),
            ("category", s("Preset Options")),
            ("short_desc", s("Shows the maximum number of index keys.")),
            ("extra_desc", Value::Null),
            ("context", s("internal")),
            ("vartype", s("integer")),
            ("source", s("default")),
            ("min_val", s("16")),
            ("max_val", s("16")),
            (
                "enumvals",
                if compat {
                    Value::Array(Arc::from(Vec::new()))
                } else {
                    Value::Null
                },
            ),
            ("boot_val", s("16")),
            ("reset_val", s("16")),
            ("sourcefile", Value::Null),
            ("sourceline", Value::Null),
            ("pending_restart", Value::Bool(false)),
        ])),
        "pg_tables" => {
            let row = |sch: &str, name: &str, indexes: bool| {
                named([
                    ("schemaname", s(sch)),
                    ("tablename", s(name)),
                    ("tableowner", Value::Null),
                    ("tablespace", Value::Null),
                    ("hasindexes", Value::Bool(indexes)),
                    ("hasrules", Value::Null),
                    ("hastriggers", Value::Null),
                    ("rowsecurity", Value::Null),
                ])
            };
            let managed = info_schema::managed_index_names(schema, cat.emulator_compat);
            for t in schema.tables.values().filter(|t| !t.is_queue()) {
                let (sch, name) = split(&t.name);
                let indexed = schema
                    .indexes
                    .values()
                    .any(|ix| ix.table.eq_ignore_ascii_case(&t.name))
                    || managed
                        .iter()
                        .any(|(table, _)| table.eq_ignore_ascii_case(&t.name));
                out.push(row(sch, name, indexed));
            }
            // Production lists its pg_catalog relations that aren't views as tables.
            if !compat {
                let views: Vec<_> = system_views(false).collect();
                for t in pg_info_tables(false) {
                    if t.schema == InfoSchema::PgCatalog
                        && !views.contains(&("pg_catalog", t.name.as_str()))
                    {
                        out.push(row("pg_catalog", &t.name, false));
                    }
                }
            }
        }
        "pg_views" => {
            let row = |sch: &str, name: &str, def: Value| {
                named([
                    ("schemaname", s(sch)),
                    ("viewname", s(name)),
                    ("viewowner", Value::Null),
                    ("definition", def),
                ])
            };
            for v in schema.views.values() {
                let (sch, name) = split(&v.name);
                out.push(row(sch, name, s(v.origin.as_deref().unwrap_or(&v.sql))));
            }
            for (sch, name) in system_views(compat) {
                out.push(row(sch, name, Value::Null));
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgresql_types_keep_their_postgresql_names() {
        let arr = |t: ColumnType| ColumnType::Array(Box::new(t));
        assert_eq!(pg_type(&ColumnType::PgNumeric), "numeric");
        assert_eq!(pg_type(&ColumnType::PgJsonb), "jsonb");
        assert_eq!(pg_type(&arr(ColumnType::PgNumeric)), "numeric[]");
        assert_eq!(pg_type(&arr(ColumnType::PgJsonb)), "jsonb[]");
        assert_eq!(pg_type_of_ddl("PG.NUMERIC"), "numeric");
        assert_eq!(pg_type_of_ddl("ARRAY<PG.JSONB>"), "jsonb[]");
    }

    #[test]
    fn spanner_sys_lists_productions_views() {
        let mut views: Vec<&str> = spanner_sys_columns().iter().map(|c| c.0).collect();
        views.dedup();
        assert_eq!(views.len(), 52);
        assert_eq!(views.first(), Some(&"active_batch_operations"));
        assert_eq!(views.last(), Some(&"vector_index_metrics_history"));
        assert_eq!(spanner_sys_columns().len(), 574);
    }
}
