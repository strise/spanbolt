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
//! by name; the primary key parts; the columns with a default or expression. Indexes, views,
//! sequences, named schemas and change streams (the stream, then its `read_json_` function) take
//! one each in both.
//!
//! The emulator numbers each statement of a batch as it applies. Cloud Spanner numbers a batch's
//! new objects once the batch is done, walking its schema: the tables in creation order with the
//! objects above; the change streams `FOR ALL`; the indexes, managed ones included, by table and
//! then in creation order; the sequences; the views; the named schemas; the other change streams.
//! So an object a batch replaces (`CREATE OR REPLACE VIEW`, a dropped and re-created index, a
//! column whose default it sets) takes a new oid in its place in that walk.
//!
//! Oids nothing shows (later primary key parts, `INTERLEAVE IN PARENT`, change streams, search
//! indexes) are kept as keys too, so dropping and creating objects numbers like the originals.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use spanbolt_ddl::{
    AlterTable, Column, ColumnNumbers, Dialect, Generated, OidMap, Schema, Statement, Table,
};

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

/// After `stmt` applied: forgets the oids of dropped objects and, in the emulator's numbering,
/// hands out oids to the objects that have none, in its order. Cloud Spanner's numbering queues
/// them for [`finish_batch`].
pub(crate) fn assign(schema: &mut Schema, stmt: &Statement) {
    if schema.dialect != Dialect::PostgreSql {
        return;
    }
    number_columns(schema, stmt);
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
        before(map, stmt, emulator);
        let live: HashSet<&str> = slots.iter().map(String::as_str).collect();
        map.oids.retain(|k, _| live.contains(k.as_str()));
        map.pending.retain(|k| live.contains(k.as_str()));
        let mut queued: HashSet<String> = map.pending.iter().cloned().collect();
        for k in slots {
            if map.oids.contains_key(&k) || queued.contains(&k) {
                continue;
            }
            if emulator {
                map.oids.insert(k, map.next);
                map.next += 1;
            } else {
                queued.insert(k.clone());
                map.pending.push(k);
            }
        }
    }
}

/// After the last statement of a batch: hands out Cloud Spanner's oids to the objects the batch
/// created, in the order its walk of the schema meets them.
pub(crate) fn finish_batch(schema: &mut Schema) {
    if schema.dialect != Dialect::PostgreSql || schema.pg_oids.spanner.pending.is_empty() {
        return;
    }
    let order = batch_order(schema);
    let map = &mut schema.pg_oids.spanner;
    let mut pending: Vec<((u8, usize), usize, String)> = std::mem::take(&mut map.pending)
        .into_iter()
        .enumerate()
        .map(|(i, k)| (order.get(&k).copied().unwrap_or((u8::MAX, 0)), i, k))
        .collect();
    pending.sort();
    if map.next == 0 {
        map.next = FIRST;
    }
    for (_, _, k) in pending {
        if !map.oids.contains_key(&k) {
            map.oids.insert(k, map.next);
            map.next += 1;
        }
    }
}

/// A column's number in the given mode: its position in the emulator, Cloud Spanner's counter
/// otherwise. A queue's DeliverTime is its first column in both, then come the declared ones:
/// from 2 in the emulator, from 9 in Cloud Spanner (which numbers hidden columns in between).
pub(crate) fn column_number(schema: &Schema, emulator: bool, t: &Table, col: &str) -> Option<i64> {
    let pos = t
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(col))?;
    if t.deliver_time().is_some() {
        if t.is_deliver_time(&t.columns[pos]) {
            return Some(1);
        }
        return Some(pos as i64 + if emulator { 2 } else { 9 });
    }
    let counted = (!emulator)
        .then(|| schema.pg_oids.columns.get(&lower(&t.name)))
        .flatten()
        .and_then(|n| n.columns.get(&lower(col)));
    Some(counted.map_or(pos as i64 + 1, |&n| i64::from(n)))
}

/// After a statement: numbers new columns from their table's counter, and advances a table's
/// counter for each table or index newly interleaved in it.
fn number_columns(schema: &mut Schema, stmt: &Statement) {
    let mut nums = std::mem::take(&mut schema.pg_oids.columns);
    let renames: Vec<(&str, &str)> = match stmt {
        Statement::AlterTable {
            table,
            action: AlterTable::Rename { to } | AlterTable::RenameWithSynonym { to, .. },
            ..
        } => vec![(table.as_str(), to.as_str())],
        Statement::RenameTables { renames } => renames
            .iter()
            .map(|(f, t)| (f.as_str(), t.as_str()))
            .collect(),
        _ => Vec::new(),
    };
    let moved: Vec<(String, ColumnNumbers)> = renames
        .iter()
        .filter_map(|(from, to)| nums.remove(&lower(from)).map(|n| (lower(to), n)))
        .collect();
    nums.extend(moved);
    for n in nums.values_mut() {
        let children = std::mem::take(&mut n.children);
        n.children = children
            .into_iter()
            .map(|k| {
                renames
                    .iter()
                    .find(|(from, _)| k == format!("t:{}", lower(from)))
                    .map_or(k, |(_, to)| format!("t:{}", lower(to)))
            })
            .collect();
    }
    nums.retain(|t, _| schema.table(t).is_some());
    for t in tables_in_creation_order(schema) {
        let n = nums.entry(lower(&t.name)).or_insert_with(|| ColumnNumbers {
            next: 1,
            ..ColumnNumbers::default()
        });
        n.columns.retain(|c, _| t.column(c).is_some());
        for c in &t.columns {
            if !n.columns.contains_key(&lower(&c.name)) {
                n.columns.insert(lower(&c.name), n.next);
                n.next += 1;
            }
        }
    }
    let children: Vec<(String, String)> = schema
        .tables
        .values()
        .filter_map(|t| {
            let il = t.interleave.as_ref()?;
            Some((lower(&il.parent), format!("t:{}", lower(&t.name))))
        })
        .chain(schema.indexes.values().filter_map(|ix| {
            let parent = ix.interleave_in.as_ref()?;
            Some((lower(parent), format!("i:{}", lower(&ix.name))))
        }))
        .collect();
    for n in nums.values_mut() {
        n.children.retain(|k| children.iter().any(|(_, c)| c == k));
    }
    for (parent, child) in children {
        if let Some(n) = nums.get_mut(&parent)
            && n.children.insert(child)
        {
            n.next += 1;
        }
    }
    schema.pg_oids.columns = nums;
}

/// Where Cloud Spanner's walk of the schema meets each key: (section, table), ties broken by
/// creation order.
fn batch_order(schema: &Schema) -> HashMap<String, (u8, usize)> {
    let tables = tables_in_creation_order(schema);
    let position: HashMap<String, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| (lower(&t.name), i))
        .collect();
    let at = |table: &str| position.get(&lower(table)).copied().unwrap_or(usize::MAX);
    let mut out = HashMap::new();
    for (i, t) in tables.iter().enumerate() {
        let mut keys = Vec::new();
        table_slots(schema, t, false, &mut keys);
        for k in keys {
            out.insert(k, (0, i));
        }
        for fk in &t.foreign_keys {
            let (referenced, referencing) = info_schema::fk_managed_index_names(schema, t, fk);
            if let Some(n) = referenced {
                out.insert(index_key(&n), (2, at(&fk.ref_table)));
            }
            if let Some(n) = referencing {
                out.insert(index_key(&n), (2, i));
            }
        }
    }
    for ix in schema.indexes.values() {
        out.insert(index_key(&ix.name), (2, at(&ix.table)));
    }
    for si in schema.search_indexes.values() {
        out.insert(format!("x:{}", lower(&si.name)), (2, at(&si.table)));
    }
    for s in schema.sequences.values() {
        out.insert(sequence_key(&s.name), (3, 0));
    }
    for v in schema.views.values() {
        out.insert(view_key(&v.name), (4, 0));
    }
    for name in schema.schemas.keys() {
        out.insert(schema_key(name), (5, 0));
    }
    for o in &schema.opaque {
        if o.kind.eq_ignore_ascii_case("CHANGE STREAM") {
            let section = if o.ddl.to_ascii_uppercase().contains(" FOR ALL") {
                1
            } else {
                6
            };
            out.insert(format!("cs:{}", lower(&o.name)), (section, 0));
            out.insert(change_stream_fn_key(&o.name), (section, 0));
        }
    }
    out
}

/// What a statement does to existing oids: `CREATE OR REPLACE` of an existing view takes one in
/// the emulator, which the view doesn't keep, and a new one in Cloud Spanner; a rename moves the
/// table's.
fn before(map: &mut OidMap, stmt: &Statement, emulator: bool) {
    match stmt {
        Statement::CreateView {
            view,
            or_replace: true,
        } if map.oids.contains_key(&view_key(&view.name)) => {
            if emulator {
                map.next += 1;
            } else {
                map.oids.remove(&view_key(&view.name));
            }
        }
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
        .chain(map.pending.iter())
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
            map.oids.insert(new.clone(), v);
        }
        for k in map.pending.iter_mut().filter(|k| **k == old) {
            *k = new.clone();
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

/// The tables in creation order. Queues take no oids (in the emulator; Cloud Spanner's
/// pg_catalog doesn't show them either), so they aren't here.
fn tables_in_creation_order(schema: &Schema) -> Vec<&Table> {
    let mut out: Vec<&Table> = schema
        .creation_order
        .iter()
        .filter(|(k, _)| *k == spanbolt_ddl::ObjectKind::Table)
        .filter_map(|(_, n)| schema.table(n))
        .filter(|t| !t.is_queue())
        .collect();
    for t in schema.tables.values().filter(|t| !t.is_queue()) {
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
