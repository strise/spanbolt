//! Reading a change stream: `SELECT ChangeRecord FROM READ_<stream>(...)`, or on a PostgreSQL
//! database `SELECT * FROM spanner.read_json_<stream>(...)` (#278).
//!
//! A change stream's read function can only be the whole query, a projection of its one column
//! over the call ([`plan`]); its arguments must be literals or parameters. It runs outside the
//! operator tree ([`run`]): after the checks Spanner makes (in the order each mode makes them), a
//! query without a partition token returns the stream's two partitions as child partitions
//! records; a query with one streams that partition's records in real time, in 100 ms windows, as
//! the emulator does: the data change records of the commits that became visible, rendered from
//! the database's change log ([`spanbolt_txn::ChangeLog`]), or a heartbeat when a window had none
//! and `heartbeat_milliseconds` passed since the last record. It ends once `end_timestamp` has
//! passed, or when the client goes away.
//!
//! Partition tokens are opaque to clients: base64url of the token version, the database's
//! incarnation (when its change log started), the partition's index and start, its epoch, and the
//! stream's name. Without churning (production mode by default) a stream has two partitions that
//! never end, and data goes to one of them (the second in production, the first in the emulator);
//! the other only heartbeats.
//!
//! With churning (`--emulator-compat` by default, as the emulator's
//! `--enable_change_stream_churning`), partitions end every churn interval and hand over to
//! children, as the emulator's churner does ([`Churn`]): one lineage moves (one partition to one),
//! the other alternately splits (one to two) and merges (two to one). A read of an ended
//! partition sends its data, then one child partitions record naming its children, and ends.
//! Partitions are a function of the stream's start and the interval, so nothing is stored.
//!
//! Records follow the stream's definition at each commit (its tables and columns, its
//! `value_capture_type`, `exclude_insert` / `exclude_update` / `exclude_delete`, and
//! `allow_txn_exclusion` for transactions sent with `exclude_txn_from_change_streams`), so an
//! ALTER applies to later commits only. Row deletion policies' deletes (TTL) come as a system
//! transaction tagged `RowDeletionPolicy`, which `exclude_ttl_deletes` and `exclude_delete` leave
//! out. A delete that cascades to interleaved rows comes as Cloud Spanner records it, a walk of
//! the deleted rows in descending key order (#344, [`row_order`]).
//!
//! A partition query's resume tokens name its position, the commit and how many of its records
//! were sent, or the timestamp of the last heartbeat ([`Position`]), not a row count: a resumed
//! read starts right after its last record, so commits made while the client was away come once,
//! as on Cloud Spanner (#332). The emulator runs a resumed read again from its start, and so
//! does `--emulator-compat`.
//!
//! Both dialects build the same [`Record`]s; GoogleSQL returns each as a `ChangeRecord` STRUCT
//! array, PostgreSQL as a jsonb object with the same fields ([`Format`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use chrono_tz::Tz;
use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
use googlesql_sys::proto::any_resolved_scan_proto::Node as S;
use googlesql_sys::proto::{ResolvedQueryStmtProto, ResolvedTvfScanProto};
use serde_json::Value as Json;
use spanbolt_ddl::{ChangeStream, Dialect, Schema};
use spanbolt_proto::spanner as pb;
use spanbolt_storage::{Code, Error, Result, TableId, Timestamp, Value};
use spanbolt_txn::{CommitChanges, Database, RowChange};

use crate::catalog::SqlCatalog;
use crate::engine::RowSink;
use crate::plan::{Planner, literal_of, type_of};
use crate::types::Type;

/// The read function of each change stream: `READ_<stream>`.
const PREFIX: &str = "READ_";
/// Its one output column.
const OUTPUT_COLUMN: &str = "ChangeRecord";
/// How far ahead of now a read may start (the emulator's `kChangeStreamsMaxStartTimestampDelay`).
const MAX_START_DELAY: Duration = Duration::from_secs(10 * 60);
/// The longest retention period a change stream can have: production refuses a start before now
/// minus this before it looks at the stream.
const MAX_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);
const MIN_HEARTBEAT_MS: i64 = 100;
const MAX_HEARTBEAT_MS: i64 = 300_000;
/// A partition query reads in windows of this much real time.
const WINDOW: Duration = Duration::from_millis(100);
/// Partitions an initial query returns.
const PARTITIONS: u8 = 2;
/// Version 2 added the epoch; version 1 tokens read as epoch 0.
const TOKEN_VERSION: u8 = 2;
const ARGS: usize = 5;

/// A planned change stream read.
#[derive(Debug, Clone)]
pub struct ChangeStreamRead {
    /// The stream's name, as the schema spells it.
    pub stream: String,
    /// The read function's name, as resolved (`READ_cs`).
    pub tvf: String,
    /// `start_timestamp`, `end_timestamp`, `partition_token`, `heartbeat_milliseconds` and
    /// `read_options`; or the position of the first argument that is neither a literal nor a
    /// parameter (an error whose place in the order of checks depends on the mode).
    pub args: std::result::Result<[Arg; ARGS], usize>,
}

/// Where an argument's value comes from.
#[derive(Debug, Clone)]
pub enum Arg {
    /// A literal (NULL for an omitted argument).
    Value(Value),
    /// A query parameter, by its index among the statement's parameters.
    Param(usize),
}

/// The read function's prefix in `dialect`: `READ_`, or PostgreSQL's `read_json_` (in schema
/// `spanner`).
fn prefix(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::PostgreSql => "read_json_",
        _ => PREFIX,
    }
}

/// The change stream `tvf` reads in `schema`, if it is a change stream read function.
fn stream_of<'s>(schema: &'s Schema, tvf: &str) -> Option<&'s str> {
    let prefix = prefix(schema.dialect);
    let name = tvf
        .get(..prefix.len())
        .filter(|p| p.eq_ignore_ascii_case(prefix))
        .map(|_| &tvf[prefix.len()..])?;
    schema
        .opaque
        .iter()
        .find(|o| o.kind.eq_ignore_ascii_case("CHANGE STREAM") && o.name.eq_ignore_ascii_case(name))
        .map(|o| o.name.as_str())
}

/// The error for a read function used other than as `SELECT ChangeRecord FROM READ_cs(...)`
/// (PostgreSQL: `SELECT * FROM spanner.read_json_cs(...)`; production calls it a function there).
pub fn combined_error(tvf: &str, dialect: Dialect, compat: bool) -> Error {
    let (what, usage) = match dialect {
        Dialect::PostgreSql => (
            if compat { "TVF" } else { "function" },
            format!("select * from \"spanner\".\"{tvf}\"(<args>)"),
        ),
        _ => ("TVF", format!("SELECT {OUTPUT_COLUMN} FROM {tvf}(<args>)")),
    };
    Error::new(
        Code::Unimplemented,
        format!(
            "Change stream {what} must not be combined with any other SQL statements. Change \
             stream records should be read using `{usage}`."
        ),
    )
}

/// The error for a change stream read function inside a larger query, if `t` calls one.
pub fn check_nested(cat: &SqlCatalog, t: &ResolvedTvfScanProto) -> Result<()> {
    let name = t.tvf.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("");
    match stream_of(&cat.schema, name) {
        Some(_) => Err(combined_error(
            name,
            cat.schema.dialect,
            cat.emulator_compat,
        )),
        None => Ok(()),
    }
}

/// A query that reads a change stream: a projection of the read function's one column over the
/// call, nothing else. `None` for any other query (a read function elsewhere in it fails in
/// [`check_nested`] when the planner reaches it).
pub fn plan(
    planner: &mut Planner,
    q: &ResolvedQueryStmtProto,
    compat: bool,
) -> Result<Option<ChangeStreamRead>> {
    let Some(S::ResolvedProjectScanNode(project)) = q.query.as_ref().and_then(|s| s.node.as_ref())
    else {
        return Ok(None);
    };
    let Some(S::ResolvedTvfscanNode(tvf)) =
        project.input_scan.as_ref().and_then(|s| s.node.as_ref())
    else {
        return Ok(None);
    };
    let name = tvf
        .tvf
        .as_ref()
        .and_then(|f| f.name.clone())
        .unwrap_or_default();
    let Some(stream) = stream_of(&planner.cat.schema, &name).map(str::to_string) else {
        return Ok(None);
    };
    // Production lets the column be renamed (`SELECT ChangeRecord AS r`); the emulator doesn't.
    // (PostgreSQL's `SELECT *` names it after the function.)
    let dialect = planner.cat.schema.dialect;
    let shape_ok = q.output_column_list.len() == 1
        && project.expr_list.is_empty()
        && tvf.alias.as_deref().unwrap_or("").is_empty()
        && (!compat
            || dialect == Dialect::PostgreSql
            || q.output_column_list[0].name.as_deref() == Some(OUTPUT_COLUMN));
    if !shape_ok {
        return Err(combined_error(&name, dialect, compat));
    }
    Ok(Some(ChangeStreamRead {
        stream,
        tvf: name,
        args: arguments(planner, tvf)?,
    }))
}

fn arguments(
    planner: &mut Planner,
    tvf: &ResolvedTvfScanProto,
) -> Result<std::result::Result<[Arg; ARGS], usize>> {
    let mut args: [Arg; ARGS] = std::array::from_fn(|_| Arg::Value(Value::Null));
    for (i, a) in tvf.argument_list.iter().enumerate().take(ARGS) {
        let Some(e) = a.expr.as_ref() else {
            return Ok(Err(i));
        };
        args[i] = match e.node.as_ref() {
            Some(E::ResolvedLiteralNode(_)) => match literal_of(e) {
                Some(v) => Arg::Value(v),
                None => return Err(Error::internal("change stream argument literal")),
            },
            Some(E::ResolvedParameterNode(p)) => {
                let name = p.name.clone().unwrap_or_default();
                Arg::Param(planner.param_index(&name, type_of(e)?))
            }
            _ => return Ok(Err(i)),
        };
    }
    Ok(Ok(args))
}

/// How the request's transaction suits a change stream read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnUse {
    /// A single-use strong read-only transaction (or no selector, which is one).
    SingleUseStrong,
    /// A single-use transaction that is not a strong read.
    SingleUseOther,
    /// A transaction that begins or continues: read-write, partitioned DML or read-only.
    MultiUse,
}

impl TxnUse {
    /// The use the request's selector makes; `read_write`: it runs in a read-write or
    /// partitioned DML transaction.
    pub fn of(sel: Option<&pb::TransactionSelector>, read_write: bool, compat: bool) -> TxnUse {
        use pb::transaction_options::Mode;
        use pb::transaction_options::read_only::TimestampBound;
        use pb::transaction_selector::Selector;
        if read_write {
            return TxnUse::MultiUse;
        }
        match sel.and_then(|s| s.selector.as_ref()) {
            None => TxnUse::SingleUseStrong,
            Some(Selector::SingleUse(o)) => match &o.mode {
                Some(Mode::ReadOnly(ro)) => match ro.timestamp_bound {
                    Some(TimestampBound::Strong(true)) => TxnUse::SingleUseStrong,
                    // Spanner reads strong when no bound is set; the emulator wants one.
                    None if !compat => TxnUse::SingleUseStrong,
                    _ => TxnUse::SingleUseOther,
                },
                _ => TxnUse::SingleUseOther,
            },
            Some(_) => TxnUse::MultiUse,
        }
    }
}

/// What a read runs against.
pub struct Call<'a> {
    pub db: &'a Database,
    /// The schema the query was planned against.
    pub schema: &'a Arc<Schema>,
    pub params: &'a [Value],
    pub txn: TxnUse,
    /// Unary ExecuteSql, which can't read a change stream.
    pub unary: bool,
    /// QueryMode PLAN: checked, not run.
    pub plan: bool,
    pub compat: bool,
    pub fields: &'a [(String, Type)],
}

/// The arguments' values.
struct Args {
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    token: Option<String>,
    heartbeat: Option<i64>,
    read_options: bool,
}

fn timestamp(v: &Value) -> Result<Option<Timestamp>> {
    match v {
        Value::Null => Ok(None),
        Value::Timestamp(t) => Ok(Some(*t)),
        v => Err(Error::internal(format!("change stream timestamp {v:?}"))),
    }
}

impl Args {
    fn of(args: &[Arg; ARGS], params: &[Value]) -> Result<Args> {
        let vals: Vec<&Value> = args
            .iter()
            .map(|a| match a {
                Arg::Value(v) => v,
                Arg::Param(i) => params.get(*i).unwrap_or(&Value::Null),
            })
            .collect();
        Ok(Args {
            start: timestamp(vals[0])?,
            end: timestamp(vals[1])?,
            token: match vals[2] {
                Value::String(s) => Some(s.to_string()),
                _ => None,
            },
            heartbeat: match vals[3] {
                Value::Int64(n) => Some(*n),
                _ => None,
            },
            read_options: !vals[4].is_null(),
        })
    }
}

fn period(compat: bool) -> &'static str {
    if compat { "." } else { "" }
}

fn api_error(compat: bool) -> Error {
    Error::invalid_argument(format!(
        "Change stream queries are not supported for the ExecuteSql API. Change stream queries \
         must be strong reads executed via single use transactions using the ExecuteStreamingSql \
         API{}",
        period(compat)
    ))
}

fn txn_error(txn: TxnUse, compat: bool) -> Option<Error> {
    let tail = "Change stream queries must be strong reads executed via single use transactions \
                using the ExecuteStreamingSql API";
    match txn {
        TxnUse::SingleUseStrong => None,
        TxnUse::SingleUseOther if !compat => Some(Error::invalid_argument(format!(
            "Invalid concurrency mode for change stream query. {tail}"
        ))),
        _ => Some(Error::invalid_argument(format!(
            "Change stream queries are not supported for multi use transactions. {tail}{}",
            period(compat)
        ))),
    }
}

fn argument_error(tvf: &str, i: usize) -> Error {
    Error::invalid_argument(format!(
        "Invalid argument of change stream TVF {tvf}. Argument {i} is not a literal or parameter. \
         Implicit type conversions are not supported."
    ))
}

/// A timestamp as the emulator prints it (`+00:00`), or as Cloud Spanner does in most messages
/// and in PostgreSQL's records: at the offset of `tz`, America/Los_Angeles whatever the
/// database's `default_time_zone` (`2026-12-04T02:30:06.22847-08:00`;
/// `sql/change_stream_read_messages.case`).
fn rfc3339(t: Timestamp, tz: Option<Tz>) -> String {
    let Some(tz) = tz else {
        return t.format_offset();
    };
    let offset = crate::time::offset_secs(t, tz);
    let local = Timestamp {
        secs: t.secs + i64::from(offset),
        nanos: t.nanos,
    };
    let mut out = local.format_offset();
    out.truncate(out.len() - "+00:00".len());
    let a = offset.abs();
    let sign = if offset < 0 { '-' } else { '+' };
    out.push_str(&format!("{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60));
    out
}

/// A timestamp as Cloud Spanner's too-old message prints it: `2026-12-04 10:41:02.018435+00`.
fn pg_style(t: Timestamp) -> String {
    let s = t.to_rfc3339().replacen('T', " ", 1);
    match s.strip_suffix('Z') {
        Some(s) => format!("{s}+00"),
        None => s,
    }
}

fn add(t: Timestamp, d: Duration) -> Timestamp {
    Timestamp::from_nanos(t.as_nanos() + d.as_nanos() as i128)
}

fn sub(t: Timestamp, d: Duration) -> Timestamp {
    Timestamp::from_nanos(t.as_nanos() - d.as_nanos() as i128)
}

/// The stream's definition in `schema`.
fn find_stream(schema: &Schema, name: &str) -> Option<ChangeStream> {
    schema
        .change_streams()
        .into_iter()
        .find(|cs| cs.name.eq_ignore_ascii_case(name))
}

/// The argument values' checks, in the mode's order.
fn check_values(
    a: &Args,
    call: &Call,
    stream: &ChangeStream,
    now: Timestamp,
) -> Result<(Timestamp, Option<Timestamp>, Duration)> {
    let compat = call.compat;
    // Production prints its messages' timestamps in America/Los_Angeles, even when the database
    // has another default time zone.
    let tz = (!compat).then_some(crate::time::DEFAULT_TZ);
    let ts = |t: Timestamp| rfc3339(t, tz);
    let heartbeat_null = || Error::invalid_argument("heartbeat_milliseconds must not be null.");
    // Production checks the heartbeat is set before the timestamps.
    if !compat && a.heartbeat.is_none() {
        return Err(heartbeat_null());
    }
    let start = a
        .start
        .ok_or_else(|| Error::invalid_argument("start_timestamp must not be null."))?;
    let latest = add(now, MAX_START_DELAY);
    // Production first checks the start lies within the longest retention period of now, and
    // says so in the future message's words either way.
    let window = sub(now, MAX_RETENTION);
    if !compat && (start < window || start > latest) {
        return Err(Error::new(
            Code::OutOfRange,
            format!(
                "Specified start_timestamp is too far in the {}. Please specify a \
                 start_timestamp within the earliest read timestamp: {}, and the current maximum \
                 start timestamp: {}. Received start_timestamp: {}.",
                if start < window { "past" } else { "future" },
                ts(window),
                ts(latest),
                ts(start)
            ),
        ));
    }
    let horizon = sub(now, stream.retention());
    let (floor, pruned) = {
        let log = call.db.changes().read();
        let mut floor = log.stream_created(&stream.name).max(log.since());
        let pruned = log.pruned_until();
        if let Some(p) = pruned {
            floor = floor.max(Timestamp::from_nanos(p.as_nanos() + 1));
        }
        (floor, pruned)
    };
    let earliest = horizon.max(floor);
    // A start the stream covered but whose records are past its retention (an old partition
    // token's start, a day later): production answers in the first message's words, with the
    // retention horizon as the earliest read timestamp. A start before the stream existed gets
    // the message below.
    if !compat && start >= floor && start < horizon && pruned.is_none_or(|p| start > p) {
        return Err(Error::new(
            Code::OutOfRange,
            format!(
                "Specified start_timestamp is too far in the past. Please specify a \
                 start_timestamp within the earliest read timestamp: {}, and the current maximum \
                 start timestamp: {}. Received start_timestamp: {}.",
                ts(horizon),
                ts(latest),
                ts(start)
            ),
        ));
    }
    if start < earliest || pruned.is_some_and(|p| start <= p) {
        return Err(Error::new(
            Code::OutOfRange,
            if compat {
                format!(
                    "Specified start_timestamp is too far in the past. Please specify a \
                     start_timestamp within the earliest read timestamp: {}. Received \
                     start_timestamp: {}.",
                    ts(earliest),
                    ts(start)
                )
            } else {
                format!(
                    "Specified start_timestamp is too far in the past. Please specify a \
                     start_timestamp greater than or equal to the earliest read timestamp: {}. \
                     Received start_timestamp: {}.",
                    pg_style(earliest),
                    pg_style(start)
                )
            },
        ));
    }
    if start > latest {
        return Err(Error::new(
            Code::OutOfRange,
            format!(
                "Specified start_timestamp is too far in the future. Please specify a \
                 start_timestamp within the earliest read timestamp: {}, and the current maximum \
                 start timestamp: {}. Received start_timestamp: {}.",
                ts(earliest),
                ts(latest),
                ts(start)
            ),
        ));
    }
    if let Some(end) = a.end
        && start > end
    {
        return Err(Error::invalid_argument(format!(
            "If end_timestamp is specified, start_timestamp must be <= end_timestamp. Received \
             start_timestamp: {}, end_timestamp: {}.",
            ts(start),
            ts(end)
        )));
    }
    let hb = a.heartbeat.ok_or_else(heartbeat_null)?;
    if !(MIN_HEARTBEAT_MS..=MAX_HEARTBEAT_MS).contains(&hb) {
        return Err(Error::new(
            if compat {
                Code::OutOfRange
            } else {
                Code::InvalidArgument
            },
            format!(
                "heartbeat_milliseconds must be within min {MIN_HEARTBEAT_MS} and max \
                 {MAX_HEARTBEAT_MS}. Received heartbeat_milliseconds: {hb}."
            ),
        ));
    }
    if a.read_options {
        return Err(Error::new(
            if compat {
                Code::Unimplemented
            } else {
                Code::InvalidArgument
            },
            "read_options must be null.",
        ));
    }
    Ok((start, a.end, Duration::from_millis(hb as u64)))
}

/// A partition of a stream: what its token names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The database's incarnation: when its change log started.
    pub since: Timestamp,
    pub stream: String,
    pub index: u8,
    /// When the partition starts.
    pub start: Timestamp,
    /// How many times the stream's partitions churned before this one started ([`Churn`]).
    pub epoch: u32,
}

impl Token {
    pub fn encode(&self) -> String {
        let mut b = Vec::with_capacity(32 + self.stream.len());
        b.push(TOKEN_VERSION);
        b.extend_from_slice(&self.since.secs.to_be_bytes());
        b.extend_from_slice(&self.since.nanos.to_be_bytes());
        b.push(self.index);
        b.extend_from_slice(&self.start.secs.to_be_bytes());
        b.extend_from_slice(&self.start.nanos.to_be_bytes());
        b.extend_from_slice(&self.epoch.to_be_bytes());
        b.extend_from_slice(self.stream.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    pub fn decode(s: &str) -> Option<Token> {
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .ok()?;
        let (&version, rest) = b.split_first()?;
        if !(1..=TOKEN_VERSION).contains(&version) {
            return None;
        }
        let ts = |r: &[u8]| -> Option<(Timestamp, usize)> {
            let secs = i64::from_be_bytes(r.get(..8)?.try_into().ok()?);
            let nanos = u32::from_be_bytes(r.get(8..12)?.try_into().ok()?);
            (nanos < 1_000_000_000).then_some((Timestamp { secs, nanos }, 12))
        };
        let (since, n) = ts(rest)?;
        let rest = &rest[n..];
        let (&index, rest) = rest.split_first()?;
        let (start, n) = ts(rest)?;
        let mut rest = &rest[n..];
        let mut epoch = 0;
        if version >= 2 {
            epoch = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
            rest = &rest[4..];
        }
        let stream = std::str::from_utf8(rest).ok()?.to_string();
        Some(Token {
            since,
            stream,
            index,
            start,
            epoch,
        })
    }
}

fn token_error(tok: &str, compat: bool) -> Error {
    Error::invalid_argument(if compat {
        format!(
            "Specified partition_token is invalid, as it does not belong to the Change Stream \
             associated with the TVF. Received partition_token: {tok}."
        )
    } else {
        format!(
            "Specified partition_token is invalid. Please provide a partition_token obtained from \
             the ChildPartitionsRecord. Received partition_token: '{tok}'."
        )
    })
}

/// Partition reads streaming now (tests watch that a cancelled read stops).
static LIVE_READS: AtomicUsize = AtomicUsize::new(0);

/// The number of partition reads running.
pub fn live_reads() -> usize {
    LIVE_READS.load(Ordering::Acquire)
}

struct Live;

impl Live {
    fn start() -> Live {
        LIVE_READS.fetch_add(1, Ordering::AcqRel);
        Live
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        LIVE_READS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs a change stream read: checks, then the initial query's child partitions records or a
/// partition's records.
pub fn run(
    read: &ChangeStreamRead,
    call: &Call,
    sink: &mut dyn RowSink,
) -> Result<Option<pb::ResultSetStats>> {
    let compat = call.compat;
    // The emulator checks the API and transaction before the arguments; production checks the
    // arguments' kinds first, then the API and transaction, then their values.
    if compat {
        if call.unary {
            return Err(api_error(compat));
        }
    } else {
        if let Err(i) = read.args {
            return Err(argument_error(&read.tvf, i));
        }
        if call.unary {
            return Err(api_error(compat));
        }
        if let Some(e) = txn_error(call.txn, compat) {
            return Err(e);
        }
    }
    let args = match &read.args {
        Ok(a) => Args::of(a, call.params)?,
        Err(i) => return Err(argument_error(&read.tvf, *i)),
    };
    let stream = find_stream(call.schema, &read.stream)
        .ok_or_else(|| Error::not_found(format!("Change stream {} not found", read.stream)))?;
    // On the commit clock: no earlier than any commit timestamp handed out, as the live window's
    // upper bound ([`Database::change_horizon`]) is (#330).
    let now = call.db.clock().read_ts();
    let (start, end, heartbeat) = check_values(&args, call, &stream, now)?;
    if compat && let Some(e) = txn_error(call.txn, compat) {
        return Err(e);
    }
    let (since, partition_start, churn) = {
        let log = call.db.changes().read();
        let created = log.stream_created(&stream.name);
        (
            log.since(),
            created,
            log.churn().map(|every| Churn {
                base: created,
                every,
            }),
        )
    };
    let token = match &args.token {
        None => None,
        Some(t) => match Token::decode(t) {
            Some(tok)
                if tok.since == since
                    && tok.stream.eq_ignore_ascii_case(&stream.name)
                    && match &churn {
                        None => tok.epoch == 0 && tok.index < PARTITIONS,
                        Some(c) => {
                            tok.index < Churn::slots(tok.epoch) && tok.start == c.start(tok.epoch)
                        }
                    } =>
            {
                Some(tok)
            }
            _ => return Err(token_error(t, compat)),
        },
    };
    // A partition that churned covers its start to its end, both included.
    if let (Some(c), Some(tok)) = (&churn, &token) {
        let (from, to) = (c.start(tok.epoch), c.start(tok.epoch + 1));
        if start < from || start > to {
            let ts = |t: Timestamp| rfc3339(t, None);
            return Err(Error::new(
                Code::OutOfRange,
                format!(
                    "Specified start_timestamp is invalid for the partition. Please specify a \
                     start_timestamp within {} and {}. Received start_timestamp: {}.",
                    ts(from),
                    ts(to),
                    ts(start)
                ),
            ));
        }
    }
    sink.metadata(crate::engine::metadata(call.fields))?;
    if call.plan {
        return Ok(Some(crate::engine::stats(None)));
    }
    let format = Format::of(call.schema, compat);
    let Some(token) = token else {
        if let Some(c) = &churn {
            // The partitions live at the start, each in its own record.
            let epoch = c.epoch_at(start);
            for i in 0..Churn::slots(epoch) {
                let tok = c.token(since, &stream.name, epoch, i);
                let record = Record::ChildPartitions {
                    start,
                    seq: u32::from(i) + u32::from(!compat),
                    children: vec![(tok, vec![])],
                };
                sink.row(vec![record.render(format)])?;
            }
            return Ok(None);
        }
        // The initial query: the stream's partitions, each in its own record.
        for i in 0..PARTITIONS {
            let tok = Token {
                since,
                stream: stream.name.clone(),
                index: i,
                start: partition_start,
                epoch: 0,
            };
            let record = Record::ChildPartitions {
                start: if compat { start } else { partition_start },
                seq: u32::from(i) + u32::from(!compat),
                children: vec![(tok.encode(), vec![])],
            };
            sink.row(vec![record.render(format)])?;
        }
        return Ok(None);
    };
    let _live = Live::start();
    let (data, ends) = match &churn {
        // Production puts the data in the second partition, the emulator in the first.
        None => (token.index == u8::from(!compat), None),
        Some(c) => {
            let at = c.start(token.epoch + 1);
            let children = Churn::children(token.epoch, token.index)
                .into_iter()
                .map(|(i, parents)| {
                    let parents = parents
                        .into_iter()
                        .map(|p| c.token(since, &stream.name, token.epoch, p))
                        .collect();
                    (c.token(since, &stream.name, token.epoch + 1, i), parents)
                })
                .collect();
            let record = Record::ChildPartitions {
                start: at,
                seq: 0,
                children,
            };
            (token.index == Churn::DATA, Some((at, record)))
        }
    };
    let from = start.max(token.start);
    let read = Partition {
        stream: &stream.name,
        from,
        end,
        heartbeat,
        data,
        format,
        ends,
    };
    stream_partition(call, &read, now, sink)?;
    Ok(None)
}

/// Partitions that churn every `every` from `base` (the stream's start), as the emulator's
/// churner does. Epoch `k` runs from `base + k * every` (included) to the next (excluded). Slot 0
/// moves each epoch to one new partition; the other lineage splits in even epochs (slot 1 to slots
/// 1 and 2) and merges in odd ones (slots 1 and 2 to slot 1), so even epochs have two partitions
/// and odd ones three. The emulator sends each transaction's data to the partition with the
/// smallest (random) token; here it always goes to slot 1, so data passes through the splits and
/// merges.
#[derive(Debug, Clone, Copy)]
struct Churn {
    base: Timestamp,
    every: Duration,
}

impl Churn {
    /// The slot the data goes to.
    const DATA: u8 = 1;

    fn slots(epoch: u32) -> u8 {
        if epoch.is_multiple_of(2) { 2 } else { 3 }
    }

    fn start(&self, epoch: u32) -> Timestamp {
        Timestamp::from_nanos(
            self.base.as_nanos() + self.every.as_nanos() as i128 * i128::from(epoch),
        )
    }

    /// The epoch live at `t` (0 before the base).
    fn epoch_at(&self, t: Timestamp) -> u32 {
        let since = t.as_nanos() - self.base.as_nanos();
        if since <= 0 {
            return 0;
        }
        u32::try_from(since / self.every.as_nanos() as i128).unwrap_or(u32::MAX - 1)
    }

    fn token(&self, since: Timestamp, stream: &str, epoch: u32, index: u8) -> String {
        Token {
            since,
            stream: stream.to_string(),
            index,
            start: self.start(epoch),
            epoch,
        }
        .encode()
    }

    /// The children of partition `index` of `epoch`: their slots in the next epoch, each with its
    /// parents' slots in this one.
    fn children(epoch: u32, index: u8) -> Vec<(u8, Vec<u8>)> {
        match (index, epoch.is_multiple_of(2)) {
            (0, _) => vec![(0, vec![0])],
            (_, true) => vec![(1, vec![1]), (2, vec![1])],
            (_, false) => vec![(1, vec![1, 2])],
        }
    }
}

/// Where a partition query stands: every record of commits before `ts` was sent, and the first
/// `done` of commit `ts` (all of them, and nothing after `ts`, with [`Position::ALL`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    ts: Timestamp,
    done: u32,
}

impl Position {
    const ALL: u32 = u32::MAX;

    fn encode(self) -> Vec<u8> {
        let mut b = Vec::with_capacity(16);
        b.extend_from_slice(&self.ts.secs.to_be_bytes());
        b.extend_from_slice(&self.ts.nanos.to_be_bytes());
        b.extend_from_slice(&self.done.to_be_bytes());
        b
    }

    fn decode(b: &[u8]) -> Option<Position> {
        let b: &[u8; 16] = b.try_into().ok()?;
        let secs = i64::from_be_bytes(b[..8].try_into().ok()?);
        let nanos = u32::from_be_bytes(b[8..12].try_into().ok()?);
        let done = u32::from_be_bytes(b[12..].try_into().ok()?);
        (nanos < 1_000_000_000).then_some(Position {
            ts: Timestamp { secs, nanos },
            done,
        })
    }

    /// Everything up to and including `ts`.
    fn through(ts: Timestamp) -> Position {
        Position {
            ts,
            done: Position::ALL,
        }
    }
}

/// A partition query.
struct Partition<'a> {
    stream: &'a str,
    from: Timestamp,
    /// Without one, the read streams until the client goes away.
    end: Option<Timestamp>,
    heartbeat: Duration,
    /// Whether the partition carries the stream's data, not only heartbeats.
    data: bool,
    format: Format,
    /// When the partition churns, and the child partitions record that ends its reads.
    ends: Option<(Timestamp, Record)>,
}

/// Streams one partition's records from `from` to `end` (forever without one), in real time.
fn stream_partition(
    call: &Call,
    p: &Partition,
    started: Timestamp,
    sink: &mut dyn RowSink,
) -> Result<()> {
    let Partition {
        stream,
        from,
        end,
        heartbeat,
        data,
        format,
        ..
    } = *p;
    // Data until the partition ends (excluded), then its children.
    let ends = p.ends.as_ref().map(|(at, _)| *at);
    // A resumed read starts after the position its token names; the emulator runs it again from
    // the start.
    let resumed = match sink.resumed_at() {
        None => None,
        Some(_) if call.compat => None,
        Some(b) => Some(
            Position::decode(b).ok_or_else(|| Error::invalid_argument("Invalid resume token."))?,
        ),
    };
    let mut cur = from;
    // Records of this commit the client already has.
    let mut skip: Option<Position> = None;
    if let Some(p) = resumed {
        if p.done == Position::ALL {
            cur = cur.max(Timestamp::from_nanos(p.ts.as_nanos() + 1));
        } else if p.ts >= cur {
            cur = p.ts;
            skip = Some(p);
        }
    }
    // Start the stream now, so a client waits on records, not on the response.
    sink.position(Position::through(Timestamp::from_nanos(cur.as_nanos() - 1)).encode());
    sink.flush()?;
    let hb = heartbeat.as_nanos() as i128;
    let mut last_emit = started;
    let mut emitted = resumed.is_some();
    let mut renderer = Renderer::new(stream, call.compat);
    loop {
        if sink.closed() {
            return Ok(());
        }
        let horizon = call.db.change_horizon();
        let upper = end.map_or(horizon, |e| e.min(horizon));
        let upper = ends.map_or(upper, |at| upper.min(at));
        if upper >= cur {
            let mut rows = 0;
            if data {
                let commits = call.db.changes().read().between(cur, upper);
                for c in commits {
                    if ends.is_some_and(|at| c.ts >= at) {
                        break;
                    }
                    let sent = match skip.take() {
                        Some(p) if p.ts == c.ts => p.done as usize,
                        _ => 0,
                    };
                    for (i, r) in renderer.records(&c).into_iter().enumerate().skip(sent) {
                        let at = Position {
                            ts: c.ts,
                            done: u32::try_from(i + 1).unwrap_or(Position::ALL - 1),
                        };
                        sink.row_at(vec![r.render(format)], at.encode())?;
                        rows += 1;
                    }
                }
            }
            if rows > 0 {
                last_emit = upper;
                emitted = true;
                sink.position(Position::through(upper).encode());
                sink.flush()?;
            } else if upper.as_nanos() - last_emit.as_nanos() >= hb {
                let at = Position::through(upper).encode();
                sink.row_at(vec![Record::Heartbeat(upper).render(format)], at)?;
                last_emit = upper;
                emitted = true;
                sink.flush()?;
            }
            cur = Timestamp::from_nanos(upper.as_nanos() + 1);
        }
        if let Some((at, children)) = &p.ends
            && upper >= *at
        {
            let pos = Position::through(*at).encode();
            sink.row_at(vec![children.render(format)], pos)?;
            sink.flush()?;
            return Ok(());
        }
        if end.is_some_and(|e| upper >= e) {
            break;
        }
        std::thread::sleep(WINDOW);
    }
    if !emitted && let Some(e) = end {
        sink.row(vec![Record::Heartbeat(e).render(format)])?;
    }
    Ok(())
}

fn s(v: &str) -> Value {
    Value::string(v)
}

fn array(v: Vec<Value>) -> Value {
    Value::Array(v.into())
}

/// How a query renders its records: GoogleSQL's `ChangeRecord`, an array of one STRUCT with one of
/// its three arrays set; or PostgreSQL's jsonb object with one key, its timestamps at the offset
/// of `tz` (production: America/Los_Angeles, as in its messages) or of UTC (`+00:00`, the
/// emulator).
#[derive(Debug, Clone, Copy)]
enum Format {
    GoogleSql,
    Pg(Option<Tz>),
}

impl Format {
    fn of(schema: &Schema, compat: bool) -> Format {
        if schema.dialect != Dialect::PostgreSql {
            Format::GoogleSql
        } else if compat {
            Format::Pg(None)
        } else {
            Format::Pg(Some(crate::time::DEFAULT_TZ))
        }
    }

    /// A timestamp in a jsonb record.
    fn timestamp(self, t: Timestamp) -> Json {
        let tz = match self {
            Format::Pg(tz) => tz,
            Format::GoogleSql => None,
        };
        Json::String(rfc3339(t, tz))
    }
}

/// A JSON object with its keys in order (as Spanner prints a record's).
fn object<'a>(fields: impl IntoIterator<Item = (&'a str, Json)>) -> Json {
    let m: BTreeMap<String, Json> = fields
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    Json::Object(m.into_iter().collect())
}

/// One change record, before the query's dialect renders it.
#[derive(Debug, Clone)]
enum Record {
    Data(DataRecord),
    Heartbeat(Timestamp),
    /// Child partitions, each a token and its parents' tokens.
    ChildPartitions {
        start: Timestamp,
        seq: u32,
        children: Vec<(String, Vec<String>)>,
    },
}

#[derive(Debug, Clone)]
struct DataRecord {
    commit: Timestamp,
    seq: usize,
    txn: String,
    last: bool,
    table: String,
    /// Name, type (`{"code":"INT64"}`), whether it is a key column, and ordinal position.
    column_types: Vec<(String, Json, bool, i64)>,
    /// Each mod's keys, new values and old values.
    mods: Vec<[Json; 3]>,
    mod_type: &'static str,
    capture: Capture,
    records: usize,
    tag: &'static str,
    /// A system transaction: row deletion policies' deletes.
    system: bool,
}

fn seq(n: usize) -> String {
    format!("{n:08}")
}

impl Record {
    fn render(&self, f: Format) -> prost_types::Value {
        match f {
            Format::GoogleSql => self.value().to_proto(),
            Format::Pg(_) => {
                let (kind, record) = self.json(f);
                Value::PgJsonb(object([(kind, record)]).to_string().into()).to_proto()
            }
        }
    }

    /// The GoogleSQL `ChangeRecord` value.
    fn value(&self) -> Value {
        let one = |v: Value| vec![v];
        let (data, heartbeat, children) = match self {
            Record::Data(d) => (one(d.value()), vec![], vec![]),
            Record::Heartbeat(t) => (
                vec![],
                one(Value::Struct(vec![Value::Timestamp(*t)].into())),
                vec![],
            ),
            Record::ChildPartitions {
                start,
                seq: n,
                children,
            } => {
                let children = children
                    .iter()
                    .map(|(token, parents)| {
                        let parents = parents.iter().map(|p| s(p)).collect();
                        Value::Struct(vec![s(token), array(parents)].into())
                    })
                    .collect();
                let record = vec![
                    Value::Timestamp(*start),
                    s(&seq(*n as usize)),
                    array(children),
                ];
                (vec![], vec![], one(Value::Struct(record.into())))
            }
        };
        array(vec![Value::Struct(
            vec![array(data), array(heartbeat), array(children)].into(),
        )])
    }

    /// The PostgreSQL record: its kind and its fields.
    fn json(&self, f: Format) -> (&'static str, Json) {
        match self {
            Record::Data(d) => ("data_change_record", d.json(f)),
            Record::Heartbeat(t) => ("heartbeat_record", object([("timestamp", f.timestamp(*t))])),
            Record::ChildPartitions {
                start,
                seq: n,
                children,
            } => (
                "child_partitions_record",
                object([
                    ("start_timestamp", f.timestamp(*start)),
                    ("record_sequence", Json::String(seq(*n as usize))),
                    (
                        "child_partitions",
                        Json::Array(
                            children
                                .iter()
                                .map(|(token, parents)| {
                                    object([
                                        ("token", Json::String(token.clone())),
                                        (
                                            "parent_partition_tokens",
                                            Json::Array(
                                                parents
                                                    .iter()
                                                    .map(|p| Json::String(p.clone()))
                                                    .collect(),
                                            ),
                                        ),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ]),
            ),
        }
    }
}

impl DataRecord {
    fn value(&self) -> Value {
        let column_types = self
            .column_types
            .iter()
            .map(|(name, ty, key, ordinal)| {
                Value::Struct(
                    vec![
                        s(name),
                        Value::Json(ty.to_string().into()),
                        Value::Bool(*key),
                        Value::Int64(*ordinal),
                    ]
                    .into(),
                )
            })
            .collect();
        let mods = self
            .mods
            .iter()
            .map(|m| {
                Value::Struct(
                    m.iter()
                        .map(|j| Value::Json(j.to_string().into()))
                        .collect(),
                )
            })
            .collect();
        Value::Struct(
            vec![
                Value::Timestamp(self.commit),
                s(&seq(self.seq)),
                s(&self.txn),
                Value::Bool(self.last),
                s(&self.table),
                array(column_types),
                array(mods),
                s(self.mod_type),
                s(self.capture.name()),
                Value::Int64(self.records as i64),
                Value::Int64(1),
                s(self.tag),
                Value::Bool(self.system),
            ]
            .into(),
        )
    }

    fn json(&self, f: Format) -> Json {
        let column_types = self
            .column_types
            .iter()
            .map(|(name, ty, key, ordinal)| {
                object([
                    ("name", Json::String(name.clone())),
                    ("type", ty.clone()),
                    ("is_primary_key", Json::Bool(*key)),
                    ("ordinal_position", Json::from(*ordinal)),
                ])
            })
            .collect();
        let mods = self
            .mods
            .iter()
            .map(|[keys, new, old]| {
                object([
                    ("keys", keys.clone()),
                    ("new_values", new.clone()),
                    ("old_values", old.clone()),
                ])
            })
            .collect();
        object([
            ("commit_timestamp", f.timestamp(self.commit)),
            ("record_sequence", Json::String(seq(self.seq))),
            ("server_transaction_id", Json::String(self.txn.clone())),
            (
                "is_last_record_in_transaction_in_partition",
                Json::Bool(self.last),
            ),
            ("table_name", Json::String(self.table.clone())),
            ("column_types", Json::Array(column_types)),
            ("mods", Json::Array(mods)),
            ("mod_type", Json::String(self.mod_type.into())),
            (
                "value_capture_type",
                Json::String(self.capture.name().into()),
            ),
            ("number_of_records_in_transaction", Json::from(self.records)),
            ("number_of_partitions_in_transaction", Json::from(1)),
            ("transaction_tag", Json::String(self.tag.into())),
            ("is_system_transaction", Json::Bool(self.system)),
        ])
    }
}

/// A value as JSON, the way its wire form reads (INT64 as a string, BYTES as base64).
fn wire_json(v: &Value) -> Json {
    proto_json(&v.to_proto())
}

fn proto_json(v: &prost_types::Value) -> Json {
    use prost_types::value::Kind;
    match &v.kind {
        None | Some(Kind::NullValue(_)) => Json::Null,
        Some(Kind::BoolValue(b)) => Json::Bool(*b),
        Some(Kind::NumberValue(n)) => {
            serde_json::Number::from_f64(*n).map_or(Json::Null, Json::Number)
        }
        Some(Kind::StringValue(s)) => Json::String(s.clone()),
        Some(Kind::ListValue(l)) => Json::Array(l.values.iter().map(proto_json).collect()),
        Some(Kind::StructValue(st)) => Json::Object(
            st.fields
                .iter()
                .map(|(k, v)| (k.clone(), proto_json(v)))
                .collect(),
        ),
    }
}

/// A Spanner type as change records spell it: `{"code":"INT64"}`.
fn type_json(t: &pb::Type) -> Json {
    let mut m = serde_json::Map::new();
    let code = pb::TypeCode::try_from(t.code).unwrap_or(pb::TypeCode::Unspecified);
    m.insert("code".into(), Json::String(code.as_str_name().into()));
    if let Some(e) = &t.array_element_type {
        m.insert("array_element_type".into(), type_json(e));
    }
    if !t.proto_type_fqn.is_empty() {
        m.insert(
            "proto_type_fqn".into(),
            Json::String(t.proto_type_fqn.clone()),
        );
    }
    if t.type_annotation != 0
        && let Ok(a) = pb::TypeAnnotationCode::try_from(t.type_annotation)
    {
        m.insert(
            "type_annotation".into(),
            Json::String(a.as_str_name().into()),
        );
    }
    Json::Object(m)
}

/// One mod before grouping.
struct Mod {
    table: TableId,
    mod_type: &'static str,
    /// Table positions of the columns in `column_types`, in table order.
    columns: Vec<usize>,
    keys: Json,
    new: Json,
    old: Json,
}

/// Renders a commit's data change records for one stream, with the stream's definition in force
/// at each commit.
struct Renderer {
    stream: String,
    compat: bool,
    cached: Option<(Arc<Schema>, Option<ChangeStream>)>,
}

impl Renderer {
    fn new(stream: &str, compat: bool) -> Renderer {
        Renderer {
            stream: stream.to_string(),
            compat,
            cached: None,
        }
    }

    fn definition(&mut self, schema: &Arc<Schema>) -> Option<ChangeStream> {
        match &self.cached {
            Some((s, d)) if Arc::ptr_eq(s, schema) => d.clone(),
            _ => {
                let d = find_stream(schema, &self.stream);
                self.cached = Some((schema.clone(), d.clone()));
                d
            }
        }
    }

    /// The data change records of `c` for the stream.
    fn records(&mut self, c: &CommitChanges) -> Vec<Record> {
        let Some(cs) = self.definition(&c.schema) else {
            return Vec::new();
        };
        if c.marks.exclude_from_change_streams && flag(&cs, "allow_txn_exclusion") {
            return Vec::new();
        }
        if c.marks.ttl && flag(&cs, "exclude_ttl_deletes") {
            return Vec::new();
        }
        let capture = Capture::of(&cs);
        let excluded = |mod_type: &str| flag(&cs, &format!("exclude_{}", mod_type.to_lowercase()));
        let mut mods = mods(c, &cs, capture, self.compat);
        mods.retain(|m| !excluded(m.mod_type));
        // Production tags a partitioned DML statement's records.
        let tag = if c.marks.ttl {
            "RowDeletionPolicy"
        } else if c.marks.partitioned_dml && !self.compat {
            "PartitionedUpdateMutationPoolOnServer"
        } else {
            ""
        };
        // A record per run of mods with the same table, mod type and columns.
        let mut groups: Vec<Vec<&Mod>> = Vec::new();
        for m in &mods {
            match groups.last_mut() {
                Some(g)
                    if g[0].table == m.table
                        && g[0].mod_type == m.mod_type
                        && g[0].columns == m.columns =>
                {
                    g.push(m)
                }
                _ => groups.push(vec![m]),
            }
        }
        let txn = if self.compat {
            c.txn.to_string()
        } else {
            base64::engine::general_purpose::STANDARD.encode(c.txn.to_string())
        };
        let n = groups.len();
        groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let tm = &c.catalog.tables[g[0].table];
                let column_types = g[0]
                    .columns
                    .iter()
                    .map(|&col| {
                        let cm = &tm.columns[col];
                        (
                            cm.name.clone(),
                            type_json(&crate::types::spanner_type(&cm.ty)),
                            tm.pk.contains(&col),
                            col as i64 + 1,
                        )
                    })
                    .collect();
                let mods = g
                    .iter()
                    .map(|m| [m.keys.clone(), m.new.clone(), m.old.clone()])
                    .collect();
                Record::Data(DataRecord {
                    commit: c.ts,
                    seq: i,
                    txn: txn.clone(),
                    last: i + 1 == n,
                    table: tm.name.clone(),
                    column_types,
                    mods,
                    mod_type: g[0].mod_type,
                    capture,
                    records: n,
                    tag,
                    system: c.marks.ttl,
                })
            })
            .collect()
    }
}

/// A change stream's `value_capture_type`: what a record says of a row's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capture {
    /// The columns an update wrote, before and after (the default).
    OldAndNewValues,
    /// The columns an update wrote, after only.
    NewValues,
    /// Every tracked column after an insert or update; nothing before.
    NewRow,
    /// Every tracked column after, and the columns an update wrote before.
    NewRowAndOldValues,
}

impl Capture {
    fn of(cs: &ChangeStream) -> Capture {
        match cs
            .option("value_capture_type")
            .unwrap_or_default()
            .to_ascii_uppercase()
            .as_str()
        {
            "NEW_VALUES" => Capture::NewValues,
            "NEW_ROW" => Capture::NewRow,
            "NEW_ROW_AND_OLD_VALUES" => Capture::NewRowAndOldValues,
            _ => Capture::OldAndNewValues,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Capture::OldAndNewValues => "OLD_AND_NEW_VALUES",
            Capture::NewValues => "NEW_VALUES",
            Capture::NewRow => "NEW_ROW",
            Capture::NewRowAndOldValues => "NEW_ROW_AND_OLD_VALUES",
        }
    }

    /// Whether records carry old values.
    fn old_values(self) -> bool {
        matches!(self, Capture::OldAndNewValues | Capture::NewRowAndOldValues)
    }

    /// Whether an update's record carries the whole tracked row, not only the columns written.
    fn new_row(self) -> bool {
        matches!(self, Capture::NewRow | Capture::NewRowAndOldValues)
    }
}

/// Whether the stream's boolean option `name` (`exclude_insert`, `allow_txn_exclusion`, ...) is
/// set to true.
fn flag(cs: &ChangeStream, name: &str) -> bool {
    cs.options
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case(name) && v.eq_ignore_ascii_case("true"))
}

/// The mods of `c` that `cs` tracks: tables by name, rows by key.
fn mods(c: &CommitChanges, cs: &ChangeStream, capture: Capture, compat: bool) -> Vec<Mod> {
    let tables = &c.catalog.tables;
    let rows = row_order(c, compat);
    let mut out = Vec::new();
    let mut tracked: Option<(TableId, Option<Vec<usize>>)> = None;
    for r in rows {
        if tracked.as_ref().is_none_or(|(t, _)| *t != r.table) {
            let tm = &tables[r.table];
            let cols = cs.tracked_columns(&tm.name).map(|cols| match cols {
                None => (0..tm.columns.len())
                    .filter(|i| !tm.pk.contains(i))
                    .collect(),
                Some(names) => (0..tm.columns.len())
                    .filter(|i| {
                        !tm.pk.contains(i)
                            && names
                                .iter()
                                .any(|n| n.eq_ignore_ascii_case(&tm.columns[*i].name))
                    })
                    .collect::<Vec<usize>>(),
            });
            tracked = Some((r.table, cols));
        }
        let Some((_, Some(cols))) = &tracked else {
            continue;
        };
        row_mods(c, r, cols, capture, compat, &mut out);
    }
    out
}

/// A commit's rows in the order Cloud Spanner records them (#344): by table name, then key; but
/// the interleaved rows a delete cascaded to come right before the row whose delete took them, in
/// descending key order, which walks the deleted subtree children first. Recorded on Cloud Spanner
/// (conformance `sql/change_stream_ttl_options`, and a row deletion policy's sweep): deleting P 1
/// records C (1,3), G (1,2,1), C (1,2), G (1,1,2), G (1,1,1), C (1,1), then P 1.
///
/// A deleted row counts as cascaded when a row of an interleaving ancestor that its key extends
/// was deleted in the same commit: a parent can only be deleted with its children gone too, by
/// the cascade or by the same transaction. The emulator records a cascade's rows like any others,
/// and so does `compat`, but for a row deletion policy's deletes, which the emulator never makes.
fn row_order(c: &CommitChanges, compat: bool) -> Vec<&RowChange> {
    let tables = &c.catalog.tables;
    let cascades = !compat || c.marks.ttl;
    let deleted = |r: &RowChange| cascades && r.old.is_some() && r.new.is_none();
    // Deleted keys by table, sorted.
    let mut gone: HashMap<TableId, Vec<&[u8]>> = HashMap::new();
    for r in c.rows.iter().filter(|r| deleted(r)) {
        gone.entry(r.table).or_default().push(&r.key);
    }
    for keys in gone.values_mut() {
        keys.sort_unstable();
    }
    let prefix_in = |t: TableId, key: &[u8]| -> Option<&[u8]> {
        let keys = gone.get(&t)?;
        let i = keys.partition_point(|k| *k <= key);
        let k = *keys.get(i.checked_sub(1)?)?;
        key.starts_with(k).then_some(k)
    };
    // The outermost deleted ancestor row a deleted row's key extends: (its table, its key).
    let owner = |r: &RowChange| -> Option<(TableId, &[u8])> {
        if !deleted(r) {
            return None;
        }
        let mut found = None;
        let mut at = tables[r.table].parent;
        while let Some(t) = at {
            if let Some(k) = prefix_in(t, &r.key) {
                found = Some((t, k));
            }
            at = tables[t].parent;
        }
        found
    };
    let mut roots: Vec<&RowChange> = Vec::with_capacity(c.rows.len());
    let mut cascaded: HashMap<(TableId, &[u8]), Vec<&RowChange>> = HashMap::new();
    for r in &c.rows {
        match owner(r) {
            Some(o) => cascaded.entry(o).or_default().push(r),
            None => roots.push(r),
        }
    }
    // Rows come by table id, then key: a stable sort by name keeps each table's keys in order.
    roots.sort_by(|a, b| tables[a.table].name.cmp(&tables[b.table].name));
    let mut out = Vec::with_capacity(c.rows.len());
    for r in roots {
        if let Some(mut under) = cascaded.remove(&(r.table, &r.key[..])) {
            under.sort_by(|a, b| {
                (&b.key, &tables[b.table].name).cmp(&(&a.key, &tables[a.table].name))
            });
            out.extend(under);
        }
        out.push(r);
    }
    out
}

/// The mods of one changed row: `cols` are the tracked non-key columns, in table order.
fn row_mods(
    c: &CommitChanges,
    r: &RowChange,
    cols: &[usize],
    capture: Capture,
    compat: bool,
    out: &mut Vec<Mod>,
) {
    let tm = &c.catalog.tables[r.table];
    let object = |row: &[Value], which: &[usize]| -> Json {
        let m: BTreeMap<String, Json> = which
            .iter()
            .map(|&i| {
                (
                    tm.columns[i].name.clone(),
                    wire_json(row.get(i).unwrap_or(&Value::Null)),
                )
            })
            .collect();
        Json::Object(m.into_iter().collect())
    };
    let empty = || Json::Object(Default::default());
    let with_keys = |which: &[usize]| -> Vec<usize> {
        let mut all: Vec<usize> = tm.pk.iter().copied().chain(which.iter().copied()).collect();
        all.sort_unstable();
        all.dedup();
        all
    };
    let key_row = r.new.as_ref().or(r.old.as_ref());
    let Some(key_row) = key_row else { return };
    let keys = object(key_row, &tm.pk);
    let insert = |new: &[Value]| Mod {
        table: r.table,
        mod_type: "INSERT",
        columns: with_keys(cols),
        keys: keys.clone(),
        new: object(new, cols),
        old: empty(),
    };
    let delete = |old: &[Value]| Mod {
        table: r.table,
        mod_type: "DELETE",
        columns: with_keys(cols),
        keys: keys.clone(),
        new: empty(),
        old: if capture.old_values() {
            object(old, cols)
        } else {
            empty()
        },
    };
    match (&r.old, &r.new) {
        (None, Some(new)) => out.push(insert(new)),
        (Some(old), None) => out.push(delete(old)),
        (Some(old), Some(new)) if r.note.replaced => {
            // Production records a REPLACE of an existing row as its delete and insert; the
            // emulator as an insert.
            if !compat {
                out.push(delete(old));
            }
            out.push(insert(new));
        }
        (Some(old), Some(new)) => {
            // The columns the transaction wrote; the emulator's DML writes whole rows.
            let written: Vec<usize> = if compat && r.note.dml {
                cols.to_vec()
            } else {
                cols.iter()
                    .copied()
                    .filter(|c| r.note.columns.contains(c))
                    .collect()
            };
            // An update of untracked columns only has no record; the emulator still records
            // one with the whole tracked row (and old values JSON null) for NEW_ROW and
            // NEW_ROW_AND_OLD_VALUES.
            let untracked = written.is_empty();
            if untracked && !(compat && capture.new_row() && !cols.is_empty()) {
                return;
            }
            let shown: &[usize] = if capture.new_row() { cols } else { &written };
            out.push(Mod {
                table: r.table,
                mod_type: "UPDATE",
                columns: with_keys(shown),
                keys,
                new: object(new, shown),
                old: match capture {
                    Capture::NewValues | Capture::NewRow => empty(),
                    _ if untracked => Json::Null,
                    _ => object(old, &written),
                },
            });
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_and_reject_garbage() {
        let t = Token {
            since: Timestamp::from_micros(1_700_000_000_123_456),
            stream: "cs".into(),
            index: 1,
            start: Timestamp::from_micros(1_700_000_001_000_000),
            epoch: 7,
        };
        let enc = t.encode();
        assert!(
            enc.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(Token::decode(&enc), Some(t));
        assert_eq!(Token::decode("bogus"), None);
        assert_eq!(Token::decode(""), None);
        assert_eq!(Token::decode("AAAA"), None);
    }

    #[test]
    fn positions_round_trip() {
        let p = Position {
            ts: Timestamp::from_micros(1_700_000_000_123_456),
            done: 3,
        };
        assert_eq!(Position::decode(&p.encode()), Some(p));
        let all = Position::through(p.ts);
        assert_eq!(Position::decode(&all.encode()), Some(all));
        assert_eq!(Position::decode(b"short"), None);
    }

    #[test]
    fn messages() {
        let ts = Timestamp::from_micros(1_796_380_862_018_435);
        assert_eq!(pg_style(ts), "2026-12-04 10:41:02.018435+00");
        // Production's messages and PostgreSQL records: the database's time zone.
        let la = Some(crate::time::DEFAULT_TZ);
        let commit = Timestamp::from_micros(1_796_380_206_594_575);
        assert_eq!(rfc3339(commit, la), "2026-12-04T02:30:06.594575-08:00");
        assert_eq!(rfc3339(commit, None), "2026-12-04T10:30:06.594575+00:00");
        let start = Timestamp::from_micros(1_796_380_206_228_470);
        assert_eq!(rfc3339(start, la), "2026-12-04T02:30:06.22847-08:00");
        let summer = Timestamp::from_micros(1_783_000_000_000_000);
        assert!(rfc3339(summer, la).ends_with("-07:00"));
        assert_eq!(
            combined_error("read_json_cs", Dialect::PostgreSql, false).message,
            "Change stream function must not be combined with any other SQL statements. Change \
             stream records should be read using `select * from \"spanner\".\"read_json_cs\"(<args>)`."
        );
        assert!(
            combined_error("read_json_cs", Dialect::PostgreSql, true)
                .message
                .starts_with("Change stream TVF must not")
        );
        assert_eq!(
            combined_error("READ_cs", Dialect::GoogleSql, false).message,
            "Change stream TVF must not be combined with any other SQL statements. Change stream \
             records should be read using `SELECT ChangeRecord FROM READ_cs(<args>)`."
        );
        assert!(api_error(true).message.ends_with("API."));
        assert!(api_error(false).message.ends_with("API"));
        assert!(txn_error(TxnUse::SingleUseStrong, false).is_none());
        let stale = txn_error(TxnUse::SingleUseOther, false).map(|e| e.message);
        assert!(stale.is_some_and(|m| m.starts_with("Invalid concurrency mode")));
        let stale = txn_error(TxnUse::SingleUseOther, true).map(|e| e.message);
        assert!(stale.is_some_and(|m| m.contains("multi use") && m.ends_with('.')));
    }

    #[test]
    fn selectors() {
        use pb::transaction_options::read_only::TimestampBound;
        use pb::transaction_options::{Mode, ReadOnly};
        use pb::transaction_selector::Selector;
        let single = |b: Option<TimestampBound>| pb::TransactionSelector {
            selector: Some(Selector::SingleUse(pb::TransactionOptions {
                mode: Some(Mode::ReadOnly(ReadOnly {
                    timestamp_bound: b,
                    ..Default::default()
                })),
                ..Default::default()
            })),
        };
        assert_eq!(TxnUse::of(None, false, true), TxnUse::SingleUseStrong);
        let strong = single(Some(TimestampBound::Strong(true)));
        assert_eq!(
            TxnUse::of(Some(&strong), false, true),
            TxnUse::SingleUseStrong
        );
        let stale = single(Some(TimestampBound::ExactStaleness(Default::default())));
        assert_eq!(
            TxnUse::of(Some(&stale), false, false),
            TxnUse::SingleUseOther
        );
        assert_eq!(TxnUse::of(Some(&strong), true, false), TxnUse::MultiUse);
        let begin = pb::TransactionSelector {
            selector: Some(Selector::Begin(Default::default())),
        };
        assert_eq!(TxnUse::of(Some(&begin), false, false), TxnUse::MultiUse);
    }

    #[test]
    fn type_json_spells_codes() {
        use spanbolt_ddl::ColumnType;
        let t = crate::types::spanner_type(&ColumnType::Array(Box::new(ColumnType::Int64)));
        assert_eq!(
            type_json(&t).to_string(),
            r#"{"array_element_type":{"code":"INT64"},"code":"ARRAY"}"#
        );
        assert_eq!(
            type_json(&crate::types::spanner_type(&ColumnType::String(None))).to_string(),
            r#"{"code":"STRING"}"#
        );
    }
}
