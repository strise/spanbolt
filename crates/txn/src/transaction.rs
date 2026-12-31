use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use spanbolt_storage::sequence::Draws;
use spanbolt_storage::{
    Catalog, DbState, Error, KeySet, Mutation, Result, Span, TableId, Target, Timestamp, Writer,
};

use crate::database::{
    ClaimGuard, CommitInput, CommitOutcome, Database, Footprint, ReadSet, TimestampBound, Version,
};

/// Checks the `(table, column)`s pending a commit timestamp after a DML statement.
pub type PendingCheck<'a> = dyn Fn(&[(TableId, usize)]) -> Result<()> + 'a;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Active,
    Committed,
    RolledBack,
    Aborted,
    /// A DML statement failed with a constraint error; every later use returns that error.
    Invalid,
    /// The commit failed (other than ABORTED): a retried commit returns the same error.
    CommitFailed,
}

/// Cloud Spanner's answer to a read, query or DML in a transaction after its Commit.
const PROD_AFTER_COMMIT: &str = "Cannot start a read or query within a transaction after Commit() or Rollback() has been called.";

struct Inner {
    status: Status,
    /// Pinned at the first read, so blind-write transactions never conflict on reads.
    snapshot: Option<Arc<Version>>,
    /// Snapshot plus this transaction's DML, for read-your-writes.
    local: Option<Arc<DbState>>,
    reads: ReadSet,
    dml: Vec<Mutation>,
    /// The `CURRENT_TIMESTAMP()` of the statement each `dml` op came from: its DEFAULTs take the
    /// same value when the op is re-applied at commit.
    dml_now: Vec<Timestamp>,
    /// The sequence values `dml` drew for DEFAULTs and identity columns, in order.
    drawn: Vec<i64>,
    /// `(table, column)`s DML wrote with the commit timestamp: unreadable until commit.
    pending: Vec<(TableId, usize)>,
    commit: Option<CommitOutcome>,
    /// The constraint error that invalidated the transaction (`Status::Invalid`), or the error
    /// its commit failed with (`Status::CommitFailed`).
    invalid: Option<Error>,
    /// Once aborted: what the transaction touched, for the priority of its retry.
    lost: Option<Arc<Footprint>>,
    /// Of a retry: its priority on what its aborted attempt touched.
    claim: Option<ClaimGuard>,
    /// Production's messages (else the emulator's) for a transaction used after its commit.
    prod: bool,
}

/// A read-write transaction: optimistic, first committer wins.
pub struct ReadWriteTxn {
    db: Arc<Database>,
    inner: Mutex<Inner>,
    /// What change streams record of it beyond its rows.
    marks: crate::TxnMarks,
    /// The order the first attempts began in: a retry keeps its first attempt's.
    age: u64,
}

/// The state a read sees, with the spans it covers already recorded in the read set.
pub struct ReadView {
    pub state: Arc<DbState>,
    pub target: Target,
    pub spans: Vec<Span>,
    /// Snapshot timestamp (for read-only transactions and stale reads).
    pub ts: Timestamp,
}

impl ReadWriteTxn {
    pub fn new(db: Arc<Database>) -> ReadWriteTxn {
        let prod = db.latest().state.prod_messages;
        let age = db.next_age();
        ReadWriteTxn {
            db,
            age,
            inner: Mutex::new(Inner {
                status: Status::Active,
                snapshot: None,
                local: None,
                reads: ReadSet::default(),
                dml: Vec::new(),
                dml_now: Vec::new(),
                drawn: Vec::new(),
                pending: Vec::new(),
                commit: None,
                invalid: None,
                lost: None,
                claim: None,
                prod,
            }),
            marks: crate::TxnMarks::default(),
        }
    }

    /// Makes this transaction the retry of `previous`, if that one aborted. Spanner gives a retry
    /// the lock priority of its first attempt, so it gets through under contention. Here commits
    /// of younger transactions wait while they write what the aborted attempt read or tried to
    /// write, until this one ends or 10 s have passed.
    pub fn retrying(mut self, previous: &ReadWriteTxn) -> ReadWriteTxn {
        if !Arc::ptr_eq(&self.db, &previous.db) {
            return self;
        }
        let lost = previous.inner.lock().lost.clone();
        if let Some(footprint) = lost {
            self.age = previous.age;
            self.inner.get_mut().claim = Some(self.db.claim(self.age, footprint));
        }
        self
    }

    /// Marks the transaction as sent with `exclude_txn_from_change_streams` (when `on`): change
    /// streams with `allow_txn_exclusion` keep no records of it.
    pub fn excluding_change_streams(mut self, on: bool) -> ReadWriteTxn {
        self.marks.exclude_from_change_streams = on;
        self
    }

    /// Marks the transaction as a batch of a partitioned DML statement.
    pub fn partitioned_dml(mut self) -> ReadWriteTxn {
        self.marks.partitioned_dml = true;
        self
    }

    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    fn active(inner: &Inner) -> Result<()> {
        match inner.status {
            Status::Active => Ok(()),
            Status::Committed | Status::CommitFailed if inner.prod => {
                Err(Error::failed_precondition(PROD_AFTER_COMMIT))
            }
            Status::Committed => Err(Error::failed_precondition(
                "Cannot read or query using a transaction after it has been committed or \
                 rolledback.",
            )),
            Status::RolledBack => Err(Error::failed_precondition(
                "Cannot use a transaction after it has been rolled back.",
            )),
            Status::Aborted => Err(crate::database::aborted()),
            Status::Invalid | Status::CommitFailed => Err(inner
                .invalid
                .clone()
                .unwrap_or_else(|| Error::internal("transaction invalidated"))),
        }
    }

    /// Like [`Self::active`] for a read or a query: production Spanner (`prod`) still serves
    /// them in a transaction a failed DML statement invalidated.
    fn readable(inner: &Inner, prod: bool) -> Result<()> {
        match inner.status {
            Status::Invalid if prod => Ok(()),
            _ => Self::active(inner),
        }
    }

    /// Records a failed DML statement. Constraint errors invalidate the transaction, as in
    /// production Spanner and the emulator: later DML and the commit return that error, so
    /// nothing the transaction wrote is committed. The emulator fails later reads and queries
    /// with it too; production serves them. Other errors (analysis, runtime) leave the
    /// transaction usable.
    pub fn dml_failed(&self, e: &Error) {
        if !e.constraint {
            return;
        }
        let mut inner = self.inner.lock();
        if inner.status == Status::Active {
            inner.status = Status::Invalid;
            // The emulator keeps code and message only, without the ConstraintError detail.
            inner.invalid = Some(Error::new(e.code, e.message.clone()));
            inner.claim = None;
        }
    }

    fn view(&self, inner: &mut Inner) -> (Arc<DbState>, Timestamp) {
        let snap = inner
            .snapshot
            .get_or_insert_with(|| self.db.latest())
            .clone();
        match &inner.local {
            Some(l) => (l.clone(), snap.ts),
            None => (snap.state.clone(), snap.ts),
        }
    }

    /// Resolves `keys` on `target` against the transaction's view and records the read.
    pub fn read(
        &self,
        resolve: impl FnOnce(&Catalog) -> Result<(Target, KeySet)>,
    ) -> Result<ReadView> {
        let mut inner = self.inner.lock();
        let (state, ts) = self.view(&mut inner);
        Self::readable(&inner, state.prod_messages)?;
        let (target, keys) = resolve(&state.catalog)?;
        let spans = state.spans(target, &keys)?;
        inner.reads.record(target, &spans);
        Ok(ReadView {
            state,
            target,
            spans,
            ts,
        })
    }

    /// The current view without recording a read (SQL engines record what they scan).
    pub fn current_state(&self) -> Result<Arc<DbState>> {
        let mut inner = self.inner.lock();
        Self::active(&inner)?;
        Ok(self.view(&mut inner).0)
    }

    /// [`Self::current_state`] for a statement that may be a query, which production serves
    /// after a failed DML statement; check [`Self::check_active`] before running DML on it.
    pub fn query_state(&self) -> Result<Arc<DbState>> {
        let mut inner = self.inner.lock();
        let state = self.view(&mut inner).0;
        Self::readable(&inner, state.prod_messages)?;
        Ok(state)
    }

    /// Fails as DML on this transaction would: committed, rolled back, aborted or invalidated.
    pub fn check_active(&self) -> Result<()> {
        Self::active(&self.inner.lock())
    }

    pub fn record_read(&self, target: Target, spans: &[Span]) {
        self.inner.lock().reads.record(target, spans);
    }

    /// Applies DML effects to the transaction's private view; they are re-applied at commit.
    pub fn apply_dml(&self, ops: Vec<Mutation>) -> Result<()> {
        let now = self.db.clock().statement_ts();
        self.apply_dml_checked(ops, now, &|_| Ok(()), true)
    }

    /// Like [`Self::apply_dml`], but first hands `check` the `(table, column)`s that would be
    /// pending a commit timestamp afterwards; an error leaves the transaction as it was.
    /// `limit_mutations` applies production's per-statement mutation limit (not to partitioned DML).
    /// `now` is the statement's `CURRENT_TIMESTAMP()` (`Clock::statement_ts`), which DEFAULTs
    /// take as in Spanner.
    pub fn apply_dml_checked(
        &self,
        ops: Vec<Mutation>,
        now: Timestamp,
        check: &PendingCheck,
        limit_mutations: bool,
    ) -> Result<()> {
        let mut inner = self.inner.lock();
        Self::active(&inner)?;
        let (state, ts) = self.view(&mut inner);
        // The commit timestamp isn't chosen yet; it will exceed everything the clock handed out.
        let clock = self.db.clock();
        let drawn = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut w = Writer::new(&state, ts)
            .with_max_ts(clock.write_horizon())
            .with_now(now)
            .with_dml()
            .with_draws(Draws::Record(self.db.sequences().clone(), drawn.clone()));
        for m in &ops {
            w.apply(m)?;
        }
        let too_large = w.take_row_too_large();
        if limit_mutations {
            w.check_mutation_limit(0)?;
        }
        let mut pending = inner.pending.clone();
        for &p in w.pending_commit_ts() {
            if !pending.contains(&p) {
                pending.push(p);
            }
        }
        let (next, written) = w.finish()?;
        check(&pending)?;
        inner.pending = pending;
        inner.local = Some(Arc::new(next));
        // DML reads the rows it changes.
        for (t, k) in written {
            inner.reads.record(t, &[Span::Point(k)]);
        }
        inner.dml_now.extend(std::iter::repeat_n(now, ops.len()));
        inner.dml.extend(ops);
        inner
            .drawn
            .extend(drawn.lock().unwrap_or_else(|e| e.into_inner()).iter());
        // A row over the size limit fails the statement but leaves its writes in place.
        too_large.map_or(Ok(()), Err)
    }

    /// The `(table, column)`s this transaction's DML wrote with `PENDING_COMMIT_TIMESTAMP()`.
    /// Spanner rejects reading them before commit.
    pub fn pending_commit_ts(&self) -> Vec<(TableId, usize)> {
        self.inner.lock().pending.clone()
    }

    /// Commits DML effects plus `mutations`, which are resolved against `catalog`.
    pub fn commit(&self, catalog: &Arc<Catalog>, mutations: &[Mutation]) -> Result<CommitOutcome> {
        let mut inner = self.inner.lock();
        // A commit sent again (clients retry one that failed with RESOURCE_EXHAUSTED or
        // UNAVAILABLE) answers as the first did (`conformance/cases/mutations/commit_retry.case`).
        if inner.status == Status::Committed
            && let Some(c) = inner.commit
        {
            return Ok(c);
        }
        if inner.status == Status::CommitFailed
            && let Some(e) = &inner.invalid
        {
            return Err(e.clone());
        }
        Self::active(&inner)?;
        let dml_ops = inner.dml.len();
        let all: Vec<Mutation>;
        let muts = if inner.dml.is_empty() {
            mutations
        } else {
            all = inner.dml.iter().chain(mutations).cloned().collect();
            &all
        };
        let result = self.db.commit(CommitInput {
            read_ts: inner.snapshot.as_ref().map(|s| s.ts),
            reads: &inner.reads,
            catalog,
            mutations: muts,
            dml_ops,
            dml_now: &inner.dml_now,
            drawn: &inner.drawn,
            marks: self.marks,
            age: self.age,
        });
        inner.claim = None;
        match &result {
            Ok(c) => {
                inner.status = Status::Committed;
                inner.commit = Some(*c);
            }
            Err(e) if e.code == spanbolt_storage::Code::Aborted => {
                inner.status = Status::Aborted;
                let reads = std::mem::take(&mut inner.reads);
                inner.lost = Some(Arc::new(Footprint::new(catalog, reads, muts)));
            }
            Err(e) => {
                inner.status = Status::CommitFailed;
                inner.invalid = Some(e.clone());
            }
        }
        // The transaction stays answerable after its commit; it no longer needs its view.
        inner.snapshot = None;
        inner.local = None;
        inner.reads = ReadSet::default();
        inner.dml = Vec::new();
        inner.dml_now = Vec::new();
        inner.drawn = Vec::new();
        inner.pending = Vec::new();
        result
    }

    /// The catalog mutations should be resolved against: the snapshot's if pinned, else the latest.
    pub fn catalog(&self) -> Arc<Catalog> {
        let inner = self.inner.lock();
        match &inner.snapshot {
            Some(s) => s.state.catalog.clone(),
            None => self.db.latest().state.catalog.clone(),
        }
    }

    /// Rolls back. After a commit Cloud Spanner refuses; the emulator refuses after a commit
    /// that succeeded and rolls back one that failed.
    pub fn rollback(&self) -> Result<()> {
        let mut inner = self.inner.lock();
        match inner.status {
            Status::Active | Status::CommitFailed if !inner.prod => {
                inner.status = Status::RolledBack;
            }
            Status::Active => inner.status = Status::RolledBack,
            Status::Committed | Status::CommitFailed if inner.prod => {
                return Err(Error::failed_precondition(
                    "Cannot rollback a transaction after Commit() has been called.",
                ));
            }
            Status::Committed => {
                return Err(Error::failed_precondition(
                    "Cannot rollback a transaction after it has been committed.",
                ));
            }
            _ => {}
        }
        inner.claim = None;
        Ok(())
    }

    /// Whether a commit has run: it succeeded, failed or aborted.
    pub fn is_finished(&self) -> bool {
        matches!(
            self.inner.lock().status,
            Status::Committed | Status::CommitFailed | Status::Aborted
        )
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().status == Status::Active
    }
}

/// A read-only transaction or single read: a pinned version, no locks.
#[derive(Clone)]
pub struct ReadOnlyTxn {
    pub version: Arc<Version>,
    /// The read timestamp clients are told: when a strong read was served, or the stale bound's
    /// timestamp. At least `version.ts`, except for a read from before the database existed.
    pub read_ts: Timestamp,
    /// Emulator-compat mode: the staleness error every read returns once it has resolved its
    /// table, key set or query (see [`Database::read_only`]).
    pub expired: Option<Error>,
}

impl ReadOnlyTxn {
    /// Reads `version` as of its own timestamp.
    pub fn new(version: Arc<Version>) -> ReadOnlyTxn {
        ReadOnlyTxn {
            read_ts: version.ts,
            version,
            expired: None,
        }
    }

    /// Fails with the deferred staleness error, if any.
    pub fn check_expired(&self) -> Result<()> {
        match &self.expired {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    pub fn read(
        &self,
        resolve: impl FnOnce(&Catalog) -> Result<(Target, KeySet)>,
    ) -> Result<ReadView> {
        let state = self.version.state.clone();
        let (target, keys) = resolve(&state.catalog)?;
        self.check_expired()?;
        let spans = state.spans(target, &keys)?;
        Ok(ReadView {
            state,
            target,
            spans,
            ts: self.version.ts,
        })
    }
}

/// A read-only transaction kept between requests (`BeginTransaction`, or begun inline): its read
/// timestamp, and the version it reads while it is in use.
///
/// Holding the version for the transaction's whole life would keep that version's whole state
/// alive after the history drops it, and clients never close read-only transactions: a client per
/// test that runs a PartitionQuery on a multiplexed session leaves one behind each time, each
/// pinning a different version under a steady writer, until the hour-long transaction sweep.
/// So the version stays pinned only while the transaction is read: [`release_if_idle`]
/// (from the session sweeper) drops the pin of a transaction not read since its previous call,
/// and the next read finds the version in the database's history again by timestamp. If the
/// history has dropped it by then (more than its cap of versions or schema changes since), that
/// read fails as garbage collected, like a stale read at the same timestamp.
///
/// [`release_if_idle`]: OpenReadOnlyTxn::release_if_idle
pub struct OpenReadOnlyTxn {
    db: Arc<Database>,
    /// The version's timestamp: finds it again in the history.
    ts: Timestamp,
    /// The read timestamp (now at begin, or the bound's timestamp); the retention period counts
    /// from here. A strong read of a database nobody wrote to for hours gets an old version, and
    /// must not count as stale for it.
    read_at: Timestamp,
    pin: Mutex<Option<Arc<Version>>>,
    used: AtomicBool,
}

impl OpenReadOnlyTxn {
    /// Begins a transaction reading `db` at `bound`, its version pinned until it goes idle.
    pub fn begin(db: Arc<Database>, bound: TimestampBound) -> Result<OpenReadOnlyTxn> {
        let ro = db.read_only(bound)?;
        Ok(OpenReadOnlyTxn {
            db,
            ts: ro.version.ts,
            read_at: ro.read_ts,
            pin: Mutex::new(Some(ro.version)),
            used: AtomicBool::new(true),
        })
    }

    /// The transaction's read timestamp.
    pub fn read_ts(&self) -> Timestamp {
        self.read_at
    }

    /// The version one request reads. Every read checks the retention period, as Spanner and the
    /// emulator do: a transaction older than `version_retention_period` can no longer read. In
    /// emulator-compat mode the read fails only after resolving what it reads, as in the emulator.
    pub fn reader(&self) -> Result<ReadOnlyTxn> {
        let expired = match self.db.check_retention(self.read_at) {
            Ok(()) => None,
            Err(e) if !self.db.prod_messages() => Some(e),
            Err(e) => return Err(e),
        };
        self.used.store(true, Ordering::Relaxed);
        let mut pin = self.pin.lock();
        let version = match &*pin {
            Some(v) => v.clone(),
            None => {
                let v = self.db.find_version(self.ts)?;
                *pin = Some(v.clone());
                v
            }
        };
        Ok(ReadOnlyTxn {
            version,
            read_ts: self.read_at,
            expired,
        })
    }

    /// Unpins the version if the transaction hasn't been read since the previous call. Returns
    /// whether it did.
    pub fn release_if_idle(&self) -> bool {
        if self.used.swap(false, Ordering::Relaxed) {
            return false;
        }
        self.pin.lock().take().is_some()
    }

    /// Whether the version is pinned (tests).
    pub fn is_pinned(&self) -> bool {
        self.pin.lock().is_some()
    }
}
