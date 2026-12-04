//! Receiving from a queue: `SELECT ... FROM RECEIVE_<queue>(...)`, and renewing leases with
//! `RENEWLEASE_<queue>(lease_tokens => [...])`; on a PostgreSQL database
//! `spanner.receive_<queue>(...)` and `spanner.renewlease_<queue>(...)` (#322).
//!
//! A queue function can only sit under a chain of projections (`SELECT Id, Payload FROM
//! RECEIVE_Q()`, `SELECT * FROM (SELECT Id FROM RECEIVE_Q())`); anything else is "combined with
//! other SQL". Production allows only columns there; the emulator any expression. The call plans
//! as a [`crate::ops::WithRef`] on [`ROWS`], so the projections run in the operator tree; [`run`]
//! puts each batch there and runs the tree once per batch, outside the usual query path.
//!
//! Production (recorded on Cloud Spanner, `conformance/cases/ddl/queues_receive.case`): only
//! ExecuteStreamingSql in a single-use strong read; messages in (DeliverTime, key) order, those
//! not yet due left out; each delivered message is leased for [`LEASE`] and hidden from other
//! receives until a little after the lease ends ([`REDELIVERY_GRACE`]); the stream lasts
//! `max_duration` (until the client goes away without one) and looks for messages again at once
//! after a batch, [`RESCAN`] after an empty look. Leases live in the database
//! ([`spanbolt_txn::QueueLeases`]), so an Ack, or another receive, sees them.
//!
//! The emulator (`backend/query/queue/queryable_queue_tvfs.cc`, `frontend/handlers/queries.cc`):
//! any API and transaction; messages in key order; a stream lasts `max_duration` (1s by default)
//! and looks every 50 ms, each look one batch; leases are per stream, with mock tokens
//! (`mock-lease-token-<n>`), so another receive gets the same messages.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use googlesql_sys::proto::ResolvedTvfScanProto;
use googlesql_sys::proto::any_resolved_scan_proto::Node as S;
use spanbolt_ddl::Dialect;
use spanbolt_storage::{Code, DbState, Error, Result, Timestamp, Value};
use spanbolt_txn::{Database, Lease};

use crate::catalog::SqlCatalog;
use crate::change_stream::TxnUse;
use crate::engine::RowSink;
use crate::exec::{BoxOp, Cx, Env, Eval, Row};
use crate::plan::{Planned, Planner, Scope};
use crate::types::Type;

/// The WITH entry a queue call reads its rows from (a name SQL can't spell).
pub const ROWS: &str = "\u{0}queue";
/// How long a delivered message is leased (`SpannerLeaseExpirationTimestamp`).
const LEASE: Duration = Duration::from_secs(10);
/// How long after its lease ends a message becomes receivable again in production: fitted to the
/// recordings (not again 11 s after a receive, again after 12 s).
const REDELIVERY_GRACE: Duration = Duration::from_millis(2500);
/// How long a production stream waits after a look that found nothing.
const RESCAN: Duration = Duration::from_secs(10);
/// How often an emulator stream looks.
const EMULATOR_POLL: Duration = Duration::from_millis(50);
const EMULATOR_DEFAULT_DURATION: Duration = Duration::from_secs(1);
const MAX_DURATION: Duration = Duration::from_secs(59 * 60);
const MAX_BATCH: i64 = 1000;

/// Which of a queue's functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Receive,
    RenewLease,
}

/// A planned call of a queue function.
#[derive(Clone)]
pub struct QueueCall {
    /// The queue's name, as the schema spells it.
    pub queue: String,
    /// The function's name, as resolved.
    pub tvf: String,
    pub kind: Kind,
    /// The arguments, each a literal or a parameter.
    pub args: Vec<Eval>,
}

impl std::fmt::Debug for QueueCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Queue({:?} {})", self.kind, self.tvf)
    }
}

/// The receive and renew functions' names for queue `name`: GoogleSQL's `RECEIVE_Q` and
/// `RENEWLEASE_Q`, PostgreSQL's `receive_q` and `renewlease_q` (spanner_pg finds them by that
/// bare name for `spanner.receive_q`).
pub fn function_names(name: &str, pg: bool) -> (String, String) {
    if pg {
        (format!("receive_{name}"), format!("renewlease_{name}"))
    } else {
        (format!("RECEIVE_{name}"), format!("RENEWLEASE_{name}"))
    }
}

/// The queue and function `tvf` names in `cat`, if it is a queue function.
fn lookup(cat: &SqlCatalog, tvf: &str) -> Option<(String, Kind)> {
    let pg = cat.schema.dialect == Dialect::PostgreSql;
    for t in cat.storage.tables.iter().filter(|t| t.queue) {
        let (receive, renew) = function_names(&t.name, pg);
        if tvf.eq_ignore_ascii_case(&receive) {
            return Some((t.name.clone(), Kind::Receive));
        }
        if tvf.eq_ignore_ascii_case(&renew) {
            return Some((t.name.clone(), Kind::RenewLease));
        }
    }
    None
}

/// The error for a queue function used other than under projections.
pub fn combined_error(tvf: &str, dialect: Dialect, compat: bool) -> Error {
    let (code, what, usage) = match (dialect, compat) {
        (_, true) => (Code::InvalidArgument, "TVF", tvf.to_string()),
        (Dialect::PostgreSql, false) => (
            Code::Unimplemented,
            "function",
            format!("\"spanner\".\"{tvf}\""),
        ),
        _ => (Code::Unimplemented, "TVF", tvf.to_string()),
    };
    Error::new(
        code,
        format!(
            "Queue {what} must not be combined with any other SQL statements. Queue records \
             should be read using `SELECT ... FROM {usage}(<args>)`."
        ),
    )
}

/// Whether the query `scan` is a queue function under projections only, the one shape a queue
/// function may take. Production allows no computed expressions in those projections.
pub fn shape_ok(cat: &SqlCatalog, scan: &googlesql_sys::proto::AnyResolvedScanProto) -> bool {
    let compat = cat.emulator_compat;
    let mut cur = scan;
    loop {
        match cur.node.as_ref() {
            Some(S::ResolvedProjectScanNode(p)) => {
                if !compat && !p.expr_list.is_empty() {
                    return false;
                }
                match p.input_scan.as_deref() {
                    Some(s) => cur = s,
                    None => return false,
                }
            }
            Some(S::ResolvedTvfscanNode(t)) => {
                let name = t.tvf.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("");
                return lookup(cat, name).is_some();
            }
            _ => return false,
        }
    }
}

impl Planner<'_> {
    /// A queue function's scan, when `t` calls one: the rows [`run`] puts in [`ROWS`]. `None`
    /// for any other function.
    pub(crate) fn queue_scan(
        &mut self,
        t: &ResolvedTvfScanProto,
        outer: &Scope,
    ) -> Result<Option<Planned>> {
        let name = t.tvf.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("");
        let Some((queue, kind)) = lookup(self.cat, name) else {
            return Ok(None);
        };
        let once = self.queue_in_dml && !self.queue_allowed;
        if !once && (!self.queue_allowed || self.queue.is_some()) {
            return Err(combined_error(
                name,
                self.cat.schema.dialect,
                self.opts.emulator_compat,
            ));
        }
        let mut args = Vec::new();
        for (i, a) in t.argument_list.iter().enumerate() {
            let Some(e) = a.expr.as_ref() else {
                return Err(argument_error(i));
            };
            use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
            if kind == Kind::Receive
                && !matches!(
                    e.node.as_ref(),
                    Some(E::ResolvedLiteralNode(_) | E::ResolvedParameterNode(_))
                )
            {
                return Err(argument_error(i));
            }
            args.push(self.expr(
                e,
                &Scope {
                    cols: &[],
                    up: Some(outer),
                },
            )?);
        }
        let columns = t.parent.as_ref().map_or(&[][..], |p| &p.column_list[..]);
        let width = t
            .column_index_list
            .iter()
            .map(|&i| i as usize + 1)
            .max()
            .unwrap_or(0);
        let mut layout = vec![-1; width];
        for (c, &i) in columns.iter().zip(&t.column_index_list) {
            layout[i as usize] = c.column_id.unwrap_or(-1);
        }
        let call = QueueCall {
            queue,
            tvf: name.to_string(),
            kind,
            args,
        };
        if once {
            return Ok(Some(Planned {
                op: Box::new(Once(call)),
                layout,
            }));
        }
        self.queue = Some(call);
        Ok(Some(Planned {
            op: Box::new(crate::ops::WithRef {
                name: ROWS.to_string(),
            }),
            layout,
        }))
    }
}

fn argument_error(i: usize) -> Error {
    Error::invalid_argument(format!(
        "Argument {i} is not a literal or parameter. Implicit type conversions are not supported."
    ))
}

/// What a queue call runs against.
pub struct Call<'a> {
    pub db: &'a Database,
    pub cat: &'a SqlCatalog,
    /// The state the request's transaction reads (the emulator's first look reads it).
    pub state: &'a Arc<DbState>,
    pub params: &'a [Value],
    pub txn: TxnUse,
    /// Unary ExecuteSql.
    pub unary: bool,
    /// QueryMode PLAN.
    pub plan: bool,
    pub compat: bool,
    pub fields: &'a [(String, Type)],
    /// `projects/../databases/<id>`.
    pub database: &'a str,
}

/// Receive arguments' values.
struct ReceiveArgs {
    batch: usize,
    /// None: until the client goes away.
    duration: Option<Duration>,
}

/// Runs a queue call: the checks in production's order, then batches until the stream ends.
pub fn run(
    call: &Call,
    q: &QueueCall,
    op: &BoxOp,
    positions: &[usize],
    sink: &mut dyn RowSink,
) -> Result<Option<spanbolt_proto::spanner::ResultSetStats>> {
    let compat = call.compat;
    if q.kind == Kind::Receive && !compat {
        if call.unary || call.plan {
            return Err(Error::invalid_argument(
                "Queue receive queries must be executed via ExecuteStreamingSql.",
            ));
        }
        match call.txn {
            TxnUse::SingleUseStrong => {}
            TxnUse::MultiUse => {
                return Err(Error::invalid_argument(
                    "Queue receive queries must be single-use only.",
                ));
            }
            TxnUse::SingleUseOther => {
                return Err(Error::invalid_argument(
                    "Queue receive queries must use strong concurrency.",
                ));
            }
        }
    }
    let draws = call.db.draws();
    let first = Cx {
        state: call.state,
        cat: call.cat,
        params: call.params,
        now: call.db.clock().now(),
        rw: None,
        database: call.database,
        with: RefCell::new(Vec::new()),
        memo: RefCell::new(HashMap::new()),
        seq: spanbolt_storage::sequence::SeqCx::new(&call.state.schema, Some(&draws)),
        profile: None,
    };
    let values = q
        .args
        .iter()
        .map(|a| a(&first, &Env::EMPTY))
        .collect::<Result<Vec<Value>>>()?;
    let emit = |cx: &Cx, rows: Vec<Row>, sink: &mut dyn RowSink| -> Result<()> {
        cx.with.borrow_mut().push((ROWS.to_string(), Rc::new(rows)));
        let out = (|| {
            for r in op.open(cx, &Env::EMPTY)? {
                let r = r?;
                sink.row(
                    positions
                        .iter()
                        .map(|&i| r.get(i).map_or(Value::Null.to_proto(), Value::to_proto))
                        .collect(),
                )?;
            }
            Ok(())
        })();
        cx.with.borrow_mut().pop();
        out
    };
    if q.kind == Kind::RenewLease {
        let rows = renew(call, q, &values)?;
        sink.metadata(crate::engine::metadata(call.fields))?;
        if !call.plan {
            emit(&first, rows, sink)?;
        }
        return Ok(None);
    }
    let args = receive_args(&values, compat)?;
    sink.metadata(crate::engine::metadata(call.fields))?;
    if call.plan {
        return Ok(Some(crate::engine::stats(None)));
    }
    let started = Instant::now();
    let deadline = args.duration.map(|d| started + d);
    let mut stream = Stream {
        compat,
        leased: HashMap::new(),
        tokens: 0,
        track: !call.unary,
    };
    // The emulator's first look runs in the request's transaction; later ones (and every look in
    // production) read the latest state.
    let mut state = if compat {
        call.state.clone()
    } else {
        call.db.latest().state.clone()
    };
    loop {
        if sink.closed() {
            return Ok(None);
        }
        let now = call.db.clock().now();
        let rows = stream.look(call, q, &state, &args, now)?;
        let found = !rows.is_empty();
        if found {
            let cx = Cx {
                state: &state,
                cat: call.cat,
                params: call.params,
                now,
                rw: None,
                database: call.database,
                with: RefCell::new(Vec::new()),
                memo: RefCell::new(HashMap::new()),
                seq: spanbolt_storage::sequence::SeqCx::new(&state.schema, Some(&draws)),
                profile: None,
            };
            emit(&cx, rows, sink)?;
            sink.flush()?;
        }
        if call.unary {
            return Ok(None);
        }
        let wait = match (compat, found) {
            (true, _) => EMULATOR_POLL,
            (false, true) => Duration::ZERO,
            (false, false) => RESCAN,
        };
        let next = Instant::now() + wait;
        // Sleep until the next look, the end, or the client leaving.
        loop {
            let now = Instant::now();
            if deadline.is_some_and(|d| now >= d) {
                return Ok(None);
            }
            if now >= next {
                break;
            }
            if sink.closed() {
                return Ok(None);
            }
            let until = deadline.map_or(next, |d| d.min(next));
            std::thread::sleep(
                until
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(100)),
            );
        }
        state = call.db.latest().state.clone();
    }
}

fn receive_args(values: &[Value], compat: bool) -> Result<ReceiveArgs> {
    let int = |i: usize| match values.get(i) {
        Some(Value::Int64(n)) => Some(*n),
        _ => None,
    };
    let batch = match int(0) {
        Some(n) if !(1..=MAX_BATCH).contains(&n) => {
            return Err(Error::invalid_argument(format!(
                "Max batch size {n} for Queue Receive TVF is invalid; must be between 1 and \
                 {MAX_BATCH}."
            )));
        }
        Some(n) => n as usize,
        None if compat => 10,
        None => 30,
    };
    if let Some(p) = int(1)
        && !(0..=3).contains(&p)
    {
        return Err(Error::invalid_argument(
            "Invalid priority for Queue Receive TVF.",
        ));
    }
    let duration = match values.get(2) {
        Some(Value::String(s)) => match parse_duration(s) {
            Some(d) if d > Duration::ZERO && d <= MAX_DURATION => Some(d),
            _ => return Err(Error::invalid_argument("Invalid max_duration format.")),
        },
        _ if compat => Some(EMULATOR_DEFAULT_DURATION),
        _ => None,
    };
    Ok(ReceiveArgs { batch, duration })
}

/// A duration as absl::ParseDuration reads it: `0`, or numbers with units (`1m1s`, `1.5s`,
/// `1500ms`); None for anything else or a negative one.
fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.strip_prefix('+').unwrap_or(s);
    if s == "0" {
        return Some(Duration::ZERO);
    }
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    let mut rest = s;
    let mut total = 0f64;
    while !rest.is_empty() {
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if n == 0 {
            return None;
        }
        let value: f64 = rest[..n].parse().ok()?;
        rest = &rest[n..];
        let unit = ["ns", "us", "ms", "s", "m", "h"]
            .into_iter()
            .find(|u| rest.starts_with(u))?;
        rest = &rest[unit.len()..];
        total += value
            * match unit {
                "ns" => 1e-9,
                "us" => 1e-6,
                "ms" => 1e-3,
                "s" => 1.0,
                "m" => 60.0,
                _ => 3600.0,
            };
    }
    Duration::try_from_secs_f64(total).ok()
}

/// A queue function inside a DML statement, which the emulator runs as it reads: one batch from
/// the statement's snapshot, with no leases.
struct Once(QueueCall);

impl crate::exec::Op for Once {
    fn explain(&self, b: &mut crate::query_plan::PlanBuilder) -> usize {
        b.node("Queue Receive", Some(crate::query_plan::key(self)), &[])
    }
    fn open<'a>(&'a self, cx: &'a Cx<'a>, env: &'a Env<'a>) -> Result<crate::exec::RowIter<'a>> {
        let values = self
            .0
            .args
            .iter()
            .map(|a| a(cx, env))
            .collect::<Result<Vec<Value>>>()?;
        let rows = match self.0.kind {
            Kind::RenewLease => renew_mock(&values, cx.now)?,
            Kind::Receive => {
                let args = receive_args(&values, true)?;
                let mut stream = Stream {
                    compat: true,
                    leased: HashMap::new(),
                    tokens: 0,
                    track: false,
                };
                stream.emulator_batch(cx.state, &self.0.queue, args.batch, cx.now)
            }
        };
        Ok(Box::new(rows.into_iter().map(Ok)))
    }
    fn describe(&self, out: &mut String, d: usize) {
        crate::exec::indent(out, d);
        out.push_str(&format!("{:?}\n", self.0));
    }
}

/// A message's identity (key and delivery time) and its row.
type Message = (String, Arc<[Value]>);

/// The queue's messages due at `now`, in key order, each with its identity (key and delivery
/// time), and the DeliverTime column's position.
fn due(state: &DbState, queue: &str, now: Timestamp) -> (Vec<Message>, usize) {
    let Some(id) = state.catalog.table_id(queue) else {
        return (Vec::new(), 0);
    };
    let tm = state.catalog.table(id);
    let dt = tm.columns.len().saturating_sub(1);
    let rows = state
        .rows(id)
        .values()
        .filter(|r| match &r[dt] {
            Value::Timestamp(t) => *t <= now,
            _ => true,
        })
        .map(|r| {
            let key: Vec<&Value> = tm.pk.iter().map(|&c| &r[c]).collect();
            (format!("{key:?}|{:?}", r[dt]), r.clone())
        })
        .collect();
    (rows, dt)
}

/// A receive stream's own state.
struct Stream {
    compat: bool,
    /// The emulator's per-stream leases: message -> when it was last delivered.
    leased: HashMap<String, Instant>,
    /// Emulator tokens handed out by this stream.
    tokens: u64,
    /// Whether the emulator stream tracks leases (not for unary ExecuteSql).
    track: bool,
}

impl Stream {
    /// One look: the next batch of the queue's messages, leased, as the function's rows.
    fn look(
        &mut self,
        call: &Call,
        q: &QueueCall,
        state: &DbState,
        args: &ReceiveArgs,
        now: Timestamp,
    ) -> Result<Vec<Row>> {
        if self.compat {
            return Ok(self.emulator_batch(state, &q.queue, args.batch, now));
        }
        let (mut rows, dt) = due(state, &q.queue, now);
        let expires = add(now, LEASE);
        let mut out: Vec<Row> = Vec::new();
        // Production: by delivery time, then key (the rows come in key order).
        rows.sort_by_key(|r| match r.1[dt] {
            Value::Timestamp(t) => t.as_nanos(),
            _ => i128::MIN,
        });
        let mut leases = call.db.queue_leases().lock();
        let grace = REDELIVERY_GRACE.as_nanos() as i128;
        leases
            .leases
            .retain(|_, l| l.expires.as_nanos() + grace > now.as_nanos());
        let queue = q.queue.to_ascii_lowercase();
        for (m, r) in rows {
            if out.len() >= args.batch {
                break;
            }
            let key = (queue.clone(), m);
            if leases.leases.contains_key(&key) {
                continue;
            }
            leases.issued += 1;
            let token = token(call.database, leases.issued, now);
            leases.leases.insert(
                key,
                Lease {
                    token: token.clone(),
                    expires,
                },
            );
            out.push(output_row(&r, expires, token));
        }
        mark_last(&mut out);
        Ok(out)
    }

    /// The emulator's batch: due messages in key order not delivered by this stream in the last
    /// lease period, with mock tokens.
    fn emulator_batch(
        &mut self,
        state: &DbState,
        queue: &str,
        batch: usize,
        now: Timestamp,
    ) -> Vec<Row> {
        let (rows, _) = due(state, queue, now);
        let expires = add(now, LEASE);
        let at = Instant::now();
        let mut out = Vec::new();
        for (m, r) in rows {
            if out.len() >= batch {
                break;
            }
            if self.track {
                if let Some(t) = self.leased.get(&m)
                    && at < *t + LEASE
                {
                    continue;
                }
                self.leased.insert(m, at);
            }
            self.tokens += 1;
            out.push(output_row(
                &r,
                expires,
                format!("mock-lease-token-{}", self.tokens),
            ));
        }
        mark_last(&mut out);
        out
    }
}

/// Flags the last row of a batch.
fn mark_last(out: &mut [Row]) {
    if let Some(last) = out.last_mut()
        && let Some(flag) = last.last_mut()
    {
        *flag = Value::Bool(true);
    }
}

/// A message's row of RECEIVE: its columns, then the lease's expiry and token, and whether it is
/// the last of its batch (set afterwards).
fn output_row(r: &[Value], expires: Timestamp, token: String) -> Row {
    let mut row = r.to_vec();
    row.push(Value::Timestamp(expires));
    row.push(Value::string(&token));
    row.push(Value::Bool(false));
    row
}

fn add(t: Timestamp, d: Duration) -> Timestamp {
    Timestamp::from_nanos(t.as_nanos() + d.as_nanos() as i128)
}

/// A lease token as production's look: base64url of a small proto (an id, 0, a random number and
/// the lease's time in microseconds).
fn token(database: &str, n: u64, now: Timestamp) -> String {
    use std::hash::{BuildHasher, Hash, Hasher};
    let random = std::collections::hash_map::RandomState::new().hash_one((database, n));
    let mut id = std::collections::hash_map::DefaultHasher::new();
    database.hash(&mut id);
    let mut out = Vec::new();
    for (field, v) in [
        (1u8, id.finish() >> 20),
        (2, 0),
        (3, random),
        (4, (now.as_nanos() / 1000) as u64),
    ] {
        out.push(field << 3);
        let mut v = v;
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(out)
}

/// RENEWLEASE's rows: each token's old and new token and new expiry. Production renews leases it
/// handed out and still holds; the emulator renews any token (`<token>-renewed`).
fn renew(call: &Call, q: &QueueCall, values: &[Value]) -> Result<Vec<Row>> {
    let invalid = invalid_token;
    let now = call.db.clock().now();
    if call.compat {
        return renew_mock(values, now);
    }
    let tokens = tokens_of(values);
    let expires = add(now, LEASE);
    let mut rows = Vec::new();
    let queue = q.queue.to_ascii_lowercase();
    let mut leases = call.db.queue_leases().lock();
    for t in tokens {
        let Value::String(old) = &t else {
            return Err(invalid());
        };
        if old.is_empty() {
            return Err(invalid());
        }
        let new = {
            leases.issued += 1;
            let new = token(call.database, leases.issued, now);
            let lease = leases
                .leases
                .iter_mut()
                .find(|((q, _), l)| *q == queue && *l.token == **old && l.expires > now)
                .map(|(_, l)| l)
                .ok_or_else(invalid)?;
            lease.token = new.clone();
            lease.expires = expires;
            new
        };
        rows.push(vec![
            t.clone(),
            Value::string(&new),
            Value::Timestamp(expires),
        ]);
    }
    Ok(rows)
}

/// Splits `s` at its top-level commas (outside quotes and brackets).
fn top_level_split(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut quote, mut start) = (0i32, None, 0);
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(' | '[' | '<') => depth += 1,
            (None, ')' | ']' | '>') => depth -= 1,
            (None, ',') if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Cloud Spanner lists only the arguments a call gives in a queue function's "No matching
/// signature" error; GoogleSQL lists the defaulted ones after them too.
pub fn given_argument_types(sql: &str, mut e: Error) -> Error {
    const NO_MATCH: &str = "No matching signature for ";
    let Some(name) = e.message.strip_prefix(NO_MATCH) else {
        return e;
    };
    let upper = name.to_ascii_uppercase();
    if !upper.starts_with("RECEIVE_") && !upper.starts_with("RENEWLEASE_") {
        return e;
    }
    // The call's place: `[at line:column]`.
    let Some(at) = e.message.rfind("[at ").and_then(|i| {
        let (l, c) = e.message[i + 4..].trim_end_matches(']').split_once(':')?;
        let (l, c): (usize, usize) = (l.parse().ok()?, c.parse().ok()?);
        let line_start: usize = sql.split_inclusive('\n').take(l - 1).map(str::len).sum();
        Some(line_start + c - 1)
    }) else {
        return e;
    };
    let Some(open) = sql.get(at..).and_then(|r| r.find('(')).map(|o| at + o + 1) else {
        return e;
    };
    let rest = &sql[open..];
    let mut depth = 0i32;
    let mut close = None;
    let mut quote = None;
    for (i, c) in rest.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')') if depth == 0 => {
                close = Some(i);
                break;
            }
            (None, ')' | ']') => depth -= 1,
            _ => {}
        }
    }
    let Some(close) = close else {
        return e;
    };
    let args = &rest[..close];
    if args.trim().is_empty() {
        return e;
    }
    let given = top_level_split(args).len();
    const TYPES: &str = "Argument types: ";
    let Some(i) = e.message.find(TYPES).map(|i| i + TYPES.len()) else {
        return e;
    };
    let end = e.message[i..].find('\n').map_or(e.message.len(), |j| i + j);
    let types = top_level_split(&e.message[i..end]);
    if types.len() > given {
        let kept = types[..given].join(", ");
        e.message.replace_range(i..end, &kept);
    }
    e
}

fn tokens_of(values: &[Value]) -> Vec<Value> {
    match values.first() {
        Some(Value::Array(a)) => a.iter().cloned().collect(),
        _ => Vec::new(),
    }
}

/// The emulator's RENEWLEASE: `<token>-renewed` for any token but an empty or NULL one.
fn renew_mock(values: &[Value], now: Timestamp) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for t in tokens_of(values) {
        let Value::String(old) = &t else {
            return Err(invalid_token());
        };
        if old.is_empty() {
            return Err(invalid_token());
        }
        let new = format!("{old}-renewed");
        rows.push(vec![
            t.clone(),
            Value::string(&new),
            Value::Timestamp(add(now, LEASE)),
        ]);
    }
    Ok(rows)
}

fn invalid_token() -> Error {
    Error::invalid_argument(
        "The request has an invalid lease token. Please provide a valid lease token returned by \
         the queue receiver APIs.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn given_argument_types_drops_defaults() {
        let e = Error::invalid_argument(
            "No matching signature for RECEIVE_Q\n Argument types: STRING, INT64, STRING\n \
             Signature: RECEIVE_Q([max_batch_size => INT64])\n Argument 1: x [at 1:16]",
        );
        let e = given_argument_types("SELECT Id FROM RECEIVE_Q('1s')", e);
        assert!(
            e.message.contains("Argument types: STRING\n"),
            "{}",
            e.message
        );
    }

    #[test]
    fn durations() {
        let ok = |s: &str| parse_duration(s).unwrap();
        assert_eq!(ok("1s"), Duration::from_secs(1));
        assert_eq!(ok("1500ms"), Duration::from_millis(1500));
        assert_eq!(ok("1m1s"), Duration::from_secs(61));
        assert_eq!(ok("0"), Duration::ZERO);
        for bad in ["1", "x", "-1s", "", "1d"] {
            assert!(parse_duration(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn tokens_look_like_productions() {
        let t = token(
            "projects/p/instances/i/databases/d",
            1,
            Timestamp::from_nanos(1),
        );
        assert!(t.starts_with('C'), "{t}");
        assert!(!t.contains('='));
    }
}
