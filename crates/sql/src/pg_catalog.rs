//! The `pg_catalog` relations with `oid` columns on a PostgreSQL database: rows for the schema's
//! objects, numbered by [`crate::pg_oids`], then the system rows an empty database has
//! (`pg_catalog_rows.tsv`, dumped from emulator 1.5.59 and Cloud Spanner). Ports the emulator's
//! `PGCatalog::FillPG*Table` (`backend/query/pg_catalog.cc`); Cloud Spanner differs in a few
//! columns, noted where they are set.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use spanbolt_ddl::{ColumnType, Generated, OnDelete, Schema, Table};
use spanbolt_storage::Value;

use crate::catalog::{Relation, SqlCatalog};
use crate::info_schema;
use crate::pg_oids::{self as oids};

type Named = Vec<(String, Value)>;

/// The table access method; [`INDEX_AM`] is the index one.
const TABLE_AM: i64 = 75001;
const INDEX_AM: i64 = 75002;

/// The namespaces with fixed oids.
const NAMESPACES: [(&str, i64); 5] = [
    ("pg_catalog", 11),
    ("public", 2200),
    ("spanner", 50000),
    ("information_schema", 75003),
    ("spanner_sys", 75004),
];

fn s(v: &str) -> Value {
    Value::String(Arc::from(v))
}

fn int(v: i64) -> Value {
    Value::Int64(v)
}

fn ints(v: impl IntoIterator<Item = i64>) -> Value {
    Value::Array(v.into_iter().map(Value::Int64).collect())
}

fn row<const N: usize>(cols: [(&str, Value); N]) -> Named {
    cols.into_iter().map(|(n, v)| (n.to_string(), v)).collect()
}

/// `schema.name` → (`schema`, `name`), `public` for the default schema.
fn split(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("public", name))
}

/// The rows of `pg_catalog.<view>`, or `None` for the views without oids. Queues have none: both
/// list only tables (a queue's backing table isn't one).
pub(crate) fn rows(cat: &SqlCatalog, view: &str) -> Option<Vec<Named>> {
    let o = Oids {
        schema: &cat.schema,
        emulator: cat.emulator_compat,
    };
    let mut out = Vec::new();
    match view {
        "pg_attrdef" => attrdef(&o, &mut out),
        "pg_attribute" => attribute(cat, &o, &mut out),
        "pg_class" => class(cat, &o, &mut out),
        "pg_constraint" => constraint(&o, &mut out),
        "pg_index" => index(&o, &mut out),
        "pg_namespace" => namespace(&o, &mut out),
        "pg_proc" => proc(&o, &mut out),
        "pg_sequence" => sequence(&o, &mut out),
        "pg_am" | "pg_collation" | "pg_type" => {}
        "pg_description" | "pg_enum" | "pg_extension" | "pg_language" | "pg_range" | "pg_roles" => {
        }
        _ => return None,
    }
    out.extend(system_rows(cat, view));
    Some(out)
}

/// The oids of one mode's numbering.
struct Oids<'a> {
    schema: &'a Schema,
    emulator: bool,
}

impl Oids<'_> {
    fn get(&self, key: &str) -> Option<i64> {
        oids::get(self.schema, self.emulator, key).map(i64::from)
    }

    /// A namespace's oid by schema name.
    fn namespace(&self, sch: &str) -> Option<i64> {
        NAMESPACES
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(sch))
            .map(|(_, oid)| *oid)
            .or_else(|| self.get(&oids::schema_key(sch)))
    }

    fn namespace_of(&self, name: &str) -> Option<i64> {
        self.namespace(split(name).0)
    }
}

/// A user index or a managed one, as the catalog lists it.
struct Ix<'t> {
    /// Fully qualified for managed indexes, as named for user ones.
    name: String,
    key: Vec<&'t str>,
    stored: Vec<&'t str>,
    unique: bool,
    /// The index keeps no NULLs of these columns (`NULL_FILTERED`, `WHERE c IS NOT NULL`).
    no_nulls: Vec<String>,
}

impl Ix<'_> {
    fn no_nulls(&self, col: &str) -> bool {
        self.no_nulls.iter().any(|c| c.eq_ignore_ascii_case(col))
    }
}

/// The indexes on `t` that take an oid: user indexes, then the managed ones.
fn indexes<'t>(schema: &'t Schema, t: &'t Table, emulator: bool) -> Vec<Ix<'t>> {
    let mut out: Vec<Ix<'t>> = schema
        .indexes
        .values()
        .filter(|ix| ix.table.eq_ignore_ascii_case(&t.name))
        .map(|ix| {
            let key: Vec<&str> = ix.key.iter().map(|k| k.column.as_str()).collect();
            let mut no_nulls: Vec<String> = ix
                .filter
                .as_deref()
                .and_then(|f| spanbolt_ddl::null_filter_columns(f).ok())
                .unwrap_or_default();
            if ix.null_filtered {
                no_nulls.extend(key.iter().map(|c| c.to_string()));
            }
            Ix {
                name: ix.name.clone(),
                key,
                stored: ix.storing.iter().map(String::as_str).collect(),
                unique: ix.unique,
                no_nulls,
            }
        })
        .collect();
    for m in info_schema::managed_indexes(schema, emulator) {
        if !m.table.eq_ignore_ascii_case(&t.name) {
            continue;
        }
        let key: Vec<&str> = m
            .cols
            .iter()
            .filter_map(|c| t.column(c).map(|c| c.name.as_str()))
            .collect();
        let no_nulls = if m.null_filtered {
            key.iter().map(|c| c.to_string()).collect()
        } else {
            Vec::new()
        };
        out.push(Ix {
            name: m.name,
            key,
            stored: Vec::new(),
            unique: m.unique,
            no_nulls,
        });
    }
    out
}

impl Oids<'_> {
    /// A column's number in its table (`attnum`).
    fn attnum(&self, t: &Table, col: &str) -> Option<i64> {
        oids::column_number(self.schema, self.emulator, t, col)
    }

    fn attnums<'a>(&self, t: &Table, cols: impl IntoIterator<Item = &'a str>) -> Value {
        ints(cols.into_iter().filter_map(|c| self.attnum(t, c)))
    }
}

/// A type's oid as `pg_attribute` shows it (`text` as `varchar`), and whether it is an array.
fn type_oid(ty: &ColumnType) -> (i64, bool) {
    let base = |t: &ColumnType| match t {
        ColumnType::Bool => (16, 1000),
        ColumnType::Int64 => (20, 1016),
        ColumnType::Float32 => (700, 1021),
        ColumnType::Float64 => (701, 1022),
        ColumnType::Numeric | ColumnType::PgNumeric => (1700, 1231),
        ColumnType::Bytes(_) => (17, 1001),
        ColumnType::Date => (1082, 1182),
        ColumnType::Timestamp => (1184, 1185),
        ColumnType::Json | ColumnType::PgJsonb => (3802, 3807),
        ColumnType::Interval => (1186, 1187),
        ColumnType::Uuid => (2950, 2951),
        ColumnType::TokenList => (50001, 50002),
        ColumnType::PgOid => (26, 1028),
        _ => (1043, 1015),
    };
    match ty {
        ColumnType::Array(e) => (base(e).1, true),
        t => (base(t).0, false),
    }
}

/// What `pg_attribute` says about a column besides its type.
#[derive(Default)]
struct Facts {
    not_null: bool,
    has_default: bool,
    identity: bool,
    generated: bool,
}

impl Facts {
    /// A table column's; `identity` false for index rows, which never show it.
    fn of(c: &spanbolt_ddl::Column, identity: bool) -> Self {
        let is_identity = matches!(c.generated, Some(Generated::Identity { .. }));
        Facts {
            not_null: c.not_null,
            has_default: c.default.is_some() || is_identity,
            identity: identity && is_identity,
            generated: matches!(c.generated, Some(Generated::Expr { .. })),
        }
    }
}

/// A `pg_attribute` row.
fn attribute_row(relid: i64, name: &str, ty: Option<&ColumnType>, num: i64, f: Facts) -> Named {
    let Facts {
        not_null,
        has_default,
        identity,
        generated,
    } = f;
    let nul = || s("\0");
    let (typ, array) = ty.map_or((Value::Null, false), |t| {
        let (oid, array) = type_oid(t);
        (int(oid), array)
    });
    row([
        ("attrelid", int(relid)),
        ("attname", s(name)),
        ("atttypid", typ),
        ("attnum", int(num)),
        ("attndims", int(array as i64)),
        ("attcacheoff", int(-1)),
        ("attcompression", nul()),
        ("attnotnull", Value::Bool(not_null)),
        ("atthasdef", Value::Bool(has_default)),
        ("atthasmissing", Value::Bool(false)),
        ("attidentity", if identity { s("d") } else { nul() }),
        ("attgenerated", if generated { s("s") } else { nul() }),
        ("attisdropped", Value::Bool(false)),
        ("attislocal", Value::Bool(true)),
        ("attinhcount", int(0)),
    ])
}

fn attrdef(o: &Oids, out: &mut Vec<Named>) {
    for t in o.schema.tables.values().filter(|t| !t.is_queue()) {
        let Some(rel) = o.get(&oids::table_key(&t.name)) else {
            continue;
        };
        for (i, c) in t.columns.iter().enumerate() {
            let identity = matches!(c.generated, Some(Generated::Identity { .. }));
            let expr = matches!(c.generated, Some(Generated::Expr { .. })) || c.default.is_some();
            if identity || !expr {
                continue;
            }
            let (Some(oid), Some(origin)) = (o.get(&oids::column_key(&t.name, c)), &c.origin)
            else {
                continue;
            };
            out.push(row([
                ("oid", int(oid)),
                ("adrelid", int(rel)),
                ("adnum", int(o.attnum(t, &c.name).unwrap_or(i as i64 + 1))),
                ("adbin", s(origin)),
            ]));
        }
    }
}

/// Each view's columns: name and type (lengths dropped).
fn view_columns(cat: &SqlCatalog) -> HashMap<String, Vec<(String, Option<ColumnType>)>> {
    let mut out = HashMap::new();
    for rel in cat.relations() {
        let Relation::View(v) = rel else { continue };
        let cols = v
            .query
            .output_column_list
            .iter()
            .map(|oc| {
                let ty = oc
                    .column
                    .as_ref()
                    .and_then(|c| c.r#type.as_ref())
                    .and_then(|t| crate::types::from_proto(t).ok());
                (oc.name.clone().unwrap_or_default(), ty)
            })
            .collect();
        out.insert(v.name.to_ascii_lowercase(), cols);
    }
    out
}

fn attribute(cat: &SqlCatalog, o: &Oids, out: &mut Vec<Named>) {
    let schema = o.schema;
    for t in schema.tables.values().filter(|t| !t.is_queue()) {
        let (Some(rel), Some(pk)) = (
            o.get(&oids::table_key(&t.name)),
            o.get(&oids::pk_index_key(&t.name)),
        ) else {
            continue;
        };
        for (i, c) in t.columns.iter().enumerate() {
            // Cloud Spanner doesn't list the hidden column of an expression index key (its
            // indexes still key on its number).
            if !cat.emulator_compat && c.is_expression_index_key() {
                continue;
            }
            out.push(attribute_row(
                rel,
                &c.name,
                Some(&c.ty),
                o.attnum(t, &c.name).unwrap_or(i as i64 + 1),
                Facts::of(c, true),
            ));
        }
        // The primary key index's rows take the column's facts but never identity.
        let pk_row = |col: &str, num: i64| {
            let c = t.column(col)?;
            Some(attribute_row(
                pk,
                &c.name,
                Some(&c.ty),
                num,
                Facts::of(c, false),
            ))
        };
        for (i, k) in t.primary_key.iter().enumerate() {
            out.extend(pk_row(&k.column, i as i64 + 1));
        }
        for ix in indexes(schema, t, o.emulator) {
            let Some(relid) = o.get(&oids::index_key(&ix.name)) else {
                continue;
            };
            // Other indexes' rows are their own columns: nullable as the table's unless the
            // index drops NULLs, with no default or expression.
            let row = |col: &str, num: i64| {
                let c = t.column(col)?;
                let facts = Facts {
                    not_null: c.not_null || ix.no_nulls(col),
                    ..Facts::default()
                };
                Some(attribute_row(relid, &c.name, Some(&c.ty), num, facts))
            };
            for (i, col) in ix.key.iter().enumerate() {
                out.extend(row(col, i as i64 + 1));
            }
            // The emulator leaves a gap after the key ("account for inherited primary key").
            for (i, col) in ix.stored.iter().enumerate() {
                out.extend(row(col, (ix.key.len() + 2 + i) as i64));
            }
        }
    }
    let views = view_columns(cat);
    for v in schema.views.values() {
        let Some(rel) = o.get(&oids::view_key(&v.name)) else {
            continue;
        };
        for (i, (name, ty)) in views
            .get(&v.name.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .enumerate()
        {
            out.push(attribute_row(
                rel,
                name,
                ty.as_ref(),
                i as i64 + 1,
                Facts::default(),
            ));
        }
    }
}

/// A `pg_class` row of a schema object: `r` table, `i` index, `S` sequence, `v` view.
fn class_row(
    oid: i64,
    name: &str,
    ns: i64,
    kind: &str,
    has_index: bool,
    natts: Value,
    checks: i64,
) -> Named {
    let am = match kind {
        "r" => TABLE_AM,
        "i" => INDEX_AM,
        _ => 0,
    };
    row([
        ("oid", int(oid)),
        ("relname", s(name)),
        ("relnamespace", int(ns)),
        ("relam", int(am)),
        ("relhasindex", Value::Bool(has_index)),
        ("relpersistence", s("p")),
        ("relkind", s(kind)),
        ("relnatts", natts),
        ("relchecks", int(checks)),
        ("relispopulated", Value::Bool(true)),
    ])
}

fn class(cat: &SqlCatalog, o: &Oids, out: &mut Vec<Named>) {
    let schema = o.schema;
    for t in schema.tables.values().filter(|t| !t.is_queue()) {
        let (Some(ns), Some(rel), Some(pk)) = (
            o.namespace_of(&t.name),
            o.get(&oids::table_key(&t.name)),
            o.get(&oids::pk_index_key(&t.name)),
        ) else {
            continue;
        };
        let name = split(&t.name).1;
        let ixs = indexes(schema, t, o.emulator);
        let searched = schema
            .search_indexes
            .values()
            .any(|si| si.table.eq_ignore_ascii_case(&t.name));
        out.push(class_row(
            rel,
            name,
            ns,
            "r",
            !ixs.is_empty() || searched,
            int(t.columns.len() as i64),
            t.checks.len() as i64,
        ));
        out.push(class_row(
            pk,
            &format!("PK_{name}"),
            ns,
            "i",
            false,
            int(t.primary_key.len() as i64),
            0,
        ));
        for ix in ixs {
            if let Some(oid) = o.get(&oids::index_key(&ix.name)) {
                out.push(class_row(
                    oid,
                    split(&ix.name).1,
                    ns,
                    "i",
                    false,
                    int((ix.key.len() + ix.stored.len()) as i64),
                    0,
                ));
            }
        }
    }
    for q in schema.sequences.values() {
        if let (Some(oid), Some(ns)) =
            (o.get(&oids::sequence_key(&q.name)), o.namespace_of(&q.name))
        {
            out.push(class_row(
                oid,
                split(&q.name).1,
                ns,
                "S",
                false,
                Value::Null,
                0,
            ));
        }
    }
    let views = view_columns(cat);
    for v in schema.views.values() {
        if let (Some(oid), Some(ns)) = (o.get(&oids::view_key(&v.name)), o.namespace_of(&v.name)) {
            let natts = views.get(&v.name.to_ascii_lowercase()).map_or(0, Vec::len);
            out.push(class_row(
                oid,
                split(&v.name).1,
                ns,
                "v",
                false,
                int(natts as i64),
                0,
            ));
        }
    }
}

fn constraint(o: &Oids, out: &mut Vec<Named>) {
    let schema = o.schema;
    for t in schema.tables.values().filter(|t| !t.is_queue()) {
        let (Some(ns), Some(rel)) = (o.namespace_of(&t.name), o.get(&oids::table_key(&t.name)))
        else {
            continue;
        };
        let con = |oid: i64, name: &str, kind: &str, frel: i64, upd: &str, del: &str| {
            row([
                ("oid", int(oid)),
                ("conname", s(name)),
                ("connamespace", int(ns)),
                ("contype", s(kind)),
                ("convalidated", Value::Bool(true)),
                ("conrelid", int(rel)),
                ("confrelid", int(frel)),
                ("confupdtype", s(upd)),
                ("confdeltype", s(del)),
            ])
        };
        for ck in &t.checks {
            if let Some(oid) = o.get(&oids::check_key(&t.name, &ck.name)) {
                let mut r = con(oid, &ck.name, "c", 0, " ", " ");
                let cols = info_schema::check_columns(t, &ck.expr);
                r.push(("conkey".into(), o.attnums(t, cols)));
                out.push(r);
            }
        }
        for fk in &t.foreign_keys {
            let (Some(oid), Some(frel)) = (
                o.get(&oids::fk_key(&t.name, &fk.name)),
                o.get(&oids::table_key(&fk.ref_table)),
            ) else {
                continue;
            };
            let del = match fk.on_delete {
                OnDelete::Cascade => "c",
                OnDelete::NoAction => "a",
            };
            // Cloud Spanner reports ON UPDATE NO ACTION; the emulator leaves it blank.
            let upd = if o.emulator { " " } else { "a" };
            let mut r = con(oid, &fk.name, "f", frel, upd, del);
            r.push((
                "conkey".into(),
                o.attnums(t, fk.columns.iter().map(String::as_str)),
            ));
            if let Some(rt) = schema.table(&fk.ref_table) {
                r.push((
                    "confkey".into(),
                    o.attnums(rt, fk.ref_columns.iter().map(String::as_str)),
                ));
            }
            out.push(r);
        }
        if let Some(oid) = o.get(&oids::pk_key(&t.name)) {
            let mut r = con(oid, &format!("PK_{}", split(&t.name).1), "p", 0, " ", " ");
            r.push((
                "conkey".into(),
                o.attnums(t, t.primary_key.iter().map(|k| k.column.as_str())),
            ));
            out.push(r);
        }
    }
}

fn index(o: &Oids, out: &mut Vec<Named>) {
    let schema = o.schema;
    for t in schema.tables.values().filter(|t| !t.is_queue()) {
        let Some(rel) = o.get(&oids::table_key(&t.name)) else {
            continue;
        };
        let ind = |oid: i64, natts: usize, keys: usize, unique: bool, primary: bool, key: Value| {
            row([
                ("indexrelid", int(oid)),
                ("indrelid", int(rel)),
                ("indnatts", int(natts as i64)),
                ("indnkeyatts", int(keys as i64)),
                ("indisunique", Value::Bool(unique)),
                ("indisprimary", Value::Bool(primary)),
                ("indisexclusion", Value::Bool(false)),
                ("indisclustered", Value::Bool(false)),
                ("indisvalid", Value::Bool(true)),
                ("indcheckxmin", Value::Bool(false)),
                ("indisready", Value::Bool(true)),
                ("indislive", Value::Bool(true)),
                ("indisreplident", Value::Bool(false)),
                ("indkey", key),
            ])
        };
        for ix in indexes(schema, t, o.emulator) {
            if let Some(oid) = o.get(&oids::index_key(&ix.name)) {
                let cols = ix.key.iter().chain(&ix.stored).copied();
                out.push(ind(
                    oid,
                    ix.key.len() + ix.stored.len(),
                    ix.key.len(),
                    ix.unique,
                    false,
                    o.attnums(t, cols),
                ));
            }
        }
        if let Some(oid) = o.get(&oids::pk_index_key(&t.name)) {
            let n = t.primary_key.len();
            let key = o.attnums(t, t.primary_key.iter().map(|k| k.column.as_str()));
            out.push(ind(oid, n, n, true, true, key));
        }
    }
}

fn namespace(o: &Oids, out: &mut Vec<Named>) {
    for name in o.schema.schemas.keys() {
        if let Some(oid) = o.get(&oids::schema_key(name)) {
            out.push(row([("oid", int(oid)), ("nspname", s(name))]));
        }
    }
}

/// Each change stream's `read_json_<name>` function.
fn proc(o: &Oids, out: &mut Vec<Named>) {
    for cs in &o.schema.opaque {
        if !cs.kind.eq_ignore_ascii_case("CHANGE STREAM") {
            continue;
        }
        let (Some(oid), Some(ns)) = (
            o.get(&oids::change_stream_fn_key(&cs.name)),
            o.namespace_of(&cs.name),
        ) else {
            continue;
        };
        let mut r = row([
            ("oid", int(oid)),
            ("proname", s(&format!("read_json_{}", split(&cs.name).1))),
            ("pronamespace", int(ns)),
            ("provariadic", int(0)),
            ("prokind", s("f")),
            ("proretset", Value::Bool(true)),
            ("pronargs", int(5)),
            ("prorettype", int(3802)),
            ("proargtypes", ints([1184, 1184, 25, 20, 1009])),
        ]);
        if o.emulator {
            r.push(("pronargdefaults".into(), int(0)));
        } else {
            // Cloud Spanner: SQL language, the arguments' names and their defaults.
            r.push(("prolang".into(), int(12)));
            r.push(("pronargdefaults".into(), int(4)));
            let names = [
                "start_timestamp",
                "end_timestamp",
                "partition_token",
                "heartbeat_milliseconds",
                "read_options",
            ];
            r.push((
                "proargnames".into(),
                Value::Array(names.into_iter().map(s).collect()),
            ));
        }
        out.push(r);
    }
}

fn sequence(o: &Oids, out: &mut Vec<Named>) {
    for q in o.schema.sequences.values() {
        let Some(oid) = o.get(&oids::sequence_key(&q.name)) else {
            continue;
        };
        let start = q
            .options
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("start_with_counter"))
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
            .map_or(Value::Null, int);
        out.push(row([
            ("seqrelid", int(oid)),
            ("seqtypid", int(20)),
            ("seqstart", start),
            ("seqcache", int(1000)),
            ("seqcycle", Value::Bool(false)),
        ]));
    }
}

/// The system rows of `view` in this mode.
fn system_rows(cat: &SqlCatalog, view: &str) -> Vec<Named> {
    /// (emulator, relation) → rows as JSON values in that mode's column order.
    type Rows = HashMap<(bool, &'static str), Vec<Vec<serde_json::Value>>>;
    static ROWS: LazyLock<Rows> = LazyLock::new(|| {
        let mut out: Rows = HashMap::new();
        for line in include_str!("pg_catalog_rows.tsv").lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let mut p = line.splitn(3, '\t');
            let (Some(mode), Some(rel), Some(json)) = (p.next(), p.next(), p.next()) else {
                continue;
            };
            let Ok(serde_json::Value::Array(row)) = serde_json::from_str(json) else {
                continue;
            };
            out.entry((mode == "emulator", rel)).or_default().push(row);
        }
        out
    });
    let Some(rows) = ROWS.get(&(cat.emulator_compat, view)) else {
        return Vec::new();
    };
    let Some(it) = cat.info_table(&format!("pg_catalog.{view}")) else {
        return Vec::new();
    };
    if view == "pg_attribute" {
        // Stored as attrelid, attname, atttypid, attnum, attndims.
        return rows
            .iter()
            .filter_map(|r| {
                let [relid, name, typ, num, dims] = &r[..] else {
                    return None;
                };
                let mut out = attribute_row(0, name.as_str()?, None, 0, Facts::default());
                for (col, v) in [
                    ("attrelid", relid),
                    ("atttypid", typ),
                    ("attnum", num),
                    ("attndims", dims),
                ] {
                    let v = v.as_i64().map_or(Value::Null, int);
                    match out.iter_mut().find(|(n, _)| n == col) {
                        Some(slot) => slot.1 = v,
                        None => out.push((col.to_string(), v)),
                    }
                }
                Some(out)
            })
            .collect();
    }
    rows.iter()
        .map(|r| {
            it.columns
                .iter()
                .zip(r)
                .map(|((n, ty, _), v)| (n.clone(), json_value(ty, v)))
                .collect()
        })
        .collect()
}

fn json_value(ty: &ColumnType, v: &serde_json::Value) -> Value {
    use serde_json::Value as J;
    match (ty, v) {
        (_, J::Null) => Value::Null,
        (_, J::Bool(b)) => Value::Bool(*b),
        (ColumnType::Float64, J::Number(n)) => n.as_f64().map_or(Value::Null, Value::Float64),
        (_, J::Number(n)) => n.as_i64().map_or(Value::Null, int),
        (_, J::String(t)) => s(t),
        (ColumnType::Array(e), J::Array(items)) => {
            Value::Array(items.iter().map(|i| json_value(e, i)).collect())
        }
        (_, J::Array(_) | J::Object(_)) => Value::Null,
    }
}
