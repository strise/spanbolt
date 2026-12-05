//! INFORMATION_SCHEMA rows derived from the schema. Production's views
//! (`info_schema_columns_spanner.tsv`) by default, the emulator's (1.5.59,
//! `info_schema_columns.tsv`) with `--emulator-compat`.
//!
//! Rows are built in one layout for both modes: the emulator's columns, then the columns only
//! production has (`layout`). [`rows`] then picks the catalog's columns by name; values a row
//! leaves out at the end are NULL.

use std::collections::HashMap;
use std::sync::Arc;

use spanbolt_ddl::names::{fingerprint, make_name};
use spanbolt_ddl::{
    ChangeStream, ColumnType, CsTarget, DEFAULT_LOCALITY_GROUP, DEFAULT_PLACEMENT, ForeignKey,
    LocalityGroup, OnDelete, Schema, SortOrder, Table,
};
use spanbolt_storage::{Result, Value};

use crate::catalog::{InfoSchema, Relation, SqlCatalog};
use crate::exec::Row;

fn s(v: &str) -> Value {
    Value::String(Arc::from(v))
}

fn opt(v: Option<&str>) -> Value {
    v.map_or(Value::Null, s)
}

fn b(v: bool) -> Value {
    Value::Bool(v)
}

fn i(v: usize) -> Value {
    Value::Int64(v as i64)
}

/// `schema.table` → (`schema`, `table`).
fn split(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("", name))
}

/// DDL spelling of a column type: `STRING(MAX)`, `ARRAY<BYTES(16)>`.
pub fn ddl_type(t: &ColumnType) -> String {
    let len = |n: &Option<u64>| n.map_or("MAX".to_string(), |n| n.to_string());
    match t {
        ColumnType::String(n) => format!("STRING({})", len(n)),
        ColumnType::Bytes(n) => format!("BYTES({})", len(n)),
        ColumnType::Array(e) => format!("ARRAY<{}>", ddl_type(e)),
        other => crate::types::spanner_name(other),
    }
}

/// [`ddl_type`] of a user column: the emulator spells a PROTO or ENUM type as its backticked
/// name.
fn column_type(t: &ColumnType, compat: bool) -> String {
    match t {
        ColumnType::Proto(n) | ColumnType::Enum(n) if compat => format!("`{n}`"),
        ColumnType::Array(e) if compat => format!("ARRAY<{}>", column_type(e, compat)),
        other => ddl_type(other),
    }
}

fn delete_rule(o: &OnDelete) -> &'static str {
    match o {
        OnDelete::Cascade => "CASCADE",
        OnDelete::NoAction => "NO ACTION",
    }
}

type InfoCols = Vec<(String, ColumnType, bool)>;

fn info_tables(cat: &SqlCatalog) -> Vec<(String, InfoCols)> {
    let mut v: Vec<_> = cat
        .relations()
        .filter_map(|r| match r {
            Relation::Info(it) if it.schema == InfoSchema::GoogleSql => {
                Some((it.name.clone(), it.columns.clone()))
            }
            _ => None,
        })
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// Columns a CHECK expression mentions (identifiers that are column names).
pub(crate) fn check_columns<'t>(t: &'t Table, expr: &str) -> Vec<&'t str> {
    let words: Vec<&str> = expr
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    t.columns
        .iter()
        .filter(|c| words.iter().any(|w| w.eq_ignore_ascii_case(&c.name)))
        .map(|c| c.name.as_str())
        .collect()
}

/// An INFORMATION_SCHEMA table's rows, with row positions by ASCII-lowercased `TABLE_NAME` when
/// the table has that column. Spanner names are ASCII, so every case-insensitive comparison
/// (`=`, `LOWER(..) =`, `UPPER(..) =`) that matches a row finds it under the lowercased key.
pub struct InfoRows {
    pub rows: Vec<Row>,
    by_table_name: Option<HashMap<String, Vec<usize>>>,
    /// Columns that hold [`crate::pg_info::DATABASE`] in some row.
    database_cols: Vec<usize>,
}

impl InfoRows {
    pub fn new(rows: Vec<Row>, table_name_col: Option<usize>) -> Self {
        let by_table_name = table_name_col.map(|c| {
            let mut m: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, r) in rows.iter().enumerate() {
                if let Some(Value::String(n)) = r.get(c) {
                    m.entry(n.to_ascii_lowercase()).or_default().push(i);
                }
            }
            m
        });
        let width = rows.first().map_or(0, Vec::len);
        let database_cols = (0..width)
            .filter(|&c| rows.iter().any(|r| is_database(r.get(c))))
            .collect();
        InfoRows {
            rows,
            by_table_name,
            database_cols,
        }
    }

    /// Row `i`, with the database id `database` in place of [`crate::pg_info::DATABASE`].
    pub fn row(&self, i: usize, database: &str) -> Row {
        let mut r = self.rows[i].clone();
        for &c in &self.database_cols {
            if is_database(r.get(c)) {
                r[c] = s(database);
            }
        }
        r
    }

    /// Positions of the rows whose `TABLE_NAME` equals `name` ignoring ASCII case; `None` when
    /// the table has no `TABLE_NAME` column.
    pub fn by_table_name(&self, name: &str) -> Option<&[usize]> {
        let m = self.by_table_name.as_ref()?;
        Some(
            m.get(&name.to_ascii_lowercase())
                .map_or(&[][..], |v| v.as_slice()),
        )
    }
}

fn is_database(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::String(v)) if &**v == crate::pg_info::DATABASE)
}

fn null_row(n: usize) -> Row {
    vec![Value::Null; n]
}

/// The column names rows of `table` are built with: the emulator's, then production's others.
pub(crate) fn layout(table: &str) -> Vec<&'static str> {
    let cols = |compat: bool| {
        crate::catalog::info_tables(compat)
            .iter()
            .find(|t| t.name == table)
            .map(|t| {
                t.columns
                    .iter()
                    .map(|(n, ..)| n.as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let mut out = cols(true);
    for c in cols(false) {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// The rows of `INFORMATION_SCHEMA.<table>`, in the catalog's columns for it.
pub fn rows(cat: &SqlCatalog, table: &str) -> Result<Vec<Row>> {
    let built = layout_rows(cat, table)?;
    let Some(Relation::Info(it)) = cat.relation(&format!("information_schema.{table}")) else {
        return Ok(built);
    };
    let layout = layout(table);
    let pick: Vec<Option<usize>> = it
        .columns
        .iter()
        .map(|(n, ..)| layout.iter().position(|l| l == n))
        .collect();
    if pick.iter().enumerate().all(|(k, p)| *p == Some(k)) {
        return Ok(built
            .into_iter()
            .map(|mut r| {
                r.resize(pick.len(), Value::Null);
                r
            })
            .collect());
    }
    Ok(built
        .into_iter()
        .map(|r| {
            pick.iter()
                .map(|p| p.and_then(|k| r.get(k).cloned()).unwrap_or(Value::Null))
                .collect()
        })
        .collect())
}

/// The change streams of `schema`, parsed from their canonical DDL.
fn change_streams(schema: &Schema) -> Vec<ChangeStream> {
    schema
        .opaque
        .iter()
        .filter(|o| o.kind.eq_ignore_ascii_case("CHANGE STREAM"))
        .filter_map(|o| ChangeStream::parse(&o.ddl).ok())
        .collect()
}

/// The row type of a change stream's read function (`READ_<stream>`), as production spells it.
const CHANGE_RECORD_TYPE: &str = "TABLE<ChangeRecord ARRAY<STRUCT<data_change_record ARRAY<STRUCT<\
commit_timestamp TIMESTAMP, record_sequence STRING, server_transaction_id STRING, \
is_last_record_in_transaction_in_partition BOOL, table_name STRING, column_types ARRAY<STRUCT<\
name STRING, type JSON, is_primary_key BOOL, ordinal_position INT64>>, mods ARRAY<STRUCT<\
keys JSON, new_values JSON, old_values JSON>>, mod_type STRING, value_capture_type STRING, \
number_of_records_in_transaction INT64, number_of_partitions_in_transaction INT64, \
transaction_tag STRING, is_system_transaction BOOL>>, heartbeat_record ARRAY<STRUCT<\
timestamp TIMESTAMP>>, child_partitions_record ARRAY<STRUCT<start_timestamp TIMESTAMP, \
record_sequence STRING, child_partitions ARRAY<STRUCT<token STRING, \
parent_partition_tokens ARRAY<STRING>>>>>>>>";

/// The parameters of a change stream's read function: name, type, default, Spanner type.
const READ_PARAMETERS: [(&str, &str, Option<&str>, &str); 5] = [
    ("start_timestamp", "TIMESTAMP", None, "TIMESTAMP"),
    ("end_timestamp", "TIMESTAMP", Some("NULL"), "TIMESTAMP"),
    ("partition_token", "STRING", Some("NULL"), "STRING(MAX)"),
    ("heartbeat_milliseconds", "INT64", Some("NULL"), "INT64"),
    (
        "read_options",
        "ARRAY<STRING>",
        Some("NULL"),
        "ARRAY<STRING(MAX)>",
    ),
];

/// A table's synonym as (schema, name): a synonym lives in its table's schema.
fn synonym(t: &Table) -> Option<(&str, &str)> {
    let syn = t.synonym.as_deref()?;
    let (sch, name) = split(syn);
    Some((
        if sch.is_empty() {
            split(&t.name).0
        } else {
            sch
        },
        name,
    ))
}

pub(crate) fn layout_rows(cat: &SqlCatalog, table: &str) -> Result<Vec<Row>> {
    let schema = &cat.schema;
    let compat = cat.emulator_compat;
    let mut out: Vec<Row> = Vec::new();
    match table {
        "TABLES" => {
            for t in schema.tables.values() {
                let (sch, name) = split(&t.name);
                let (parent, on_delete, kind) = match &t.interleave {
                    Some(il) => (
                        Some(split(&il.parent).1.to_string()),
                        Some(delete_rule(&il.on_delete)),
                        Some(if il.in_parent { "IN PARENT" } else { "IN" }),
                    ),
                    None => (None, None, None),
                };
                let rdp = t
                    .row_deletion_policy
                    .as_ref()
                    .map(|p| format!("OLDER_THAN({}, INTERVAL {} DAY)", p.column, p.days));
                out.push(vec![
                    s(""),
                    s(sch),
                    s(name),
                    opt(parent.as_deref()),
                    opt(on_delete),
                    s(if t.is_queue() { "QUEUE" } else { "BASE TABLE" }),
                    // Both leave a queue's SPANNER_STATE NULL.
                    if t.is_queue() {
                        Value::Null
                    } else {
                        s("COMMITTED")
                    },
                    opt(kind),
                    opt(rdp.as_deref()),
                ]);
            }
            if !compat {
                for (sch, name) in schema.tables.values().filter_map(synonym) {
                    let mut r = null_row(9);
                    r[0] = s("");
                    r[1] = s(sch);
                    r[2] = s(name);
                    r[5] = s("SYNONYM");
                    out.push(r);
                }
            }
            for v in schema.views.values() {
                let (sch, name) = split(&v.name);
                let mut r = null_row(9);
                r[0] = s("");
                r[1] = s(sch);
                r[2] = s(name);
                r[5] = s("VIEW");
                out.push(r);
            }
            let mut sys: Vec<(String, String)> = info_tables(cat)
                .into_iter()
                .map(|(n, _)| ("INFORMATION_SCHEMA".to_string(), n))
                .collect();
            sys.push(("SPANNER_SYS".into(), "SUPPORTED_OPTIMIZER_VERSIONS".into()));
            for (sch, name) in sys {
                let mut r = null_row(9);
                r[0] = s("");
                r[1] = s(&sch);
                r[2] = s(&name);
                r[5] = s("VIEW");
                r[7] = s("");
                out.push(r);
            }
        }
        "COLUMNS" => {
            for t in schema.tables.values() {
                let (sch, name) = split(&t.name);
                for (pos, c) in t.columns.iter().enumerate() {
                    // Cloud Spanner doesn't list the hidden column of an expression index key.
                    if !compat && c.is_expression_index_key() {
                        continue;
                    }
                    let (generated, expr, stored) = match &c.generated {
                        // The emulator keeps the key as written, `LOWER(S)` or `(V + 1)`, and
                        // shows it without a leading `(` and without its last character, as if
                        // parenthesised: `LOWER(S`, `V + 1`.
                        Some(spanbolt_ddl::Generated::Expr { expr, stored })
                            if c.is_expression_index_key() =>
                        {
                            let open = expr.strip_prefix('(').unwrap_or(expr);
                            let inner =
                                open.get(..open.len().saturating_sub(1)).unwrap_or_default();
                            (
                                "ALWAYS",
                                Some(inner),
                                Some(if *stored { "YES" } else { "NO" }),
                            )
                        }
                        Some(spanbolt_ddl::Generated::Expr { expr, stored }) => (
                            "ALWAYS",
                            Some(expr.as_str()),
                            Some(if *stored { "YES" } else { "NO" }),
                        ),
                        Some(spanbolt_ddl::Generated::Identity { .. }) | None => {
                            ("NEVER", None, None)
                        }
                    };
                    let identity =
                        matches!(c.generated, Some(spanbolt_ddl::Generated::Identity { .. }));
                    let mut ty = column_type(&c.ty, compat);
                    if let Some(n) = c.vector_length {
                        ty.push_str(&format!("(vector_length=>{n})"));
                    }
                    let mut r =
                        column_row(sch, name, &c.name, pos, &ty, !c.not_null, Some("COMMITTED"));
                    // A queue's DeliverTime shows no default, though writes default it.
                    if !t.is_deliver_time(c) {
                        r[5] = opt(c.default.as_deref());
                    }
                    r[12] = opt(c.on_update.as_deref());
                    r[9] = s(generated);
                    r[10] = b(c.hidden);
                    r[11] = opt(expr);
                    r[13] = opt(stored);
                    if identity {
                        r[15] = s("YES");
                        r[16] = s("BY DEFAULT");
                        // NULL when the column takes the database's `default_sequence_kind`.
                        if c.generated.as_ref().is_some_and(|g| g.identity_has_kind()) {
                            r[17] = s("BIT_REVERSED_POSITIVE_SEQUENCE");
                        }
                    }
                    out.push(r);
                }
            }
            for rel in cat.relations() {
                let Relation::View(v) = rel else { continue };
                let (sch, name) = split(&v.name);
                for (pos, oc) in v.query.output_column_list.iter().enumerate() {
                    let ty = oc
                        .column
                        .as_ref()
                        .and_then(|c| c.r#type.as_ref())
                        .and_then(|t| crate::types::from_proto(t).ok())
                        .map(|t| ddl_type(&t))
                        .unwrap_or_default();
                    let col = oc.name.as_deref().unwrap_or("");
                    out.push(column_row(
                        sch,
                        name,
                        col,
                        pos,
                        &ty,
                        true,
                        Some("COMMITTED"),
                    ));
                }
            }
            for (name, cols) in info_tables(cat) {
                for (pos, (c, ty, nullable)) in cols.iter().enumerate() {
                    let ty = ddl_type(ty);
                    out.push(column_row(
                        "INFORMATION_SCHEMA",
                        &name,
                        c,
                        pos,
                        &ty,
                        *nullable,
                        None,
                    ));
                }
            }
        }
        "INDEXES" => {
            let pk = |sch: &str, name: &str| {
                vec![
                    s(""),
                    s(sch),
                    s(name),
                    s("PRIMARY_KEY"),
                    s("PRIMARY_KEY"),
                    s(""),
                    b(true),
                    b(false),
                    Value::Null,
                    Value::Null,
                    b(false),
                    Value::Null,
                    Value::Null,
                ]
            };
            for t in schema.tables.values() {
                let (sch, name) = split(&t.name);
                out.push(pk(sch, name));
            }
            for ix in schema.indexes.values() {
                let (sch, tname) = split(&ix.table);
                out.push(vec![
                    s(""),
                    s(sch),
                    s(tname),
                    s(split(&ix.name).1),
                    s("INDEX"),
                    s(ix.interleave_in.as_deref().map_or("", |p| split(p).1)),
                    b(ix.unique),
                    b(ix.null_filtered),
                    s("READ_WRITE"),
                    opt(ix.filter.as_deref()),
                    b(false),
                    Value::Null,
                    Value::Null,
                ]);
            }
            for ix in managed_indexes(schema, compat) {
                let (sch, tname) = split(&ix.table);
                out.push(vec![
                    s(""),
                    s(sch),
                    s(tname),
                    s(split(&ix.name).1),
                    s("INDEX"),
                    s(if ix.interleaved { tname } else { "" }),
                    b(ix.unique),
                    b(ix.null_filtered),
                    s("READ_WRITE"),
                    Value::Null,
                    b(true),
                    Value::Null,
                    Value::Null,
                ]);
            }
            for si in schema.search_indexes.values() {
                let (sch, tname) = split(&si.table);
                let arr = |v: Vec<String>| {
                    Value::Array(Arc::from(v.iter().map(|x| s(x)).collect::<Vec<_>>()))
                };
                out.push(vec![
                    s(""),
                    s(sch),
                    s(tname),
                    s(split(&si.name).1),
                    s("SEARCH"),
                    s(si.interleave_in.as_deref().map_or("", |p| split(p).1)),
                    b(true),
                    b(false),
                    s("READ_WRITE"),
                    opt(si.filter.as_deref()),
                    b(false),
                    arr(si.partition_by.clone()),
                    arr(si.order_by.iter().map(|k| k.column.clone()).collect()),
                    arr(Vec::new()),
                ]);
            }
            for (name, _) in info_tables(cat) {
                out.push(pk("INFORMATION_SCHEMA", &name));
            }
        }
        "INDEX_COLUMNS" => {
            let pg = schema.dialect == spanbolt_ddl::Dialect::PostgreSql;
            for ix in managed_indexes(schema, compat) {
                let Some(t) = schema.table(&ix.table) else {
                    continue;
                };
                let (sch, tname) = split(&t.name);
                for (pos, col) in ix.cols.iter().enumerate() {
                    let Some(c) = t.column(col) else { continue };
                    // A key column keeps its table ordering; every other column is ascending.
                    let order = t
                        .primary_key
                        .iter()
                        .find(|k| k.column.eq_ignore_ascii_case(col))
                        .map_or(&SortOrder::Asc, |k| &k.order);
                    out.push(index_col_row(
                        [sch, tname, split(&ix.name).1, "INDEX", &c.name],
                        Some((pos + 1, order)),
                        !c.not_null && !ix.null_filtered,
                        &column_type(&c.ty, compat),
                        pg,
                    ));
                }
            }
            for t in schema.tables.values() {
                let (sch, name) = split(&t.name);
                for (pos, k) in t.primary_key.iter().enumerate() {
                    let Some(c) = t.column(&k.column) else {
                        continue;
                    };
                    out.push(index_col_row(
                        [sch, name, "PRIMARY_KEY", "PRIMARY_KEY", &c.name],
                        Some((pos + 1, &k.order)),
                        !c.not_null,
                        &column_type(&c.ty, compat),
                        pg,
                    ));
                }
            }
            for ix in schema.indexes.values() {
                let Some(t) = schema.table(&ix.table) else {
                    continue;
                };
                let (sch, tname) = split(&t.name);
                let iname = split(&ix.name).1;
                // A filtered index's `WHERE c IS NOT NULL` columns are NOT NULL in the index.
                let filtered: Vec<String> = ix
                    .filter
                    .as_deref()
                    .and_then(|f| spanbolt_ddl::null_filter_columns(f).ok())
                    .unwrap_or_default();
                let in_filter = |n: &str| filtered.iter().any(|f| f.eq_ignore_ascii_case(n));
                for (pos, k) in ix.key.iter().enumerate() {
                    let Some(c) = t.column(&k.column) else {
                        continue;
                    };
                    let mut row = index_col_row(
                        [sch, tname, iname, "INDEX", &c.name],
                        Some((pos + 1, &k.order)),
                        !c.not_null && !ix.null_filtered && !in_filter(&c.name),
                        &column_type(&c.ty, compat),
                        pg,
                    );
                    // Production's EXPRESSION: an expression key as written.
                    if c.is_expression_index_key() {
                        let written = if pg {
                            c.origin.as_deref()
                        } else {
                            c.generated.as_ref().and_then(|g| g.expr()).map(|(e, _)| e)
                        };
                        row.push(opt(written));
                    }
                    out.push(row);
                }
                for st in &ix.storing {
                    let Some(c) = t.column(st) else { continue };
                    out.push(index_col_row(
                        [sch, tname, iname, "INDEX", &c.name],
                        None,
                        !c.not_null && !in_filter(&c.name),
                        &column_type(&c.ty, compat),
                        pg,
                    ));
                }
            }
            for si in schema.search_indexes.values() {
                let Some(t) = schema.table(&si.table) else {
                    continue;
                };
                let (sch, tname) = split(&t.name);
                let iname = split(&si.name).1;
                let filtered = si
                    .filter
                    .as_deref()
                    .and_then(|f| spanbolt_ddl::null_filter_columns(f).ok())
                    .unwrap_or_default();
                // Recorded for PostgreSQL databases: columns the WHERE clause null-filters are
                // NOT NULL in the index.
                let in_filter = |n: &str| pg && filtered.iter().any(|f| f.eq_ignore_ascii_case(n));
                // Token columns, then PARTITION BY and ORDER BY columns, numbered in that order.
                // A PARTITION BY column is plain ASC in a PostgreSQL database too.
                let asc = SortOrder::Asc;
                let partitions = si.columns.len()..si.columns.len() + si.partition_by.len();
                let keyed = si
                    .columns
                    .iter()
                    .map(|c| (c.as_str(), None))
                    .chain(si.partition_by.iter().map(|c| (c.as_str(), Some(&asc))))
                    .chain(
                        si.order_by
                            .iter()
                            .map(|k| (k.column.as_str(), Some(&k.order))),
                    );
                for (pos, (col, order)) in keyed.enumerate() {
                    let Some(c) = t.column(col) else { continue };
                    let mut r = index_col_row(
                        [sch, tname, iname, "SEARCH", &c.name],
                        Some((pos + 1, order.unwrap_or(&asc))),
                        !c.not_null && !in_filter(&c.name),
                        &column_type(&c.ty, compat),
                        pg && !partitions.contains(&pos),
                    );
                    if order.is_none() {
                        r[7] = Value::Null;
                    }
                    out.push(r);
                }
                // The emulator lists a PostgreSQL search index's stored columns as INDEX ones.
                let stored_kind = if pg && compat { "INDEX" } else { "SEARCH" };
                for st in &si.storing {
                    let Some(c) = t.column(st) else { continue };
                    out.push(index_col_row(
                        [sch, tname, iname, stored_kind, &c.name],
                        None,
                        !c.not_null && !in_filter(&c.name),
                        &column_type(&c.ty, compat),
                        pg,
                    ));
                }
            }
        }
        "SCHEMATA" => {
            // PROTO_BUNDLE: the emulator returns the descriptors as the request sent them, on
            // every schema; production its own rebuilt set, on the user's schemas.
            let bundle = |production: bool| {
                let b = schema.proto_bundle.as_ref()?;
                let bytes = if production {
                    spanbolt_ddl::protos::production_set(&b.descriptors, &b.types)?
                } else {
                    b.descriptors.to_vec()
                };
                Some(Value::Bytes(bytes.into()))
            };
            if compat {
                let bundle = bundle(false).unwrap_or(Value::Null);
                let mut names: Vec<&str> = vec!["", "INFORMATION_SCHEMA", "SPANNER_SYS"];
                names.extend(schema.schemas.values().map(String::as_str));
                for n in names {
                    out.push(vec![s(""), s(n), Value::Int64(0), s(""), bundle.clone()]);
                }
            } else {
                // Production's EFFECTIVE_TIMESTAMP is the commit time of the latest schema
                // change, the same for the default schema and every named one; 0 before the
                // first UpdateDatabaseDdl.
                let effective = Value::Int64(schema.ddl_timestamp.unwrap_or(0));
                let bundle = bundle(true).unwrap_or(Value::Null);
                let row = |n: &str, effective: Value, owner: &str, bundle: Value| {
                    vec![s(""), s(n), effective, s(owner), bundle]
                };
                out.push(row("", effective.clone(), "spanner_admin", bundle.clone()));
                for n in ["INFORMATION_SCHEMA", "SPANNER_SYS"] {
                    out.push(row(n, Value::Null, "spanner_system", Value::Null));
                }
                for n in schema.schemas.values() {
                    out.push(row(n, effective.clone(), "spanner_admin", bundle.clone()));
                }
            }
        }
        "TABLE_CONSTRAINTS"
        | "CONSTRAINT_TABLE_USAGE"
        | "KEY_COLUMN_USAGE"
        | "CONSTRAINT_COLUMN_USAGE"
        | "CHECK_CONSTRAINTS"
        | "REFERENTIAL_CONSTRAINTS" => constraints(schema, table, compat, &mut out),
        "COLUMN_COLUMN_USAGE" => {
            for t in schema.tables.values() {
                let (sch, name) = split(&t.name);
                for c in &t.columns {
                    if !compat && c.is_expression_index_key() {
                        continue;
                    }
                    let Some((expr, _)) = c.generated.as_ref().and_then(|g| g.expr()) else {
                        continue;
                    };
                    for used in check_columns(t, expr) {
                        if used != c.name {
                            out.push(vec![s(""), s(sch), s(name), s(used), s(&c.name)]);
                        }
                    }
                }
            }
        }
        "COLUMN_OPTIONS" => {
            for t in schema.tables.values() {
                // Cloud Spanner lists no options of a queue's columns; the emulator does.
                if t.is_queue() && !compat {
                    continue;
                }
                let (sch, name) = split(&t.name);
                for c in &t.columns {
                    // Production lists every column's locality group: its own, or inherited
                    // from the table (`default` when neither sets one).
                    if !compat {
                        let group = c
                            .locality_group
                            .as_deref()
                            .or(t.locality_group.as_deref())
                            .unwrap_or(DEFAULT_LOCALITY_GROUP);
                        out.push(vec![
                            s(""),
                            s(sch),
                            s(name),
                            s(&c.name),
                            s("locality_group"),
                            s("STRING"),
                            s(group),
                            b(c.locality_group.is_none()),
                        ]);
                    } else if let Some(group) = &c.locality_group {
                        // The emulator lists only a column's own locality group.
                        out.push(vec![
                            s(""),
                            s(sch),
                            s(name),
                            s(&c.name),
                            s("locality_group"),
                            s("STRING"),
                            s(group),
                        ]);
                    }
                    if !c.allow_commit_timestamp {
                        continue;
                    }
                    out.push(vec![
                        s(""),
                        s(sch),
                        s(name),
                        s(&c.name),
                        s("allow_commit_timestamp"),
                        s("BOOL"),
                        s("TRUE"),
                    ]);
                }
            }
        }
        "DATABASE_OPTIONS" => {
            out.push(vec![
                s(""),
                s(""),
                s("database_dialect"),
                s("STRING"),
                s("GOOGLE_STANDARD_SQL"),
            ]);
            for (k, v) in &schema.options {
                let (ty, val) = option_value(v);
                out.push(vec![s(""), s(""), s(k), s(ty), s(&val)]);
            }
        }
        "VIEWS" => {
            for v in schema.views.values() {
                let (sch, name) = split(&v.name);
                let security = if v.sql_security_invoker {
                    "INVOKER"
                } else {
                    "DEFINER"
                };
                out.push(vec![s(""), s(sch), s(name), s(&v.sql), s(security)]);
            }
        }
        "PROPERTY_GRAPHS" => {
            let mut graphs: Vec<_> = cat.graphs.values().collect();
            graphs.sort_by(|a, b| a.name.cmp(&b.name));
            for g in graphs {
                let meta = crate::graph::metadata_json(g, !cat.emulator_compat);
                out.push(vec![
                    s(""),
                    s(""),
                    s(&g.name),
                    Value::Json(meta.to_string().into()),
                ]);
            }
        }
        "SEQUENCES" => {
            for q in schema.sequences.values() {
                let (sch, name) = split(&q.name);
                out.push(vec![s(""), s(sch), s(name), s("INT64")]);
            }
        }
        "SEQUENCE_OPTIONS" => {
            for q in schema.sequences.values() {
                let (sch, name) = split(&q.name);
                for (k, v) in &q.options {
                    let (ty, val) = option_value(v);
                    out.push(vec![s(""), s(sch), s(name), s(k), s(ty), s(&val)]);
                }
            }
        }
        "LOCALITY_GROUP_OPTIONS" => locality_group_options(cat, &mut out),
        "PLACEMENTS" => {
            out.push(vec![s(DEFAULT_PLACEMENT), b(true)]);
            for p in &schema.placements {
                out.push(vec![s(&p.name), b(false)]);
            }
        }
        "PLACEMENT_OPTIONS" => {
            // `default` lives in the instance's `default` partition, led by the database's
            // default leader; a placement's options set to NULL aren't rows.
            let row = |p: &str, k: &str, v: &str| {
                vec![s(p), s(k), s("STRING(MAX)"), s(&option_value(v).1)]
            };
            out.push(row(DEFAULT_PLACEMENT, "instance_partition", "'default'"));
            if let Some((_, v)) = schema
                .options
                .iter()
                .find(|(k, v)| k.eq_ignore_ascii_case("default_leader") && v != "NULL")
            {
                out.push(row(DEFAULT_PLACEMENT, "default_leader", v));
            }
            for p in &schema.placements {
                for k in ["instance_partition", "default_leader"] {
                    if let Some(v) = p.option(k) {
                        out.push(row(&p.name, k, v));
                    }
                }
            }
        }
        "CHANGE_STREAMS" => {
            for cs in change_streams(schema) {
                let (sch, name) = split(&cs.name);
                out.push(vec![s(""), s(sch), s(name), b(cs.target == CsTarget::All)]);
            }
        }
        "CHANGE_STREAM_TABLES" | "CHANGE_STREAM_COLUMNS" => {
            for cs in change_streams(schema) {
                let (sch, name) = split(&cs.name);
                let CsTarget::Tables(tables) = &cs.target else {
                    continue;
                };
                for (t, cols) in tables {
                    let (tsch, tname) = split(t);
                    let head = [s(""), s(sch), s(name), s(""), s(tsch), s(tname)];
                    if table == "CHANGE_STREAM_TABLES" {
                        let mut r = head.to_vec();
                        r.push(b(cols.is_none()));
                        out.push(r);
                    } else {
                        for c in cols.iter().flatten() {
                            let mut r = head.to_vec();
                            r.push(s(c));
                            out.push(r);
                        }
                    }
                }
            }
        }
        "CHANGE_STREAM_OPTIONS" => {
            for cs in change_streams(schema) {
                let (sch, name) = split(&cs.name);
                for (k, v) in &cs.options {
                    if v.eq_ignore_ascii_case("NULL") {
                        continue;
                    }
                    // The emulator lists its string options only.
                    if compat
                        && !matches!(
                            k.as_str(),
                            "retention_period" | "value_capture_type" | "partition_mode"
                        )
                    {
                        continue;
                    }
                    let (ty, val) = option_value(v);
                    out.push(vec![s(""), s(sch), s(name), s(k), s(ty), s(&val)]);
                }
            }
        }
        "TABLE_SYNONYMS" => {
            for t in schema.tables.values() {
                let Some((ssch, sname)) = synonym(t) else {
                    continue;
                };
                let (tsch, tname) = split(&t.name);
                out.push(vec![s(""), s(ssch), s(sname), s(""), s(tsch), s(tname)]);
            }
        }
        "ROLES" => {
            for o in &schema.opaque {
                if o.kind.eq_ignore_ascii_case("ROLE") {
                    out.push(vec![s(&o.name), b(false)]);
                }
            }
            for r in spanbolt_ddl::SYSTEM_ROLES {
                out.push(vec![s(r), b(true)]);
            }
        }
        "ROUTINES" | "ROUTINE_OPTIONS" | "PARAMETERS" => {
            for cs in change_streams(schema) {
                let (sch, name) = split(&cs.name);
                let routine = format!("READ_{name}");
                let head = [s(""), s(sch), s(&routine)];
                match table {
                    "ROUTINES" => {
                        let mut r = head.to_vec();
                        r.extend([
                            s(""),
                            s(sch),
                            s(&routine),
                            s("TABLE FUNCTION"),
                            s(CHANGE_RECORD_TYPE),
                            s("EXTERNAL"),
                            s(""),
                            s("INVOKER"),
                            s(CHANGE_RECORD_TYPE),
                        ]);
                        out.push(r);
                    }
                    "ROUTINE_OPTIONS" => {
                        let mut r = head.to_vec();
                        r.extend([s("change_stream_name"), s("STRING"), s(name)]);
                        out.push(r);
                    }
                    _ => {
                        for (pos, (p, ty, default, spanner_ty)) in
                            READ_PARAMETERS.iter().enumerate()
                        {
                            let mut r = head.to_vec();
                            r.extend([i(pos + 1), s(p), s(ty), opt(*default), s(spanner_ty)]);
                            out.push(r);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(out)
}

fn locality_group_options(cat: &SqlCatalog, out: &mut Vec<Row>) {
    let schema = &cat.schema;
    let set = |g: &LocalityGroup, k: &str| {
        g.options
            .iter()
            .find(|(n, v)| n.eq_ignore_ascii_case(k) && v != "NULL")
            .map(|(_, v)| option_value(v).1)
    };
    if cat.emulator_compat {
        // The emulator lists the options it set, under internal names, with their type as value.
        for g in &schema.locality_groups {
            if set(g, "storage").is_some() {
                out.push(vec![s(&g.name), s("inflash"), s("BOOL")]);
            }
            if set(g, "ssd_to_hdd_spill_timespan").is_some() {
                out.push(vec![
                    s(&g.name),
                    s("age_based_spill_policy"),
                    s("STRING_LIST"),
                ]);
            }
        }
        return;
    }
    // Production lists both options of every group, `default` included.
    let default = LocalityGroup {
        name: DEFAULT_LOCALITY_GROUP.to_string(),
        options: Vec::new(),
    };
    let groups = schema.locality_groups.iter();
    let groups = std::iter::once(&default)
        .filter(|_| {
            !schema
                .locality_groups
                .iter()
                .any(|g| g.name.eq_ignore_ascii_case(DEFAULT_LOCALITY_GROUP))
        })
        .chain(groups);
    for g in groups {
        let storage = set(g, "storage").unwrap_or_else(|| "ssd".to_string());
        out.push(vec![s(&g.name), s("storage"), s(&storage)]);
        let spill = set(g, "ssd_to_hdd_spill_timespan");
        out.push(vec![
            s(&g.name),
            s("ssd_to_hdd_spill_timespan"),
            opt(spill.as_deref()),
        ]);
    }
}

/// DDL option literal → (type, value): `'7d'` → STRING 7d, `true` → BOOL TRUE, `5` → INT64.
fn option_value(v: &str) -> (&'static str, String) {
    let t = v.trim();
    let unquoted = t
        .strip_prefix('\'')
        .and_then(|x| x.strip_suffix('\''))
        .or_else(|| t.strip_prefix('"').and_then(|x| x.strip_suffix('"')));
    if let Some(inner) = unquoted {
        ("STRING", inner.to_string())
    } else if t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false") {
        ("BOOL", t.to_ascii_uppercase())
    } else if t.parse::<i64>().is_ok() {
        ("INT64", t.to_string())
    } else {
        ("STRING", t.to_string())
    }
}

fn column_row(
    sch: &str,
    table: &str,
    col: &str,
    pos: usize,
    ty: &str,
    nullable: bool,
    state: Option<&str>,
) -> Row {
    let mut r = null_row(21);
    r[0] = s("");
    r[1] = s(sch);
    r[2] = s(table);
    r[3] = s(col);
    r[4] = i(pos + 1);
    r[7] = s(if nullable { "YES" } else { "NO" });
    r[8] = s(ty);
    r[9] = s("NEVER");
    r[10] = b(false);
    r[14] = opt(state);
    r[15] = s("NO");
    r
}

/// `names` = schema, table, index, index type, column.
/// The order of an index key column as `COLUMN_ORDERING` spells it. PostgreSQL names the null
/// order when it isn't the direction's default (ASC NULLS LAST, DESC NULLS FIRST).
fn column_ordering(o: &SortOrder, pg: bool) -> &'static str {
    match (pg, o.is_desc(), o.nulls_last()) {
        (false, false, _) => "ASC",
        (false, true, _) => "DESC",
        (true, false, true) => "ASC",
        (true, false, false) => "ASC NULLS FIRST",
        (true, true, false) => "DESC",
        (true, true, true) => "DESC NULLS LAST",
    }
}

fn index_col_row(
    names: [&str; 5],
    key: Option<(usize, &SortOrder)>,
    nullable: bool,
    ty: &str,
    pg: bool,
) -> Row {
    let [sch, table, index, kind, col] = names;
    vec![
        s(""),
        s(sch),
        s(table),
        s(index),
        s(kind),
        s(col),
        key.map_or(Value::Null, |(p, _)| i(p)),
        key.map_or(Value::Null, |(_, o)| s(column_ordering(o, pg))),
        s(if nullable { "YES" } else { "NO" }),
        s(ty),
    ]
}

/// An index the emulator creates to back a foreign key (`SPANNER_IS_MANAGED`). Names follow the
/// emulator's `GlobalSchemaNames::GenerateManagedIndexName`.
pub(crate) struct ManagedIndex {
    /// Fully qualified, as the emulator names it: `mon.IDX_alerts_code_U_…` in a named schema.
    pub(crate) name: String,
    /// The indexed table, fully qualified.
    pub(crate) table: String,
    pub(crate) cols: Vec<String>,
    pub(crate) unique: bool,
    pub(crate) null_filtered: bool,
    /// The index is interleaved in its own table (the table's key is a prefix of its columns).
    interleaved: bool,
}

fn managed_index_name(
    table: &str,
    cols: &[String],
    null_filtered: bool,
    unique: bool,
    emulator: bool,
) -> String {
    let (sch, tname) = split(table);
    let prefix = if sch.is_empty() {
        "IDX".to_string()
    } else {
        format!("{sch}.IDX")
    };
    let base = format!("{prefix}_{tname}_{}", cols.join("_"));
    // One code: U for unique indexes (null-filtered or not), else N for null-filtered ones.
    let codes = if unique {
        "U"
    } else if null_filtered {
        "N"
    } else {
        ""
    };
    if codes.is_empty() {
        make_name(&base, &fingerprint(&base, emulator))
    } else {
        let fp = fingerprint(&format!("{base}_{codes}"), emulator);
        make_name(&base, &format!("{codes}_{fp}"))
    }
}

fn managed_index(t: &Table, cols: Vec<String>, unique: bool, emulator: bool) -> ManagedIndex {
    let null_filtered = cols
        .iter()
        .any(|c| t.column(c).is_some_and(|c| !c.not_null));
    let interleaved = t.primary_key.len() <= cols.len()
        && t.primary_key
            .iter()
            .zip(&cols)
            .all(|(k, c)| k.column.eq_ignore_ascii_case(c));
    ManagedIndex {
        name: managed_index_name(&t.name, &cols, null_filtered, unique, emulator),
        table: t.name.clone(),
        cols,
        unique,
        null_filtered,
        interleaved,
    }
}

/// The indexes the emulator creates for a foreign key of table `t`: a unique index on the
/// referenced columns unless they are exactly the referenced table's primary key, and (enforced
/// keys only) an index on the referencing columns unless they are a non-null prefix of `t`'s
/// primary key in the same order. Ports `CreateForeignKeyConstraint` and the
/// `EvaluateForeignKeyRefere*PrimaryKey` helpers of the emulator's schema updater.
fn fk_indexes(
    schema: &Schema,
    t: &Table,
    fk: &ForeignKey,
    emulator: bool,
) -> (Option<ManagedIndex>, Option<ManagedIndex>) {
    let Some(rt) = schema.table(&fk.ref_table) else {
        return (None, None);
    };
    let n = fk.ref_columns.len();
    let pos = |name: &str| {
        fk.ref_columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
    };
    // Referenced columns in index order: the matching primary key prefix, then table order.
    let mut order: Vec<usize> = Vec::with_capacity(n);
    let mut referenced_required = None;
    for k in &rt.primary_key {
        let Some(p) = pos(&k.column) else { break };
        order.push(p);
        if order.len() == n {
            referenced_required = Some(rt.primary_key.len() != n);
            break;
        }
    }
    let referenced_required = referenced_required.unwrap_or_else(|| {
        for c in &rt.columns {
            if let Some(p) = pos(&c.name)
                && !order.contains(&p)
            {
                order.push(p);
                if order.len() == n {
                    break;
                }
            }
        }
        order.len() == n
    });
    if order.len() != n || fk.columns.len() != n {
        return (None, None);
    }
    let referenced = referenced_required.then(|| {
        let cols = order.iter().map(|&p| fk.ref_columns[p].clone()).collect();
        managed_index(rt, cols, true, emulator)
    });
    if !fk.enforced {
        return (referenced, None);
    }
    let nullable = fk
        .columns
        .iter()
        .any(|c| t.column(c).is_some_and(|c| !c.not_null));
    let referencing_required = n > t.primary_key.len() || nullable || {
        let at = |name: &str| {
            fk.columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .map(|i| order[i])
        };
        let matching = t
            .primary_key
            .iter()
            .enumerate()
            .take_while(|(i, k)| at(&k.column) == Some(*i))
            .count();
        matching != n
    };
    let referencing = referencing_required.then(|| {
        let cols = order.iter().map(|&p| fk.columns[p].clone()).collect();
        managed_index(t, cols, false, emulator)
    });
    (referenced, referencing)
}

/// Every foreign key's managed indexes, once each (keys with the same columns share one), in
/// schema order.
/// The indexes the database manages for foreign keys: (table, index), both fully qualified.
pub(crate) fn managed_index_names(schema: &Schema, emulator: bool) -> Vec<(String, String)> {
    managed_indexes(schema, emulator)
        .into_iter()
        .map(|ix| (ix.table, ix.name))
        .collect()
}

/// Cloud Spanner's `FILTER` of each null-filtered managed index on a PostgreSQL database: index
/// name (unqualified), table (qualified) and `c1 IS NOT NULL AND c2 IS NOT NULL`. The emulator
/// leaves it NULL.
pub(crate) fn managed_index_filters(
    schema: &Schema,
    emulator: bool,
) -> Vec<(String, String, String)> {
    managed_indexes(schema, emulator)
        .into_iter()
        .filter(|ix| ix.null_filtered)
        .map(|ix| {
            let filter = ix
                .cols
                .iter()
                .map(|c| format!("{c} IS NOT NULL"))
                .collect::<Vec<_>>()
                .join(" AND ");
            (split(&ix.name).1.to_string(), ix.table, filter)
        })
        .collect()
}

/// The names of the managed indexes a foreign key of `t` creates: on the referenced columns, on
/// the referencing columns.
pub(crate) fn fk_managed_index_names(
    schema: &Schema,
    t: &Table,
    fk: &ForeignKey,
    emulator: bool,
) -> (Option<String>, Option<String>) {
    let (a, b) = fk_indexes(schema, t, fk, emulator);
    (a.map(|i| i.name), b.map(|i| i.name))
}

pub(crate) fn managed_indexes(schema: &Schema, emulator: bool) -> Vec<ManagedIndex> {
    let mut out: Vec<ManagedIndex> = Vec::new();
    for t in schema.tables.values() {
        for fk in &t.foreign_keys {
            let (a, b) = fk_indexes(schema, t, fk, emulator);
            for ix in [a, b].into_iter().flatten() {
                if !out.iter().any(|o| o.name == ix.name) {
                    out.push(ix);
                }
            }
        }
    }
    out
}

/// A constraint: name, type, the table it uses (FK: referenced table) and its columns there.
struct Constraint {
    name: String,
    kind: &'static str,
    used: String,
    cols: Vec<String>,
}

fn constraints(schema: &Schema, which: &str, compat: bool, out: &mut Vec<Row>) {
    // Managed unique indexes already listed (production lists each once).
    let mut listed: Vec<String> = Vec::new();
    // A queue has no constraints, not even its primary key's.
    for t in schema.tables.values().filter(|t| !t.is_queue()) {
        let (sch, name) = split(&t.name);
        let mut list: Vec<Constraint> = vec![Constraint {
            name: format!("PK_{name}"),
            kind: "PRIMARY KEY",
            used: t.name.clone(),
            cols: t.primary_key.iter().map(|k| k.column.clone()).collect(),
        }];
        for c in t.columns.iter().filter(|c| c.not_null) {
            let n = format!("CK_IS_NOT_NULL_{name}_{}", c.name);
            if which == "CHECK_CONSTRAINTS" {
                let clause = format!("{} IS NOT NULL", c.name);
                out.push(vec![s(""), s(sch), s(&n), s(&clause), s("COMMITTED")]);
            }
            list.push(Constraint {
                name: n,
                kind: "CHECK",
                used: t.name.clone(),
                cols: vec![c.name.clone()],
            });
        }
        for ck in &t.checks {
            if which == "CHECK_CONSTRAINTS" {
                out.push(vec![
                    s(""),
                    s(sch),
                    s(&ck.name),
                    s(&ck.expr),
                    s("COMMITTED"),
                ]);
            }
            list.push(Constraint {
                name: ck.name.clone(),
                kind: "CHECK",
                used: t.name.clone(),
                cols: check_columns(t, &ck.expr)
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
        for fk in &t.foreign_keys {
            let (rsch, rname) = split(&fk.ref_table);
            // A name generated in a named schema carries the schema (`sch.FK_T_R_..._1`); the
            // views show the in-schema part.
            let fk_name = split(&fk.name).1;
            // A key onto the referenced primary key names it; any other key names the unique
            // index backing it, which is also a UNIQUE constraint of the referenced table.
            // Production lists that constraint once, in the index's schema, by its in-schema
            // name. The emulator lists it once per foreign key using it, in the referencing
            // table's schema (TABLE_CONSTRAINTS: no schema), and names it with its schema in
            // TABLE_CONSTRAINTS and CONSTRAINT_TABLE_USAGE.
            let unique = fk_indexes(schema, t, fk, compat).0;
            let unique_name = unique
                .as_ref()
                .map_or_else(|| format!("PK_{rname}"), |ix| split(&ix.name).1.to_string());
            // The unique constraint's columns, in its order.
            let unique_cols: Vec<String> = match &unique {
                Some(ix) => ix.cols.clone(),
                None => schema.table(&fk.ref_table).map_or_else(Vec::new, |rt| {
                    rt.primary_key.iter().map(|k| k.column.clone()).collect()
                }),
            };
            let unique = unique.filter(|ix| {
                compat || {
                    let first = !listed.contains(&ix.name);
                    if first {
                        listed.push(ix.name.clone());
                    }
                    first
                }
            });
            if let Some(ix) = &unique {
                let short = split(&ix.name).1;
                let (csch, cname) = if compat {
                    (sch, ix.name.as_str())
                } else {
                    (rsch, short)
                };
                match which {
                    "TABLE_CONSTRAINTS" => out.push(vec![
                        s(""),
                        s(if compat { "" } else { rsch }),
                        s(cname),
                        s(""),
                        s(rsch),
                        s(rname),
                        s("UNIQUE"),
                        s("NO"),
                        s("NO"),
                        s("YES"),
                    ]),
                    "KEY_COLUMN_USAGE" => {
                        for (p, c) in ix.cols.iter().enumerate() {
                            out.push(vec![
                                s(""),
                                s(csch),
                                s(short),
                                s(""),
                                s(rsch),
                                s(rname),
                                s(c),
                                i(p + 1),
                                Value::Null,
                            ]);
                        }
                    }
                    "CONSTRAINT_TABLE_USAGE" => {
                        out.push(vec![s(""), s(rsch), s(rname), s(""), s(csch), s(cname)])
                    }
                    "CONSTRAINT_COLUMN_USAGE" => {
                        for c in &ix.cols {
                            out.push(vec![
                                s(""),
                                s(rsch),
                                s(rname),
                                s(c),
                                s(""),
                                s(csch),
                                s(short),
                            ]);
                        }
                    }
                    _ => {}
                }
            }
            match which {
                "REFERENTIAL_CONSTRAINTS" => out.push(vec![
                    s(""),
                    s(sch),
                    s(fk_name),
                    s(""),
                    s(rsch),
                    s(&unique_name),
                    s("SIMPLE"),
                    s("NO ACTION"),
                    s(delete_rule(&fk.on_delete)),
                    s("COMMITTED"),
                ]),
                "KEY_COLUMN_USAGE" => {
                    for (p, c) in fk.columns.iter().enumerate() {
                        // Production gives the referenced column's position in the unique
                        // constraint; the emulator repeats the key column's own position.
                        let in_unique = fk
                            .ref_columns
                            .get(p)
                            .filter(|_| !compat)
                            .and_then(|r| {
                                unique_cols.iter().position(|u| u.eq_ignore_ascii_case(r))
                            })
                            .unwrap_or(p);
                        out.push(vec![
                            s(""),
                            s(sch),
                            s(fk_name),
                            s(""),
                            s(sch),
                            s(name),
                            s(c),
                            i(p + 1),
                            i(in_unique + 1),
                        ]);
                    }
                }
                "TABLE_CONSTRAINTS" => out.push(vec![
                    s(""),
                    s(sch),
                    s(fk_name),
                    s(""),
                    s(sch),
                    s(name),
                    s("FOREIGN KEY"),
                    s("NO"),
                    s("NO"),
                    s(if fk.enforced { "YES" } else { "NO" }),
                ]),
                _ => list.push(Constraint {
                    name: fk_name.to_string(),
                    kind: "FOREIGN KEY",
                    used: fk.ref_table.clone(),
                    cols: fk.ref_columns.clone(),
                }),
            }
        }
        for c in list {
            let (usch, uname) = split(&c.used);
            match which {
                "TABLE_CONSTRAINTS" => out.push(vec![
                    s(""),
                    s(sch),
                    s(&c.name),
                    s(""),
                    s(sch),
                    s(name),
                    s(c.kind),
                    s("NO"),
                    s("NO"),
                    s("YES"),
                ]),
                "CONSTRAINT_TABLE_USAGE" => {
                    out.push(vec![s(""), s(usch), s(uname), s(""), s(sch), s(&c.name)])
                }
                "CONSTRAINT_COLUMN_USAGE" => {
                    for col in &c.cols {
                        out.push(vec![
                            s(""),
                            s(usch),
                            s(uname),
                            s(col),
                            s(""),
                            s(sch),
                            s(&c.name),
                        ]);
                    }
                }
                "KEY_COLUMN_USAGE" if c.kind == "PRIMARY KEY" => {
                    for (p, col) in c.cols.iter().enumerate() {
                        out.push(vec![
                            s(""),
                            s(sch),
                            s(&c.name),
                            s(""),
                            s(sch),
                            s(name),
                            s(col),
                            i(p + 1),
                            Value::Null,
                        ]);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_index_names_match_the_emulator() {
        // Recorded from emulator 1.5.59 (conformance/cases/sql/information_schema_fk.case).
        let cols = |c: &[&str]| c.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        assert_eq!(
            managed_index_name("Parents", &cols(&["Code"]), false, true, true),
            "IDX_Parents_Code_U_1138935A6D4FCC53"
        );
        assert_eq!(
            managed_index_name("mon.alerts", &cols(&["code"]), true, true, true),
            "mon.IDX_alerts_code_U_54EEBC5310A8EBE2"
        );
        assert_eq!(
            managed_index_name("mon.comments", &cols(&["alert_id"]), false, false, true),
            "mon.IDX_comments_alert_id_D5970CE6F9EF9329"
        );
        assert_eq!(
            managed_index_name("Children", &cols(&["PA", "PB"]), true, false, true),
            "IDX_Children_PA_PB_N_34E3181FE3AAD541"
        );
    }

    #[test]
    fn managed_index_names_match_cloud_spanner() {
        // Recorded on Cloud Spanner (conformance/cases/pg/generated_names.case): the fingerprint
        // covers the table's schema.
        let cols = |c: &[&str]| c.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        assert_eq!(
            managed_index_name("bands", &cols(&["band_name"]), false, true, false),
            "IDX_bands_band_name_U_866E1F4567AA71A0"
        );
        assert_eq!(
            managed_index_name("crew.roadies", &cols(&["band_id"]), false, false, false),
            "crew.IDX_roadies_band_id_8148C81699398C20"
        );
        assert_eq!(
            managed_index_name("crew.tours", &cols(&["band_id"]), true, false, false),
            "crew.IDX_tours_band_id_N_FC451B64116BF856"
        );
    }

    #[test]
    fn long_managed_index_names_are_cut_to_128_bytes() {
        let col = "C".repeat(120);
        let name = managed_index_name("T", &[col], true, true, true);
        assert_eq!(name.len(), spanbolt_ddl::names::MAX_IDENTIFIER);
        assert!(name.starts_with("IDX_T_CCC"));
        assert!(name.ends_with(&format!("_U_{}", &name[name.len() - 16..])));
    }
}
