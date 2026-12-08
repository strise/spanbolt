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
    if let Some(entry) = batch_entry(stmt) {
        schema.pg_oids.spanner.batch.push(entry);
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
/// created, in the order [`batch_walk`] meets them.
pub(crate) fn finish_batch(schema: &mut Schema) {
    if schema.dialect != Dialect::PostgreSql {
        return;
    }
    let batch = std::mem::take(&mut schema.pg_oids.spanner.batch);
    if schema.pg_oids.spanner.pending.is_empty() {
        return;
    }
    let walked: HashMap<String, usize> = batch_walk(schema, &batch)
        .into_iter()
        .enumerate()
        .map(|(i, k)| (k, i))
        .collect();
    let fallback = fallback_order(schema);
    let map = &mut schema.pg_oids.spanner;
    // Objects no creating statement accounts for (columns, constraints and indexes `ALTER TABLE`
    // adds to an older table) keep the place the walk of the whole schema gives them: an older
    // table's own objects before the batch's, the rest after.
    let mut pending: Vec<((u8, usize, usize), usize, String)> = std::mem::take(&mut map.pending)
        .into_iter()
        .enumerate()
        .map(|(i, k)| {
            let rank = match (walked.get(&k), fallback.get(&k)) {
                (Some(&w), _) => (1, w, 0),
                (None, Some(&(0, t))) => (0, t, 0),
                (None, Some(&(section, t))) => (2, section as usize, t),
                (None, None) => (3, 0, 0),
            };
            (rank, i, k)
        })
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

/// A statement's entry in [`OidMap::batch`]: `kind\tname[\ttable]` for a statement creating a
/// table (T), change stream (S), index or search index (I), sequence (Q), view (V) or schema (N).
fn batch_entry(stmt: &Statement) -> Option<String> {
    Some(match stmt {
        Statement::CreateTable { table, .. } => format!("T\t{}", table.name),
        Statement::CreateIndex { index, .. } => format!("I\ti:{}\t{}", index.name, index.table),
        Statement::CreateSearchIndex { index } => {
            format!("I\tx:{}\t{}", index.name, index.table)
        }
        Statement::CreateSequence { sequence, .. } => {
            format!("Q\t{}", sequence_key(&sequence.name))
        }
        Statement::CreateView { view, .. } => format!("V\t{}", view_key(&view.name)),
        Statement::CreateSchema { name, .. } => format!("N\t{}", schema_key(name)),
        Statement::Opaque {
            object,
            drop: false,
        } if object.kind.eq_ignore_ascii_case("CHANGE STREAM")
            && object
                .ddl
                .trim_start()
                .to_ascii_uppercase()
                .starts_with("CREATE") =>
        {
            format!("S\t{}", object.name)
        }
        _ => return None,
    })
}

/// An object a batch created that waits for its place in [`batch_walk`].
struct Waiting {
    /// Index, sequence, view, schema: the order a flush numbers kinds in.
    kind: u8,
    /// Its statement in the batch.
    pos: usize,
    key: String,
    /// An index's table, by its place in creation order.
    table: usize,
}

/// Cloud Spanner's order for the objects a batch created, read off its catalog after batches of
/// every shape (`conformance/cases/pg/oid_batch_order.case`). The statements creating a table or
/// a change stream number their objects in statement order: a table its own (as
/// [`table_slots`]), a change stream itself and its `read_json_` function. Indexes, sequences,
/// views and named schemas wait. A change stream numbers everything waiting right after itself;
/// what waits at the end of the batch comes last. An index on a table older than the batch's
/// last change stream (or than the batch) doesn't wait: it numbers itself, then everything
/// waiting, and the next table or change stream first numbers what waits up to the last waiting
/// index. Each flush numbers indexes first, by table and then statement, then sequences, views and
/// schemas, each in statement order. The managed indexes of a table's foreign keys wait as
/// indexes of its statement.
fn batch_walk(schema: &Schema, batch: &[String]) -> Vec<String> {
    let created: HashSet<String> = batch
        .iter()
        .filter_map(|e| e.strip_prefix("T\t"))
        .map(lower)
        .collect();
    let tables = tables_in_creation_order(schema);
    let position: HashMap<String, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| (lower(&t.name), i))
        .collect();
    let at = |table: &str| position.get(&lower(table)).copied().unwrap_or(usize::MAX);
    let mut old: HashSet<String> = position
        .keys()
        .filter(|t| !created.contains(*t))
        .cloned()
        .collect();
    let mut seen_tables: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    let mut waiting: Vec<Waiting> = Vec::new();
    let mut flagged = false;
    fn flush(out: &mut Vec<String>, mut items: Vec<Waiting>) {
        items.sort_by_key(|w| {
            if w.kind == 0 {
                (0, w.table, w.pos)
            } else {
                (w.kind, 0, w.pos)
            }
        });
        out.extend(items.into_iter().map(|w| w.key));
    }
    fn up_to_last_index(out: &mut Vec<String>, waiting: &mut Vec<Waiting>) {
        if let Some(last) = waiting.iter().filter(|w| w.kind == 0).map(|w| w.pos).max() {
            let (now, later) = std::mem::take(waiting)
                .into_iter()
                .partition(|w| w.pos <= last);
            *waiting = later;
            flush(out, now);
        }
    }
    for (pos, entry) in batch.iter().enumerate() {
        let mut parts = entry.split('\t');
        let (Some(kind), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let table = parts.next();
        match kind {
            "T" => {
                let Some(t) = schema.table(name).filter(|t| !t.is_queue()) else {
                    continue;
                };
                if std::mem::take(&mut flagged) {
                    up_to_last_index(&mut out, &mut waiting);
                }
                let managed: Vec<(String, String)> = t
                    .foreign_keys
                    .iter()
                    .flat_map(|fk| {
                        let (referenced, referencing) =
                            info_schema::fk_managed_index_names(schema, t, fk, false);
                        referenced
                            .map(|n| (n, fk.ref_table.clone()))
                            .into_iter()
                            .chain(referencing.map(|n| (n, t.name.clone())))
                    })
                    .collect();
                let mut keys = Vec::new();
                table_slots(schema, t, false, &mut keys);
                keys.retain(|k| !managed.iter().any(|(n, _)| *k == index_key(n)));
                out.extend(keys);
                waiting.extend(managed.into_iter().map(|(n, table)| Waiting {
                    kind: 0,
                    pos,
                    key: index_key(&n),
                    table: at(&table),
                }));
                seen_tables.push(lower(&t.name));
            }
            "S" => {
                if std::mem::take(&mut flagged) {
                    up_to_last_index(&mut out, &mut waiting);
                }
                out.push(format!("cs:{}", lower(name)));
                out.push(change_stream_fn_key(name));
                flush(&mut out, std::mem::take(&mut waiting));
                old.extend(seen_tables.iter().cloned());
            }
            "I" => {
                let table = table.unwrap_or_default();
                let key = match name.split_once(':') {
                    Some((p, n)) => format!("{p}:{}", lower(n)),
                    None => continue,
                };
                if old.contains(&lower(table)) {
                    out.push(key);
                    flush(&mut out, std::mem::take(&mut waiting));
                    flagged = true;
                } else {
                    waiting.push(Waiting {
                        kind: 0,
                        pos,
                        key,
                        table: at(table),
                    });
                }
            }
            "Q" | "V" | "N" => waiting.push(Waiting {
                kind: match kind {
                    "Q" => 1,
                    "V" => 2,
                    _ => 3,
                },
                pos,
                key: name.to_string(),
                table: 0,
            }),
            _ => {}
        }
    }
    flush(&mut out, waiting);
    out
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

/// Where a walk of the whole schema meets each key: (section, table). [`finish_batch`] places the
/// objects [`batch_walk`] doesn't account for with it.
fn fallback_order(schema: &Schema) -> HashMap<String, (u8, usize)> {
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
            let (referenced, referencing) =
                info_schema::fk_managed_index_names(schema, t, fk, false);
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
        .map(|fk| info_schema::fk_managed_index_names(schema, t, fk, emulator))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// One statement of a batch in short form: `T name`, `S name`, `I name table`, `Q name`,
    /// `V name`, `N name`, as DDL, and its object's key.
    fn ddl(short: &str) -> (String, String) {
        let w: Vec<&str> = short.split(' ').collect();
        match w[0] {
            "T" => (
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, v bigint)", w[1]),
                format!("t:{}", w[1]),
            ),
            "S" => (
                format!("CREATE CHANGE STREAM {}", w[1]),
                format!("cs:{}", w[1]),
            ),
            "I" => (
                format!("CREATE INDEX {} ON {} (v)", w[1], w[2]),
                index_key(w[1]),
            ),
            "Q" => (
                format!("CREATE SEQUENCE {} BIT_REVERSED_POSITIVE", w[1]),
                sequence_key(w[1]),
            ),
            "V" => (
                format!("CREATE VIEW {} SQL SECURITY INVOKER AS SELECT 1 AS x", w[1]),
                view_key(w[1]),
            ),
            "N" => (format!("CREATE SCHEMA {}", w[1]), schema_key(w[1])),
            k => panic!("kind {k}"),
        }
    }

    /// The objects of `batch` in the order Cloud Spanner's oids put them, after a batch creating
    /// the tables `before`.
    fn oid_order(before: &[&str], batch: &[&str]) -> String {
        let mut schema = Schema {
            dialect: Dialect::PostgreSql,
            ..Schema::default()
        };
        let mut run = |stmts: Vec<String>| {
            for sql in &stmts {
                let st = crate::pg_ddl::statement(&schema, sql, false)
                    .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                schema.apply(&st).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                assign(&mut schema, &st);
            }
            finish_batch(&mut schema);
        };
        if !before.is_empty() {
            run(before.iter().map(|t| ddl(&format!("T {t}")).0).collect());
        }
        let stmts: Vec<(String, String)> = batch.iter().map(|s| ddl(s)).collect();
        run(stmts.iter().map(|(sql, _)| sql.clone()).collect());
        let oids = &schema.pg_oids.spanner.oids;
        let mut named: Vec<(u32, &str)> = batch
            .iter()
            .zip(&stmts)
            .map(|(short, (_, key))| {
                let oid = *oids.get(key).unwrap_or_else(|| panic!("no oid for {key}"));
                (oid, short.split(' ').nth(1).unwrap())
            })
            .collect();
        named.sort();
        named
            .into_iter()
            .map(|(_, n)| n)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Batches recorded on Cloud Spanner (`conformance/cases/pg/oid_batch_order.case` keeps a few):
    /// statements, then the order their objects' oids come in.
    #[test]
    fn a_batch_numbers_its_objects_in_cloud_spanners_order() {
        let cases: &[(&[&str], &[&str], &str)] = &[
            (&[], &["S x", "T a", "S y", "T b", "S z"], "x a y b z"),
            (&[], &["Q sq", "T t1", "T t2", "T t3"], "t1 t2 t3 sq"),
            (&[], &["T a", "T b", "I ia a", "I ib b"], "a b ia ib"),
            (&[], &["T a", "I ia a", "T b", "I ib b"], "a b ia ib"),
            (&[], &["N sc", "V vw", "T a", "Q sq", "T b"], "a b sq vw sc"),
            (
                &[],
                &[
                    "T a",
                    "S s_first",
                    "I ia a",
                    "Q sq",
                    "V vw",
                    "T t2",
                    "S s_all",
                    "S s_none",
                    "T z",
                    "I iz z",
                ],
                "a s_first ia t2 s_all sq vw s_none z iz",
            ),
            (
                &[],
                &["T t1", "Q q1", "T t2", "T t3", "Q q2", "T t10"],
                "t1 t2 t3 t10 q1 q2",
            ),
            (
                &[],
                &[
                    "V v1", "S s1", "V v2", "T a", "I ia a", "S s2", "Q q1", "S s3",
                ],
                "s1 v1 a s2 ia v2 s3 q1",
            ),
            (
                &[],
                &[
                    "T a",
                    "S s_first",
                    "I ia a",
                    "Q sq",
                    "V vw",
                    "N sc",
                    "T t",
                    "S s_all",
                    "S s_none",
                    "T z",
                    "I iz z",
                ],
                "a s_first ia t s_all sq vw sc s_none z iz",
            ),
            (
                &[],
                &[
                    "S n1", "S all1", "N sc", "T a", "I ia a", "V vw", "Q sq", "S n0", "S fa",
                ],
                "n1 all1 a n0 ia sq vw sc fa",
            ),
            (
                &[],
                &[
                    "T a", "T b2", "T c2", "S zz", "S aa", "S mm", "S zall", "S aall", "S qnone",
                    "S bnone", "Q s1",
                ],
                "a b2 c2 zz aa mm zall aall qnone bnone s1",
            ),
            (
                &[],
                &["T a", "T b", "I ia a", "I ib b", "S s", "T c"],
                "a b s ia ib c",
            ),
            (
                &[],
                &["T a", "T b", "S s", "I ib b", "I ia a", "T c"],
                "a b s ib ia c",
            ),
            (
                &[],
                &["T a", "T b", "S s", "I ib b", "I ia a", "T c", "I ic c"],
                "a b s ib ia c ic",
            ),
            (&[], &["T a", "S s", "I ia a", "T b"], "a s ia b"),
            (
                &[],
                &["T a", "Q q", "S s", "V v", "I ia a", "T b"],
                "a s q ia v b",
            ),
            (
                &[],
                &["T a", "I ia a", "T b", "I ib b", "Q q", "T c"],
                "a b c ia ib q",
            ),
            (
                &[],
                &["T a", "I ia a", "S s", "T b", "I ib b", "S s2", "T c"],
                "a s ia b s2 ib c",
            ),
            (&[], &["T a", "Q q", "S s", "V v", "T b"], "a s q b v"),
            (&[], &["T a", "S s", "V v", "T b", "V w"], "a s b v w"),
            (
                &[],
                &["T a", "S s", "V v", "I ia a", "T b", "V w", "Q q"],
                "a s ia v b q w",
            ),
            (
                &[],
                &["T a", "S s", "T b", "I ia a", "I ib b", "S s2", "T c"],
                "a s b ia ib s2 c",
            ),
            (
                &[],
                &[
                    "T a", "S s", "T b", "I ib b", "I ia a", "Q q", "V v", "T c", "I ic c",
                    "I ia2 a",
                ],
                "a s b ia ib c ia2 ic q v",
            ),
            (&[], &["T a", "T b", "I ib b", "I ia a"], "a b ia ib"),
            (
                &[],
                &["T a", "S s", "Q q", "V v", "T b", "S s2"],
                "a s b s2 q v",
            ),
            (
                &[],
                &[
                    "T t1", "T t2", "T t3", "I i1 t1", "S s1", "N n1", "S s2", "N n2", "S s3",
                    "I i2 t3", "V v1", "I i3 t3", "Q q1", "V v2",
                ],
                "t1 t2 t3 s1 i1 s2 n1 s3 n2 i2 i3 v1 q1 v2",
            ),
            (
                &[],
                &[
                    "T t1", "I i1 t1", "N n1", "T t2", "Q q1", "S s1", "T t3", "I i2 t1", "S s2",
                    "T t4", "S s3", "I i3 t4",
                ],
                "t1 t2 s1 i1 q1 n1 t3 i2 s2 t4 s3 i3",
            ),
            (
                &[],
                &["T a", "S s", "T b", "Q q", "I ia a", "I ib b"],
                "a s b ia q ib",
            ),
            (
                &[],
                &["T a", "S s", "T b", "Q q", "I ia a", "I ib b", "S s2"],
                "a s b ia q ib s2",
            ),
            (
                &[],
                &["T a", "S s", "N sc", "T b", "Q q", "I ia a", "I ib b"],
                "a s b ia q sc ib",
            ),
            (
                &[],
                &["T a", "S s", "T b", "V v", "I ia a", "I ib b", "T c"],
                "a s b ia v ib c",
            ),
            (
                &[],
                &["T a", "S s", "T b", "I ia a", "Q q", "I ib b"],
                "a s b ia ib q",
            ),
            (
                &[],
                &["T a", "S s", "T b", "I ia a", "Q q", "I ib b", "T c"],
                "a s b ia ib q c",
            ),
            (
                &[],
                &[
                    "S s1", "T t1", "N n1", "S s2", "I i1 t1", "S s3", "S s4", "T t2", "Q q1",
                    "T t3", "Q q2", "I i2 t1", "V v1", "I i3 t2",
                ],
                "s1 t1 s2 n1 i1 s3 s4 t2 t3 i2 q1 q2 i3 v1",
            ),
            (
                &["p1", "p2"],
                &[
                    "I i1 p1", "Q q1", "Q q2", "I i2 p1", "I i3 p1", "S s1", "I i4 p1", "S s2",
                    "I i5 p1", "T t1", "T t2", "I i6 p1",
                ],
                "i1 i2 q1 q2 i3 s1 i4 s2 i5 t1 t2 i6",
            ),
            (
                &["p1", "p2"],
                &[
                    "I i1 p2", "N n1", "S s1", "I i2 p1", "Q q1", "I i3 p1", "N n2", "Q q2",
                    "T t1", "I i4 p1", "I i5 p2",
                ],
                "i1 s1 n1 i2 i3 q1 t1 i4 q2 n2 i5",
            ),
            (
                &["p1", "p2"],
                &[
                    "T t1", "Q q1", "I i1 p2", "I i2 p1", "S s1", "I i3 p1", "I i4 p2", "N n1",
                    "T t2", "I i5 t2",
                ],
                "t1 i1 q1 i2 s1 i3 i4 t2 i5 n1",
            ),
        ];
        let mut bad = Vec::new();
        for (before, batch, want) in cases {
            let got = oid_order(before, batch);
            if got != *want {
                bad.push(format!("{batch:?}\n  got  {got}\n  want {want}"));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}
