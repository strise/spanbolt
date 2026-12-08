//! Data changes kept per commit for change stream reads (#278).
//!
//! A commit to a database with change streams keeps, for every row of a tracked table it changed,
//! the row before and after and a [`RowNote`]. Records are rendered from these per stream when a
//! stream is read, against the schema the commit applied to. A database without change streams
//! keeps nothing and pays one `Option` check per commit.
//!
//! Memory is bounded twice: entries older than the longest `retention_period` of the streams are
//! dropped, and so are the oldest entries once their estimated size passes a byte budget
//! (`--change-stream-memory-mb`). Production never drops records inside the retention period, so
//! the budget prune warns; a read that starts before what was dropped fails as too old.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use spanbolt_ddl::Schema;
pub use spanbolt_storage::RowChange;
use spanbolt_storage::snapshot::{ChangeLogImage, CommitImage};
use spanbolt_storage::{
    Catalog, ChangeTracking, DbState, Key, Row, RowNotes, TableId, Target, Timestamp, Value,
};

/// The default byte budget of one database's change log.
pub const DEFAULT_CHANGE_LOG_BYTES: usize = 256 << 20;

/// What change streams need to know of a transaction beyond its rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxnMarks {
    /// Sent with `exclude_txn_from_change_streams`: streams with `allow_txn_exclusion` skip it.
    pub exclude_from_change_streams: bool,
    /// A partitioned DML transaction (production tags its records).
    pub partitioned_dml: bool,
    /// A row deletion policy's deletes (TTL): a system transaction, which streams with
    /// `exclude_ttl_deletes` skip.
    pub ttl: bool,
}

impl TxnMarks {
    /// As saved in snapshots.
    pub fn bits(self) -> u8 {
        let TxnMarks {
            exclude_from_change_streams,
            partitioned_dml,
            ttl,
        } = self;
        exclude_from_change_streams as u8 | (partitioned_dml as u8) << 1 | (ttl as u8) << 2
    }

    pub fn from_bits(b: u8) -> TxnMarks {
        TxnMarks {
            exclude_from_change_streams: b & 1 != 0,
            partitioned_dml: b & 2 != 0,
            ttl: b & 4 != 0,
        }
    }
}

/// The changes of one commit.
#[derive(Debug)]
pub struct CommitChanges {
    pub ts: Timestamp,
    /// Numbers the database's commits with changes, from 1: the server transaction id.
    pub txn: u64,
    /// The schema and storage catalog the commit applied to.
    pub schema: Arc<Schema>,
    pub catalog: Arc<Catalog>,
    /// By table id, then key.
    pub rows: Vec<RowChange>,
    pub marks: TxnMarks,
    bytes: usize,
}

/// The changes of a database's recent commits, oldest first.
#[derive(Debug)]
pub struct ChangeLog {
    entries: VecDeque<Arc<CommitChanges>>,
    bytes: usize,
    budget: usize,
    /// The newest commit dropped to stay within the budget while still inside the retention
    /// period: a read must start after it.
    pruned: Option<Timestamp>,
    warned: bool,
    next_txn: u64,
    /// When the log started keeping changes: the database's creation, clone or load. Nothing
    /// before it can be read. Also names the database's incarnation in partition tokens.
    floor: Timestamp,
    /// When each change stream (by lower-case name) was created, if after `floor`.
    streams: HashMap<String, Timestamp>,
    /// How long a change stream partition lasts before it splits, merges or moves, as the
    /// emulator's churning does; `None`: partitions never end.
    churn: Option<Duration>,
}

impl ChangeLog {
    pub fn new(budget: usize) -> ChangeLog {
        ChangeLog {
            entries: VecDeque::new(),
            bytes: 0,
            budget,
            pruned: None,
            warned: false,
            next_txn: 1,
            floor: Timestamp::from_nanos(0),
            streams: HashMap::new(),
            churn: None,
        }
    }

    /// How long a partition lasts before it churns, if partitions churn.
    pub fn churn(&self) -> Option<Duration> {
        self.churn
    }

    pub(crate) fn set_churn(&mut self, every: Option<Duration>) {
        self.churn = every.filter(|d| !d.is_zero());
    }

    pub fn budget(&self) -> usize {
        self.budget
    }

    pub(crate) fn set_budget(&mut self, bytes: usize) {
        self.budget = bytes;
        self.prune_budget();
    }

    /// Starts the log at `ts`: the database was created, cloned or loaded then.
    pub(crate) fn start_at(&mut self, ts: Timestamp) {
        self.floor = ts;
    }

    /// When the log started keeping changes (the database's creation, clone or load): reads
    /// can't start before it, and partition tokens name the database's incarnation by it.
    pub fn since(&self) -> Timestamp {
        self.floor
    }

    /// When the change stream `name` started recording: its creation, or [`ChangeLog::since`]
    /// for a stream older than the log.
    pub fn stream_created(&self, name: &str) -> Timestamp {
        self.streams
            .get(&name.to_ascii_lowercase())
            .copied()
            .unwrap_or(self.floor)
            .max(self.floor)
    }

    /// Notes the change streams a schema change at `ts` created or dropped.
    pub(crate) fn streams_changed(&mut self, before: &Schema, after: &Schema, ts: Timestamp) {
        let names = |s: &Schema| -> HashSet<String> {
            s.opaque
                .iter()
                .filter(|o| o.kind.eq_ignore_ascii_case("CHANGE STREAM"))
                .map(|o| o.name.to_ascii_lowercase())
                .collect()
        };
        let (old, new) = (names(before), names(after));
        self.streams.retain(|n, _| new.contains(n));
        for n in new.difference(&old) {
            self.streams.insert(n.clone(), ts);
        }
    }

    /// Keeps the changes a commit made at `ts` from `before` to `after`, given the keys it wrote
    /// and its notes, then prunes past `tracking`'s retention and the budget. `marks`: the
    /// transaction's marks.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        ts: Timestamp,
        before: &DbState,
        after: &DbState,
        written: &[(Target, Key)],
        mut notes: RowNotes,
        tracking: &ChangeTracking,
        marks: TxnMarks,
    ) {
        let mut seen: HashSet<(TableId, &Key)> = HashSet::new();
        let mut rows: Vec<RowChange> = Vec::new();
        for (target, key) in written {
            let Target::Table(t) = *target else {
                continue;
            };
            if !tracking.tracks(t) || !seen.insert((t, key)) {
                continue;
            }
            let old = before.tables[t].get(key).cloned();
            let new = after.tables[t].get(key).cloned();
            match (&old, &new) {
                (None, None) => continue,
                (Some(o), Some(n)) if Arc::ptr_eq(o, n) => continue,
                _ => {}
            }
            let note = notes.remove(&(t, key.clone())).unwrap_or_default();
            rows.push(RowChange {
                table: t,
                key: key.clone(),
                old,
                new,
                note,
            });
        }
        let now = ts;
        self.prune_retention(now, tracking.retention);
        if rows.is_empty() {
            return;
        }
        rows.sort_by(|a, b| (a.table, &a.key).cmp(&(b.table, &b.key)));
        let bytes = rows.iter().map(row_change_bytes).sum::<usize>() + 128;
        let txn = self.next_txn;
        self.next_txn += 1;
        self.entries.push_back(Arc::new(CommitChanges {
            ts,
            txn,
            schema: before.schema.clone(),
            catalog: before.catalog.clone(),
            rows,
            marks,
            bytes,
        }));
        self.bytes += bytes;
        self.prune_budget();
    }

    /// The log's commits up to `upto`, for a snapshot.
    pub fn image(&self, upto: Timestamp) -> ChangeLogImage {
        let mut streams: Vec<(String, Timestamp)> =
            self.streams.iter().map(|(n, t)| (n.clone(), *t)).collect();
        streams.sort();
        ChangeLogImage {
            since: self.floor,
            next_txn: self.next_txn,
            pruned: self.pruned,
            streams,
            commits: self
                .entries
                .iter()
                .take_while(|c| c.ts <= upto)
                .map(|c| CommitImage {
                    ts: c.ts,
                    txn: c.txn,
                    schema: c.schema.clone(),
                    catalog: c.catalog.clone(),
                    rows: c.rows.clone(),
                    marks: c.marks.bits(),
                })
                .collect(),
        }
    }

    /// Replaces the log with a snapshot's, then drops what is past `retention` of `now` (`None`:
    /// no change stream remains) and over the budget.
    pub(crate) fn restore(
        &mut self,
        image: ChangeLogImage,
        now: Timestamp,
        retention: Option<Duration>,
    ) {
        self.floor = image.since;
        self.next_txn = image.next_txn;
        self.pruned = image.pruned;
        self.streams = image.streams.into_iter().collect();
        self.entries.clear();
        self.bytes = 0;
        for c in image.commits {
            let bytes = c.rows.iter().map(row_change_bytes).sum::<usize>() + 128;
            self.bytes += bytes;
            self.entries.push_back(Arc::new(CommitChanges {
                ts: c.ts,
                txn: c.txn,
                schema: c.schema,
                catalog: c.catalog,
                rows: c.rows,
                marks: TxnMarks::from_bits(c.marks),
                bytes,
            }));
        }
        match retention {
            Some(r) => self.prune_retention(now, r),
            None => self.clear(),
        }
        self.prune_budget();
    }

    /// Drops what no change stream remains to read (the schema has none now).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Estimated bytes of the kept changes.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The newest commit dropped inside the retention period to stay within the budget, if any:
    /// a read starting at or before it would miss records and fails as too old.
    pub fn pruned_until(&self) -> Option<Timestamp> {
        self.pruned
    }

    /// The commits with changes at `from..=to`, oldest first.
    pub fn between(&self, from: Timestamp, to: Timestamp) -> Vec<Arc<CommitChanges>> {
        let start = self.entries.partition_point(|e| e.ts < from);
        self.entries
            .range(start..)
            .take_while(|e| e.ts <= to)
            .cloned()
            .collect()
    }

    fn prune_retention(&mut self, now: Timestamp, retention: Duration) {
        let horizon = now.as_nanos() - retention.as_nanos() as i128;
        while let Some(e) = self.entries.front() {
            if e.ts.as_nanos() >= horizon {
                break;
            }
            self.bytes -= e.bytes;
            self.entries.pop_front();
        }
    }

    fn prune_budget(&mut self) {
        while self.bytes > self.budget && self.entries.len() > 1 {
            let Some(e) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= e.bytes;
            self.pruned = Some(e.ts);
            if !self.warned {
                self.warned = true;
                eprintln!(
                    "spanbolt: warning: a database's change stream records passed {} MB \
                     (--change-stream-memory-mb); dropping the oldest inside their retention \
                     period, which Cloud Spanner never does. Reads that start at or before {} \
                     now fail as too old.",
                    self.budget >> 20,
                    e.ts.to_rfc3339()
                );
            }
        }
    }
}

/// Estimated heap bytes a change pins: its key and both row versions.
fn row_change_bytes(c: &RowChange) -> usize {
    let row = |r: &Option<Row>| {
        r.as_ref()
            .map_or(0, |r| 16 + r.iter().map(value_bytes).sum::<usize>())
    };
    std::mem::size_of::<RowChange>()
        + 16
        + c.key.len()
        + c.note.columns.len() * std::mem::size_of::<usize>()
        + row(&c.old)
        + row(&c.new)
}

fn value_bytes(v: &Value) -> usize {
    let heap = match v {
        Value::String(s) | Value::Json(s) | Value::PgJsonb(s) => 16 + s.len(),
        Value::Bytes(b) | Value::TokenList(b) => 16 + b.len(),
        Value::Array(vs) | Value::Struct(vs) => 16 + vs.iter().map(value_bytes).sum::<usize>(),
        _ => 0,
    };
    std::mem::size_of::<Value>() + heap
}
