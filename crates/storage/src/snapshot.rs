//! Snapshot files: every instance and database (schema + rows), compact binary, zstd compressed.
//!
//! Layout: `MAGIC`, then a zstd stream of: format version, instances, and per database its schema
//! (GetDatabaseDdl statements, `Schema::to_ddl_snapshot`; from version 2 preceded by its proto
//! bundle, whose descriptors the statements don't carry) and each table's rows keyed by column
//! name (so column order changes stay loadable). From version 3 a dialect byte comes first; a
//! PostgreSQL schema is the bytes of [`crate::pg::PgDdl::encode`] instead of bundle and statements.
//! From version 4 the database's sequence counters follow its rows (key and next counter, see
//! [`crate::sequence`]); a database from an older file starts with none, as if no sequence had
//! been used. Indexes are rebuilt on load. From version 6 the database's change log follows
//! (see [`ChangeLogImage`]), so change stream reads and partition tokens carry across a save and
//! load; a database from an older file starts its change log when loaded. From version 7 a
//! PostgreSQL schema is followed by its oids ([`spanbolt_ddl::PgOids`]), so they survive the replay
//! of its DDL; an older file numbers them again from the DDL.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use spanbolt_ddl::protos::ProtoKind;
use std::collections::BTreeMap;

use spanbolt_ddl::{ColumnNumbers, Dialect, OidMap, PgOids, ProtoBundle, Schema, Statement};

use crate::catalog::{Catalog, TableId};
use crate::error::{Error, Result};
use crate::key::{Key, encode_key};
use crate::state::{DbState, Row, RowChange, RowMap, RowNote};
use crate::value::{Date, Interval, Numeric, PgNumeric, Timestamp, Value};

const MAGIC: &[u8; 8] = b"SPANBOLT";
/// Version 2 added the proto bundle, version 3 the database dialect, version 4 sequence counters,
/// version 5 PostgreSQL's numeric and jsonb values (tags 16 and 17), version 6 the change log,
/// version 7 a PostgreSQL database's oids; older files still load (as GoogleSQL databases before
/// version 3, without counters before version 4, without a change log before version 6, with oids
/// renumbered from the DDL before version 7).
const FORMAT_VERSION: u32 = 7;

#[derive(Debug, Clone, Default)]
pub struct InstanceImage {
    pub name: String,
    pub config: String,
    pub display_name: String,
    pub node_count: i32,
    pub processing_units: i32,
    pub labels: Vec<(String, String)>,
    pub databases: Vec<DatabaseImage>,
}

#[derive(Debug, Clone)]
pub struct DatabaseImage {
    pub name: String,
    pub commit_ts: Timestamp,
    pub state: Arc<DbState>,
    /// Sequence counters ([`crate::sequence::Sequences::entries`]).
    pub sequences: Vec<(String, i64)>,
    /// The change log, up to `commit_ts`; `None` from a file before version 6.
    pub changes: Option<ChangeLogImage>,
}

/// A database's change log for change stream reads (`spanbolt_txn::ChangeLog`).
#[derive(Debug, Clone, Default)]
pub struct ChangeLogImage {
    /// When the log started keeping changes; partition tokens name the database by it.
    pub since: Timestamp,
    /// The server transaction id of the next commit with changes.
    pub next_txn: u64,
    /// The newest commit dropped inside the retention period to stay within the byte budget.
    pub pruned: Option<Timestamp>,
    /// When each change stream (by lower-case name) was created, if after `since`.
    pub streams: Vec<(String, Timestamp)>,
    /// Oldest first.
    pub commits: Vec<CommitImage>,
}

/// The changes of one commit (`spanbolt_txn::CommitChanges`).
#[derive(Debug, Clone)]
pub struct CommitImage {
    pub ts: Timestamp,
    pub txn: u64,
    /// The schema and catalog the commit applied to.
    pub schema: Arc<Schema>,
    pub catalog: Arc<Catalog>,
    pub rows: Vec<RowChange>,
    /// The transaction's marks as bits (`spanbolt_txn::TxnMarks::bits`).
    pub marks: u8,
}

fn io_err(e: std::io::Error) -> Error {
    Error::internal(format!("snapshot I/O error: {e}"))
}

fn corrupt() -> Error {
    Error::failed_precondition("Snapshot file is corrupt or truncated")
}

pub fn save(path: &Path, instances: &[InstanceImage]) -> Result<u64> {
    let tmp = path.with_extension("tmp");
    let file = std::fs::File::create(&tmp).map_err(io_err)?;
    let mut w = std::io::BufWriter::new(file);
    write_to(&mut w, instances)?;
    w.flush().map_err(io_err)?;
    drop(w);
    std::fs::rename(&tmp, path).map_err(io_err)?;
    Ok(std::fs::metadata(path).map_err(io_err)?.len())
}

pub fn load(path: &Path) -> Result<Vec<InstanceImage>> {
    let file = std::fs::File::open(path).map_err(io_err)?;
    read_from(std::io::BufReader::new(file))
}

pub fn write_to<W: Write>(mut w: W, instances: &[InstanceImage]) -> Result<()> {
    w.write_all(MAGIC).map_err(io_err)?;
    let mut z = zstd::stream::Encoder::new(w, 3).map_err(io_err)?;
    let mut e = Enc {
        buf: Vec::with_capacity(1 << 16),
    };
    e.u32(FORMAT_VERSION);
    e.len(instances.len());
    for inst in instances {
        e.str(&inst.name);
        e.str(&inst.config);
        e.str(&inst.display_name);
        e.i64(inst.node_count as i64);
        e.i64(inst.processing_units as i64);
        e.pairs(&inst.labels);
        e.len(inst.databases.len());
        for db in &inst.databases {
            e.str(&db.name);
            e.ts(db.commit_ts);
            e.schema(&db.state.schema)?;
            let cat = &db.state.catalog;
            e.len(cat.tables.len());
            for (t, tm) in cat.tables.iter().enumerate() {
                e.str(&tm.name);
                e.len(tm.columns.len());
                for c in &tm.columns {
                    e.str(&c.name);
                }
                let rows = db.state.rows(t);
                e.len(rows.len());
                for (_, row) in rows.iter() {
                    for v in row.iter() {
                        e.value(v);
                    }
                    if e.buf.len() > 1 << 20 {
                        z.write_all(&e.buf).map_err(io_err)?;
                        e.buf.clear();
                    }
                }
            }
            e.len(db.sequences.len());
            for (k, v) in &db.sequences {
                e.str(k);
                e.i64(*v);
            }
            match &db.changes {
                None => e.byte(0),
                Some(log) => {
                    e.byte(1);
                    e.change_log(log, &db.state)?;
                }
            }
        }
    }
    z.write_all(&e.buf).map_err(io_err)?;
    z.finish().map_err(io_err)?.flush().map_err(io_err)?;
    Ok(())
}

pub fn read_from<R: Read>(mut r: R) -> Result<Vec<InstanceImage>> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).map_err(|_| corrupt())?;
    if &magic != MAGIC {
        return Err(Error::failed_precondition("Not a spanbolt snapshot file"));
    }
    let mut data = Vec::new();
    zstd::stream::Decoder::new(r)
        .map_err(io_err)?
        .read_to_end(&mut data)
        .map_err(|_| corrupt())?;
    let mut d = Dec { buf: &data, pos: 0 };
    let version = d.u32()?;
    if !(1..=FORMAT_VERSION).contains(&version) {
        return Err(Error::failed_precondition(format!(
            "Unsupported snapshot format version {version}"
        )));
    }
    let n = d.len()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let mut inst = InstanceImage {
            name: d.str()?,
            config: d.str()?,
            display_name: d.str()?,
            node_count: d.i64()? as i32,
            processing_units: d.i64()? as i32,
            labels: d.pairs()?,
            databases: Vec::new(),
        };
        for _ in 0..d.len()? {
            let name = d.str()?;
            let commit_ts = d.ts()?;
            let sch = d.schema(version)?;
            let mut state = DbState::new(sch)?;
            for _ in 0..d.len()? {
                let tname = d.str()?;
                let ncols = d.len()?;
                let mut names = Vec::with_capacity(ncols);
                for _ in 0..ncols {
                    names.push(d.str()?);
                }
                let tid = state.catalog.table_id(&tname).ok_or_else(corrupt)?;
                let tm = state.catalog.table(tid).clone();
                let mapping: Vec<Option<usize>> = names.iter().map(|n| tm.column(n)).collect();
                let nrows = d.len()?;
                let mut map = RowMap::new();
                let mut key_vals = Vec::with_capacity(tm.pk.len());
                for _ in 0..nrows {
                    let mut row = vec![Value::Null; tm.columns.len()];
                    for m in &mapping {
                        let v = d.value()?;
                        if let Some(i) = m {
                            row[*i] = v;
                        }
                    }
                    key_vals.clear();
                    key_vals.extend(tm.pk.iter().map(|&c| row[c].clone()));
                    let key = encode_key(&key_vals, &tm.pk_order)?;
                    map.insert(Arc::from(key), Row::from(row));
                }
                state.tables.set(tid, map);
            }
            state.rebuild_indexes()?;
            let mut sequences = Vec::new();
            if version >= 4 {
                for _ in 0..d.len()? {
                    sequences.push((d.str()?, d.i64()?));
                }
            }
            let state = Arc::new(state);
            let changes = if version >= 6 && d.bool()? {
                Some(d.change_log(version, &state)?)
            } else {
                None
            };
            inst.databases.push(DatabaseImage {
                name,
                commit_ts,
                state,
                sequences,
                changes,
            });
        }
        out.push(inst);
    }
    Ok(out)
}

struct Enc {
    buf: Vec<u8>,
}

impl Enc {
    fn oid_map(&mut self, m: &OidMap) {
        self.u32(m.next);
        self.len(m.oids.len());
        for (k, v) in &m.oids {
            self.str(k);
            self.u32(*v);
        }
    }
    fn pg_oids(&mut self, o: &PgOids) {
        self.oid_map(&o.emulator);
        self.oid_map(&o.spanner);
        self.len(o.columns.len());
        for (t, c) in &o.columns {
            self.str(t);
            self.u32(c.next);
            self.len(c.columns.len());
            for (k, v) in &c.columns {
                self.str(k);
                self.u32(*v);
            }
            self.len(c.children.len());
            for k in &c.children {
                self.str(k);
            }
        }
    }
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }
    fn len(&mut self, n: usize) {
        self.varint(n as u64);
    }
    fn byte(&mut self, b: u8) {
        self.buf.push(b);
    }
    fn u32(&mut self, v: u32) {
        self.varint(v as u64);
    }
    fn i64(&mut self, v: i64) {
        self.varint(((v << 1) ^ (v >> 63)) as u64);
    }
    fn bytes(&mut self, b: &[u8]) {
        self.len(b.len());
        self.buf.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn ts(&mut self, t: Timestamp) {
        self.i64(t.secs);
        self.u32(t.nanos);
    }
    /// A schema: dialect byte, then for GoogleSQL its proto bundle and GetDatabaseDdl
    /// statements, for PostgreSQL [`crate::pg::PgDdl::encode`]'s bytes.
    fn schema(&mut self, s: &Schema) -> Result<()> {
        match s.dialect {
            Dialect::GoogleSql => {
                self.byte(0);
                self.bundle(s.proto_bundle.as_ref());
                self.strs(&s.to_ddl_snapshot());
            }
            Dialect::PostgreSql => {
                self.byte(1);
                self.bytes(&crate::pg::pg_ddl()?.encode(s));
                self.pg_oids(&s.pg_oids);
            }
        }
        Ok(())
    }
    /// A catalog's tables and their columns by name, so rows stay loadable however the schema
    /// rebuilds them.
    fn layout(&mut self, cat: &Catalog) {
        self.len(cat.tables.len());
        for tm in &cat.tables {
            self.str(&tm.name);
            self.len(tm.columns.len());
            for c in &tm.columns {
                self.str(&c.name);
            }
        }
    }
    fn row(&mut self, r: Option<&Row>) {
        match r {
            None => self.byte(0),
            Some(r) => {
                self.byte(1);
                for v in r.iter() {
                    self.value(v);
                }
            }
        }
    }
    /// A change log: its header, the schemas its commits applied to (index 0 is `db`'s own,
    /// which isn't repeated), then the commits.
    fn change_log(&mut self, log: &ChangeLogImage, db: &DbState) -> Result<()> {
        self.ts(log.since);
        self.varint(log.next_txn);
        match log.pruned {
            None => self.byte(0),
            Some(t) => {
                self.byte(1);
                self.ts(t);
            }
        }
        self.len(log.streams.len());
        for (name, t) in &log.streams {
            self.str(name);
            self.ts(*t);
        }
        let mut schemas: Vec<(&Arc<Schema>, &Catalog)> = vec![(&db.schema, &db.catalog)];
        let mut index = Vec::with_capacity(log.commits.len());
        for c in &log.commits {
            let i = match schemas.iter().position(|(s, _)| Arc::ptr_eq(s, &c.schema)) {
                Some(i) => i,
                None => {
                    schemas.push((&c.schema, &c.catalog));
                    schemas.len() - 1
                }
            };
            index.push(i);
        }
        self.len(schemas.len() - 1);
        for (s, cat) in &schemas[1..] {
            self.schema(s)?;
            self.layout(cat);
        }
        self.layout(&db.catalog);
        self.len(log.commits.len());
        for (c, &si) in log.commits.iter().zip(&index) {
            self.ts(c.ts);
            self.varint(c.txn);
            self.len(si);
            self.byte(c.marks);
            self.len(c.rows.len());
            for r in &c.rows {
                self.len(r.table);
                self.bytes(&r.key);
                self.row(r.old.as_ref());
                self.row(r.new.as_ref());
                self.len(r.note.columns.len());
                for &col in &r.note.columns {
                    self.len(col);
                }
                self.byte(
                    r.note.replaced as u8 | (r.note.dml as u8) << 1 | (r.note.deleted as u8) << 2,
                );
            }
        }
        Ok(())
    }
    fn pairs(&mut self, p: &[(String, String)]) {
        self.len(p.len());
        for (a, b) in p {
            self.str(a);
            self.str(b);
        }
    }
    /// A proto bundle: present flag, descriptors, then each type with its kind and, for an
    /// enum, its numbers.
    fn bundle(&mut self, b: Option<&ProtoBundle>) {
        let Some(b) = b else {
            self.len(0);
            return;
        };
        self.len(1);
        self.bytes(&b.descriptors);
        self.len(b.types.len());
        for (name, kind) in &b.types {
            self.str(name);
            match kind {
                ProtoKind::Message => self.len(0),
                ProtoKind::Enum => {
                    self.len(1);
                    let numbers = b.enum_numbers.get(name).map(|n| &n[..]).unwrap_or_default();
                    self.len(numbers.len());
                    for &n in numbers {
                        self.i64(n.into());
                    }
                }
            }
        }
    }

    fn strs(&mut self, v: &[String]) {
        self.len(v.len());
        for s in v {
            self.str(s);
        }
    }
    fn value(&mut self, v: &Value) {
        match v {
            Value::Null => self.buf.push(0),
            Value::Bool(b) => self.buf.extend_from_slice(&[1, *b as u8]),
            Value::Int64(i) => {
                self.buf.push(2);
                self.i64(*i);
            }
            Value::Float32(f) => {
                self.buf.push(3);
                self.buf.extend_from_slice(&f.to_le_bytes());
            }
            Value::Float64(f) => {
                self.buf.push(4);
                self.buf.extend_from_slice(&f.to_le_bytes());
            }
            Value::Numeric(n) => {
                self.buf.push(5);
                self.buf.extend_from_slice(&n.0.to_le_bytes());
            }
            Value::String(s) => {
                self.buf.push(6);
                self.str(s);
            }
            Value::Bytes(b) => {
                self.buf.push(7);
                self.bytes(b);
            }
            Value::Date(d) => {
                self.buf.push(8);
                self.i64(d.0 as i64);
            }
            Value::Timestamp(t) => {
                self.buf.push(9);
                self.i64(t.secs);
                self.u32(t.nanos);
            }
            Value::Json(s) => {
                self.buf.push(10);
                self.str(s);
            }
            Value::Interval(iv) => {
                self.buf.push(11);
                self.i64(iv.months as i64);
                self.i64(iv.days as i64);
                self.buf.extend_from_slice(&iv.nanos.to_le_bytes());
            }
            Value::Uuid(u) => {
                self.buf.push(12);
                self.buf.extend_from_slice(&u.to_le_bytes());
            }
            Value::TokenList(b) => {
                self.buf.push(13);
                self.bytes(b);
            }
            Value::PgNumeric(n) => {
                self.buf.push(16);
                self.str(n.as_str());
            }
            Value::PgJsonb(s) => {
                self.buf.push(17);
                self.str(s);
            }
            Value::Array(items) | Value::Struct(items) => {
                self.buf
                    .push(if matches!(v, Value::Array(_)) { 14 } else { 15 });
                self.len(items.len());
                for i in items.iter() {
                    self.value(i);
                }
            }
        }
    }
}

/// Where a saved table's columns land in the loaded catalog.
struct Layout {
    table: TableId,
    columns: Vec<Option<usize>>,
    width: usize,
}

struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Dec<'_> {
    fn oid_map(&mut self) -> Result<OidMap> {
        let next = self.u32()?;
        let mut oids = BTreeMap::new();
        for _ in 0..self.len()? {
            oids.insert(self.str()?, self.u32()?);
        }
        Ok(OidMap {
            next,
            oids,
            ..OidMap::default()
        })
    }
    fn pg_oids(&mut self) -> Result<PgOids> {
        let emulator = self.oid_map()?;
        let spanner = self.oid_map()?;
        let mut columns = BTreeMap::new();
        for _ in 0..self.len()? {
            let table = self.str()?;
            let next = self.u32()?;
            let mut numbers = ColumnNumbers {
                next,
                ..ColumnNumbers::default()
            };
            for _ in 0..self.len()? {
                numbers.columns.insert(self.str()?, self.u32()?);
            }
            for _ in 0..self.len()? {
                numbers.children.insert(self.str()?);
            }
            columns.insert(table, numbers);
        }
        Ok(PgOids {
            emulator,
            spanner,
            columns,
        })
    }
    fn byte(&mut self) -> Result<u8> {
        let b = *self.buf.get(self.pos).ok_or_else(corrupt)?;
        self.pos += 1;
        Ok(b)
    }
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.buf.len())
            .ok_or_else(corrupt)?;
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| corrupt())
    }
    fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return Ok(v);
            }
        }
        Err(corrupt())
    }
    fn len(&mut self) -> Result<usize> {
        let n = self.varint()? as usize;
        if n > self.buf.len() * 8 + 1024 {
            return Err(corrupt());
        }
        Ok(n)
    }
    fn u32(&mut self) -> Result<u32> {
        u32::try_from(self.varint()?).map_err(|_| corrupt())
    }
    fn i64(&mut self) -> Result<i64> {
        let v = self.varint()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    fn bool(&mut self) -> Result<bool> {
        Ok(self.byte()? != 0)
    }
    fn bytes(&mut self) -> Result<&[u8]> {
        let n = self.len()?;
        self.take(n)
    }
    fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| corrupt())
    }
    fn ts(&mut self) -> Result<Timestamp> {
        Ok(Timestamp {
            secs: self.i64()?,
            nanos: self.u32()?,
        })
    }
    fn schema(&mut self, version: u32) -> Result<Schema> {
        let dialect = if version >= 3 { self.byte()? } else { 0 };
        match dialect {
            0 => {
                let bundle = if version >= 2 { self.bundle()? } else { None };
                schema_with_bundle(bundle, &self.strs()?)
            }
            1 => {
                let mut sch = crate::pg::pg_ddl()?.decode(self.bytes()?)?;
                // Replaying the DDL numbers it as one statement per batch; the oids the database
                // had come with the snapshot.
                if version >= 7 {
                    sch.pg_oids = self.pg_oids()?;
                }
                Ok(sch)
            }
            _ => Err(corrupt()),
        }
    }
    /// Reads [`Enc::layout`] and maps it onto `cat`.
    fn layout(&mut self, cat: &Catalog) -> Result<Vec<Layout>> {
        let n = self.len()?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let name = self.str()?;
            let table = cat.table_id(&name).ok_or_else(corrupt)?;
            let tm = cat.table(table);
            let ncols = self.len()?;
            let mut columns = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                columns.push(tm.column(&self.str()?));
            }
            out.push(Layout {
                table,
                columns,
                width: tm.columns.len(),
            });
        }
        Ok(out)
    }
    fn row(&mut self, l: &Layout) -> Result<Option<Row>> {
        if !self.bool()? {
            return Ok(None);
        }
        let mut row = vec![Value::Null; l.width];
        for m in &l.columns {
            let v = self.value()?;
            if let Some(i) = m {
                row[*i] = v;
            }
        }
        Ok(Some(Row::from(row)))
    }
    fn change_log(&mut self, version: u32, db: &DbState) -> Result<ChangeLogImage> {
        let since = self.ts()?;
        let next_txn = self.varint()?;
        let pruned = if self.bool()? { Some(self.ts()?) } else { None };
        let mut streams = Vec::new();
        for _ in 0..self.len()? {
            streams.push((self.str()?, self.ts()?));
        }
        let mut schemas = Vec::new();
        for _ in 0..self.len()? {
            let schema = self.schema(version)?;
            let catalog = Arc::new(Catalog::build(&schema)?);
            let layout = self.layout(&catalog)?;
            schemas.push((Arc::new(schema), catalog, layout));
        }
        let own = self.layout(&db.catalog)?;
        schemas.insert(0, (db.schema.clone(), db.catalog.clone(), own));
        let n = self.len()?;
        let mut commits = Vec::with_capacity(n);
        for _ in 0..n {
            let ts = self.ts()?;
            let txn = self.varint()?;
            let (schema, catalog, layout) = schemas.get(self.len()?).ok_or_else(corrupt)?;
            let marks = self.byte()?;
            let nrows = self.len()?;
            let mut rows = Vec::with_capacity(nrows);
            for _ in 0..nrows {
                let l = layout.get(self.len()?).ok_or_else(corrupt)?;
                let key = Key::from(self.bytes()?);
                let old = self.row(l)?;
                let new = self.row(l)?;
                let mut columns = Vec::new();
                for _ in 0..self.len()? {
                    let c = self.len()?;
                    if let Some(Some(i)) = l.columns.get(c) {
                        columns.push(*i);
                    }
                }
                let flags = self.byte()?;
                rows.push(RowChange {
                    table: l.table,
                    key,
                    old,
                    new,
                    note: RowNote {
                        columns,
                        replaced: flags & 1 != 0,
                        dml: flags & 2 != 0,
                        deleted: flags & 4 != 0,
                    },
                });
            }
            rows.sort_by(|a, b| (a.table, &a.key).cmp(&(b.table, &b.key)));
            commits.push(CommitImage {
                ts,
                txn,
                schema: schema.clone(),
                catalog: catalog.clone(),
                rows,
                marks,
            });
        }
        Ok(ChangeLogImage {
            since,
            next_txn,
            pruned,
            streams,
            commits,
        })
    }
    fn pairs(&mut self) -> Result<Vec<(String, String)>> {
        let n = self.len()?;
        (0..n).map(|_| Ok((self.str()?, self.str()?))).collect()
    }
    fn bundle(&mut self) -> Result<Option<ProtoBundle>> {
        if self.len()? == 0 {
            return Ok(None);
        }
        let descriptors = Arc::new(self.bytes()?.to_vec());
        let mut types = std::collections::BTreeMap::new();
        let mut enum_numbers = std::collections::BTreeMap::new();
        for _ in 0..self.len()? {
            let name = self.str()?;
            let kind = match self.len()? {
                0 => ProtoKind::Message,
                1 => {
                    let mut numbers = Vec::new();
                    for _ in 0..self.len()? {
                        numbers.push(i32::try_from(self.i64()?).map_err(|_| corrupt())?);
                    }
                    enum_numbers.insert(name.clone(), Arc::from(numbers));
                    ProtoKind::Enum
                }
                _ => return Err(corrupt()),
            };
            types.insert(name, kind);
        }
        Ok(Some(ProtoBundle {
            types,
            descriptors,
            enum_numbers,
        }))
    }

    fn strs(&mut self) -> Result<Vec<String>> {
        let n = self.len()?;
        (0..n).map(|_| self.str()).collect()
    }
    fn value(&mut self) -> Result<Value> {
        Ok(match self.byte()? {
            0 => Value::Null,
            1 => Value::Bool(self.bool()?),
            2 => Value::Int64(self.i64()?),
            3 => Value::Float32(f32::from_le_bytes(self.arr()?)),
            4 => Value::Float64(f64::from_le_bytes(self.arr()?)),
            5 => Value::Numeric(Numeric(i128::from_le_bytes(self.arr()?))),
            6 => Value::String(Arc::from(
                std::str::from_utf8(self.bytes()?).map_err(|_| corrupt())?,
            )),
            7 => Value::Bytes(Arc::from(self.bytes()?)),
            8 => Value::Date(Date(self.i64()? as i32)),
            9 => Value::Timestamp(Timestamp {
                secs: self.i64()?,
                nanos: self.u32()?,
            }),
            10 => Value::Json(Arc::from(
                std::str::from_utf8(self.bytes()?).map_err(|_| corrupt())?,
            )),
            11 => Value::Interval(Interval {
                months: self.i64()? as i32,
                days: self.i64()? as i32,
                nanos: i128::from_le_bytes(self.arr()?),
            }),
            12 => Value::Uuid(u128::from_le_bytes(self.arr()?)),
            13 => Value::TokenList(Arc::from(self.bytes()?)),
            t @ (14 | 15) => {
                let n = self.len()?;
                let items: Vec<Value> = (0..n).map(|_| self.value()).collect::<Result<_>>()?;
                if t == 14 {
                    Value::Array(Arc::from(items))
                } else {
                    Value::Struct(Arc::from(items))
                }
            }
            16 => Value::PgNumeric(PgNumeric::from_normalized(Arc::from(
                std::str::from_utf8(self.bytes()?).map_err(|_| corrupt())?,
            ))),
            17 => Value::PgJsonb(Arc::from(
                std::str::from_utf8(self.bytes()?).map_err(|_| corrupt())?,
            )),
            _ => return Err(corrupt()),
        })
    }
}

/// Rebuilds a schema from its GetDatabaseDdl statements.
pub fn schema_from_ddl(statements: &[String]) -> Result<Schema> {
    schema_with_bundle(None, statements)
}

/// [`schema_from_ddl`] with the proto bundle the statements' `CREATE PROTO BUNDLE` stands for.
fn schema_with_bundle(bundle: Option<ProtoBundle>, statements: &[String]) -> Result<Schema> {
    let mut schema = Schema {
        proto_bundle: bundle,
        ..Schema::default()
    };
    for sql in statements {
        let stmt = spanbolt_ddl::parse_statement(sql).map_err(|e| {
            Error::failed_precondition(format!(
                "Snapshot schema statement does not parse: {e}: {sql}"
            ))
        })?;
        if matches!(stmt, Statement::CreateProtoBundle { .. }) && schema.proto_bundle.is_some() {
            continue;
        }
        // The more lenient rules, so a schema the emulator-compat server accepted loads back.
        schema.apply_emulator_compat(&stmt)?;
    }
    Ok(schema)
}
