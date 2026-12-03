//! The oids `pg_catalog` shows for a PostgreSQL database's schema objects. Both the emulator and
//! Cloud Spanner hand them out from 100000 as DDL applies, one per object, never reusing one; they
//! differ in the order the objects of one statement take theirs, so the schema keeps both
//! numberings (`Schema::pg_oids`) and a server reads the one of its mode.
//!
//! The emulator's order is `SchemaUpdater`'s (`backend/schema/updater/schema_updater.cc`, every
//! `GetNextPostgresqlOid` call). `CREATE TABLE`: the table; each column with a default, a generated
//! expression or identity (identity first takes its internal sequence's); one per primary key
//! part (the first is the `PK_<table>` constraint's); the primary key index; per foreign key the
//! key, then the managed index on the referenced columns and the one on the referencing columns
//! when it creates them; `INTERLEAVE IN PARENT`; the checks. Cloud Spanner's, read off its
//! catalog: the table; `INTERLEAVE IN PARENT`; the primary key index; the checks and foreign keys
//! by name; the primary key parts; the columns with a default or expression; the managed indexes
//! on referenced columns, then those on referencing columns. Indexes, views, sequences, named
//! schemas and change streams (the stream, then its `read_json_` function) take one each in both.
//!
//! Oids nothing shows (later primary key parts, `INTERLEAVE IN PARENT`, change streams, search
//! indexes) are kept as keys too, so dropping and creating objects numbers like the originals.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use spanbolt_ddl::{AlterTable, Column, Dialect, Generated, OidMap, Schema, Statement, Table};

use crate::info_schema;

/// The first oid of a database's objects.
pub(crate) const FIRST: u32 = 100_000;

fn lower(s: &str) -> String {
    s.to_ascii_lowercase()
}

pub(crate) fn schema_key(name: &str) -> String {
    format!("n:{}", lower(name))
}
pub(crate) fn table_key(t: &str) -> String {
    format!("t:{}", lower(t))
}
pub(crate) fn pk_key(t: &str) -> String {
    format!("pk:{}", lower(t))
}
pub(crate) fn pk_index_key(t: &str) -> String {
    format!("pki:{}", lower(t))
}
/// A column with a default or expression. The key holds a hash of the expression: `SET DEFAULT`
/// gives the column a new oid, and a PostgreSQL `SET DEFAULT` arrives as a whole new column.
pub(crate) fn column_key(t: &str, c: &Column) -> String {
    let mut h = std::hash::DefaultHasher::new();
    (&c.default, &c.origin).hash(&mut h);
    format!("d:{}/{}#{:016x}", lower(t), lower(&c.name), h.finish())
}
pub(crate) fn fk_key(t: &str, name: &str) -> String {
    format!("f:{}/{}", lower(t), lower(name))
}
pub(crate) fn check_key(t: &str, name: &str) -> String {
    format!("c:{}/{}", lower(t), lower(name))
}
/// A user index or a managed one (by its schema-qualified name).
pub(crate) fn index_key(name: &str) -> String {
    format!("i:{}", lower(name))
}
pub(crate) fn view_key(name: &str) -> String {
    format!("v:{}", lower(name))
}
pub(crate) fn sequence_key(name: &str) -> String {
    format!("s:{}", lower(name))
}
/// A change stream's `read_json_<name>` function.
pub(crate) fn change_stream_fn_key(name: &str) -> String {
    format!("cf:{}", lower(name))
}

/// The oid of `key` in the numbering of the given mode.
pub(crate) fn get(schema: &Schema, emulator: bool, key: &str) -> Option<u32> {
    let map = if emulator {
        &schema.pg_oids.emulator
    } else {
        &schema.pg_oids.spanner
    };
    map.oids.get(key).copied()
}

/// After `stmt` applied: hands out oids to the objects that have none, in each mode's order, and
/// forgets those of dropped objects.
pub(crate) fn assign(schema: &mut Schema, stmt: &Statement) {
    if schema.dialect != Dialect::PostgreSql {
        return;
    }
    for emulator in [true, false] {
        let slots = slots(schema, emulator);
        let map = if emulator {
            &mut schema.pg_oids.emulator
        } else {
            &mut schema.pg_oids.spanner
        };
        if map.next == 0 {
            map.next = FIRST;
        }
        before(map, stmt);
        let live: HashSet<&str> = slots.iter().map(String::as_str).collect();
        map.oids.retain(|k, _| live.contains(k.as_str()));
        for k in slots {
            if !map.oids.contains_key(&k) {
                map.oids.insert(k, map.next);
                map.next += 1;
            }
        }
    }
}

/// What a statement does to existing oids: `CREATE OR REPLACE` of an existing view takes one it
/// doesn't keep, a rename moves the table's.
fn before(map: &mut OidMap, stmt: &Statement) {
    match stmt {
        Statement::CreateView {
            view,
            or_replace: true,
        } if map.oids.contains_key(&view_key(&view.name)) => map.next += 1,
        Statement::AlterTable {
            table,
            action: AlterTable::Rename { to } | AlterTable::RenameWithSynonym { to, .. },
            ..
        } => rename(map, table, to),
        Statement::RenameTables { renames } => {
            for (from, to) in renames {
                rename(map, from, to);
            }
        }
        _ => {}
    }
}

fn rename(map: &mut OidMap, from: &str, to: &str) {
    let (from, to) = (lower(from), lower(to));
    let moved: Vec<(String, String)> = map
        .oids
        .keys()
        .filter_map(|k| {
            let (kind, rest) = k.split_once(':')?;
            let (table, sub) = match rest.split_once('/') {
                Some((t, s)) => (t, Some(s)),
                None => (rest, None),
            };
            if table != from
                || !matches!(
                    kind,
                    "t" | "ip" | "pk" | "pkn" | "pki" | "q" | "d" | "f" | "c"
                )
            {
                return None;
            }
            let new = match sub {
                Some(s) => format!("{kind}:{to}/{s}"),
                None => format!("{kind}:{to}"),
            };
            Some((k.clone(), new))
        })
        .collect();
    for (old, new) in moved {
        if let Some(v) = map.oids.remove(&old) {
            map.oids.insert(new, v);
        }
    }
}

/// Every object's key, in the order a statement creating several of them numbers them.
fn slots(schema: &Schema, emulator: bool) -> Vec<String> {
    let mut out = Vec::new();
    for name in schema.schemas.keys() {
        out.push(schema_key(name));
    }
    for t in tables_in_creation_order(schema) {
        table_slots(schema, t, emulator, &mut out);
    }
    for ix in schema.indexes.values() {
        out.push(index_key(&ix.name));
    }
    for si in schema.search_indexes.values() {
        out.push(format!("x:{}", lower(&si.name)));
    }
    for v in schema.views.values() {
        out.push(view_key(&v.name));
    }
    for s in schema.sequences.values() {
        out.push(sequence_key(&s.name));
    }
    for o in &schema.opaque {
        if o.kind.eq_ignore_ascii_case("CHANGE STREAM") {
            out.push(format!("cs:{}", lower(&o.name)));
            out.push(change_stream_fn_key(&o.name));
        }
    }
    let mut seen = HashSet::new();
    out.retain(|k| seen.insert(k.clone()));
    out
}

fn tables_in_creation_order(schema: &Schema) -> Vec<&Table> {
    let mut out: Vec<&Table> = schema
        .creation_order
        .iter()
        .filter(|(k, _)| *k == spanbolt_ddl::ObjectKind::Table)
        .filter_map(|(_, n)| schema.table(n))
        .collect();
    for t in schema.tables.values() {
        if !out.iter().any(|o| o.name == t.name) {
            out.push(t);
        }
    }
    out
}

fn table_slots(schema: &Schema, t: &Table, emulator: bool, out: &mut Vec<String>) {
    let name = &t.name;
    let columns = || {
        let mut v = Vec::new();
        for c in &t.columns {
            match &c.generated {
                Some(Generated::Identity { .. }) => {
                    v.push(format!("q:{}/{}", lower(name), lower(&c.name)));
                    v.push(column_key(name, c));
                }
                Some(Generated::Expr { .. }) => v.push(column_key(name, c)),
                None if c.default.is_some() => v.push(column_key(name, c)),
                None => {}
            }
        }
        v
    };
    let pk_parts = || {
        let mut v = vec![pk_key(name)];
        for i in 2..=t.primary_key.len() {
            v.push(format!("pkn:{}/{i}", lower(name)));
        }
        v
    };
    let interleave = t
        .interleave
        .as_ref()
        .filter(|il| il.in_parent)
        .map(|_| format!("ip:{}", lower(name)));
    let managed: Vec<(Option<String>, Option<String>)> = t
        .foreign_keys
        .iter()
        .map(|fk| info_schema::fk_managed_index_names(schema, t, fk))
        .collect();
    out.push(table_key(name));
    if emulator {
        out.extend(columns());
        out.extend(pk_parts());
        out.push(pk_index_key(name));
        for (fk, (referenced, referencing)) in t.foreign_keys.iter().zip(&managed) {
            out.push(fk_key(name, &fk.name));
            out.extend(referenced.iter().map(|n| index_key(n)));
            out.extend(referencing.iter().map(|n| index_key(n)));
        }
        out.extend(interleave);
        out.extend(t.checks.iter().map(|ck| check_key(name, &ck.name)));
    } else {
        out.extend(interleave);
        out.push(pk_index_key(name));
        let mut constraints: Vec<(String, String)> = t
            .checks
            .iter()
            .map(|ck| (lower(&ck.name), check_key(name, &ck.name)))
            .chain(
                t.foreign_keys
                    .iter()
                    .map(|fk| (lower(&fk.name), fk_key(name, &fk.name))),
            )
            .collect();
        constraints.sort();
        out.extend(constraints.into_iter().map(|(_, k)| k));
        out.extend(pk_parts());
        out.extend(columns());
        for (referenced, _) in &managed {
            out.extend(referenced.iter().map(|n| index_key(n)));
        }
        for (_, referencing) in &managed {
            out.extend(referencing.iter().map(|n| index_key(n)));
        }
    }
}
