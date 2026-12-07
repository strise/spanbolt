//! A commit may not both write and delete one row of a table that an `ON DELETE CASCADE` foreign
//! key references (`conformance/cases/mutations/fk_cascade_write_delete*.case`). The emulator's
//! `ForeignKeyRestrictions` checks this over one Commit's mutations, in order: a delete of a key
//! the commit inserted or updated before, or a write of a key it deleted before, fails. Writes
//! count only when they name a column a cascading foreign key references; a Replace deletes the
//! row first, so it always fails. Cloud Spanner fails the same commits, naming the column.

use std::collections::{BTreeMap, HashMap};

use spanbolt_ddl::{ColumnType, OnDelete};

use crate::catalog::{TableId, TableMeta};
use crate::error::{Code, Error, Result};
use crate::key::{Key, KeySet, Span, encode_key};
use crate::state::{DbState, Mutation, WriteKind, key_debug};
use crate::value::Value;

/// The keys one commit wrote and the spans it deleted, per table a cascading foreign key references.
#[derive(Default)]
pub struct CascadeWrites {
    tables: HashMap<TableId, Touched>,
}

#[derive(Default)]
struct Touched {
    /// Written keys, each with the referenced column its first write named.
    written: BTreeMap<Key, usize>,
    deleted: Vec<Span>,
}

fn contains(span: &Span, key: &[u8]) -> bool {
    match span {
        Span::Point(k) => &**k == key,
        Span::Range { lo, hi } => &**lo <= key && hi.as_ref().is_none_or(|h| key < &**h),
    }
}

impl CascadeWrites {
    /// Checks `m`, the next mutation of the commit, and records what it writes or deletes.
    pub fn check(&mut self, state: &DbState, m: &Mutation) -> Result<()> {
        let cat = &state.catalog;
        let (Mutation::Write { table, .. } | Mutation::Delete { table, .. }) = m else {
            return Ok(());
        };
        let tm = cat.table(*table);
        let referenced: Vec<usize> = tm
            .fks_in
            .iter()
            .map(|&f| &cat.foreign_keys[f])
            .filter(|f| f.on_delete == OnDelete::Cascade)
            .flat_map(|f| f.ref_columns.iter().copied())
            .collect();
        if referenced.is_empty() {
            return Ok(());
        }
        let touched = self.tables.entry(*table).or_default();
        match m {
            Mutation::Delete { keys, .. } => {
                let spans = state.spans(crate::state::Target::Table(*table), keys)?;
                for (i, span) in spans.iter().enumerate() {
                    if let Some((_, &c)) = touched.written.iter().find(|(k, _)| contains(span, k)) {
                        return Err(restricted(state, tm, c, || range_debug(tm, keys, i)));
                    }
                }
                touched.deleted.extend(spans);
            }
            Mutation::Write {
                kind,
                columns,
                rows,
                ..
            } => {
                // Cloud Spanner names the first referenced column the write names.
                let named = referenced.iter().copied().find(|c| columns.contains(c));
                let key_pos: Option<Vec<usize>> = tm
                    .pk
                    .iter()
                    .map(|k| columns.iter().position(|c| c == k))
                    .collect();
                let Some(key_pos) = key_pos else {
                    return Ok(());
                };
                for row in rows {
                    let vals: Vec<Value> = key_pos.iter().map(|&p| row[p].clone()).collect();
                    let key: Key = encode_key(&vals, &tm.pk_order)?.into();
                    // A Replace deletes the row, then inserts it.
                    if *kind == WriteKind::Replace {
                        if let Some(&c) = touched.written.get(&key) {
                            return Err(restricted(state, tm, c, || point_range_debug(tm, &vals)));
                        }
                        touched.deleted.push(Span::Point(key.clone()));
                    }
                    let Some(column) = named else {
                        continue;
                    };
                    if touched.deleted.iter().any(|s| contains(s, &key)) {
                        // Updating a deleted row fails on its own first ("Row ... was deleted
                        // and then updated in the same transaction.").
                        if *kind == WriteKind::Update {
                            return Ok(());
                        }
                        return Err(restricted(state, tm, column, || {
                            key_debug(&vals, &key_types(tm))
                        }));
                    }
                    touched.written.entry(key).or_insert(column);
                }
            }
            Mutation::Ack { .. } => {}
        }
        Ok(())
    }
}

fn key_types(tm: &TableMeta) -> Vec<&ColumnType> {
    tm.pk.iter().map(|&c| &tm.columns[c].ty).collect()
}

/// Cloud Spanner names the referenced column, the emulator the key (or deleted range).
fn restricted(
    state: &DbState,
    tm: &TableMeta,
    column: usize,
    key: impl FnOnce() -> String,
) -> Error {
    if state.prod_messages {
        return Error::constraint(
            Code::FailedPrecondition,
            format!(
                "Cannot write a value for the referenced column `{}.{}` and delete it in the same \
                 transaction.",
                tm.name, tm.columns[column].name
            ),
        );
    }
    let key = key();
    Error::constraint(
        Code::FailedPrecondition,
        format!(
            "Cannot write and delete the row with key {key} in the foreign key referenced table {} \
             within the same transaction.",
            tm.name
        ),
    )
}

/// The emulator's `KeyRange` debug string for a deleted key: `[{Int64(4)} ... {Int64(4)}+)`.
fn point_range_debug(tm: &TableMeta, key: &[Value]) -> String {
    let k = key_debug(key, &key_types(tm)[..key.len()]);
    format!("[{k} ... {k}+)")
}

/// The debug string of the `i`th span of `keys` (points first, then ranges, as `spans` orders
/// them), closed-open as the emulator turns it: an open start or a closed end is a prefix limit.
fn range_debug(tm: &TableMeta, keys: &KeySet, i: usize) -> String {
    if keys.all {
        return "[{} ... {∞})".to_string();
    }
    if let Some(k) = keys.keys.get(i) {
        return point_range_debug(tm, k);
    }
    let Some(r) = keys.ranges.get(i - keys.keys.len()) else {
        return String::new();
    };
    let types = key_types(tm);
    let start = key_debug(&r.start, &types[..r.start.len().min(types.len())]);
    let end = key_debug(&r.end, &types[..r.end.len().min(types.len())]);
    format!(
        "[{start}{} ... {end}{})",
        if r.start_closed { "" } else { "+" },
        if r.end_closed { "+" } else { "" }
    )
}
