use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use parking_lot::{Condvar, Mutex, RwLock};
use spanbolt_ddl::Schema;
use spanbolt_storage::key::{PointMode, encode_key, encode_keyset};
use spanbolt_storage::sequence::{Draws, Sequences};
use spanbolt_storage::snapshot::ChangeLogImage;
use spanbolt_storage::{
    Catalog, DbState, Error, Key, KeySet, Mutation, Result, Span, Target, Timestamp, Value, Writer,
};

use crate::changes::{ChangeLog, DEFAULT_CHANGE_LOG_BYTES};
use crate::clock::Clock;
use crate::queues::QueueLeases;
use crate::transaction::ReadOnlyTxn;

/// Versions kept for stale reads; older ones are dropped even inside the retention period.
const MAX_VERSIONS: usize = 4096;
/// Distinct schemas kept in the stale-read history. A data commit shares almost everything with
/// the version before it, but every schema change carries a whole new schema, storage catalog and,
/// once queried, GoogleSQL catalog (~2.4 MB for the common schema). A Liquibase migration makes
/// ~1,700 of them, which held ~4 GB for the retention period. Reads from before the
/// oldest kept schema fail as garbage collected.
const MAX_SCHEMAS: usize = 16;
/// Commit write sets kept for conflict checks. Transactions that started before the oldest
/// entry abort rather than risk a missed conflict.
const MAX_LOG: usize = 16384;
/// Longest DDL text an abort message quotes.
const MAX_DDL_IN_MESSAGE: usize = 300;

/// One committed database state.
#[derive(Debug)]
pub struct Version {
    pub ts: Timestamp,
    pub state: Arc<DbState>,
}

/// How a read picks its version.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TimestampBound {
    Strong,
    ReadTimestamp(Timestamp),
    MinReadTimestamp(Timestamp),
    ExactStaleness(Duration),
    MaxStaleness(Duration),
}

/// Keys and ranges a read-write transaction read, per table or index.
#[derive(Debug, Default, Clone)]
pub struct ReadSet {
    points: HashSet<(Target, Key)>,
    ranges: Vec<(Target, Span)>,
}

impl ReadSet {
    pub fn record(&mut self, target: Target, spans: &[Span]) {
        for s in spans {
            match s {
                Span::Point(k) => {
                    self.points.insert((target, k.clone()));
                }
                Span::Range { .. } => self.ranges.push((target, s.clone())),
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty() && self.ranges.is_empty()
    }

    fn hit(&self, target: Target, key: &Key) -> bool {
        self.points.contains(&(target, key.clone()))
            || self
                .ranges
                .iter()
                .any(|(t, s)| *t == target && s.contains(key))
    }
}

/// What a commit changed, for conflict checks.
enum WriteLog {
    /// The keys a data commit wrote.
    Keys(Arc<[(Target, Key)]>),
    /// A schema change, which conflicts with every older transaction; `ddl` says which, when the
    /// caller described it.
    Schema { ddl: Option<Arc<str>> },
}

/// Versions for stale reads, oldest first, with the number of distinct schemas among them.
struct History {
    versions: VecDeque<Arc<Version>>,
    schemas: usize,
}

impl History {
    fn new(version: Arc<Version>) -> History {
        History {
            versions: VecDeque::from([version]),
            schemas: 1,
        }
    }

    fn push(&mut self, version: Arc<Version>) {
        if self
            .versions
            .back()
            .is_none_or(|v| !Arc::ptr_eq(&v.state.schema, &version.state.schema))
        {
            self.schemas += 1;
        }
        self.versions.push_back(version);
    }

    fn pop_front(&mut self) {
        let Some(old) = self.versions.pop_front() else {
            return;
        };
        if self
            .versions
            .front()
            .is_none_or(|v| !Arc::ptr_eq(&v.state.schema, &old.state.schema))
        {
            self.schemas -= 1;
        }
    }
}

#[derive(Default)]
struct CommitLog {
    entries: VecDeque<(Timestamp, WriteLog)>,
    /// Set once entries have been dropped: transactions older than the first entry must abort.
    truncated: bool,
}

impl CommitLog {
    /// The abort for a transaction whose catalog predates the latest schema: names the newest
    /// schema change still in the log.
    fn schema_abort(&self) -> Error {
        self.entries
            .iter()
            .rev()
            .find_map(|(ts, e)| match e {
                WriteLog::Schema { ddl } => Some(schema_change_aborted(*ts, ddl.as_deref())),
                WriteLog::Keys(_) => None,
            })
            .unwrap_or_else(aborted)
    }
}

/// The parts of a transaction the commit needs.
pub struct CommitInput<'a> {
    /// Snapshot timestamp of the transaction's reads; `None` for blind writes.
    pub read_ts: Option<Timestamp>,
    pub reads: &'a ReadSet,
    /// The catalog the mutations were resolved against.
    pub catalog: &'a Arc<Catalog>,
    pub mutations: &'a [Mutation],
    /// How many leading `mutations` re-apply the transaction's DML, which counted towards the
    /// mutation limit statement by statement.
    pub dml_ops: usize,
    /// The statement time each of those DML ops takes for its DEFAULTs (`Clock::statement_ts`);
    /// ops past its end take the commit's.
    pub dml_now: &'a [Timestamp],
    /// The sequence values the DML drew for DEFAULTs and identity columns when it ran, in order:
    /// re-applying it stores the same ones.
    pub drawn: &'a [i64],
    /// What change streams record of the transaction beyond its rows.
    pub marks: crate::TxnMarks,
    /// When the transaction's first attempt began, as [`Database::next_age`] counts.
    pub age: u64,
}

/// How long commits wait for a retried transaction at most, so that one its client abandoned
/// doesn't hold them up for good. Spanner lets go of an idle transaction's locks after 10 s too.
const CLAIM_TIME: Duration = Duration::from_secs(10);

/// What an aborted transaction read and tried to write, in the catalog its ids are positions in.
pub(crate) struct Footprint {
    catalog: Arc<Catalog>,
    keys: ReadSet,
}

impl Footprint {
    pub(crate) fn new(catalog: &Arc<Catalog>, mut keys: ReadSet, writes: &[Mutation]) -> Footprint {
        for m in writes {
            record_writes(catalog, m, &mut keys);
        }
        Footprint {
            catalog: catalog.clone(),
            keys,
        }
    }
}

/// Records the rows `m` names by key. Rows whose key the write leaves to a DEFAULT are left out:
/// another attempt gets another key.
fn record_writes(catalog: &Catalog, m: &Mutation, keys: &mut ReadSet) {
    let (table, spans) = match m {
        Mutation::Write {
            table,
            columns,
            rows,
            ..
        } => {
            let tm = catalog.table(*table);
            let Some(pk) = tm
                .pk
                .iter()
                .map(|k| columns.iter().position(|c| c == k))
                .collect::<Option<Vec<usize>>>()
            else {
                return;
            };
            let spans = rows
                .iter()
                .filter_map(|row| {
                    let key: Vec<Value> = pk.iter().map(|&i| row[i].clone()).collect();
                    let key = encode_key(&key, &tm.pk_order).ok()?;
                    Some(Span::Point(Arc::from(key)))
                })
                .collect();
            (table, spans)
        }
        Mutation::Delete { table, keys } => {
            let tm = catalog.table(*table);
            let spans = encode_keyset(keys, &tm.pk_order, PointMode::Exact, &tm.name);
            (table, spans.unwrap_or_default())
        }
        Mutation::Ack { table, key, .. } => {
            let key = encode_key(key, &catalog.table(*table).pk_order);
            let spans = key.map(|k| vec![Span::Point(Arc::from(k))]);
            (table, spans.unwrap_or_default())
        }
    };
    keys.record(Target::Table(*table), &spans);
}

/// The priority of an open retry ([`crate::ReadWriteTxn::retrying`]) on its aborted attempt's keys.
struct Claim {
    age: u64,
    footprint: Arc<Footprint>,
    until: Instant,
    ended: Mutex<bool>,
    end: Condvar,
}

impl Claim {
    fn end(&self) {
        *self.ended.lock() = true;
        self.end.notify_all();
    }

    fn is_open(&self) -> bool {
        !*self.ended.lock() && Instant::now() < self.until
    }

    /// Waits until the retry has ended or its time is up.
    fn wait(&self) {
        let mut ended = self.ended.lock();
        while !*ended && !self.end.wait_until(&mut ended, self.until).timed_out() {}
    }
}

/// Ends the claim of the transaction that holds it when dropped.
pub(crate) struct ClaimGuard(Arc<Claim>);

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// What came of an attempt at a commit.
enum Attempt {
    Done(CommitOutcome),
    /// It writes keys the retry of an older transaction has priority on.
    Behind(Arc<Claim>),
}

#[derive(Debug, Clone, Copy)]
pub struct CommitOutcome {
    pub ts: Timestamp,
    pub mutation_count: usize,
}

/// A database: the latest version (lock-free to read), recent versions for stale reads, and a
/// short per-database commit lock.
pub struct Database {
    clock: Arc<Clock>,
    latest: ArcSwap<Version>,
    history: RwLock<History>,
    history_truncated: AtomicBool,
    /// The database as created (its schema then, no rows), at its creation timestamp: what a
    /// read before that timestamp sees. Kept apart from the history, which prunes it.
    created: Arc<Version>,
    commit: Mutex<CommitLog>,
    abort_next: AtomicU32,
    /// Counts the read-write transactions begun.
    ages: AtomicU64,
    /// The claims of open retries.
    claims: Mutex<Vec<Arc<Claim>>>,
    dropped: AtomicBool,
    /// Sequence counters. Outside the versions: values drawn stay used whatever happens to the
    /// transaction that drew them.
    sequences: Arc<Sequences>,
    /// Data changes for change stream reads; written under the commit lock.
    changes: RwLock<ChangeLog>,
    /// Leases on queue messages (`RECEIVE_<queue>`).
    queue_leases: Mutex<QueueLeases>,
    /// When row deletion policies last ran (microseconds on the commit clock): the database's
    /// creation, clone or load until they first do.
    ttl_ran: AtomicI64,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("latest_ts", &self.latest.load().ts)
            .finish()
    }
}

pub(crate) fn aborted() -> Error {
    Error::aborted(
        "Transaction was aborted due to a conflicting concurrent transaction. Retry the transaction.",
    )
}

/// The abort for a transaction that a schema change committed at `ts` overtook, quoting the
/// change's DDL when known, so suites that apply DDL in parallel can tell which one it was.
fn schema_change_aborted(ts: Timestamp, ddl: Option<&str>) -> Error {
    let mut msg = format!(
        "Transaction was aborted due to a concurrent schema change committed at {}. Retry the \
         transaction.",
        ts.to_rfc3339()
    );
    if let Some(ddl) = ddl {
        msg.push_str(" Schema change: ");
        match ddl.char_indices().nth(MAX_DDL_IN_MESSAGE) {
            Some((cut, _)) => {
                msg.push_str(&ddl[..cut]);
                msg.push_str("...");
            }
            None => msg.push_str(ddl),
        }
    }
    Error::aborted(msg)
}

/// `version`'s schema with no rows, at `ts`.
fn empty_at(version: &Version, ts: Timestamp) -> Arc<Version> {
    Arc::new(Version {
        ts,
        state: Arc::new(version.state.without_rows()),
    })
}

impl Database {
    pub fn new(clock: Arc<Clock>, state: DbState) -> Database {
        let ts = clock.next_commit_ts();
        let version = Arc::new(Version {
            ts,
            state: Arc::new(state),
        });
        Database::with_created(clock, version.clone(), version, ts)
    }

    /// A database whose only version is `version` (snapshot load), created empty just before it.
    pub fn at_version(clock: Arc<Clock>, version: Arc<Version>) -> Database {
        let created = empty_at(&version, version.ts);
        // The change log starts now, on the commit clock, so every later commit is after it
        // (#330), unless the snapshot had one ([`Database::with_change_log`]).
        let loaded = clock.read_ts().max(version.ts);
        Database::with_created(clock, version, created, loaded)
    }

    /// `changes_since`: when the change log starts (see [`ChangeLog::since`]).
    fn with_created(
        clock: Arc<Clock>,
        version: Arc<Version>,
        created: Arc<Version>,
        changes_since: Timestamp,
    ) -> Database {
        clock.observe(version.ts);
        let mut changes = ChangeLog::new(DEFAULT_CHANGE_LOG_BYTES);
        changes.start_at(changes_since);
        Database {
            clock,
            latest: ArcSwap::new(version.clone()),
            history: RwLock::new(History::new(version)),
            history_truncated: AtomicBool::new(false),
            created,
            commit: Mutex::new(CommitLog::default()),
            abort_next: AtomicU32::new(0),
            ages: AtomicU64::new(0),
            claims: Mutex::new(Vec::new()),
            dropped: AtomicBool::new(false),
            sequences: Arc::new(Sequences::new()),
            changes: RwLock::new(changes),
            queue_leases: Mutex::new(QueueLeases::default()),
            ttl_ran: AtomicI64::new(changes_since.as_micros()),
        }
    }

    /// Sets the byte budget of the change log (`--change-stream-memory-mb`).
    pub fn with_change_log_budget(self, bytes: usize) -> Database {
        self.changes.write().set_budget(bytes);
        self
    }

    /// Leases on queue messages that receive queries handed out.
    pub fn queue_leases(&self) -> &Mutex<QueueLeases> {
        &self.queue_leases
    }

    /// Churns change stream partitions every `every` (`None`: never), as the emulator does.
    pub fn with_change_stream_churn(self, every: Option<Duration>) -> Database {
        self.changes.write().set_churn(every);
        self
    }

    /// Restores the change log from a snapshot (load), keeping its partition tokens valid; what
    /// has passed the change streams' retention since is dropped.
    pub fn with_change_log(self, image: ChangeLogImage) -> Database {
        let latest = self.latest();
        let retention = latest
            .state
            .catalog
            .change_tracking
            .as_ref()
            .map(|t| t.retention);
        let now = self.clock.read_ts().max(latest.ts);
        self.changes.write().restore(image, now, retention);
        self
    }

    /// The latest version and the change log up to it, for a snapshot.
    pub fn image(&self) -> (Arc<Version>, ChangeLogImage) {
        let latest = self.latest();
        let log = self.changes.read().image(latest.ts);
        (latest, log)
    }

    /// The data changes kept for change stream reads.
    pub fn changes(&self) -> &RwLock<ChangeLog> {
        &self.changes
    }

    /// A timestamp no later commit of this database will be at or before: every commit with a
    /// timestamp up to it is already in [`Database::changes`]. Commits take their timestamp and
    /// record their changes under the commit lock, so once it is held no commit is in between,
    /// and the strong read timestamp it returns is below every later commit's.
    pub fn change_horizon(&self) -> Timestamp {
        let _guard = self.commit.lock();
        self.clock.read_ts()
    }

    /// The database's sequence counters.
    pub fn sequences(&self) -> &Arc<Sequences> {
        &self.sequences
    }

    /// Sets the sequence counters (snapshot load).
    pub fn with_sequences(mut self, sequences: Sequences) -> Database {
        self.sequences = Arc::new(sequences);
        self
    }

    /// Draws straight from the counters, for writes outside a transaction (schema backfills).
    pub fn draws(&self) -> Draws {
        Draws::Live(self.sequences.clone())
    }

    pub fn clock(&self) -> &Arc<Clock> {
        &self.clock
    }

    pub fn latest(&self) -> Arc<Version> {
        self.latest.load_full()
    }

    /// Copy-on-write clone: shares the latest state, O(1). It is created now: a read before
    /// that sees its tables empty. Its sequence counters start where this database's are and go
    /// on independently.
    pub fn clone_database(&self) -> Database {
        let latest = self.latest();
        let created = empty_at(&latest, self.clock.read_ts().max(latest.ts));
        // The clone's change log starts on the commit clock: its later commits are after it (#330).
        let since = self.clock.read_ts().max(created.ts);
        Database::with_created(self.clock.clone(), latest, created, since)
            .with_sequences(self.sequences.copy())
            .with_change_log_budget(self.changes.read().budget())
            .with_change_stream_churn(self.changes.read().churn())
    }

    pub fn mark_dropped(&self) {
        self.dropped.store(true, Ordering::Release);
    }

    pub fn is_dropped(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }

    pub(crate) fn next_age(&self) -> u64 {
        self.ages.fetch_add(1, Ordering::Relaxed)
    }

    /// Gives the retry of the transaction of `age` priority on what its aborted attempt touched,
    /// until the guard is dropped or [`CLAIM_TIME`] passes. It replaces the claim of an earlier
    /// retry of the same transaction, which the client may have lost track of.
    ///
    /// Taken under the commit lock: a commit past its check for claims has then been published,
    /// and the retry reads what it wrote rather than losing to it.
    pub(crate) fn claim(&self, age: u64, footprint: Arc<Footprint>) -> ClaimGuard {
        let claim = Arc::new(Claim {
            age,
            footprint,
            until: Instant::now() + CLAIM_TIME,
            ended: Mutex::new(false),
            end: Condvar::new(),
        });
        let _commits = self.commit.lock();
        let mut claims = self.claims.lock();
        for c in claims.iter().filter(|c| c.age == age) {
            c.end();
        }
        claims.retain(|c| c.is_open());
        claims.push(claim.clone());
        ClaimGuard(claim)
    }

    /// The claim of an older transaction on a key in `written`, if there is one. A schema change
    /// aborts every transaction and moves the ids claims hold, so claims from before it don't count.
    fn claimed(
        &self,
        age: u64,
        catalog: &Arc<Catalog>,
        written: &[(Target, Key)],
    ) -> Option<Arc<Claim>> {
        let mut claims = self.claims.lock();
        claims.retain(|c| c.is_open());
        claims
            .iter()
            .find(|c| {
                c.age < age
                    && Arc::ptr_eq(&c.footprint.catalog, catalog)
                    && written.iter().any(|wk| c.footprint.keys.hit(wk.0, &wk.1))
            })
            .cloned()
    }

    /// Makes the next `n` commits fail with ABORTED.
    pub fn inject_aborts(&self, n: u32) {
        self.abort_next.store(n, Ordering::Release);
    }

    /// The version a read with `bound` sees.
    pub fn snapshot(&self, bound: TimestampBound) -> Result<Arc<Version>> {
        match bound {
            TimestampBound::Strong | TimestampBound::MaxStaleness(_) => Ok(self.latest()),
            TimestampBound::MinReadTimestamp(_) => Ok(self.latest()),
            TimestampBound::ReadTimestamp(ts) => self.version_at(ts),
            TimestampBound::ExactStaleness(d) => {
                // Staleness counts back from the commit clock's now, as a strong read's (#330).
                let now = self.clock.read_ts();
                let ts = Timestamp::from_nanos(now.as_nanos() - d.as_nanos() as i128);
                self.version_at(ts)
            }
        }
    }

    /// A read-only snapshot at `bound`: the version it reads and the read timestamp clients are
    /// told (`return_read_timestamp`). A strong (or bounded-staleness) read is at now, as in
    /// Spanner and the emulator, not at the last commit; a stale read is at its bound.
    ///
    /// A read past the retention period fails. In emulator-compat mode it fails only when it
    /// reads, after the table, key set or query has been resolved, as in the emulator: the error
    /// rides along in [`ReadOnlyTxn::expired`].
    pub fn read_only(&self, bound: TimestampBound) -> Result<ReadOnlyTxn> {
        let read_ts = match bound {
            TimestampBound::Strong
            | TimestampBound::MaxStaleness(_)
            | TimestampBound::MinReadTimestamp(_) => {
                let ts = self.clock.read_ts();
                let version = self.latest();
                return Ok(ReadOnlyTxn {
                    read_ts: ts.max(version.ts),
                    version,
                    expired: None,
                });
            }
            TimestampBound::ReadTimestamp(ts) => ts,
            TimestampBound::ExactStaleness(d) => {
                Timestamp::from_nanos(self.clock.read_ts().as_nanos() - d.as_nanos() as i128)
            }
        };
        let expired = match self.check_retention(read_ts) {
            Ok(()) => None,
            Err(e) if !self.created.state.prod_messages => Some(e),
            Err(e) => return Err(e),
        };
        let version = match self.find_version(read_ts) {
            Ok(v) => v,
            Err(e) => return Err(expired.unwrap_or(e)),
        };
        Ok(ReadOnlyTxn {
            version,
            read_ts,
            expired,
        })
    }

    /// Whether errors are worded as production Spanner's (not emulator-compat mode).
    pub fn prod_messages(&self) -> bool {
        self.created.state.prod_messages
    }

    /// How long old versions stay readable: the latest schema's `version_retention_period`.
    pub fn version_retention(&self) -> Duration {
        self.latest().state.schema.version_retention()
    }

    /// The oldest timestamp a stale read can still use: the retention period back from now,
    /// or the oldest version kept once the history has been pruned below that.
    pub fn earliest_version_time(&self) -> Timestamp {
        let by_retention = Timestamp::from_nanos(
            self.clock.now().as_nanos() - self.version_retention().as_nanos() as i128,
        );
        if !self.history_truncated.load(Ordering::Acquire) {
            return by_retention;
        }
        let history = self.history.read();
        history
            .versions
            .front()
            .map_or(by_retention, |v| v.ts.max(by_retention))
    }

    /// Fails once `ts` is `version_retention_period` or more in the past, as Spanner and the
    /// emulator do for stale reads and for every read in an older read-only transaction.
    ///
    /// Production Spanner (default mode) answers a read from before the database was created
    /// with an empty result instead, however stale, while the database is younger than its
    /// retention period. Past that it fails like any other stale read here; recording that would
    /// take a database older than an hour.
    pub fn check_retention(&self, ts: Timestamp) -> Result<()> {
        let retention = self.version_retention();
        let horizon = self.clock.now().as_nanos() - retention.as_nanos() as i128;
        let before_young_db = self.created.state.prod_messages
            && ts < self.created.ts
            && self.created.ts.as_nanos() > horizon;
        if ts.as_nanos() <= horizon && !before_young_db {
            return Err(Error::failed_precondition(format!(
                "Read-only transaction timestamp {} has exceeded the maximum timestamp staleness",
                ts.format_offset()
            )));
        }
        Ok(())
    }

    fn version_at(&self, ts: Timestamp) -> Result<Arc<Version>> {
        self.check_retention(ts)?;
        self.find_version(ts)
    }

    /// The version a read at `ts` sees, without the retention check (the caller made it).
    pub(crate) fn find_version(&self, ts: Timestamp) -> Result<Arc<Version>> {
        if ts < self.created.ts {
            return Ok(self.created.clone());
        }
        let latest = self.latest();
        if ts >= latest.ts {
            // Pin `ts` in the past for every later commit, under the commit lock so no commit with
            // a smaller timestamp is still being published.
            let _guard = self.commit.lock();
            self.clock.observe(ts);
            // A commit after `ts` may have been published while this read waited for the lock:
            // the version at `ts` is then in the history.
            let latest = self.latest();
            if ts >= latest.ts {
                return Ok(latest);
            }
        }
        let guard = self.history.read();
        let history = &guard.versions;
        let idx = history.partition_point(|v| v.ts <= ts);
        if idx == 0 {
            if self.history_truncated.load(Ordering::Acquire) {
                return Err(Error::failed_precondition(format!(
                    "Read timestamp {} is too old; the version has been garbage collected.",
                    ts.to_rfc3339()
                )));
            }
            return Ok(history.front().cloned().unwrap_or(latest));
        }
        Ok(history[idx - 1].clone())
    }

    /// Validates against commits since `read_ts`, applies the mutations to the latest state and
    /// publishes the new version. A commit that writes keys the retry of an older transaction has
    /// priority on first waits for that one to end, as it would for its locks in Spanner.
    pub fn commit(&self, input: CommitInput<'_>) -> Result<CommitOutcome> {
        loop {
            match self.try_commit(&input)? {
                Attempt::Done(outcome) => return Ok(outcome),
                Attempt::Behind(claim) => claim.wait(),
            }
        }
    }

    fn try_commit(&self, input: &CommitInput<'_>) -> Result<Attempt> {
        let mut log = self.commit.lock();
        if self.is_dropped() {
            return Err(Error::not_found("Database not found"));
        }
        if self
            .abort_next
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(Error::aborted(
                "Transaction was aborted (injected by spanbolt Control.InjectAbort).",
            ));
        }
        let latest = self.latest();
        if !Arc::ptr_eq(&latest.state.catalog, input.catalog) {
            return Err(log.schema_abort());
        }
        // The read set is checked before the mutations are applied: a transaction whose reads
        // went stale must abort (and retry) rather than fail a constraint against the winner's
        // rows, as it would in Spanner, where it waits on the winner's locks.
        let since = match input.read_ts {
            Some(read_ts) => Some(check_reads(&log, read_ts, input.reads)?),
            None => None,
        };
        // DEFAULTs the mutations leave out take a time on the commit clock just before the commit
        // timestamp (#330).
        let now = self.clock.statement_ts();
        let ts = self.clock.next_commit_ts();
        let replay = Arc::new(std::sync::Mutex::new(input.drawn.iter().copied().collect()));
        let mut w = Writer::new(&latest.state, ts)
            .with_now(now)
            .with_draws(Draws::Replay(self.sequences.clone(), replay))
            .with_change_notes();
        let (dml, rest) = input
            .mutations
            .split_at(input.dml_ops.min(input.mutations.len()));
        w.set_notes_dml(true);
        for (i, m) in dml.iter().enumerate() {
            w.set_now(input.dml_now.get(i).copied().unwrap_or(now));
            w.apply(m)?;
        }
        w.set_now(now);
        w.set_notes_dml(false);
        w.set_draws(Some(self.draws()));
        let before_rest = w.mutation_count();
        let mut cascade = spanbolt_storage::fk_restrict::CascadeWrites::default();
        for (i, m) in rest.iter().enumerate() {
            if let Err(e) = cascade.check(&latest.state, m).and_then(|()| w.apply(m)) {
                return Err(w.required_then_inserted(&rest[i + 1..]).unwrap_or(e));
            }
        }
        w.check_mutation_limit(before_rest)?;
        let mutation_count = w.mutation_count();
        let notes = w.take_change_notes();
        let (state, written) = w.finish()?;
        if let Some(start) = since {
            check_writes(&log, start, &written)?;
        }
        if let Some(claim) = self.claimed(input.age, input.catalog, &written) {
            return Ok(Attempt::Behind(claim));
        }
        if written.is_empty() {
            // Nothing changed: no new version, but the timestamp is still consumed.
            return Ok(Attempt::Done(CommitOutcome { ts, mutation_count }));
        }
        match (&latest.state.catalog.change_tracking, notes) {
            (Some(tracking), Some(notes)) => {
                self.changes.write().record(
                    ts,
                    &latest.state,
                    &state,
                    &written,
                    notes,
                    tracking,
                    input.marks,
                );
            }
            _ => {
                if !self.changes.read().is_empty() {
                    self.changes.write().clear();
                }
            }
        }
        self.publish(&mut log, ts, state, WriteLog::Keys(Arc::from(written)));
        Ok(Attempt::Done(CommitOutcome { ts, mutation_count }))
    }

    /// Whether row deletion policies are due at `now`: `interval` has passed since they last ran,
    /// or since the database was created, cloned or loaded. Marks them run when they are, so of
    /// callers racing on the same `now` only one gets `true`.
    pub fn row_deletion_due(&self, now: Timestamp, interval: Duration) -> bool {
        let now = now.as_micros();
        let interval = i64::try_from(interval.as_micros()).unwrap_or(i64::MAX);
        let last = self.ttl_ran.load(Ordering::Acquire);
        now.saturating_sub(last) >= interval
            && self
                .ttl_ran
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    /// Runs the row deletion policies (TTL): deletes every row whose policy column is older than
    /// the policy's days before now, in one transaction at the next commit timestamp, with
    /// interleaved children and index entries going as with any delete. The change log marks the
    /// transaction ([`crate::TxnMarks::ttl`]). Rows whose column is NULL never expire.
    /// Returns how many rows the policies matched (cascaded children not counted); with none, no
    /// commit happens.
    ///
    /// "Now" is the commit clock: the latest time a write may hold before its commit timestamp
    /// (#330), so a test that freezes the clock with `SetClock` decides exactly what expires.
    pub fn delete_expired(&self) -> Result<usize> {
        let mut log = self.commit.lock();
        if self.is_dropped() {
            return Err(Error::not_found("Database not found"));
        }
        let latest = self.latest();
        let now = self.clock.write_horizon();
        self.ttl_ran.fetch_max(now.as_micros(), Ordering::AcqRel);
        let mutations = expired_rows(&latest.state, now);
        let matched: usize = mutations
            .iter()
            .map(|m| match m {
                Mutation::Delete { keys, .. } => keys.keys.len(),
                _ => 0,
            })
            .sum();
        if matched == 0 {
            return Ok(0);
        }
        let ts = self.clock.next_commit_ts();
        let mut w = Writer::new(&latest.state, ts).with_change_notes();
        for m in &mutations {
            w.apply(m)?;
        }
        let notes = w.take_change_notes();
        let (state, written) = w.finish()?;
        if let (Some(tracking), Some(notes)) = (&latest.state.catalog.change_tracking, notes) {
            let marks = crate::TxnMarks {
                ttl: true,
                ..Default::default()
            };
            self.changes.write().record(
                ts,
                &latest.state,
                &state,
                &written,
                notes,
                tracking,
                marks,
            );
        }
        self.publish(&mut log, ts, state, WriteLog::Keys(Arc::from(written)));
        Ok(matched)
    }

    /// Replaces the schema, migrating data. Waits for in-flight commits; aborts open
    /// read-write transactions that started earlier when they commit.
    pub fn update_schema(&self, f: impl FnOnce(&DbState) -> Result<Schema>) -> Result<Timestamp> {
        let mut log = self.commit.lock();
        let latest = self.latest();
        let schema = f(&latest.state)?;
        let now = self.clock.statement_ts();
        let state = latest
            .state
            .with_schema_drawing(schema, now, Some(&self.draws()))?;
        self.follow_schema(&latest.state, &state);
        let ts = self.clock.next_commit_ts();
        self.follow_streams(&latest.state, &state, ts);
        self.publish(&mut log, ts, state, WriteLog::Schema { ddl: None });
        Ok(ts)
    }

    /// Replaces the whole state (schema and migrated data) with what `f` derives from the latest
    /// one, under the same rules as `update_schema`. `f` also returns the DDL it applied, which
    /// the transactions this change aborts are told about. Backfills in `f` draw sequence values
    /// from [`Database::draws`]; `f` gets the time DEFAULT (CURRENT_TIMESTAMP()) fills in, on the
    /// commit clock between the last commit and this change's (#330).
    pub fn update_state(
        &self,
        f: impl FnOnce(&DbState, Timestamp) -> Result<(DbState, String)>,
    ) -> Result<Timestamp> {
        let mut log = self.commit.lock();
        let latest = self.latest();
        let now = self.clock.statement_ts();
        let (mut state, ddl) = f(&latest.state, now)?;
        self.follow_schema(&latest.state, &state);
        let ts = self.clock.next_commit_ts();
        self.follow_streams(&latest.state, &state, ts);
        Arc::make_mut(&mut state.schema).ddl_timestamp = Some(ts.as_micros());
        let ddl = (!ddl.is_empty()).then(|| Arc::from(ddl));
        self.publish(&mut log, ts, state, WriteLog::Schema { ddl });
        Ok(ts)
    }

    /// Drops and restarts sequence counters as a schema change from `before` to `after` asks.
    fn follow_schema(&self, before: &DbState, after: &DbState) {
        if !Arc::ptr_eq(&before.schema, &after.schema) {
            self.sequences
                .schema_changed(&before.schema, &after.schema, !after.prod_messages);
        }
    }

    /// Notes when a schema change at `ts` created or dropped change streams.
    fn follow_streams(&self, before: &DbState, after: &DbState, ts: Timestamp) {
        if !Arc::ptr_eq(&before.schema, &after.schema) {
            self.changes
                .write()
                .streams_changed(&before.schema, &after.schema, ts);
        }
    }

    fn publish(&self, log: &mut CommitLog, ts: Timestamp, state: DbState, written: WriteLog) {
        let schema_change = matches!(written, WriteLog::Schema { .. });
        let version = Arc::new(Version {
            ts,
            state: Arc::new(state),
        });
        {
            let mut history = self.history.write();
            history.push(version.clone());
            let retention = version.state.schema.version_retention();
            let horizon = Timestamp::from_nanos(ts.as_nanos() - retention.as_nanos() as i128);
            while history.versions.len() > MAX_VERSIONS
                || history.schemas > MAX_SCHEMAS
                || (history.versions.len() > 1 && history.versions[1].ts < horizon)
            {
                history.pop_front();
                self.history_truncated.store(true, Ordering::Release);
            }
        }
        self.latest.store(version);
        log.entries.push_back((ts, written));
        while log.entries.len() > MAX_LOG {
            log.entries.pop_front();
            log.truncated = true;
        }
        if schema_change {
            // It aborts every open transaction: nothing is left to wait for.
            for claim in self.claims.lock().drain(..) {
                claim.end();
            }
        }
    }
}

/// A delete per table with a row deletion policy, of the rows it expires at `now`: those whose
/// policy column is before `now` minus the policy's days.
fn expired_rows(state: &DbState, now: Timestamp) -> Vec<Mutation> {
    let mut out = Vec::new();
    for t in state.schema.tables.values() {
        let Some(policy) = &t.row_deletion_policy else {
            continue;
        };
        let Some(id) = state.catalog.table_id(&t.name) else {
            continue;
        };
        let tm = state.catalog.table(id);
        let Some(col) = tm.column(&policy.column) else {
            continue;
        };
        let age = i128::from(policy.days).saturating_mul(86_400_000_000_000);
        let horizon = now.as_nanos().saturating_sub(age);
        let keys: Vec<Vec<Value>> = state.tables[id]
            .values()
            .filter(|row| matches!(&row[col], Value::Timestamp(ts) if ts.as_nanos() < horizon))
            .map(|row| tm.pk.iter().map(|&c| row[c].clone()).collect())
            .collect();
        if !keys.is_empty() {
            out.push(Mutation::Delete {
                table: id,
                keys: KeySet {
                    keys,
                    ..KeySet::default()
                },
            });
        }
    }
    out
}

/// Aborts when a commit since `read_ts` wrote a key in `reads` (or changed the schema, or fell
/// out of the log). Returns the index of the first log entry after `read_ts`.
fn check_reads(log: &CommitLog, read_ts: Timestamp, reads: &ReadSet) -> Result<usize> {
    let start = log.entries.partition_point(|(ts, _)| *ts <= read_ts);
    if start == 0 && log.truncated {
        return Err(aborted());
    }
    for (ts, entry) in log.entries.range(start..) {
        match entry {
            WriteLog::Schema { ddl } => return Err(schema_change_aborted(*ts, ddl.as_deref())),
            WriteLog::Keys(keys) if keys.iter().any(|wk| reads.hit(wk.0, &wk.1)) => {
                return Err(aborted());
            }
            WriteLog::Keys(_) => {}
        }
    }
    Ok(start)
}

/// Aborts when a commit in the log from `start` on wrote a key this commit also writes.
fn check_writes(log: &CommitLog, start: usize, written: &[(Target, Key)]) -> Result<()> {
    if log.entries.len() <= start || written.is_empty() {
        return Ok(());
    }
    let own: HashSet<&(Target, Key)> = written.iter().collect();
    for (_, entry) in log.entries.range(start..) {
        if let WriteLog::Keys(keys) = entry
            && keys.iter().any(|wk| own.contains(wk))
        {
            return Err(aborted());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read at a timestamp waits for the commit in flight. A commit after the timestamp that
    /// was published during that wait must not be what the read sees.
    #[test]
    fn a_read_at_a_timestamp_skips_a_later_commit_it_waited_for() {
        let state = DbState::new(Schema::default()).unwrap_or_else(|e| panic!("{e}"));
        let db = Database::new(Arc::new(Clock::default()), state);
        let before = db.latest();
        let read_ts = db.clock.read_ts();
        let seen = std::thread::scope(|s| {
            let mut log = db.commit.lock();
            let refs = Arc::strong_count(&before);
            let reader = s.spawn(|| db.snapshot(TimestampBound::ReadTimestamp(read_ts)));
            // The reader holds the version it found latest while it waits for the commit lock.
            let deadline = Instant::now() + Duration::from_secs(30);
            while Arc::strong_count(&before) == refs {
                assert!(Instant::now() < deadline, "the read never got to the lock");
                std::thread::yield_now();
            }
            let ts = db.clock.next_commit_ts();
            assert!(ts > read_ts);
            let state = before.state.without_rows();
            db.publish(&mut log, ts, state, WriteLog::Keys(Arc::from([])));
            drop(log);
            reader.join().unwrap_or_else(|_| panic!("reader"))
        })
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(db.latest().ts > read_ts);
        assert_eq!(seen.ts, before.ts);
    }

    /// A commit past its check for claims publishes without waiting. A retry must begin after
    /// that, or the version it reads is stale at once and it loses again.
    #[test]
    fn a_retry_begins_after_the_commit_in_flight() {
        let state = DbState::new(Schema::default()).unwrap_or_else(|e| panic!("{e}"));
        let db = Database::new(Arc::new(Clock::default()), state);
        let catalog = db.latest().state.catalog.clone();
        let footprint = Arc::new(Footprint::new(&catalog, ReadSet::default(), &[]));
        std::thread::scope(|s| {
            let mut log = db.commit.lock();
            let retry = s.spawn(|| {
                let _claim = db.claim(0, footprint);
                db.latest().ts
            });
            std::thread::sleep(Duration::from_millis(100));
            let ts = db.clock.next_commit_ts();
            let state = db.latest().state.without_rows();
            db.publish(&mut log, ts, state, WriteLog::Keys(Arc::from([])));
            drop(log);
            assert_eq!(retry.join().unwrap_or_else(|_| panic!("retry")), ts);
        });
    }
}
