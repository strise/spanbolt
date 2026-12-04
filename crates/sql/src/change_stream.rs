//! Reading a change stream: `SELECT ChangeRecord FROM READ_<stream>(...)` (#278).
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
//! incarnation (when its change log started), the partition's index and start, and the stream's
//! name. Data goes to one partition (the second in production, the first in the emulator); the
//! other only heartbeats.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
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
const MIN_HEARTBEAT_MS: i64 = 100;
const MAX_HEARTBEAT_MS: i64 = 300_000;
/// A partition query reads in windows of this much real time.
const WINDOW: Duration = Duration::from_millis(100);
/// Partitions an initial query returns.
const PARTITIONS: u8 = 2;
const TOKEN_VERSION: u8 = 1;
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

/// The change stream `tvf` reads in `schema`, if it is a GoogleSQL change stream read function.
fn stream_of<'s>(schema: &'s Schema, tvf: &str) -> Option<&'s str> {
    if schema.dialect == Dialect::PostgreSql {
        return None;
    }
    let name = tvf
        .get(..PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(PREFIX))
        .map(|_| &tvf[PREFIX.len()..])?;
    schema
        .opaque
        .iter()
        .find(|o| o.kind.eq_ignore_ascii_case("CHANGE STREAM") && o.name.eq_ignore_ascii_case(name))
        .map(|o| o.name.as_str())
}

/// The error for a read function used other than as `SELECT ChangeRecord FROM READ_cs(...)`.
pub fn combined_error(tvf: &str) -> Error {
    Error::new(
        Code::Unimplemented,
        format!(
            "Change stream TVF must not be combined with any other SQL statements. Change stream \
             records should be read using `SELECT {OUTPUT_COLUMN} FROM {tvf}(<args>)`."
        ),
    )
}

/// The error for a change stream read function inside a larger query, if `t` calls one.
pub fn check_nested(cat: &SqlCatalog, t: &ResolvedTvfScanProto) -> Result<()> {
    let name = t.tvf.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("");
    match stream_of(&cat.schema, name) {
        Some(_) => Err(combined_error(name)),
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
    let shape_ok = q.output_column_list.len() == 1
        && project.expr_list.is_empty()
        && tvf.alias.as_deref().unwrap_or("").is_empty()
        && (!compat || q.output_column_list[0].name.as_deref() == Some(OUTPUT_COLUMN));
    if !shape_ok {
        return Err(combined_error(&name));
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

/// A timestamp as the emulator prints it, and as Cloud Spanner does in most messages.
fn rfc3339(t: Timestamp) -> String {
    t.format_offset()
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
    let heartbeat_null = || Error::invalid_argument("heartbeat_milliseconds must not be null.");
    // Production checks the heartbeat is set before the timestamps.
    if !compat && a.heartbeat.is_none() {
        return Err(heartbeat_null());
    }
    let start = a
        .start
        .ok_or_else(|| Error::invalid_argument("start_timestamp must not be null."))?;
    let (earliest, pruned) = {
        let log = call.db.changes().read();
        let mut earliest = sub(now, stream.retention())
            .max(log.stream_created(&stream.name))
            .max(log.since());
        let pruned = log.pruned_until();
        if let Some(p) = pruned {
            earliest = earliest.max(Timestamp::from_nanos(p.as_nanos() + 1));
        }
        (earliest, pruned)
    };
    if start < earliest || pruned.is_some_and(|p| start <= p) {
        return Err(Error::new(
            Code::OutOfRange,
            if compat {
                format!(
                    "Specified start_timestamp is too far in the past. Please specify a \
                     start_timestamp within the earliest read timestamp: {}. Received \
                     start_timestamp: {}.",
                    rfc3339(earliest),
                    rfc3339(start)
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
    let latest = add(now, MAX_START_DELAY);
    if start > latest {
        return Err(Error::new(
            Code::OutOfRange,
            format!(
                "Specified start_timestamp is too far in the future. Please specify a \
                 start_timestamp within the earliest read timestamp: {}, and the current maximum \
                 start timestamp: {}. Received start_timestamp: {}.",
                rfc3339(earliest),
                rfc3339(latest),
                rfc3339(start)
            ),
        ));
    }
    if let Some(end) = a.end
        && start > end
    {
        return Err(Error::invalid_argument(format!(
            "If end_timestamp is specified, start_timestamp must be <= end_timestamp. Received \
             start_timestamp: {}, end_timestamp: {}.",
            rfc3339(start),
            rfc3339(end)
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
        b.extend_from_slice(self.stream.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    pub fn decode(s: &str) -> Option<Token> {
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .ok()?;
        let (&version, rest) = b.split_first()?;
        if version != TOKEN_VERSION {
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
        let stream = std::str::from_utf8(&rest[n..]).ok()?.to_string();
        Some(Token {
            since,
            stream,
            index,
            start,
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

/// Options of the stream this slice doesn't read yet.
fn check_supported(stream: &ChangeStream) -> Result<()> {
    if let Some(v) = stream.option("value_capture_type")
        && !v.eq_ignore_ascii_case("OLD_AND_NEW_VALUES")
    {
        return Err(crate::types::unimplemented(format!(
            "Reading a change stream with value_capture_type {v}"
        )));
    }
    for o in ["exclude_insert", "exclude_update", "exclude_delete"] {
        if stream
            .options
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(o) && v.eq_ignore_ascii_case("true"))
        {
            return Err(crate::types::unimplemented(format!(
                "Reading a change stream with {o}"
            )));
        }
    }
    Ok(())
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
    let now = call.db.clock().now();
    let (start, end, heartbeat) = check_values(&args, call, &stream, now)?;
    if compat && let Some(e) = txn_error(call.txn, compat) {
        return Err(e);
    }
    let (since, partition_start) = {
        let log = call.db.changes().read();
        (log.since(), log.stream_created(&stream.name))
    };
    let token = match &args.token {
        None => None,
        Some(t) => match Token::decode(t) {
            Some(tok)
                if tok.since == since
                    && tok.stream.eq_ignore_ascii_case(&stream.name)
                    && tok.index < PARTITIONS =>
            {
                Some(tok)
            }
            _ => return Err(token_error(t, compat)),
        },
    };
    check_supported(&stream)?;
    sink.metadata(crate::engine::metadata(call.fields))?;
    if call.plan {
        return Ok(Some(crate::engine::stats(None)));
    }
    let Some(token) = token else {
        // The initial query: the stream's partitions, each in its own record.
        for i in 0..PARTITIONS {
            let tok = Token {
                since,
                stream: stream.name.clone(),
                index: i,
                start: partition_start,
            };
            let seq = u32::from(i) + u32::from(!compat);
            let record_start = if compat { start } else { partition_start };
            sink.row(vec![
                child_partitions(record_start, seq, &tok.encode()).to_proto(),
            ])?;
        }
        return Ok(None);
    };
    let _live = Live::start();
    // Production puts the data in the second partition, the emulator in the first.
    let data = token.index == u8::from(!compat);
    let from = start.max(token.start);
    stream_partition(call, &stream.name, from, end, heartbeat, data, now, sink)?;
    Ok(None)
}

/// Streams one partition's records from `from` to `end` (forever without one), in real time.
#[allow(clippy::too_many_arguments)]
fn stream_partition(
    call: &Call,
    stream: &str,
    from: Timestamp,
    end: Option<Timestamp>,
    heartbeat: Duration,
    data: bool,
    started: Timestamp,
    sink: &mut dyn RowSink,
) -> Result<()> {
    // Start the stream now, so a client waits on records, not on the response.
    sink.flush()?;
    let hb = heartbeat.as_nanos() as i128;
    let mut cur = from;
    let mut last_emit = started;
    let mut emitted = false;
    let mut renderer = Renderer::new(stream, call.compat);
    loop {
        if sink.closed() {
            return Ok(());
        }
        let horizon = call.db.change_horizon();
        let upper = end.map_or(horizon, |e| e.min(horizon));
        if upper >= cur {
            let mut rows = 0;
            if data {
                let commits = call.db.changes().read().between(cur, upper);
                for c in commits {
                    for r in renderer.records(&c) {
                        sink.row(vec![r.to_proto()])?;
                        rows += 1;
                    }
                }
            }
            if rows > 0 {
                last_emit = upper;
                emitted = true;
                sink.flush()?;
            } else if upper.as_nanos() - last_emit.as_nanos() >= hb {
                sink.row(vec![heartbeat_record(upper).to_proto()])?;
                last_emit = upper;
                emitted = true;
                sink.flush()?;
            }
            cur = Timestamp::from_nanos(upper.as_nanos() + 1);
        }
        if end.is_some_and(|e| upper >= e) {
            break;
        }
        std::thread::sleep(WINDOW);
    }
    if !emitted && let Some(e) = end {
        sink.row(vec![heartbeat_record(e).to_proto()])?;
    }
    Ok(())
}

fn s(v: &str) -> Value {
    Value::string(v)
}

fn array(v: Vec<Value>) -> Value {
    Value::Array(v.into())
}

/// One ChangeRecord value: an array of one STRUCT with one of its three arrays set.
fn change_record(data: Vec<Value>, heartbeat: Vec<Value>, children: Vec<Value>) -> Value {
    array(vec![Value::Struct(
        vec![array(data), array(heartbeat), array(children)].into(),
    )])
}

fn heartbeat_record(t: Timestamp) -> Value {
    change_record(
        vec![],
        vec![Value::Struct(vec![Value::Timestamp(t)].into())],
        vec![],
    )
}

fn child_partitions(start: Timestamp, seq: u32, token: &str) -> Value {
    let child = Value::Struct(vec![s(token), array(vec![])].into());
    change_record(
        vec![],
        vec![],
        vec![Value::Struct(
            vec![
                Value::Timestamp(start),
                s(&format!("{seq:08}")),
                array(vec![child]),
            ]
            .into(),
        )],
    )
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

    /// The data change records of `c` for the stream, as ChangeRecord values.
    fn records(&mut self, c: &CommitChanges) -> Vec<Value> {
        let Some(cs) = self.definition(&c.schema) else {
            return Vec::new();
        };
        let mods = mods(c, &cs, self.compat);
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
                        Value::Struct(
                            vec![
                                s(&cm.name),
                                Value::Json(
                                    type_json(&crate::types::spanner_type(&cm.ty))
                                        .to_string()
                                        .into(),
                                ),
                                Value::Bool(tm.pk.contains(&col)),
                                Value::Int64(col as i64 + 1),
                            ]
                            .into(),
                        )
                    })
                    .collect();
                let mods = g
                    .iter()
                    .map(|m| {
                        Value::Struct(
                            vec![
                                Value::Json(m.keys.to_string().into()),
                                Value::Json(m.new.to_string().into()),
                                Value::Json(m.old.to_string().into()),
                            ]
                            .into(),
                        )
                    })
                    .collect();
                let record = Value::Struct(
                    vec![
                        Value::Timestamp(c.ts),
                        s(&format!("{i:08}")),
                        s(&txn),
                        Value::Bool(i + 1 == n),
                        s(&tm.name),
                        array(column_types),
                        array(mods),
                        s(g[0].mod_type),
                        s("OLD_AND_NEW_VALUES"),
                        Value::Int64(n as i64),
                        Value::Int64(1),
                        s(""),
                        Value::Bool(false),
                    ]
                    .into(),
                );
                change_record(vec![record], vec![], vec![])
            })
            .collect()
    }
}

/// The mods of `c` that `cs` tracks: tables by name, rows by key.
fn mods(c: &CommitChanges, cs: &ChangeStream, compat: bool) -> Vec<Mod> {
    let tables = &c.catalog.tables;
    let mut rows: Vec<&RowChange> = c.rows.iter().collect();
    // Rows come by table id, then key; production orders a transaction's tables by name.
    rows.sort_by(|a, b| tables[a.table].name.cmp(&tables[b.table].name));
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
        row_mods(c, r, cols, compat, &mut out);
    }
    out
}

/// The mods of one changed row: `cols` are the tracked non-key columns, in table order.
fn row_mods(c: &CommitChanges, r: &RowChange, cols: &[usize], compat: bool, out: &mut Vec<Mod>) {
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
        old: object(old, cols),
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
            if written.is_empty() {
                return;
            }
            out.push(Mod {
                table: r.table,
                mod_type: "UPDATE",
                columns: with_keys(&written),
                keys,
                new: object(new, &written),
                old: object(old, &written),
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
    fn messages() {
        let ts = Timestamp::from_micros(1_796_380_862_018_435);
        assert_eq!(pg_style(ts), "2026-12-04 10:41:02.018435+00");
        assert_eq!(
            combined_error("READ_cs").message,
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
