//! Immutable database states and the writer that derives new states from them.

use std::sync::Arc;

use imbl::{OrdMap, Vector};
use spanbolt_ddl::{ColumnType, DataCheck, OnDelete, Schema};

use crate::catalog::{Catalog, ColumnMeta, FkId, IndexId, IndexMeta, Lookup, TableId, TableMeta};
use crate::error::{Code, Error, Result};
use crate::key::{
    Key, KeySet, PointMode, Span, encode_key, encode_keyset, encode_part, prefix_end,
};
use crate::value::{COMMIT_TIMESTAMP_SENTINEL, Timestamp, Value};

/// A row: one value per table column, in schema order. For index entries: one value per
/// `IndexMeta::entry_columns`.
pub type Row = Arc<[Value]>;
pub type RowMap = OrdMap<Key, Row>;

/// What a key in a read or write set refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    Table(TableId),
    Index(IndexId),
}

/// One immutable database snapshot. Cloning is O(1); commits derive new states by structural sharing.
#[derive(Clone)]
pub struct DbState {
    pub schema: Arc<Schema>,
    pub catalog: Arc<Catalog>,
    pub tables: Vector<RowMap>,
    pub indexes: Vector<RowMap>,
    /// Follow production Spanner where it differs from the emulator (default mode): constraint
    /// violations use its message texts, and a stale read before the database was created gets
    /// an empty result. Derived states (commits, schema changes) inherit it.
    pub prod_messages: bool,
}

impl std::fmt::Debug for DbState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbState")
            .field("tables", &self.catalog.tables.len())
            .field("indexes", &self.catalog.indexes.len())
            .finish()
    }
}

impl Default for DbState {
    fn default() -> Self {
        DbState {
            schema: Arc::new(Schema::default()),
            catalog: Arc::new(Catalog::default()),
            tables: Vector::new(),
            indexes: Vector::new(),
            prod_messages: false,
        }
    }
}

pub fn key_debug(values: &[Value], types: &[&ColumnType]) -> String {
    let mut s = String::from("{");
    for (i, (v, t)) in values.iter().zip(types).enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        v.debug_typed(t, &mut s);
    }
    s.push('}');
    s
}

/// Iterator over the rows of a map that fall in a list of spans.
pub struct SpanIter<'a> {
    map: &'a RowMap,
    spans: std::slice::Iter<'a, Span>,
    cur: Option<imbl::ordmap::RangedIter<'a, Key, Row, imbl::shared_ptr::DefaultSharedPtr>>,
}

impl<'a> Iterator for SpanIter<'a> {
    type Item = (&'a Key, &'a Row);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(it) = &mut self.cur {
                if let Some(x) = it.next() {
                    return Some(x);
                }
                self.cur = None;
            }
            match self.spans.next()? {
                Span::Point(k) => {
                    if let Some(row) = self.map.get(&**k) {
                        return Some((k, row));
                    }
                }
                s @ Span::Range { .. } => self.cur = Some(self.map.range::<_, [u8]>(s.bounds())),
            }
        }
    }
}

pub fn scan<'a>(map: &'a RowMap, spans: &'a [Span]) -> SpanIter<'a> {
    SpanIter {
        map,
        spans: spans.iter(),
        cur: None,
    }
}

impl DbState {
    pub fn new(schema: Schema) -> Result<DbState> {
        let catalog = Catalog::build(&schema)?;
        Ok(DbState {
            tables: (0..catalog.tables.len()).map(|_| RowMap::new()).collect(),
            indexes: (0..catalog.indexes.len()).map(|_| RowMap::new()).collect(),
            schema: Arc::new(schema),
            catalog: Arc::new(catalog),
            prod_messages: false,
        })
    }

    /// The same schema with every table and index empty: the database as it was created.
    pub fn without_rows(&self) -> DbState {
        DbState {
            tables: (0..self.tables.len()).map(|_| RowMap::new()).collect(),
            indexes: (0..self.indexes.len()).map(|_| RowMap::new()).collect(),
            schema: self.schema.clone(),
            catalog: self.catalog.clone(),
            prod_messages: self.prod_messages,
        }
    }

    pub fn rows(&self, t: TableId) -> &RowMap {
        &self.tables[t]
    }

    pub fn index_entries(&self, i: IndexId) -> &RowMap {
        &self.indexes[i]
    }

    pub fn map(&self, target: Target) -> &RowMap {
        match target {
            Target::Table(t) => &self.tables[t],
            Target::Index(i) => &self.indexes[i],
        }
    }

    /// Encodes a `KeySet` for a table (exact point keys) or an index (point keys are prefixes).
    pub fn spans(&self, target: Target, ks: &KeySet) -> Result<Vec<Span>> {
        match target {
            Target::Table(t) => {
                let tm = self.catalog.table(t);
                encode_keyset(ks, &tm.pk_order, PointMode::Exact, &tm.name)
            }
            Target::Index(i) => {
                let im = self.catalog.index(i);
                encode_keyset(ks, &im.key_order, PointMode::Prefix, &im.name)
            }
        }
    }

    pub fn row_count(&self) -> usize {
        self.tables.iter().map(|m| m.len()).sum()
    }

    /// Runs a row-dependent DDL check (`Schema::data_checks`) against this state's rows. Run it
    /// on the state migrated to the schema that includes the statement, with `now` the schema
    /// change's `CURRENT_TIMESTAMP()`.
    pub fn run_data_check(&self, check: &DataCheck, now: Timestamp) -> Result<()> {
        let rows = |table: &str| self.catalog.table_id(table).map(|t| (t, &self.tables[t]));
        match check {
            DataCheck::TableEmpty { table, message } => match rows(table) {
                Some((_, m)) if !m.is_empty() => Err(Error::failed_precondition(message.clone())),
                _ => Ok(()),
            },
            DataCheck::NoNulls { table, column } => {
                let Some((t, m)) = rows(table) else {
                    return Ok(());
                };
                let tm = self.catalog.table(t);
                let Some(c) = tm.column(column) else {
                    return Ok(());
                };
                match m.values().find(|r| r[c].is_null()) {
                    Some(r) if self.prod_messages => Err(Error::failed_precondition(format!(
                        "Adding a NOT NULL constraint on a column {}.{} is not allowed because it has a NULL value at key: {}",
                        tm.name,
                        tm.columns[c].name,
                        pk_prod(tm, r)
                    ))),
                    Some(r) => Err(Error::failed_precondition(format!(
                        "Cannot specify a null value for column: {} in table: {} referenced by key: {}",
                        tm.columns[c].name,
                        tm.name,
                        pk_debug(tm, r)
                    ))),
                    None => Ok(()),
                }
            }
            DataCheck::MaxLength {
                table,
                column,
                limit,
            } => {
                let Some((t, m)) = rows(table) else {
                    return Ok(());
                };
                let tm = self.catalog.table(t);
                let Some(c) = tm.column(column) else {
                    return Ok(());
                };
                for r in m.values() {
                    if let Some(len) = longest(&r[c])
                        && len > *limit
                    {
                        let (column, key) = if self.prod_messages {
                            (
                                format!("{}.{}", tm.name, tm.columns[c].name),
                                pk_prod(tm, r),
                            )
                        } else {
                            (tm.columns[c].name.clone(), pk_debug(tm, r))
                        };
                        return Err(Error::failed_precondition(format!(
                            "Reducing the length of column {column} to {limit} is not allowed because it has a value of length {len} at key: {key}"
                        )));
                    }
                }
                Ok(())
            }
            // Enforced by the index backfill in `with_schema_at`.
            DataCheck::UniqueIndex { .. } => Ok(()),
            DataCheck::ForeignKey { table, name } => {
                let Some(fk) = self
                    .catalog
                    .foreign_keys
                    .iter()
                    .position(|f| f.name.eq_ignore_ascii_case(name))
                else {
                    return Ok(());
                };
                let child = self.catalog.foreign_keys[fk].table;
                if rows(table).is_none() {
                    return Ok(());
                }
                for row in self.tables[child].values() {
                    self.check_fk_child(fk, row)?;
                }
                Ok(())
            }
            DataCheck::Check { table, name } => {
                let Some((t, m)) = rows(table) else {
                    return Ok(());
                };
                if m.is_empty() {
                    return Ok(());
                }
                let tm = self.catalog.table(t);
                let Some(ev) = crate::expr::expr_evaluator() else {
                    return Err(crate::expr::no_evaluator(crate::expr::CHECKS));
                };
                let Some(ck) = tm.checks.iter().find(|c| c.name.eq_ignore_ascii_case(name)) else {
                    return Ok(());
                };
                let seq = crate::sequence::SeqCx::new(&self.schema, None);
                for r in m.values() {
                    if ev.eval(&ck.expr, tm, r, &ColumnType::Bool, now, &seq)? == Value::Bool(false)
                    {
                        if self.prod_messages {
                            return Err(Error::failed_precondition(format!(
                                "Check constraint data validation error: Check constraint `{}` on table `{}` is violated for key: {}.",
                                ck.name,
                                tm.name,
                                prod_check_key(&pk_values(tm, r), ",")
                            )));
                        }
                        // The emulator: OUT_OF_RANGE, as for the same violation in a mutation.
                        return Err(Error::new(
                            Code::OutOfRange,
                            format!(
                                "Check constraint `{}`.`{}` is violated for key {}",
                                tm.name,
                                ck.name,
                                pk_debug(tm, r)
                            ),
                        ));
                    }
                }
                Ok(())
            }
            DataCheck::ParentRows { table } => {
                let Some((t, m)) = rows(table) else {
                    return Ok(());
                };
                let tm = self.catalog.table(t);
                let Some(parent) = tm.parent else {
                    return Ok(());
                };
                let pm = self.catalog.table(parent);
                let n = pm.pk.len();
                let mut buf = Vec::with_capacity(32);
                for r in m.values() {
                    buf.clear();
                    for (&c, &order) in tm.pk[..n].iter().zip(&tm.pk_order[..n]) {
                        encode_part(&mut buf, &r[c], order)?;
                    }
                    if self.tables[parent].get(&buf[..]).is_some() {
                        continue;
                    }
                    let key = if self.prod_messages {
                        prod_check_key(&pk_values(tm, r), ",")
                    } else {
                        // The emulator prints the missing parent key.
                        let vals: Vec<Value> = tm.pk[..n].iter().map(|&c| r[c].clone()).collect();
                        let types: Vec<&ColumnType> =
                            tm.pk[..n].iter().map(|&c| &tm.columns[c].ty).collect();
                        key_debug(&vals, &types)
                    };
                    return Err(Error::failed_precondition(format!(
                        "Parent-child row existence constraint validation failed for table {} at row key: {key}. To migrate this table from INTERLEAVE IN to INTERLEAVE IN PARENT, all its rows must have existing parent rows in the {} table.",
                        tm.name, pm.name
                    )));
                }
                Ok(())
            }
        }
    }

    /// Whether `lookup` finds a row for `values` (in lookup-key order).
    fn lookup_hit(&self, lookup: &Lookup, values: &[Value]) -> Result<bool> {
        let enc = encode_key(values, &lookup.order)?;
        let map = self.map(lookup.target);
        if lookup.point {
            return Ok(map.get(&enc[..]).is_some());
        }
        let end = prefix_end(&enc);
        Ok(map
            .range::<_, [u8]>((
                std::ops::Bound::Included(&enc[..]),
                std::ops::Bound::Excluded(&end[..]),
            ))
            .next()
            .is_some())
    }

    /// A referencing row must find its referenced row (unless a foreign key column is NULL).
    fn check_fk_child(&self, fk: FkId, row: &[Value]) -> Result<()> {
        let f = &self.catalog.foreign_keys[fk];
        let vals: Vec<Value> = f
            .parent_lookup
            .from_other
            .iter()
            .map(|&c| row[c].clone())
            .collect();
        if vals.iter().any(Value::is_null) || self.lookup_hit(&f.parent_lookup, &vals)? {
            return Ok(());
        }
        let ct = self.catalog.table(f.table);
        let rt = self.catalog.table(f.ref_table);
        if self.prod_messages {
            // Spanner names the key without its schema and lists the referenced columns.
            let name = f.name.rsplit_once('.').map_or(f.name.as_str(), |(_, n)| n);
            let cols: Vec<&str> = f
                .ref_columns
                .iter()
                .map(|&c| rt.columns[c].name.as_str())
                .collect();
            return Err(Error::constraint(
                Code::FailedPrecondition,
                format!(
                    "Foreign key constraint `{name}` is violated on table `{}`. Cannot find referenced values in {}({}).",
                    ct.name,
                    rt.name,
                    cols.join(",")
                ),
            ));
        }
        let shown: Vec<Value> = f.columns.iter().map(|&c| row[c].clone()).collect();
        let types: Vec<&ColumnType> = f.columns.iter().map(|&c| &ct.columns[c].ty).collect();
        Err(Error::constraint(
            Code::FailedPrecondition,
            format!(
                "Foreign key `{}` constraint violation on table `{}`. Cannot find referenced key `{}` in table `{}`.",
                f.name,
                ct.name,
                key_debug(&shown, &types),
                rt.name
            ),
        ))
    }

    /// A referenced row that is gone must not be referenced any more.
    fn check_fk_parent(&self, fk: FkId, old: &[Value]) -> Result<()> {
        let f = &self.catalog.foreign_keys[fk];
        let parent_vals: Vec<Value> = f
            .parent_lookup
            .cols
            .iter()
            .map(|&c| old[c].clone())
            .collect();
        if parent_vals.iter().any(Value::is_null)
            || self.lookup_hit(&f.parent_lookup, &parent_vals)?
        {
            return Ok(());
        }
        let child_vals: Vec<Value> = f
            .child_lookup
            .from_other
            .iter()
            .map(|&c| old[c].clone())
            .collect();
        if !self.lookup_hit(&f.child_lookup, &child_vals)? {
            return Ok(());
        }
        let ct = self.catalog.table(f.table);
        let rt = self.catalog.table(f.ref_table);
        let shown: Vec<Value> = f.ref_columns.iter().map(|&c| old[c].clone()).collect();
        let types: Vec<&ColumnType> = f.ref_columns.iter().map(|&c| &rt.columns[c].ty).collect();
        if self.prod_messages {
            return Err(Error::constraint(
                Code::FailedPrecondition,
                format!(
                    "Foreign key constraint violation when deleting or updating referenced row(s): referencing row(s) found in table `{}`.",
                    ct.name
                ),
            ));
        }
        Err(Error::constraint(
            Code::FailedPrecondition,
            format!(
                "Foreign key `{}` constraint violation when deleting or updating referenced key `{}` in table `{}`. A row with that key exists in the referencing table `{}`.",
                f.name,
                key_debug(&shown, &types),
                rt.name,
                ct.name
            ),
        ))
    }

    /// Recomputes every index from the table rows.
    pub fn rebuild_indexes(&mut self) -> Result<()> {
        let mut indexes = Vector::new();
        for ix in 0..self.catalog.indexes.len() {
            indexes.push_back(backfill(self, ix)?);
        }
        self.indexes = indexes;
        Ok(())
    }

    /// Moves the data to a new schema: columns are matched by name, indexes are reused when their
    /// definition is unchanged and backfilled otherwise. `now` is `CURRENT_TIMESTAMP()` for the
    /// DEFAULT values it backfills: the commit clock's, never the wall clock's (#330).
    pub fn with_schema_at(&self, schema: Schema, now: Timestamp) -> Result<DbState> {
        self.with_schema_drawing(schema, now, None)
    }

    /// `with_schema_at`, drawing the sequence values of backfilled DEFAULTs and identity columns
    /// from `draws`.
    pub fn with_schema_drawing(
        &self,
        schema: Schema,
        now: Timestamp,
        draws: Option<&crate::sequence::Draws>,
    ) -> Result<DbState> {
        let catalog = Catalog::build(&schema)?;
        let backfill_ts = Timestamp::from_micros(now.as_micros());
        let mut tables = Vector::new();
        for tm in &catalog.tables {
            let Some(old_id) = self.catalog.table_id(&tm.name) else {
                tables.push_back(RowMap::new());
                continue;
            };
            let old = self.catalog.table(old_id);
            // A generated column whose expression changed (an expression index dropped and
            // created again under its name in one batch) is computed afresh, like a new column.
            let mapping: Vec<Option<usize>> = tm
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    old.column(&c.name).filter(|&o| {
                        tm.pk.contains(&i) || c.expr.is_none() || old.columns[o].expr == c.expr
                    })
                })
                .collect();
            let same_layout = mapping.len() == old.columns.len()
                && mapping.iter().enumerate().all(|(i, m)| *m == Some(i));
            // Columns whose values change representation: STRING <-> BYTES (or arrays of them).
            let converted: Vec<usize> = (0..tm.columns.len())
                .filter(|&c| {
                    mapping[c].is_some_and(|o| {
                        string_bytes(&old.columns[o].ty) != string_bytes(&tm.columns[c].ty)
                    })
                })
                .collect();
            if same_layout
                && converted.is_empty()
                && old.pk_order == tm.pk_order
                && old.pk.len() == tm.pk.len()
            {
                tables.push_back(self.tables[old_id].clone());
                continue;
            }
            if tm.pk.iter().any(|&c| mapping[c].is_none()) {
                return Err(Error::failed_precondition(format!(
                    "Cannot change the primary key of table {}",
                    tm.name
                )));
            }
            let added = |c: usize| mapping[c].is_none();
            let fill = tm.columns.iter().enumerate().any(|(c, cm)| {
                added(c) && (cm.default.is_some() || cm.expr.is_some() || cm.identity)
            });
            let mut map = RowMap::new();
            for (_, row) in self.tables[old_id].iter() {
                let mut new_row: Vec<Value> = mapping
                    .iter()
                    .map(|m| m.map_or(Value::Null, |i| row[i].clone()))
                    .collect();
                for &c in &converted {
                    new_row[c] = convert_string_bytes(&new_row[c]).ok_or_else(|| {
                        let (column, key) = if self.prod_messages {
                            (format!("{}.{}", tm.name, tm.columns[c].name), pk_prod(tm, &new_row))
                        } else {
                            (tm.columns[c].name.clone(), pk_debug(tm, &new_row))
                        };
                        Error::failed_precondition(format!(
                            "Alteration of column {column} is not allowed because it has an invalid UTF-8 character at key: {key}"
                        ))
                    })?;
                }
                if fill {
                    let seq = crate::sequence::SeqCx::new(&schema, draws);
                    crate::expr::compute_row(tm, &mut new_row, now, &added, &added, &seq)?;
                    // Spanner backfills a new `DEFAULT (PENDING_COMMIT_TIMESTAMP())` column with
                    // the schema change's time (the emulator writes 9999-12-31, a bug).
                    for (c, cm) in tm.columns.iter().enumerate() {
                        if cm.default_commit_ts && added(c) {
                            new_row[c] = Value::Timestamp(backfill_ts);
                        }
                    }
                }
                let new_row: Row = Arc::from(new_row);
                let key = encode_key(
                    &tm.pk
                        .iter()
                        .map(|&c| new_row[c].clone())
                        .collect::<Vec<_>>(),
                    &tm.pk_order,
                )?;
                map.insert(Arc::from(key), new_row);
            }
            tables.push_back(map);
        }
        let mut state = DbState {
            schema: Arc::new(schema),
            catalog: Arc::new(catalog),
            tables,
            indexes: Vector::new(),
            prod_messages: self.prod_messages,
        };
        for (ix_id, im) in state.catalog.indexes.iter().enumerate() {
            let reusable = self.catalog.index_id_any(&im.name).filter(|&old_ix| {
                let o = self.catalog.index(old_ix);
                let ot = self.catalog.table(o.table);
                let nt = state.catalog.table(im.table);
                ot.name.eq_ignore_ascii_case(&nt.name)
                    && o.unique == im.unique
                    && o.null_filtered == im.null_filtered
                    && names(ot, &o.null_filter) == names(nt, &im.null_filter)
                    && o.key_order == im.key_order
                    && names(ot, &o.entry_columns) == names(nt, &im.entry_columns)
                    && names(ot, &o.key) == names(nt, &im.key)
                    && self.tables[o.table].ptr_eq(&state.tables[im.table])
            });
            let entries = match reusable {
                Some(old_ix) => self.indexes[old_ix].clone(),
                None => backfill(&state, ix_id)?,
            };
            state.indexes.push_back(entries);
        }
        Ok(state)
    }
}

/// The primary key of `row` as the emulator prints it in errors.
fn pk_debug(tm: &TableMeta, row: &[Value]) -> String {
    let vals: Vec<Value> = tm.pk.iter().map(|&c| row[c].clone()).collect();
    let types: Vec<&ColumnType> = tm.pk.iter().map(|&c| &tm.columns[c].ty).collect();
    key_debug(&vals, &types)
}

/// The primary key of `row` as Cloud Spanner prints it in errors.
fn pk_prod(tm: &TableMeta, row: &[Value]) -> String {
    prod_key(&tm.pk.iter().map(|&c| row[c].clone()).collect::<Vec<_>>())
}

/// Length of a STRING (characters) or BYTES value, or of the longest array element.
/// Whether `ty` holds STRING (`Some(true)`) or BYTES (`Some(false)`) values, also as array
/// elements; `None` for other types.
fn string_bytes(ty: &ColumnType) -> Option<bool> {
    match ty {
        ColumnType::String(_) => Some(true),
        ColumnType::Bytes(_) => Some(false),
        ColumnType::Array(e) => string_bytes(e),
        _ => None,
    }
}

/// A STRING value as BYTES (its UTF-8) or a BYTES value as STRING; `None` when the bytes are not
/// valid UTF-8.
fn convert_string_bytes(v: &Value) -> Option<Value> {
    Some(match v {
        Value::String(s) => Value::Bytes(Arc::from(s.as_bytes())),
        Value::Bytes(b) => Value::String(Arc::from(std::str::from_utf8(b).ok()?)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(convert_string_bytes)
                .collect::<Option<Vec<_>>>()?
                .into(),
        ),
        other => other.clone(),
    })
}

fn longest(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => Some(s.chars().count() as u64),
        Value::Bytes(b) => Some(b.len() as u64),
        Value::Array(items) => items.iter().filter_map(longest).max(),
        _ => None,
    }
}

fn names(tm: &TableMeta, cols: &[usize]) -> Vec<String> {
    cols.iter()
        .map(|&c| tm.columns[c].name.to_ascii_lowercase())
        .collect()
}

fn backfill(state: &DbState, ix: IndexId) -> Result<RowMap> {
    let im = state.catalog.index(ix);
    let tm = state.catalog.table(im.table);
    let mut entries = RowMap::new();
    let mut buf = Vec::new();
    for (key, row) in state.tables[im.table].iter() {
        if let Some(prefix_len) = index_key(im, row, key, &mut buf)? {
            if im.unique {
                let prefix = &buf[..prefix_len];
                if let Some((_, other)) = entries
                    .range::<_, [u8]>((
                        std::ops::Bound::Included(prefix),
                        std::ops::Bound::Excluded(&prefix_end(prefix)[..]),
                    ))
                    .next()
                {
                    if state.prod_messages {
                        let other: Vec<Value> = other[..im.key.len()]
                            .iter()
                            .cloned()
                            .chain(entry_pk(im, tm, other))
                            .collect();
                        let this: Vec<Value> = im
                            .key
                            .iter()
                            .chain(&tm.pk)
                            .map(|&c| row[c].clone())
                            .collect();
                        return Err(Error::failed_precondition(format!(
                            "Found uniqueness violation: {} {}.",
                            prod_key(&other),
                            prod_key(&this)
                        )));
                    }
                    let vals: Vec<Value> = im.key.iter().map(|&c| row[c].clone()).collect();
                    let types: Vec<&ColumnType> =
                        im.key.iter().map(|&c| &tm.columns[c].ty).collect();
                    return Err(Error::failed_precondition(format!(
                        "Found uniqueness violation on index {}, duplicate key: {}",
                        im.name,
                        key_debug(&vals, &types)
                    )));
                }
            }
            entries.insert(Arc::from(&buf[..]), index_row(im, row));
        }
    }
    Ok(entries)
}

/// Production's limit on the size of a table or index key.
const MAX_KEY_BYTES: usize = 8 << 10;

/// Production's limit on the mutations of one commit or DML statement.
const MAX_MUTATIONS: usize = 80_000;

/// The size a key column value counts towards `MAX_KEY_BYTES` (the emulator's
/// `Key::LogicalSizeInBytes`): string and bytes lengths, fixed sizes for the rest, 2 for NULL.
fn logical_key_bytes(v: &Value) -> usize {
    match v {
        Value::Null => 2,
        Value::Bool(_) => 1,
        Value::Date(_) => 4,
        Value::Int64(_) | Value::Float64(_) => 8,
        Value::Timestamp(_) => 12,
        Value::String(s) => s.len(),
        Value::Bytes(b) => b.len(),
        Value::Numeric(_) => 25,
        _ => 0,
    }
}

/// The size of a key made of `columns` of `row`. Production counts one byte more per nullable
/// column (inferred from a recording: an index key of a nullable STRING and a NOT NULL one counted
/// a byte more than their lengths).
fn key_bytes(
    tm: &TableMeta,
    columns: impl Iterator<Item = usize>,
    row: &[Value],
    prod: bool,
) -> usize {
    columns
        .map(|c| logical_key_bytes(&row[c]) + usize::from(prod && !tm.columns[c].not_null))
        .sum()
}

fn key_too_large(table: &str, index: Option<&str>, size: usize, prod: bool) -> Error {
    let what = match (index, prod) {
        (None, true) => format!("Number of bytes in key of table {table}"),
        (Some(i), true) => format!("Number of bytes in key of table {table}, index {i}"),
        (None, false) => format!("Number of bytes for key of table {table}"),
        (Some(i), false) => format!("Number of bytes for key of index {i}"),
    };
    Error::invalid_argument(format!(
        "{what} is {size} which exceeds the maximum of {MAX_KEY_BYTES}."
    ))
}

/// An index entry's key is the index columns followed by the base table's other key columns.
fn check_index_key_size(im: &IndexMeta, tm: &TableMeta, row: &[Value], prod: bool) -> Result<()> {
    let columns = im
        .key
        .iter()
        .chain(tm.pk.iter().filter(|c| !im.key.contains(c)))
        .copied();
    let size = key_bytes(tm, columns, row, prod);
    if size > MAX_KEY_BYTES {
        return Err(key_too_large(&tm.name, Some(&im.name), size, prod));
    }
    Ok(())
}

/// Writes the entry key of `row` into `buf`; returns the length of the index-column prefix, or
/// `None` when the index leaves the row out (a NULL in a `null_filter` column).
fn index_key(
    im: &IndexMeta,
    row: &[Value],
    table_key: &[u8],
    buf: &mut Vec<u8>,
) -> Result<Option<usize>> {
    buf.clear();
    if im.null_filter.iter().any(|&c| row[c].is_null()) {
        return Ok(None);
    }
    for (&c, &order) in im.key.iter().zip(&im.key_order) {
        encode_part(buf, &row[c], order)?;
    }
    let n = buf.len();
    buf.extend_from_slice(table_key);
    Ok(Some(n))
}

/// The encoded index key of a full table row, without the primary key that ends every index
/// entry: the prefix all entries for these key values share. `None` when the index leaves the
/// row out (a NULL in a null-filtered column).
pub fn index_prefix(im: &IndexMeta, row: &[Value]) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    Ok(index_key(im, row, &[], &mut buf)?.map(|_| buf))
}

/// The base table's primary key values of an index entry row.
pub fn entry_pk(im: &IndexMeta, tm: &TableMeta, entry: &[Value]) -> Vec<Value> {
    tm.pk
        .iter()
        .map(|c| {
            im.entry_columns
                .iter()
                .position(|e| e == c)
                .map_or(Value::Null, |i| entry[i].clone())
        })
        .collect()
}

/// A key as production Spanner prints it in constraint errors: `[10,1]`.
pub fn prod_key(values: &[Value]) -> String {
    format!("[{}]", prod_key_parts(values).join(","))
}

/// A key as production Spanner prints it in CHECK violations: `(10, x)` for a write, `(10,x)` when
/// `ADD CONSTRAINT` validates existing rows.
fn prod_check_key(values: &[Value], sep: &str) -> String {
    format!("({})", prod_key_parts(values).join(sep))
}

/// Key parts as production Spanner prints them: STRING and BYTES C-escaped (`it\'s`, `\001`),
/// NULL as `<null>`.
fn prod_key_parts(values: &[Value]) -> Vec<String> {
    values
        .iter()
        .map(|v| match v {
            Value::Null => "<null>".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Int64(i) => i.to_string(),
            Value::String(s) => {
                let mut out = String::with_capacity(s.len());
                crate::wire::c_escape(&mut out, s);
                out
            }
            Value::Bytes(b) => crate::wire::c_escape_bytes(b),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The key in a CHECK violation from a write: the emulator's `{Int64(1)}` or production's `(1)`.
fn check_key_debug(prod: bool, tm: &TableMeta, row: &[Value]) -> String {
    if prod {
        prod_check_key(&pk_values(tm, row), ", ")
    } else {
        pk_debug(tm, row)
    }
}

fn pk_values(tm: &TableMeta, row: &[Value]) -> Vec<Value> {
    tm.pk.iter().map(|&c| row[c].clone()).collect()
}

fn index_row(im: &IndexMeta, row: &[Value]) -> Row {
    im.entry_columns.iter().map(|&c| row[c].clone()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    Insert,
    Update,
    InsertOrUpdate,
    Replace,
}

/// A mutation resolved against a catalog.
#[derive(Debug, Clone)]
pub enum Mutation {
    Write {
        kind: WriteKind,
        table: TableId,
        columns: Vec<usize>,
        rows: Vec<Vec<Value>>,
        /// `(row, column)` cells that hold `spanner.commit_timestamp()`.
        commit_ts_cells: Vec<(usize, usize)>,
    },
    Delete {
        table: TableId,
        keys: KeySet,
    },
    /// A queue message's Ack: deletes the row at `key`, which must exist unless
    /// `ignore_not_found`. (A Send is an insert into the queue.)
    Ack {
        table: TableId,
        key: Vec<Value>,
        ignore_not_found: bool,
    },
}

/// Cloud Spanner's error for an ENUM value its enum doesn't define. The emulator aborts on one.
fn check_enum(v: &Value, numbers: &[i32]) -> Result<()> {
    let defined = |v: &Value| match v {
        Value::Int64(n) => i32::try_from(*n).is_ok_and(|n| numbers.binary_search(&n).is_ok()),
        _ => true,
    };
    let ok = match v {
        Value::Array(items) => items.iter().all(defined),
        v => defined(v),
    };
    if ok {
        Ok(())
    } else {
        Err(Error::invalid_argument(
            "Request contains an invalid argument.",
        ))
    }
}

impl Mutation {
    /// Resolves a write mutation in wire form (column names, rows of `google.protobuf.Value`).
    pub fn write(
        catalog: &Catalog,
        kind: WriteKind,
        table: &str,
        columns: &[String],
        values: &[prost_types::ListValue],
    ) -> Result<Mutation> {
        let t = lookup_writable(catalog, table)?;
        let tm = catalog.table(t);
        let mut cols = Vec::with_capacity(columns.len());
        for name in columns {
            let c = tm.column(name).ok_or_else(|| {
                Error::not_found(format!("Column not found in table {}: {name}", tm.name))
            })?;
            if tm.columns[c].expr.is_some() {
                return Err(Error::failed_precondition(format!(
                    "Cannot write into generated column `{}.{}`.",
                    tm.name, tm.columns[c].name
                )));
            }
            if cols.contains(&c) {
                return Err(Error::invalid_argument(format!(
                    "Multiple values for column {}.",
                    tm.columns[c].name
                )));
            }
            cols.push(c);
        }
        let mut rows = Vec::with_capacity(values.len());
        let mut commit_ts_cells = Vec::new();
        for (r, lv) in values.iter().enumerate() {
            if lv.values.len() != cols.len() {
                return Err(Error::invalid_argument(format!(
                    "Mutation column and value size mismatch: Found: {} columns and {} values",
                    cols.len(),
                    lv.values.len()
                )));
            }
            let mut row = Vec::with_capacity(cols.len());
            for (i, (pv, &c)) in lv.values.iter().zip(&cols).enumerate() {
                let cm = &tm.columns[c];
                if let (ColumnType::Timestamp, Some(prost_types::value::Kind::StringValue(s))) =
                    (&cm.ty, &pv.kind)
                    && s == COMMIT_TIMESTAMP_SENTINEL
                {
                    if !cm.allow_commit_timestamp {
                        return Err(Error::constraint(
                            Code::FailedPrecondition,
                            format!(
                                "Cannot write commit timestamp because the allow_commit_timestamp column option is not set to true for column {}.{}, or for all corresponding shared key columns in this table's interleaved table hierarchy.",
                                tm.name, cm.name
                            ),
                        ));
                    }
                    commit_ts_cells.push((r, i));
                    row.push(Value::Null);
                    continue;
                }
                let v = crate::wire::decode(pv, &cm.ty)?;
                if let Some(numbers) = &cm.enum_numbers {
                    check_enum(&v, numbers)?;
                }
                row.push(v);
            }
            rows.push(row);
        }
        Ok(Mutation::Write {
            kind,
            table: t,
            columns: cols,
            rows,
            commit_ts_cells,
        })
    }

    pub fn delete(catalog: &Catalog, table: &str, keys: KeySet) -> Result<Mutation> {
        Ok(Mutation::Delete {
            table: lookup_writable(catalog, table)?,
            keys,
        })
    }

    pub fn table(&self) -> TableId {
        match self {
            Mutation::Write { table, .. }
            | Mutation::Delete { table, .. }
            | Mutation::Ack { table, .. } => *table,
        }
    }
}

/// The table a write or delete mutation names. Both Spanners refuse a queue there as they would
/// a missing table: only Send and Ack write to one.
pub fn lookup_writable(catalog: &Catalog, table: &str) -> Result<TableId> {
    let t = catalog.lookup_table(table)?;
    if catalog.table(t).queue {
        return Err(Error::not_found(format!("Table not found: {table}")));
    }
    Ok(t)
}

/// The queue a Send or Ack names; a table or a missing name is `Queue not found`.
pub fn lookup_queue(catalog: &Catalog, queue: &str) -> Result<TableId> {
    catalog
        .table_id(queue)
        .filter(|&t| catalog.table(t).queue)
        .ok_or_else(|| Error::not_found(format!("Queue not found: {queue}")))
}

/// Decodes a wire point key, which must have one part per key column. `prod_messages` words a
/// wrong number of parts as production Spanner does, with the key as JSON.
pub fn decode_point_key(
    list: &prost_types::ListValue,
    types: &[ColumnType],
    name: &str,
    prod_messages: bool,
) -> Result<Vec<Value>> {
    if list.values.len() != types.len() {
        if prod_messages {
            return Err(Error::failed_precondition(format!(
                "Wrong number of key parts for {name}. Expected: {}. Got: {}",
                types.len(),
                crate::wire::list_json(list)
            )));
        }
        let mut e = crate::key::wrong_parts(name, types.len(), list.values.len());
        e.message.push_str(" Supplied key: ");
        e.message.push_str(&crate::wire::list_short_debug(list));
        return Err(e);
    }
    decode_key(list, types)
}

/// Decodes a wire key (`ListValue`) using the key column types. Extra parts are reported by the
/// key-set encoder, so they are decoded as NULL here.
pub fn decode_key(list: &prost_types::ListValue, types: &[ColumnType]) -> Result<Vec<Value>> {
    list.values
        .iter()
        .enumerate()
        .map(|(i, v)| match types.get(i) {
            Some(t) => crate::wire::decode(v, t),
            None => Ok(Value::Null),
        })
        .collect()
}

/// A constraint checked on the state at the end of the commit (or DML statement), so that
/// several mutations can pass through an intermediate state that violates it.
enum Deferred {
    /// A unique index entry was written.
    Unique {
        ix: IndexId,
        key: Key,
        prefix: usize,
    },
    /// A referencing row (by table key) was written.
    FkChild { fk: FkId, table: TableId, key: Key },
    /// A referenced row with these values was deleted or changed.
    FkParent { fk: FkId, old: Row },
}

/// What a transaction did to one row of a table a change stream tracks, beyond its values before
/// and after (see [`Writer::with_change_notes`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowNote {
    /// The columns updates wrote, in table order. An insert writes every column.
    pub columns: Vec<usize>,
    /// The row was deleted (by a REPLACE or a delete) and then written again.
    pub replaced: bool,
    /// Last written by DML.
    pub dml: bool,
    pub(crate) deleted: bool,
}

/// [`RowNote`]s by table and key.
pub type RowNotes = std::collections::HashMap<(TableId, Key), RowNote>;

/// One row a commit changed, as a database's change log keeps it for change stream reads.
#[derive(Debug, Clone)]
pub struct RowChange {
    pub table: TableId,
    pub key: Key,
    /// The row as last committed before this commit; `None` if it didn't exist.
    pub old: Option<Row>,
    /// The row this commit left; `None` if it deleted it.
    pub new: Option<Row>,
    pub note: RowNote,
}

/// Applies mutations to a private copy of a state, enforcing Spanner's constraints and keeping
/// indexes in sync. Records every key it writes.
pub struct Writer {
    state: DbState,
    commit_ts: Timestamp,
    /// Timestamps later than this in an `allow_commit_timestamp` column are "in the future".
    max_ts: Timestamp,
    /// `CURRENT_TIMESTAMP()` for DEFAULT values and generated columns.
    now: Timestamp,
    written: Vec<(Target, Key)>,
    deferred: Vec<Deferred>,
    buf: Vec<u8>,
    mutations: usize,
    /// `(table, column)`s written with the commit timestamp.
    pending: Vec<(TableId, usize)>,
    /// Writes from DML: the emulator checks their NULLs in the table's column order.
    dml: bool,
    /// With `prod_messages`: the row a failed write needed to exist, and whether it was the
    /// written row's parent (else the row an update wrote), for [`Writer::required_then_inserted`].
    missing: Option<(TableId, Vec<Value>, bool)>,
    /// Where DEFAULTs and identity columns draw sequence values from.
    draws: Option<crate::sequence::Draws>,
    /// Notes on the rows of tables change streams track, when capturing changes.
    notes: Option<RowNotes>,
    /// Whether the writes being applied come from DML, for `notes`.
    notes_dml: bool,
    /// A DML write passed [`MAX_ROW_BYTES`] ([`Writer::take_row_too_large`]).
    row_too_large: bool,
    /// The spans this writer's deletes covered, per table: an Update of a key in one fails
    /// ([`Writer::deleted_then_updated`]).
    deleted: Vec<(TableId, Span)>,
    /// Keys in `deleted` written again since: by an Insert or InsertOrUpdate, and in production by
    /// a Replace too.
    reinserted: std::collections::HashSet<(TableId, Key)>,
}

impl Writer {
    pub fn new(base: &DbState, commit_ts: Timestamp) -> Writer {
        Writer {
            state: base.clone(),
            commit_ts,
            max_ts: commit_ts,
            now: commit_ts,
            written: Vec::new(),
            deferred: Vec::new(),
            buf: Vec::with_capacity(64),
            mutations: 0,
            dml: false,
            pending: Vec::new(),
            missing: None,
            draws: None,
            notes: None,
            notes_dml: false,
            row_too_large: false,
            deleted: Vec::new(),
            reinserted: std::collections::HashSet::new(),
        }
    }

    /// Keeps [`RowNote`]s on the rows written to tables a change stream tracks, if the schema
    /// has change streams.
    pub fn with_change_notes(mut self) -> Writer {
        if self.state.catalog.change_tracking.is_some() {
            self.notes = Some(RowNotes::new());
        }
        self
    }

    /// Whether the next writes come from DML, as [`RowNote::dml`] tells.
    pub fn set_notes_dml(&mut self, dml: bool) {
        self.notes_dml = dml;
    }

    /// The notes kept since [`Writer::with_change_notes`].
    pub fn take_change_notes(&mut self) -> Option<RowNotes> {
        self.notes.take()
    }

    /// The note on row `key` of `t`, if notes are kept and a change stream tracks `t`.
    fn note(&mut self, t: TableId, key: &Key) -> Option<&mut RowNote> {
        let notes = self.notes.as_mut()?;
        let tracking = self.state.catalog.change_tracking.as_ref()?;
        if !tracking.tracks(t) {
            return None;
        }
        Some(notes.entry((t, key.clone())).or_default())
    }

    /// Notes a write of `columns` (an update) or of a whole row (`columns` `None`) to `key`.
    fn note_write(&mut self, t: TableId, key: &Key, columns: Option<&[usize]>) {
        let dml = self.notes_dml;
        let Some(n) = self.note(t, key) else {
            return;
        };
        if std::mem::take(&mut n.deleted) {
            n.replaced = true;
        }
        n.dml = dml;
        if let Some(cols) = columns {
            for &c in cols {
                if let Err(at) = n.columns.binary_search(&c) {
                    n.columns.insert(at, c);
                }
            }
        }
    }

    /// Draws sequence values (DEFAULTs, identity columns) from `draws`.
    pub fn with_draws(mut self, draws: crate::sequence::Draws) -> Writer {
        self.draws = Some(draws);
        self
    }

    /// Switches where the next writes draw sequence values from.
    pub fn set_draws(&mut self, draws: Option<crate::sequence::Draws>) {
        self.draws = draws;
    }

    fn seq_parts(&self) -> (Arc<Schema>, Option<crate::sequence::Draws>) {
        (self.state.schema.clone(), self.draws.clone())
    }

    /// The `(table, column)`s written with the commit timestamp so far: explicitly, or by a
    /// `DEFAULT` or `ON UPDATE (PENDING_COMMIT_TIMESTAMP())`. DML staged before commit holds a
    /// placeholder there, which the transaction must not read back.
    pub fn pending_commit_ts(&self) -> &[(TableId, usize)] {
        &self.pending
    }

    fn mark_pending(&mut self, t: TableId, c: usize) {
        if !self.pending.contains(&(t, c)) {
            self.pending.push((t, c));
        }
    }

    /// Writes the commit timestamp into the columns of `row` the write leaves out whose
    /// `DEFAULT` (insert) or `ON UPDATE` (update) is `PENDING_COMMIT_TIMESTAMP()`.
    fn fill_commit_ts(
        &mut self,
        tm: &TableMeta,
        t: TableId,
        columns: &[usize],
        row: &mut [Value],
        update: bool,
    ) {
        for (c, cm) in tm.columns.iter().enumerate() {
            let fills = if update {
                cm.on_update_commit_ts
            } else {
                cm.default_commit_ts
            };
            if fills && !columns.contains(&c) {
                row[c] = Value::Timestamp(self.commit_ts);
                self.mark_pending(t, c);
            }
        }
    }

    /// Checks commit-timestamp columns against `max_ts` instead of the commit timestamp: DML
    /// staged before commit doesn't know its commit timestamp yet, only that it will be later
    /// than every `CURRENT_TIMESTAMP()` handed out so far.
    pub fn with_max_ts(mut self, max_ts: Timestamp) -> Writer {
        self.max_ts = max_ts;
        self
    }

    /// Evaluates DEFAULT values at `now` (the database clock, which tests can fix) instead of the
    /// commit timestamp, capped at `max_ts` so a commit-timestamp column accepts the value. Call
    /// after `with_max_ts`.
    pub fn with_now(mut self, now: Timestamp) -> Writer {
        self.now = now.min(self.max_ts);
        self
    }

    /// Like [`Writer::with_now`], for the writes applied from here on.
    pub fn set_now(&mut self, now: Timestamp) {
        self.now = now.min(self.max_ts);
    }

    /// The writes come from DML rather than mutations.
    /// Cloud Spanner's error for a DML statement that wrote a row over its size limit, which
    /// [`Writer::apply`] left in place: taken once the statement has run.
    pub fn take_row_too_large(&mut self) -> Option<Error> {
        std::mem::take(&mut self.row_too_large).then(row_too_large)
    }

    pub fn with_dml(mut self) -> Writer {
        self.dml = true;
        self
    }

    pub fn state(&self) -> &DbState {
        &self.state
    }

    /// Number of cell and row mutations applied, as `CommitStats.mutation_count` counts them.
    pub fn mutation_count(&self) -> usize {
        self.mutations
    }

    /// Production rejects a DML statement or a commit's mutations that count more than 80,000
    /// mutations; `since` is the count before them. The emulator has no such limit.
    pub fn check_mutation_limit(&self, since: usize) -> Result<()> {
        if self.state.prod_messages && self.mutations - since > MAX_MUTATIONS {
            return Err(Error::invalid_argument(format!(
                "The transaction contains too many mutations. Insert and update operations count with the multiplicity of the number of columns they affect. For example, inserting values into one key column and four non-key columns count as five mutations total for the insert. Delete and delete range operations count as one mutation regardless of the number of columns affected. The total mutation count includes any changes to indexes that the transaction generates. Please reduce the number of writes, or use fewer indexes. (Maximum number: {MAX_MUTATIONS})"
            )));
        }
        Ok(())
    }

    /// Checks the deferred constraints (unique indexes, foreign keys) on the final state and
    /// returns it with the keys written.
    pub fn finish(self) -> Result<(DbState, Vec<(Target, Key)>)> {
        self.validate()?;
        Ok((self.state, self.written))
    }

    fn validate(&self) -> Result<()> {
        let st = &self.state;
        for d in &self.deferred {
            match d {
                Deferred::Unique { ix, key, prefix } => {
                    let entries = &st.indexes[*ix];
                    let Some(row) = entries.get(&**key) else {
                        continue;
                    };
                    let p = &key[..*prefix];
                    let end = prefix_end(p);
                    let n = entries
                        .range::<_, [u8]>((
                            std::ops::Bound::Included(p),
                            std::ops::Bound::Excluded(&end[..]),
                        ))
                        .take(2)
                        .count();
                    if n > 1 {
                        let im = st.catalog.index(*ix);
                        let tm = st.catalog.table(im.table);
                        if st.prod_messages {
                            let written_here = |k: &[u8]| {
                                self.deferred.iter().any(|d| {
                                    matches!(d, Deferred::Unique { ix: i, key: dk, .. }
                                        if i == ix && **dk == *k)
                                })
                            };
                            // A clash with a row committed earlier names that row.
                            let committed = entries
                                .range::<_, [u8]>((
                                    std::ops::Bound::Included(p),
                                    std::ops::Bound::Excluded(&end[..]),
                                ))
                                .find(|(k, _)| !written_here(k));
                            if let Some((_, other)) = committed {
                                let pk = entry_pk(im, tm, other);
                                let index_key: Vec<Value> = other[..im.key.len()]
                                    .iter()
                                    .cloned()
                                    .chain(pk.iter().cloned())
                                    .collect();
                                return Err(Error::constraint(
                                    Code::AlreadyExists,
                                    format!(
                                        "Unique index violation on index {} at index key {}. It conflicts with row {} in table {}.",
                                        im.name,
                                        prod_key(&index_key),
                                        prod_key(&pk),
                                        tm.name
                                    ),
                                ));
                            }
                            // Otherwise the rows clashing were all written by this statement, and
                            // the duplicate is the second in primary key order, whatever order
                            // the statement wrote them in.
                            let dup = entries
                                .range::<_, [u8]>((
                                    std::ops::Bound::Included(p),
                                    std::ops::Bound::Excluded(&end[..]),
                                ))
                                .nth(1)
                                .map_or(row, |(_, other)| other);
                            return Err(Error::constraint(
                                Code::AlreadyExists,
                                format!(
                                    "UNIQUE violation on index {}. Row {} in table {} duplicates key {} created in this transaction.",
                                    im.name,
                                    prod_key(&entry_pk(im, tm, dup)),
                                    tm.name,
                                    prod_key(&dup[..im.key.len()])
                                ),
                            ));
                        }
                        let vals: Vec<Value> = row[..im.key.len()].to_vec();
                        let types: Vec<&ColumnType> =
                            im.key.iter().map(|&c| &tm.columns[c].ty).collect();
                        return Err(Error::constraint(
                            Code::AlreadyExists,
                            format!(
                                "UNIQUE violation on index {},  duplicate key: {} in this transaction.",
                                im.name,
                                key_debug(&vals, &types)
                            ),
                        ));
                    }
                }
                Deferred::FkChild { fk, table, key } => {
                    if let Some(row) = st.tables[*table].get(&**key) {
                        st.check_fk_child(*fk, row)?;
                    }
                }
                Deferred::FkParent { fk, old } => st.check_fk_parent(*fk, old)?,
            }
        }
        Ok(())
    }

    /// Production Spanner's error when `later`, the mutations after one that failed because a
    /// row it needed was missing, insert that row: `Insert(child); Insert(row)` requires the row
    /// before inserting it, and after `Update(row)` the row counts as written by the transaction.
    /// `None` keeps the failed mutation's error.
    pub fn required_then_inserted(&self, later: &[Mutation]) -> Option<Error> {
        let (table, key, parent) = self.missing.as_ref()?;
        let tm = self.state.catalog.table(*table);
        let inserted = later.iter().any(|m| match m {
            Mutation::Write {
                kind: WriteKind::Insert,
                table: t,
                columns,
                rows,
                ..
            } if t == table => {
                let pos: Option<Vec<usize>> = tm
                    .pk
                    .iter()
                    .map(|k| columns.iter().position(|c| c == k))
                    .collect();
                pos.is_some_and(|pos| {
                    rows.iter()
                        .any(|r| pos.iter().map(|&p| &r[p]).eq(key.iter()))
                })
            }
            _ => false,
        });
        inserted.then(|| {
            if !parent {
                return Error::invalid_argument(format!(
                    "Row {} in {} was already inserted in this transaction.",
                    prod_key(key),
                    tm.name
                ));
            }
            Error::invalid_argument(format!(
                "Inserting row {} to table {} requires that the row not already exist, but other \
                 mutations in the transaction require that row to exist. For example: \
                 Update(row); Insert(row) or Update(child_of_row); Insert(row).",
                prod_key(key),
                tm.name
            ))
        })
    }

    pub fn apply(&mut self, m: &Mutation) -> Result<()> {
        match m {
            Mutation::Write {
                kind,
                table,
                columns,
                rows,
                commit_ts_cells,
            } => {
                let catalog = self.state.catalog.clone();
                let tm = catalog.table(*table);
                if tm.computed {
                    crate::expr::check_generated_key_inputs(tm, *kind, columns)?;
                }
                let key_pos: Vec<Option<usize>> = tm
                    .pk
                    .iter()
                    .map(|k| columns.iter().position(|c| c == k))
                    .collect();
                let mut ts_cells = commit_ts_cells.iter().peekable();
                for (r, row) in rows.iter().enumerate() {
                    let mut row: std::borrow::Cow<'_, [Value]> = std::borrow::Cow::Borrowed(row);
                    while let Some(&&(cr, cc)) = ts_cells.peek() {
                        if cr != r {
                            break;
                        }
                        row.to_mut()[cc] = Value::Timestamp(self.commit_ts);
                        self.mark_pending(*table, columns[cc]);
                        ts_cells.next();
                    }
                    self.write_row(tm, *table, *kind, columns, &key_pos, &row)?;
                }
                Ok(())
            }
            Mutation::Delete { table, keys } => {
                let spans = self.state.spans(Target::Table(*table), keys)?;
                let mut doomed: Vec<Key> = Vec::new();
                for (k, _) in scan(&self.state.tables[*table], &spans) {
                    doomed.push(k.clone());
                }
                self.mutations += 1;
                for k in doomed {
                    self.delete_row(*table, &k)?;
                }
                self.note_deleted(*table, spans);
                Ok(())
            }
            Mutation::Ack {
                table,
                key,
                ignore_not_found,
            } => {
                let catalog = self.state.catalog.clone();
                let tm = catalog.table(*table);
                let k: Key = Arc::from(crate::key::encode_key(key, &tm.pk_order)?);
                self.mutations += 1;
                self.note_deleted(*table, vec![Span::Point(k.clone())]);
                if self.state.tables[*table].get(&*k).is_some() {
                    return self.delete_row(*table, &k);
                }
                if *ignore_not_found {
                    return Ok(());
                }
                // The emulator prints the key as its debug string, Cloud Spanner in parentheses
                // with its parts separated by bare commas.
                let printed = if self.state.prod_messages {
                    prod_check_key(key, ",")
                } else {
                    let types: Vec<&ColumnType> =
                        tm.pk.iter().map(|&c| &tm.columns[c].ty).collect();
                    key_debug(key, &types)
                };
                Err(Error::constraint(
                    Code::NotFound,
                    format!("Message not found: {}{printed}", tm.name),
                ))
            }
        }
    }

    fn write_row(
        &mut self,
        tm: &TableMeta,
        t: TableId,
        kind: WriteKind,
        columns: &[usize],
        key_pos: &[Option<usize>],
        values: &[Value],
    ) -> Result<()> {
        // A write that may add a row must name every NOT NULL column, also an InsertOrUpdate of
        // a row that exists. The emulator checks that before NULLs, which it finds in the
        // mutation's column order (in the table's for DML). Spanner takes a key column the write
        // leaves out as NULL, names the first column by name and checks an InsertOrUpdate's
        // NULLs first (`conformance/cases/mutations/not_null_wording*.case`, `constraints.case`).
        if self.state.prod_messages {
            let key_missing = tm
                .pk
                .iter()
                .filter(|&&c| must_name(&tm.columns[c]) && !columns.contains(&c))
                .map(|&c| tm.columns[c].name.as_str());
            if let Some(name) = first_by_name(key_missing) {
                return Err(null_in_not_null_prod(tm, name));
            }
            match kind {
                WriteKind::Update => check_no_nulls_prod(tm, columns, values)?,
                WriteKind::InsertOrUpdate => {
                    check_no_nulls_prod(tm, columns, values)?;
                    check_not_null_named_prod(tm, columns, kind)?;
                }
                WriteKind::Insert | WriteKind::Replace => {
                    check_not_null_named_prod(tm, columns, kind)?;
                    check_no_nulls_prod(tm, columns, values)?;
                }
            }
        } else {
            if kind != WriteKind::Update {
                check_not_null_named(tm, columns)?;
            }
            if self.dml
                && let Some(c) = columns
                    .iter()
                    .zip(values)
                    .filter(|&(&c, v)| v.is_null() && tm.columns[c].not_null)
                    .map(|(&c, _)| c)
                    .min()
            {
                self.check_value(tm, c, &Value::Null)?;
            }
        }
        for (v, &c) in values.iter().zip(columns) {
            self.check_value(tm, c, v)?;
        }
        // The limit is on DML: a DML statement keeps its writes, the row included, and fails
        // once it has run, and Cloud Spanner commits them with the transaction (`row_size.case`).
        // Cloud Spanner commits a mutation's larger row (`commit_retry.case`, #463).
        if self.state.prod_messages && self.dml && row_bytes(values) > MAX_ROW_BYTES {
            self.row_too_large = true;
        }
        self.mutations += columns.len();
        let mut computed_row = None;
        if tm.computed && key_pos.iter().any(Option::is_none) {
            // A key column the write leaves out (DEFAULT, identity or generated) gets its value
            // before the row is keyed. The whole new row is computed here, once, so a volatile
            // default such as GENERATE_UUID() is evaluated once per row and the key matches it.
            let mut row = vec![Value::Null; tm.columns.len()];
            for (v, &c) in values.iter().zip(columns) {
                row[c] = v.clone();
            }
            let (schema, draws) = self.seq_parts();
            let seq = crate::sequence::SeqCx::new(&schema, draws.as_ref());
            crate::expr::compute_row(
                tm,
                &mut row,
                self.now,
                &|c| !columns.contains(&c),
                &|_| true,
                &seq,
            )?;
            self.fill_commit_ts(tm, t, columns, &mut row, false);
            computed_row = Some(row);
        }
        self.buf.clear();
        for ((kp, &order), &c) in key_pos.iter().zip(&tm.pk_order).zip(&tm.pk) {
            let v = match (kp, &computed_row) {
                (Some(p), _) => &values[*p],
                (None, Some(row)) => &row[c],
                (None, None) => &Value::Null,
            };
            encode_part(&mut self.buf, v, order)?;
        }
        let prod = self.state.prod_messages;
        let size: usize = key_pos
            .iter()
            .zip(&tm.pk)
            .map(|(kp, &c)| {
                let v = match (kp, &computed_row) {
                    (Some(p), _) => &values[*p],
                    (None, Some(row)) => &row[c],
                    (None, None) => &Value::Null,
                };
                logical_key_bytes(v) + usize::from(prod && !tm.columns[c].not_null)
            })
            .sum();
        if size > MAX_KEY_BYTES {
            return Err(key_too_large(&tm.name, None, size, prod));
        }
        let key: Key = Arc::from(&self.buf[..]);
        if !self.deleted.is_empty() {
            match kind {
                WriteKind::Update => {
                    if self.deleted_unwritten(t, &key) {
                        return Err(self.deleted_then_updated(tm, key_pos, values));
                    }
                }
                // The emulator keeps a replaced key in the deleted ranges; Cloud Spanner doesn't.
                WriteKind::Replace if !prod => {}
                _ => {
                    self.reinserted.insert((t, key.clone()));
                }
            }
        }
        let existing = self.state.tables[t].get(&key).cloned();
        let kind = match (kind, &existing) {
            (WriteKind::InsertOrUpdate, Some(_)) => WriteKind::Update,
            (WriteKind::InsertOrUpdate, None) => WriteKind::Insert,
            (k, _) => k,
        };
        match kind {
            WriteKind::Update => {
                let Some(old) = existing else {
                    return Err(self.missing_row(tm, t, columns, key_pos, values));
                };
                let mut new_row = old.to_vec();
                for (v, &c) in values.iter().zip(columns) {
                    new_row[c] = v.clone();
                }
                self.fill_commit_ts(tm, t, columns, &mut new_row, true);
                if tm.computed {
                    let regenerate = crate::expr::expr_evaluator().is_some()
                        || tm
                            .generated_order
                            .iter()
                            .any(|&g| tm.inputs[g].iter().any(|c| columns.contains(c)));
                    let (schema, draws) = self.seq_parts();
                    let seq = crate::sequence::SeqCx::new(&schema, draws.as_ref());
                    crate::expr::compute_row(
                        tm,
                        &mut new_row,
                        self.now,
                        &|_| false,
                        &|_| regenerate,
                        &seq,
                    )?;
                    let prod = self.state.prod_messages;
                    crate::expr::check_row(tm, &new_row, self.now, &seq, &|| {
                        check_key_debug(prod, tm, &new_row)
                    })?;
                }
                self.note_write(t, &key, Some(columns));
                self.put_row(t, key, Some(old), Arc::from(new_row))
            }
            WriteKind::Insert | WriteKind::Replace => {
                if let Some(_old) = existing {
                    if kind == WriteKind::Insert && self.state.prod_messages {
                        let vals: Vec<Value> = match &computed_row {
                            Some(row) => pk_values(tm, row),
                            None => key_pos
                                .iter()
                                .map(|p| p.map_or(Value::Null, |p| values[p].clone()))
                                .collect(),
                        };
                        // A row this transaction wrote earlier is a different error.
                        let here = self
                            .written
                            .iter()
                            .any(|(tg, k)| *tg == Target::Table(t) && *k == key);
                        return Err(if here {
                            Error::invalid_argument(format!(
                                "Row {} in {} was already inserted in this transaction.",
                                prod_key(&vals),
                                tm.name
                            ))
                        } else {
                            Error::constraint(
                                Code::AlreadyExists,
                                format!(
                                    "Row {} in table {} already exists",
                                    prod_key(&vals),
                                    tm.name
                                ),
                            )
                        });
                    }
                    if kind == WriteKind::Insert {
                        return Err(Error::constraint(
                            Code::AlreadyExists,
                            format!(
                                "Table {}: Row {} already exists.",
                                tm.name,
                                row_key_debug(tm, key_pos, values)
                            ),
                        ));
                    }
                    self.delete_row(t, &key)?;
                }
                let precomputed = computed_row.is_some();
                let mut new_row = computed_row.unwrap_or_else(|| {
                    let mut row = vec![Value::Null; tm.columns.len()];
                    for (v, &c) in values.iter().zip(columns) {
                        row[c] = v.clone();
                    }
                    row
                });
                if tm.computed {
                    let missing = |c: usize| !columns.contains(&c);
                    let (schema, draws) = self.seq_parts();
                    let seq = crate::sequence::SeqCx::new(&schema, draws.as_ref());
                    if !precomputed {
                        crate::expr::compute_row(
                            tm,
                            &mut new_row,
                            self.now,
                            &missing,
                            &|_| true,
                            &seq,
                        )?;
                        self.fill_commit_ts(tm, t, columns, &mut new_row, false);
                    }
                    for (c, cm) in tm.columns.iter().enumerate() {
                        if missing(c) && !cm.identity {
                            self.check_value(tm, c, &new_row[c])?;
                        }
                    }
                    let prod = self.state.prod_messages;
                    crate::expr::check_row(tm, &new_row, self.now, &seq, &|| {
                        check_key_debug(prod, tm, &new_row)
                    })?;
                }
                self.check_parent(tm, &new_row)?;
                self.note_write(t, &key, None);
                self.put_row(t, key, None, Arc::from(new_row))
            }
            WriteKind::InsertOrUpdate => Err(Error::internal("unresolved insert_or_update")),
        }
    }

    /// Records the spans a Delete or Ack covered: a key in them is no longer written again.
    fn note_deleted(&mut self, t: TableId, spans: Vec<Span>) {
        if !self.reinserted.is_empty() {
            self.reinserted
                .retain(|(rt, k)| *rt != t || !spans.iter().any(|s| s.contains(k)));
        }
        self.deleted.extend(spans.into_iter().map(|s| (t, s)));
    }

    /// Whether this writer deleted `key` of `t` and hasn't written it again since.
    fn deleted_unwritten(&self, t: TableId, key: &Key) -> bool {
        self.deleted
            .iter()
            .any(|(dt, s)| *dt == t && s.contains(key))
            && !self.reinserted.contains(&(t, key.clone()))
    }

    /// An Update of a row the same commit deleted (`conformance/cases/mutations/delete_then_update.case`).
    fn deleted_then_updated(
        &self,
        tm: &TableMeta,
        key_pos: &[Option<usize>],
        values: &[Value],
    ) -> Error {
        if self.state.prod_messages {
            let key: Vec<Value> = key_pos
                .iter()
                .map(|p| p.map_or(Value::Null, |p| values[p].clone()))
                .collect();
            return Error::invalid_argument(format!(
                "Transaction deletes a row that must exist to write to row {} in table {}.",
                prod_key(&key),
                tm.name
            ));
        }
        Error::invalid_argument(format!(
            "Row {} in {} was deleted and then updated in the same transaction.",
            row_key_debug(tm, key_pos, values),
            tm.name
        ))
    }

    /// An update of a row that doesn't exist. Cloud Spanner words it by what the write would
    /// change: an index entry when a written non-key column is in one of the table's indexes
    /// (key or STORING), else the row.
    fn missing_row(
        &mut self,
        tm: &TableMeta,
        t: TableId,
        columns: &[usize],
        key_pos: &[Option<usize>],
        values: &[Value],
    ) -> Error {
        if !self.state.prod_messages {
            return Error::constraint(
                Code::NotFound,
                format!(
                    "Table {}: Row {} not found.",
                    tm.name,
                    row_key_debug(tm, key_pos, values)
                ),
            );
        }
        let key: Vec<Value> = key_pos
            .iter()
            .map(|p| p.map_or(Value::Null, |p| values[p].clone()))
            .collect();
        self.missing = Some((t, key.clone(), false));
        let catalog = &self.state.catalog;
        let indexed = columns.iter().any(|&c| {
            !tm.is_key_column(c)
                && tm
                    .indexes
                    .iter()
                    .any(|&ix| catalog.index(ix).entry_columns.contains(&c))
        });
        let message = if indexed {
            format!(
                "Index updates failed because no existing data was found for {}{}",
                tm.name,
                prod_key(&key)
            )
        } else {
            format!(
                "Row {} in table {} is missing. Row cannot be updated.",
                prod_key(&key),
                tm.name
            )
        };
        Error::constraint(Code::NotFound, message)
    }

    fn check_value(&self, tm: &TableMeta, c: usize, v: &Value) -> Result<()> {
        let cm = &tm.columns[c];
        match v {
            Value::Null if cm.not_null && self.state.prod_messages => {
                Err(null_in_not_null_prod(tm, &cm.name))
            }
            Value::Null if cm.not_null => Err(Error::constraint(
                Code::FailedPrecondition,
                format!(
                    "Cannot specify a null value for column: {}.{} in table: {}",
                    tm.name, cm.name, tm.name
                ),
            )),
            Value::String(_) | Value::Bytes(_) => match cell_too_long(&cm.ty, v) {
                Some((size, limit)) => Err(too_long(self.state.prod_messages, tm, cm, size, limit)),
                None => Ok(()),
            },
            Value::Json(j) if self.state.prod_messages && j.len() > MAX_CELL_BYTES => {
                Err(too_long(true, tm, cm, j.len(), MAX_CELL_BYTES as u64))
            }
            Value::Array(items) => self.check_array(tm, cm, items),
            Value::Timestamp(ts) if cm.allow_commit_timestamp && *ts > self.max_ts => {
                let message = if self.state.prod_messages {
                    format!(
                        "Cannot write timestamps in the future {} > {} (current time) because the allow_commit_timestamp column option is set to true for column {}.{}, or for a corresponding shared key column in this table's interleaved table hierarchy.",
                        ts.to_rfc3339(),
                        self.max_ts.to_rfc3339(),
                        tm.name,
                        cm.name
                    )
                } else {
                    format!(
                        "Cannot write timestamps in the future, found: {}",
                        ts.format_offset()
                    )
                };
                Err(Error::constraint(Code::FailedPrecondition, message))
            }
            _ => Ok(()),
        }
    }

    fn check_array(&self, tm: &TableMeta, cm: &ColumnMeta, items: &[Value]) -> Result<()> {
        let prod = self.state.prod_messages;
        if let ColumnType::Array(elem) = &cm.ty {
            for v in items {
                if let Some((size, limit)) = cell_too_long(elem, v) {
                    return Err(element_too_long(prod, tm, cm, size, limit));
                }
            }
        }
        match array_cell_bytes(items) {
            Some(size) if prod && size > MAX_CELL_BYTES => {
                Err(too_long(true, tm, cm, size, MAX_CELL_BYTES as u64))
            }
            _ => Ok(()),
        }
    }

    fn check_parent(&mut self, tm: &TableMeta, row: &[Value]) -> Result<()> {
        let Some(parent) = tm.parent else {
            return Ok(());
        };
        let pm = self.state.catalog.table(parent);
        let n = pm.pk.len();
        let mut buf = Vec::with_capacity(32);
        for (&c, &order) in tm.pk[..n].iter().zip(&tm.pk_order[..n]) {
            encode_part(&mut buf, &row[c], order)?;
        }
        if self.state.tables[parent].get(&buf[..]).is_some() {
            return Ok(());
        }
        if self.state.prod_messages {
            self.missing = Some((
                parent,
                tm.pk[..n].iter().map(|&c| row[c].clone()).collect(),
                true,
            ));
            return Err(Error::constraint(
                Code::NotFound,
                format!(
                    "Parent row for row {} in table {} is missing. Row cannot be written.",
                    prod_key(&pk_values(tm, row)),
                    tm.name
                ),
            ));
        }
        let vals: Vec<Value> = tm.pk[..n].iter().map(|&c| row[c].clone()).collect();
        let types: Vec<&ColumnType> = tm.pk[..n].iter().map(|&c| &tm.columns[c].ty).collect();
        Err(Error::constraint(
            Code::NotFound,
            format!(
                "Insert failed because key was not found in parent table:  Parent Table: {}  Child Table: {}  Key: {}",
                pm.name,
                tm.name,
                key_debug(&vals, &types)
            ),
        ))
    }

    fn put_row(&mut self, t: TableId, key: Key, old: Option<Row>, new: Row) -> Result<()> {
        let catalog = self.state.catalog.clone();
        let tm = catalog.table(t);
        let mut new_key = Vec::with_capacity(64);
        for &ix in &tm.indexes {
            let im = catalog.index(ix);
            let old_entry = match &old {
                Some(o) => index_key(im, o, &key, &mut self.buf)?.map(|_| Key::from(&self.buf[..])),
                None => None,
            };
            let new_prefix = index_key(im, &new, &key, &mut new_key)?;
            if new_prefix.is_some() && !im.managed {
                check_index_key_size(im, tm, &new, self.state.prod_messages)?;
            }
            let new_row = new_prefix.map(|_| index_row(im, &new));
            if let (Some(ok), Some(_)) = (&old_entry, new_prefix)
                && **ok == new_key[..]
            {
                let unchanged = self.state.indexes[ix]
                    .get(&**ok)
                    .zip(new_row.as_ref())
                    .is_some_and(|(a, b)| a == b);
                if !unchanged && let Some(r) = new_row {
                    self.state.indexes[ix].insert(ok.clone(), r);
                    self.written.push((Target::Index(ix), ok.clone()));
                }
                continue;
            }
            if let Some(ok) = old_entry {
                self.state.indexes[ix].remove(&*ok);
                self.written.push((Target::Index(ix), ok));
            }
            if let (Some(plen), Some(r)) = (new_prefix, new_row) {
                let k: Key = Arc::from(&new_key[..]);
                if im.unique {
                    self.deferred.push(Deferred::Unique {
                        ix,
                        key: k.clone(),
                        prefix: plen,
                    });
                }
                self.state.indexes[ix].insert(k.clone(), r);
                self.written.push((Target::Index(ix), k));
            }
        }
        let changed = |cols: &[usize]| match &old {
            Some(o) => cols.iter().any(|&c| o[c] != new[c]),
            None => true,
        };
        for &fk in &tm.fks_out {
            if changed(&catalog.foreign_keys[fk].columns) {
                self.deferred.push(Deferred::FkChild {
                    fk,
                    table: t,
                    key: key.clone(),
                });
            }
        }
        if let Some(o) = &old {
            for &fk in &tm.fks_in {
                if changed(&catalog.foreign_keys[fk].ref_columns) {
                    self.deferred
                        .push(Deferred::FkParent { fk, old: o.clone() });
                }
            }
        }
        self.state.tables[t].insert(key.clone(), new);
        self.written.push((Target::Table(t), key));
        Ok(())
    }

    /// Handles the foreign keys that reference a deleted row: ON DELETE CASCADE deletes the
    /// referencing rows now; NO ACTION is checked at the end.
    fn delete_referencing(&mut self, tm: &TableMeta, old: &Row) -> Result<()> {
        let catalog = self.state.catalog.clone();
        for &fk in &tm.fks_in {
            let f = &catalog.foreign_keys[fk];
            if f.on_delete == OnDelete::NoAction {
                self.deferred.push(Deferred::FkParent {
                    fk,
                    old: old.clone(),
                });
                continue;
            }
            let vals: Vec<Value> = f
                .child_lookup
                .from_other
                .iter()
                .map(|&c| old[c].clone())
                .collect();
            if vals.iter().any(Value::is_null) {
                continue;
            }
            let parent_vals: Vec<Value> = f
                .parent_lookup
                .cols
                .iter()
                .map(|&c| old[c].clone())
                .collect();
            if self.state.lookup_hit(&f.parent_lookup, &parent_vals)? {
                continue;
            }
            let prefix = encode_key(&vals, &f.child_lookup.order)?;
            let end = prefix_end(&prefix);
            let bounds = (
                std::ops::Bound::Included(&prefix[..]),
                std::ops::Bound::Excluded(&end[..]),
            );
            let ct = catalog.table(f.table);
            let doomed: Vec<Key> = match f.child_lookup.target {
                Target::Table(t) => self.state.tables[t]
                    .range::<_, [u8]>(bounds)
                    .map(|(k, _)| k.clone())
                    .collect(),
                Target::Index(ix) => {
                    let im = catalog.index(ix);
                    let mut out = Vec::new();
                    for (_, entry) in self.state.indexes[ix].range::<_, [u8]>(bounds) {
                        let pk: Vec<Value> = ct
                            .pk
                            .iter()
                            .map(|c| {
                                im.entry_columns
                                    .iter()
                                    .position(|e| e == c)
                                    .map_or(Value::Null, |p| entry[p].clone())
                            })
                            .collect();
                        out.push(Arc::from(encode_key(&pk, &ct.pk_order)?));
                    }
                    out
                }
            };
            for k in doomed {
                self.delete_row(f.table, &k)?;
            }
        }
        Ok(())
    }

    fn delete_row(&mut self, t: TableId, key: &Key) -> Result<()> {
        let Some(old) = self.state.tables[t].remove(&**key) else {
            return Ok(());
        };
        self.written.push((Target::Table(t), key.clone()));
        if let Some(n) = self.note(t, key) {
            n.deleted = true;
        }
        let catalog = self.state.catalog.clone();
        let tm = catalog.table(t);
        for &ix in &tm.indexes {
            let im = catalog.index(ix);
            if index_key(im, &old, key, &mut self.buf)?.is_some() {
                let k: Key = Arc::from(&self.buf[..]);
                self.state.indexes[ix].remove(&*k);
                self.written.push((Target::Index(ix), k));
            }
        }
        if !tm.fks_in.is_empty() {
            self.delete_referencing(tm, &old)?;
        }
        let end = prefix_end(key);
        for child in &tm.children {
            let bounds = (
                std::ops::Bound::Included(&key[..]),
                std::ops::Bound::Excluded(&end[..]),
            );
            let keys: Vec<Key> = self.state.tables[child.table]
                .range::<_, [u8]>(bounds)
                .map(|(k, _)| k.clone())
                .collect();
            if keys.is_empty() {
                continue;
            }
            if child.on_delete == OnDelete::NoAction {
                let ct = catalog.table(child.table);
                if self.state.prod_messages
                    && let Some(row) = self.state.tables[child.table].get(&*keys[0])
                {
                    return Err(Error::constraint(
                        Code::FailedPrecondition,
                        format!(
                            "Integrity constraint violation during DELETE/REPLACE. Found child row {} in table {}.",
                            prod_key(&pk_values(ct, row)),
                            ct.name
                        ),
                    ));
                }
                let vals: Vec<Value> = tm.pk.iter().map(|&c| old[c].clone()).collect();
                let types: Vec<&ColumnType> = tm.pk.iter().map(|&c| &tm.columns[c].ty).collect();
                return Err(Error::constraint(
                    Code::FailedPrecondition,
                    format!(
                        "Delete failed because one or more keys exist within the child table:  Parent Table: {}  Child Table: {}  Key: {}",
                        tm.name,
                        ct.name,
                        key_debug(&vals, &types)
                    ),
                ));
            }
            for ck in keys {
                self.delete_row(child.table, &ck)?;
            }
        }
        Ok(())
    }
}

/// The limit on one STRING(MAX) value, in characters.
const MAX_STRING_CHARS: u64 = 2_621_440;

/// The limit on one cell in bytes: a BYTES(MAX) value, and in production a JSON value's text and
/// an ARRAY cell.
const MAX_CELL_BYTES: usize = 10 << 20;

/// Cloud Spanner's limit on one written row: the key and the columns a write names, as
/// [`row_bytes`] counts them.
const MAX_ROW_BYTES: usize = 10 << 20;

fn row_too_large() -> Error {
    Error::new(Code::ResourceExhausted, "Row is too large.")
}

/// The size Cloud Spanner counts for a written row (`Row is too large.` above
/// [`MAX_ROW_BYTES`]): the key and the columns the write names, not the stored row, so an update
/// of one column of a full row fits. A non-NULL column takes a tag byte and its value, mostly as
/// protobuf encodes it (varints, length-prefixed text, a Timestamp message), as measured type by
/// type at the limit on Cloud Spanner (`conformance/cases/mutations/row_size*.case`). INTERVAL
/// and TOKENLIST columns can't be written, so their sizes are never counted.
fn row_bytes(values: &[Value]) -> usize {
    values
        .iter()
        .filter(|v| !v.is_null())
        .map(|v| 1 + value_bytes(v))
        .sum()
}

fn varint_len(mut n: u64) -> usize {
    let mut len = 1;
    while n >= 0x80 {
        n >>= 7;
        len += 1;
    }
    len
}

fn delimited(len: usize) -> usize {
    varint_len(len as u64) + len
}

/// A google.protobuf.Timestamp message: seconds and nanos, each left out when zero.
fn timestamp_bytes(ts: &crate::value::Timestamp) -> usize {
    let secs = if ts.secs == 0 {
        0
    } else {
        1 + varint_len(ts.secs as u64)
    };
    let nanos = if ts.nanos == 0 {
        0
    } else {
        1 + varint_len(u64::from(ts.nanos))
    };
    secs + nanos
}

/// A NUMERIC: its digits in base-10^9 limbs (the fraction is the lowest), from the lowest
/// non-zero limb to the highest, 4 bytes each after 3 bytes of header; zero takes 2. `1` and
/// `0.1` take 7, `1.5` and `1000000001` 11, `1000000000.5` 15 and the largest value 23.
fn numeric_bytes(n: &crate::value::Numeric) -> usize {
    const LIMB: u128 = 1_000_000_000;
    let mut m = n.0.unsigned_abs();
    if m == 0 {
        return 2;
    }
    while m.is_multiple_of(LIMB) {
        m /= LIMB;
    }
    let mut limbs = 0;
    while m > 0 {
        m /= LIMB;
        limbs += 1;
    }
    3 + 4 * limbs
}

/// A PostgreSQL numeric (`numeric_out`'s text): the same limbs as a NUMERIC after 2 bytes of
/// header; zero and NaN take 2. `1` takes 6, `1.5` 10, `12345678901234567890` 14.
fn pg_numeric_bytes(text: &str) -> usize {
    let digits = text.trim_start_matches('-');
    let (whole, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if !whole
        .bytes()
        .chain(frac.bytes())
        .all(|c| c.is_ascii_digit())
    {
        return 2;
    }
    // Pad both parts to whole limbs around the decimal point.
    let lead = (9 - whole.len() % 9) % 9;
    let trail = (9 - frac.len() % 9) % 9;
    let padded: Vec<u8> = std::iter::repeat_n(b'0', lead)
        .chain(whole.bytes())
        .chain(frac.bytes())
        .chain(std::iter::repeat_n(b'0', trail))
        .collect();
    let nonzero: Vec<usize> = padded
        .chunks(9)
        .enumerate()
        .filter(|(_, l)| l.iter().any(|&c| c != b'0'))
        .map(|(i, _)| i)
        .collect();
    match (nonzero.first(), nonzero.last()) {
        (Some(first), Some(last)) => 2 + 4 * (last - first + 1),
        _ => 2,
    }
}

/// A column value's size after its tag byte.
fn value_bytes(v: &Value) -> usize {
    match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int64(i) => varint_len(*i as u64),
        Value::Date(d) => varint_len(i64::from(d.0) as u64),
        Value::Float32(_) | Value::Float64(_) => 8,
        Value::String(s) | Value::Json(s) | Value::PgJsonb(s) => delimited(s.len()),
        Value::Bytes(b) | Value::TokenList(b) => delimited(b.len()),
        Value::PgNumeric(n) => pg_numeric_bytes(n.as_str()),
        Value::Timestamp(ts) => delimited(timestamp_bytes(ts)),
        Value::Numeric(n) => numeric_bytes(n),
        Value::Uuid(_) => delimited(16),
        Value::Interval(_) => delimited(16),
        Value::Array(items) | Value::Struct(items) => {
            delimited(items.iter().map(element_bytes).sum())
        }
    }
}

/// An ARRAY element's size: 1 for NULL or BOOL, 9 for a FLOAT64 and 5 for a FLOAT32 (a FLOAT32
/// column stores 8 bytes); INT64 and DATE take 1 byte from 0 to 246, 5 up to `u32::MAX` and 9
/// otherwise (negative values too). Other elements take what the column value takes.
fn element_bytes(v: &Value) -> usize {
    let int = |i: i64| match i {
        0..=246 => 1,
        247..=0xffff_ffff => 5,
        _ => 9,
    };
    match v {
        Value::Null | Value::Bool(_) => 1,
        Value::Int64(i) => int(*i),
        Value::Date(d) => int(i64::from(d.0)),
        Value::Float64(_) => 9,
        Value::Float32(_) => 5,
        v => value_bytes(v),
    }
}

/// `(size, limit)` when a STRING or BYTES value `v` is longer than a column (or array element) of
/// type `ty` allows; STRING lengths count characters.
fn cell_too_long(ty: &ColumnType, v: &Value) -> Option<(usize, u64)> {
    match (ty, v) {
        (ColumnType::String(n), Value::String(s)) => {
            let limit = n.unwrap_or(MAX_STRING_CHARS);
            if s.len() as u64 <= limit {
                return None;
            }
            let chars = s.chars().count();
            (chars as u64 > limit).then_some((chars, limit))
        }
        (ColumnType::Bytes(n), Value::Bytes(b)) => {
            let limit = n.unwrap_or(MAX_CELL_BYTES as u64);
            (b.len() as u64 > limit).then_some((b.len(), limit))
        }
        _ => None,
    }
}

/// The size production counts for an ARRAY cell of STRING or BYTES elements: the elements' bytes
/// plus 5 per element, 1 per NULL element (fitted to recorded sizes).
fn array_cell_bytes(items: &[Value]) -> Option<usize> {
    items.iter().try_fold(0usize, |n, v| match v {
        Value::Null => Some(n + 1),
        Value::String(s) => Some(n + s.len() + 5),
        Value::Bytes(b) => Some(n + b.len() + 5),
        _ => None,
    })
}

fn too_long(prod: bool, tm: &TableMeta, cm: &ColumnMeta, size: usize, limit: u64) -> Error {
    let what = if prod {
        "this column in this database"
    } else {
        "this column"
    };
    Error::constraint(
        Code::FailedPrecondition,
        format!(
            "New value exceeds the maximum size limit for {what}: {}.{}, size: {size}, limit: {limit}.",
            tm.name, cm.name
        ),
    )
}

fn element_too_long(prod: bool, tm: &TableMeta, cm: &ColumnMeta, size: usize, limit: u64) -> Error {
    if !prod {
        return too_long(false, tm, cm, size, limit);
    }
    Error::constraint(
        Code::FailedPrecondition,
        format!(
            "New value exceeds the maximum size limit for elements in this column in this database: {}.{}, size: {size}, limit: {limit}.",
            tm.name, cm.name
        ),
    )
}

fn row_key_debug(tm: &TableMeta, key_pos: &[Option<usize>], values: &[Value]) -> String {
    let vals: Vec<Value> = key_pos
        .iter()
        .map(|p| p.map_or(Value::Null, |p| values[p].clone()))
        .collect();
    let types: Vec<&ColumnType> = tm.pk.iter().map(|&c| &tm.columns[c].ty).collect();
    key_debug(&vals, &types)
}

/// A NOT NULL column without a DEFAULT that isn't generated: every new row must name it.
fn must_name(cm: &crate::catalog::ColumnMeta) -> bool {
    cm.not_null && !cm.generated && cm.default.is_none()
}

/// Spanner names one column when several break a NOT NULL check: the first by name, ignoring case.
fn first_by_name<'a>(names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    names.min_by(|a, b| {
        a.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
    })
}

/// [`check_not_null_named`] worded as Spanner does.
fn check_not_null_named_prod(tm: &TableMeta, columns: &[usize], kind: WriteKind) -> Result<()> {
    let missing = tm
        .columns
        .iter()
        .enumerate()
        .filter(|&(c, cm)| must_name(cm) && !columns.contains(&c))
        .map(|(_, cm)| cm.name.as_str());
    match first_by_name(missing) {
        Some(name) => Err(Error::constraint(
            Code::FailedPrecondition,
            format!(
                "A {}new row in table {} does not specify a non-null value for these NOT NULL columns: {name}.",
                if kind == WriteKind::InsertOrUpdate {
                    "potentially-"
                } else {
                    ""
                },
                tm.name
            ),
        )),
        None => Ok(()),
    }
}

/// A NULL written to a NOT NULL column, checked before the other values as Spanner does.
fn check_no_nulls_prod(tm: &TableMeta, columns: &[usize], values: &[Value]) -> Result<()> {
    let nulls = columns
        .iter()
        .zip(values)
        .filter(|&(&c, v)| v.is_null() && tm.columns[c].not_null)
        .map(|(&c, _)| tm.columns[c].name.as_str());
    match first_by_name(nulls) {
        Some(name) => Err(null_in_not_null_prod(tm, name)),
        None => Ok(()),
    }
}

fn null_in_not_null_prod(tm: &TableMeta, column: &str) -> Error {
    // A queue's DeliverTime set to NULL fails Cloud Spanner's request validation.
    if tm.queue
        && tm
            .columns
            .last()
            .is_some_and(|c| c.name.eq_ignore_ascii_case(column))
    {
        return Error::invalid_argument("Request contains an invalid argument.");
    }
    Error::constraint(
        Code::FailedPrecondition,
        format!("{column} must not be NULL in table {}.", tm.name),
    )
}

/// A new row must name every NOT NULL column that has no DEFAULT and isn't generated.
fn check_not_null_named(tm: &TableMeta, columns: &[usize]) -> Result<()> {
    for (c, cm) in tm.columns.iter().enumerate() {
        if must_name(cm) && !columns.contains(&c) {
            return Err(Error::constraint(
                Code::FailedPrecondition,
                format!(
                    "A new row in table {} does not specify a non-null value for NOT NULL column: {}",
                    tm.name, cm.name
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod row_size_tests {
    use super::*;
    use crate::value::{Date, Numeric, Timestamp};

    /// Value sizes (after the tag byte) measured at the row limit on Cloud Spanner.
    #[test]
    fn value_sizes_match_cloud_spanner() {
        let num = |s: &str| value_bytes(&Value::Numeric(Numeric::parse(s).unwrap()));
        for (s, n) in [
            ("0", 2),
            ("1", 7),
            ("0.000000001", 7),
            ("123456789", 7),
            ("1e27", 7),
            ("1234567890", 11),
            ("-1.5", 11),
            ("1000000000.5", 15),
            ("12345678901234567890", 15),
            ("99999999999999999999999999999.999999999", 23),
        ] {
            assert_eq!(num(s), n, "NUMERIC {s}");
        }
        for (s, n) in [
            ("0", 2),
            ("NaN", 2),
            ("1", 6),
            ("1.5", 10),
            ("12345678901234567890", 14),
            ("1.123456789012345678", 14),
        ] {
            assert_eq!(pg_numeric_bytes(s), n, "PG numeric {s}");
        }
        let ints =
            |v: &[i64]| value_bytes(&Value::Array(v.iter().map(|&i| Value::Int64(i)).collect()));
        for (v, n) in [
            (&[1, 2][..], 3),
            (&[246], 2),
            (&[247], 6),
            (&[4294967295], 6),
            (&[4294967296], 10),
            (&[-1], 10),
            (&[300, 1], 7),
        ] {
            assert_eq!(ints(v), n, "ARRAY<INT64> {v:?}");
        }
        assert_eq!(value_bytes(&Value::Int64(-1)), 10);
        assert_eq!(value_bytes(&Value::Date(Date(18262))), 3);
        let ts = |secs, nanos| Value::Timestamp(Timestamp { secs, nanos });
        assert_eq!(value_bytes(&ts(1577836800, 0)), 7);
        assert_eq!(value_bytes(&ts(0, 0)), 1);
        assert_eq!(value_bytes(&ts(1577836800, 123456789)), 12);
        assert_eq!(value_bytes(&Value::Array([Value::Float32(1.5)].into())), 6);
        assert_eq!(value_bytes(&Value::Uuid(0)), 17);
    }
}
