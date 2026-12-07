//! Conversions between wire types and storage types.

use spanbolt_ddl::ColumnType;
use spanbolt_proto::spanner as pb;
use spanbolt_storage::{KeyRange, KeySet, Timestamp, decode_key, decode_point_key};
use tonic::Status;

use crate::status::to_status;

pub fn spanner_type(t: &ColumnType) -> pb::Type {
    use pb::TypeCode as C;
    let code = |c: C| pb::Type {
        code: c as i32,
        ..Default::default()
    };
    let annotated = |c: C, a: pb::TypeAnnotationCode| pb::Type {
        code: c as i32,
        type_annotation: a as i32,
        ..Default::default()
    };
    match t {
        ColumnType::Bool => code(C::Bool),
        ColumnType::Int64 => code(C::Int64),
        ColumnType::Float32 => code(C::Float32),
        ColumnType::Float64 => code(C::Float64),
        ColumnType::Numeric => code(C::Numeric),
        ColumnType::String(_) => code(C::String),
        ColumnType::Bytes(_) | ColumnType::TokenList => code(C::Bytes),
        ColumnType::Date => code(C::Date),
        ColumnType::Timestamp => code(C::Timestamp),
        ColumnType::Json => code(C::Json),
        ColumnType::Interval => code(C::Interval),
        ColumnType::Uuid => code(C::Uuid),
        // PostgreSQL's types: a type code plus an annotation.
        ColumnType::PgNumeric => annotated(C::Numeric, pb::TypeAnnotationCode::PgNumeric),
        ColumnType::PgJsonb => annotated(C::Json, pb::TypeAnnotationCode::PgJsonb),
        ColumnType::PgOid => annotated(C::Int64, pb::TypeAnnotationCode::PgOid),
        ColumnType::Proto(name) => pb::Type {
            code: C::Proto as i32,
            proto_type_fqn: name.clone(),
            ..Default::default()
        },
        ColumnType::Enum(name) => pb::Type {
            code: C::Enum as i32,
            proto_type_fqn: name.clone(),
            ..Default::default()
        },
        ColumnType::Array(e) => pb::Type {
            code: C::Array as i32,
            array_element_type: Some(Box::new(spanner_type(e))),
            ..Default::default()
        },
        ColumnType::Struct(fields) => pb::Type {
            code: C::Struct as i32,
            struct_type: Some(pb::StructType {
                fields: fields
                    .iter()
                    .map(|(n, t)| pb::struct_type::Field {
                        name: n.clone().unwrap_or_default(),
                        r#type: Some(spanner_type(t)),
                    })
                    .collect(),
            }),
            ..Default::default()
        },
    }
}

/// The key columns a Read or delete key set is decoded against, for its error messages.
pub struct KeyColumns<'a> {
    /// The table or index, as named in key-arity errors.
    pub name: &'a str,
    /// The table production Spanner names in a value error: the table, or `_Index_<index>`.
    pub table: String,
    pub names: Vec<&'a str>,
    pub types: Vec<ColumnType>,
}

/// Decodes a Read or delete key set. With `prod_messages`, errors are worded as production
/// Spanner words them: key arity with the key as JSON, and a value that doesn't decode as its
/// key column's type as `Invalid value for column C in table T: Expected <type>.`.
pub fn keyset(
    ks: Option<&pb::KeySet>,
    cols: &KeyColumns<'_>,
    prod_messages: bool,
) -> spanbolt_storage::Result<KeySet> {
    let Some(ks) = ks else {
        return Ok(KeySet::default());
    };
    if ks.all {
        return Ok(KeySet::all());
    }
    let types = &cols.types[..];
    let value_error = |list: &prost_types::ListValue, e| match prod_messages {
        true => prod_value_error(list, cols, e),
        false => e,
    };
    let mut out = KeySet::default();
    for k in &ks.keys {
        out.keys.push(
            decode_point_key(k, types, cols.name, prod_messages).map_err(|e| {
                if k.values.len() == types.len() {
                    value_error(k, e)
                } else {
                    e
                }
            })?,
        );
    }
    let range_key =
        |l: &prost_types::ListValue| decode_key(l, types).map_err(|e| value_error(l, e));
    use pb::key_range::{EndKeyType, StartKeyType};
    for r in &ks.ranges {
        let (start, start_closed) = match &r.start_key_type {
            Some(StartKeyType::StartClosed(l)) => (range_key(l)?, true),
            Some(StartKeyType::StartOpen(l)) => (range_key(l)?, false),
            None => (Vec::new(), true),
        };
        let (end, end_closed) = match &r.end_key_type {
            Some(EndKeyType::EndClosed(l)) => (range_key(l)?, true),
            Some(EndKeyType::EndOpen(l)) => (range_key(l)?, false),
            None => (Vec::new(), true),
        };
        out.ranges.push(KeyRange {
            start,
            start_closed,
            end,
            end_closed,
        });
    }
    Ok(out)
}

/// Production Spanner's error for the first part of `list` that doesn't decode (`e` is the
/// emulator-worded error for it): NUMERIC strings get the NUMERIC parser's OUT_OF_RANGE error,
/// everything else names the column and the type it expected.
fn prod_value_error(
    list: &prost_types::ListValue,
    cols: &KeyColumns<'_>,
    e: spanbolt_storage::Error,
) -> spanbolt_storage::Error {
    use prost_types::value::Kind;
    use spanbolt_storage::error::{Code, Error};
    let Some((i, v)) = list
        .values
        .iter()
        .zip(&cols.types)
        .enumerate()
        .find_map(|(i, (v, t))| {
            spanbolt_storage::wire::decode(v, t)
                .is_err()
                .then_some((i, v))
        })
    else {
        return e;
    };
    let ty = &cols.types[i];
    if let (ColumnType::Numeric, Some(Kind::StringValue(s))) = (ty, &v.kind) {
        return match numeric_parse_error(s) {
            Some(detail) => {
                Error::new(Code::OutOfRange, format!("Invalid NUMERIC value: {detail}"))
            }
            None => e,
        };
    }
    let expected = expected_type(ty);
    Error::failed_precondition(format!(
        "Invalid value for column {} in table {}: Expected {expected}.",
        cols.names.get(i).copied().unwrap_or_default(),
        cols.table
    ))
}

/// Production Spanner's error for a write whose value doesn't decode as its column's type (`e` is
/// the emulator-worded one): `Invalid value for column C in table T: Expected BOOL.`, naming the
/// element type for an ARRAY column. A NUMERIC, PG.NUMERIC or JSON string that doesn't parse gets
/// its parser's error instead, and PG.JSONB values a bare INVALID_ARGUMENT. Only runs on a failed
/// write.
/// Production hides a generated column that isn't STORED, an expression index key's among them:
/// a write naming it finds no such column. So it does a TOKENLIST column in a GoogleSQL database; in a PostgreSQL one such a
/// write fails with INTERNAL.
pub fn prod_hidden_column_error(
    cat: &spanbolt_storage::Catalog,
    w: &pb::mutation::Write,
    pg: bool,
) -> Option<spanbolt_storage::Error> {
    let tm = cat.table_id(&w.table).map(|t| cat.table(t))?;
    w.columns.iter().find_map(|n| {
        let cm = &tm.columns[tm.column(n)?];
        if cm.ty == ColumnType::TokenList {
            return Some(if pg {
                spanbolt_storage::Error::internal("Internal error encountered.")
            } else {
                spanbolt_storage::Error::not_found(format!(
                    "Column not found in table {}: {n}",
                    tm.name
                ))
            });
        }
        let hidden = cm.virtual_expr || spanbolt_ddl::expression_index_of(&cm.name).is_some();
        (cm.expr.is_some() && hidden).then(|| {
            spanbolt_storage::Error::not_found(format!(
                "Column not found in table {}: {n}",
                tm.name
            ))
        })
    })
}

pub fn prod_write_error(
    cat: &spanbolt_storage::Catalog,
    w: &pb::mutation::Write,
    e: spanbolt_storage::Error,
) -> spanbolt_storage::Error {
    let Some(tm) = cat.table_id(&w.table).map(|t| cat.table(t)) else {
        return e;
    };
    let cols: Vec<_> = w.columns.iter().map(|n| tm.column(n)).collect();
    for row in &w.values {
        for (v, c) in row.values.iter().zip(&cols) {
            let Some(cm) = c.map(|c| &tm.columns[c]) else {
                return e;
            };
            if spanbolt_storage::wire::decode(v, &cm.ty).is_ok() {
                continue;
            }
            return prod_decode_error(v, &cm.ty, &cm.name, &tm.name).unwrap_or(e);
        }
    }
    e
}

/// Production Spanner's error for `v`, which doesn't decode as `ty`; `None` keeps the emulator's.
fn prod_decode_error(
    v: &prost_types::Value,
    ty: &ColumnType,
    column: &str,
    table: &str,
) -> Option<spanbolt_storage::Error> {
    use prost_types::value::Kind;
    use spanbolt_storage::error::{Code, Error};
    match (ty, &v.kind) {
        (ColumnType::Numeric, Some(Kind::StringValue(s))) => {
            return numeric_parse_error(s)
                .map(|d| Error::new(Code::OutOfRange, format!("Invalid NUMERIC value: {d}")));
        }
        (ColumnType::Json, Some(Kind::StringValue(s))) => {
            return json_parse_error(s)
                .map(|d| Error::new(Code::OutOfRange, format!("Error parsing JSON: {d}")));
        }
        // The commit timestamp in a column that doesn't allow it has its own error.
        (ColumnType::Timestamp, Some(Kind::StringValue(s)))
            if s == "spanner.commit_timestamp()" =>
        {
            return None;
        }
        _ => {}
    }
    let elem = match ty {
        ColumnType::Array(t) => t.as_ref(),
        t => t,
    };
    match elem {
        ColumnType::PgNumeric => {
            if let Some(e) = spanbolt_storage::wire::prod_pg_numeric_error(v) {
                return Some(e);
            }
            // Text its parser takes but PostgreSQL's doesn't keeps the emulator's error; a value
            // that isn't text names the element type, also for an array column.
            if pg_numeric_kind(v, matches!(ty, ColumnType::Array(_))) {
                return None;
            }
            return Some(Error::failed_precondition(format!(
                "Invalid value for column {column} in table {table}: Expected PG_NUMERIC."
            )));
        }
        ColumnType::PgJsonb => {
            return Some(Error::invalid_argument(
                "Request contains an invalid argument.",
            ));
        }
        _ => {}
    }
    let expected = match elem {
        ColumnType::Bool
        | ColumnType::Int64
        | ColumnType::Float32
        | ColumnType::Float64
        | ColumnType::Numeric
        | ColumnType::Date
        | ColumnType::Timestamp
        | ColumnType::Bytes(_)
        | ColumnType::Proto(_)
        | ColumnType::Enum(_) => expected_type(elem),
        _ => return None,
    };
    Some(Error::failed_precondition(format!(
        "Invalid value for column {column} in table {table}: Expected {expected}."
    )))
}

/// The type production Spanner says it expected for a value that doesn't decode as `ty`.
fn expected_type(ty: &ColumnType) -> String {
    match ty {
        ColumnType::Bytes(_) => "Base64 encoded BYTES".to_string(),
        ColumnType::Proto(_) => "Base64 encoded PROTO".to_string(),
        ColumnType::Enum(_) => "ENUM".to_string(),
        t => spanbolt_storage::value::type_name(t),
    }
}

/// The key columns of the queue `tm` as Send and Ack errors name them: the queue in the
/// emulator; Cloud Spanner names its backing table, `_Queue_Data_<queue>`.
fn queue_key<'a>(
    tm: &'a spanbolt_storage::TableMeta,
    backing: &'a str,
    prod: bool,
) -> KeyColumns<'a> {
    KeyColumns {
        name: if prod { backing } else { &tm.name },
        table: backing.to_string(),
        names: tm.pk.iter().map(|&c| tm.columns[c].name.as_str()).collect(),
        types: tm.key_types(),
    }
}

/// Decodes a Send or Ack key: one part per key column of the queue.
fn queue_point_key(
    list: &prost_types::ListValue,
    cols: &KeyColumns<'_>,
    prod: bool,
) -> spanbolt_storage::Result<Vec<spanbolt_storage::Value>> {
    decode_point_key(list, &cols.types, cols.name, prod).map_err(|e| {
        if prod && list.values.len() == cols.types.len() {
            prod_value_error(list, cols, e)
        } else {
            e
        }
    })
}

/// A Send as an insert into its queue: the key, the payload and the deliver time, by default
/// `now`, the server's clock when the Send arrives (before the commit timestamp, as both oracles
/// have it). Cloud Spanner (`prod`) replaces a deliver time in the past
/// with that time; the emulator keeps it. `prod` also words errors as
/// Cloud Spanner does: payload errors name the request's struct field.
pub fn send(
    cat: &spanbolt_storage::Catalog,
    s: &pb::mutation::Send,
    now: Timestamp,
    prod: bool,
) -> spanbolt_storage::Result<spanbolt_storage::Mutation> {
    use prost_types::value::Kind;
    use spanbolt_storage::{Error, Value};
    let t = spanbolt_storage::lookup_queue(cat, &s.queue)?;
    let tm = cat.table(t);
    let payload_col = tm
        .column("payload")
        .ok_or_else(|| Error::internal(format!("Queue {} has no payload column", tm.name)))?;
    let null = prost_types::Value {
        kind: Some(Kind::NullValue(0)),
    };
    let payload = s.payload.as_ref().unwrap_or(&null);
    let payload_ty = &tm.columns[payload_col].ty;
    if prod {
        let field = |what: &str| {
            Error::invalid_argument(format!(
                "Invalid value for struct field payload: Expected {what}."
            ))
        };
        if matches!(payload.kind, None | Some(Kind::NullValue(_))) {
            return Err(field("non-null value"));
        }
        if spanbolt_storage::wire::decode(payload, payload_ty).is_err() {
            return Err(field(&expected_type(payload_ty)));
        }
    }
    let backing = format!("_Queue_Data_{}", tm.name);
    let cols = queue_key(tm, &backing, prod);
    // A commit timestamp key part is filled in at commit, like a write's.
    let mut list = s.key.clone().unwrap_or_default();
    let mut commit_ts_cells = Vec::new();
    for (i, &c) in tm.pk.iter().enumerate() {
        let sentinel = matches!(
            list.values.get(i).and_then(|v| v.kind.as_ref()),
            Some(Kind::StringValue(v)) if v == spanbolt_storage::value::COMMIT_TIMESTAMP_SENTINEL
        );
        if sentinel && tm.columns[c].allow_commit_timestamp {
            list.values[i] = null.clone();
            commit_ts_cells.push((0, i));
        }
    }
    let mut row = queue_point_key(&list, &cols, prod)?;
    row.push(spanbolt_storage::wire::decode(payload, payload_ty)?);
    let mut columns = tm.pk.clone();
    columns.push(payload_col);
    let deliver_time = match &s.deliver_time {
        Some(dt) => {
            let ts = Timestamp::from_proto(dt)
                .ok_or_else(|| Error::invalid_argument("Invalid deliver_time."))?;
            if prod && ts < now { now } else { ts }
        }
        None => now,
    };
    columns.push(tm.columns.len() - 1);
    row.push(Value::Timestamp(deliver_time));
    Ok(spanbolt_storage::Mutation::Write {
        kind: spanbolt_storage::WriteKind::Insert,
        table: t,
        columns,
        rows: vec![row],
        commit_ts_cells,
    })
}

/// An Ack: deletes the message at its key, which must exist unless `ignore_not_found`.
pub fn ack(
    cat: &spanbolt_storage::Catalog,
    a: &pb::mutation::Ack,
    prod: bool,
) -> spanbolt_storage::Result<spanbolt_storage::Mutation> {
    let t = spanbolt_storage::lookup_queue(cat, &a.queue)?;
    let tm = cat.table(t);
    let backing = format!("_Queue_Data_{}", tm.name);
    let list = a.key.clone().unwrap_or_default();
    let key = queue_point_key(&list, &queue_key(tm, &backing, prod), prod)?;
    Ok(spanbolt_storage::Mutation::Ack {
        table: t,
        key,
        ignore_not_found: a.ignore_not_found,
    })
}

/// Whether `v` has the wire kind of a PG.NUMERIC value: text, or for an array a list of text
/// and NULLs.
fn pg_numeric_kind(v: &prost_types::Value, array: bool) -> bool {
    use prost_types::value::Kind;
    let text =
        |v: &prost_types::Value| matches!(v.kind, Some(Kind::StringValue(_) | Kind::NullValue(_)));
    match (&v.kind, array) {
        (Some(Kind::ListValue(l)), true) => l.values.iter().all(text),
        (_, false) => text(v),
        _ => false,
    }
}

/// Why production Spanner's JSON type rejects `s` (nlohmann's message, or a number such as `1e400`
/// it can't hold), with the SQL engine.
fn json_parse_error(s: &str) -> Option<String> {
    #[cfg(feature = "googlesql")]
    {
        spanbolt_sql::json_strict_parse_error(s)
    }
    #[cfg(not(feature = "googlesql"))]
    {
        let _ = s;
        None
    }
}

/// Production Spanner's error for a write of PG.NUMERIC text its own parser rejects, such as
/// `1_000.5` or ` 1.5`, which PostgreSQL's parser (the emulator's) takes.
pub fn prod_pg_numeric_error(
    cat: &spanbolt_storage::Catalog,
    w: &pb::mutation::Write,
) -> Option<spanbolt_storage::Error> {
    let tm = cat.table(cat.table_id(&w.table)?);
    let cols: Vec<_> = w.columns.iter().map(|n| tm.column(n)).collect();
    let numeric = |c: &Option<usize>| {
        c.is_some_and(|c| match &tm.columns[c].ty {
            ColumnType::Array(e) => **e == ColumnType::PgNumeric,
            t => *t == ColumnType::PgNumeric,
        })
    };
    if !cols.iter().any(numeric) {
        return None;
    }
    w.values.iter().find_map(|row| {
        row.values
            .iter()
            .zip(&cols)
            .filter(|(_, c)| numeric(c))
            .find_map(|(v, _)| spanbolt_storage::wire::prod_pg_numeric_error(v))
    })
}

/// Production Spanner's error for a write whose columns repeat one, or whose rows don't have one
/// value per column, checked in the order `Mutation::write` checks them; `None` leaves the write
/// to it. A repeated column's error renders the mutation as production does:
/// `insert(T,(A,B,B),(1,'x','y'))`.
pub fn prod_shape_error(
    cat: &spanbolt_storage::Catalog,
    kind: spanbolt_storage::WriteKind,
    w: &pb::mutation::Write,
) -> Option<spanbolt_storage::Error> {
    use spanbolt_storage::Error;
    let tm = cat.table_id(&w.table).map(|t| cat.table(t))?;
    let mut seen = Vec::with_capacity(w.columns.len());
    for n in &w.columns {
        let c = tm.column(n)?;
        if tm.columns[c].expr.is_some() {
            return None;
        }
        if seen.contains(&c) {
            return Some(Error::invalid_argument(format!(
                "Multiple values for column {}. Mutation: {}",
                tm.columns[c].name,
                render_write(kind, w, tm)
            )));
        }
        seen.push(c);
    }
    w.values
        .iter()
        .any(|r| r.values.len() != seen.len())
        .then(|| Error::invalid_argument("Mutation has mismatched number of columns and values."))
}

/// A write as production Spanner prints it in an error: `op(table,(columns),(row),...)`.
fn render_write(
    kind: spanbolt_storage::WriteKind,
    w: &pb::mutation::Write,
    tm: &spanbolt_storage::TableMeta,
) -> String {
    use spanbolt_storage::{Value, WriteKind};
    let op = match kind {
        WriteKind::Insert => "insert",
        WriteKind::Update => "update",
        WriteKind::InsertOrUpdate => "insert_or_update",
        WriteKind::Replace => "replace",
    };
    let value = |v: &prost_types::Value, c: Option<usize>| {
        let decoded = c.and_then(|c| spanbolt_storage::wire::decode(v, &tm.columns[c].ty).ok());
        match decoded {
            Some(Value::Null) => "NULL".to_string(),
            Some(Value::String(s)) => format!("'{s}'"),
            Some(Value::Bool(b)) => b.to_string(),
            Some(Value::Int64(i)) => i.to_string(),
            _ => match &v.kind {
                Some(prost_types::value::Kind::StringValue(s)) => format!("'{s}'"),
                Some(prost_types::value::Kind::NumberValue(n)) => n.to_string(),
                Some(prost_types::value::Kind::BoolValue(b)) => b.to_string(),
                _ => "NULL".to_string(),
            },
        }
    };
    let cols: Vec<_> = w.columns.iter().map(|n| tm.column(n)).collect();
    let rows: Vec<String> = w
        .values
        .iter()
        .map(|r| {
            let vals: Vec<String> = r
                .values
                .iter()
                .zip(&cols)
                .map(|(v, &c)| value(v, c))
                .collect();
            format!("({})", vals.join(","))
        })
        .collect();
    format!(
        "{op}({},({}),{})",
        w.table,
        w.columns.join(","),
        rows.join(",")
    )
}

/// Production Spanner's error for a DATE value that isn't `YYYY-MM-DD` exactly, such as
/// `2024-1-2`, which the emulator reads as 2024-01-02. Values that don't decode keep their error.
pub fn prod_date_error(
    cat: &spanbolt_storage::Catalog,
    w: &pb::mutation::Write,
) -> Option<spanbolt_storage::Error> {
    use prost_types::value::Kind;
    let tm = cat.table_id(&w.table).map(|t| cat.table(t))?;
    let strict = |s: &str| {
        let b = s.as_bytes();
        b.len() == 10
            && b.iter().enumerate().all(|(i, &c)| {
                if i == 4 || i == 7 {
                    c == b'-'
                } else {
                    c.is_ascii_digit()
                }
            })
    };
    let loose = |v: &prost_types::Value| match &v.kind {
        Some(Kind::StringValue(s)) => !strict(s),
        _ => false,
    };
    for (n, i) in w.columns.iter().zip(0..) {
        let Some(cm) = tm.column(n).map(|c| &tm.columns[c]) else {
            continue;
        };
        let bad = match &cm.ty {
            ColumnType::Date => w.values.iter().filter_map(|r| r.values.get(i)).any(loose),
            ColumnType::Array(e) if **e == ColumnType::Date => {
                w.values.iter().filter_map(|r| r.values.get(i)).any(
                    |v| matches!(&v.kind, Some(Kind::ListValue(l)) if l.values.iter().any(loose)),
                )
            }
            _ => false,
        };
        if bad {
            return Some(spanbolt_storage::Error::failed_precondition(format!(
                "Invalid value for column {} in table {}: Expected DATE.",
                cm.name, tm.name
            )));
        }
    }
    None
}

/// Production Spanner's error for a write of a JSON number that its JSON type can't hold exactly,
/// such as `69.83048462`, which it prints as `69.83048461999999`. The emulator accepts and rounds it.
pub fn prod_json_number_error(
    cat: &spanbolt_storage::Catalog,
    w: &pb::mutation::Write,
) -> Option<spanbolt_storage::Error> {
    use prost_types::value::Kind;
    use spanbolt_storage::json_number::first_inexact_number;
    let tm = cat.table(cat.table_id(&w.table)?);
    let cols: Vec<_> = w.columns.iter().map(|n| tm.column(n)).collect();
    let inexact = |v: &prost_types::Value| match &v.kind {
        Some(Kind::StringValue(s)) => first_inexact_number(s).map(str::to_string),
        _ => None,
    };
    for row in &w.values {
        for (v, c) in row.values.iter().zip(&cols) {
            let number = match (&tm.columns[(*c)?].ty, &v.kind) {
                (ColumnType::Json, _) => inexact(v),
                (ColumnType::Array(e), Some(Kind::ListValue(l))) if **e == ColumnType::Json => {
                    l.values.iter().find_map(inexact)
                }
                _ => None,
            };
            if let Some(n) = number {
                return Some(spanbolt_storage::Error::new(
                    spanbolt_storage::Code::OutOfRange,
                    format!(
                        "Error parsing JSON: Input number: {n} cannot round-trip through string \
                         representation"
                    ),
                ));
            }
        }
    }
    None
}

/// Why production Spanner's NUMERIC parser rejects `s`, for the plain decimal forms recorded
/// from it; `None` for anything else (exponents), which keeps the emulator's message.
fn numeric_parse_error(s: &str) -> Option<String> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if let Some(c) = digits.chars().find(|c| !c.is_ascii_digit() && *c != '.') {
        if c == 'e' || c == 'E' {
            return None;
        }
        return Some(format!("invalidCharacter {c} found in {s}"));
    }
    let (whole, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if frac.contains('.') {
        return Some(format!("{s} has more than one decimal point"));
    }
    if whole.trim_start_matches('0').len() > 29 {
        return Some(format!("whole component of NUMERIC {s} too large"));
    }
    if frac.trim_end_matches('0').len() > 9 {
        return Some(format!("fractional component of NUMERIC {s} too large"));
    }
    None
}

pub fn timestamp(t: &prost_types::Timestamp) -> Result<Timestamp, Status> {
    Timestamp::from_proto(t).ok_or_else(|| Status::invalid_argument("Invalid timestamp"))
}

pub fn duration(d: &prost_types::Duration) -> Result<std::time::Duration, Status> {
    if d.seconds < 0 || d.nanos < 0 {
        return Err(Status::invalid_argument("Staleness must be non-negative."));
    }
    Ok(std::time::Duration::new(d.seconds as u64, d.nanos as u32))
}

pub fn storage_err(e: spanbolt_storage::Error) -> Status {
    to_status(e)
}

#[cfg(test)]
mod tests {
    use super::numeric_parse_error;

    #[test]
    fn numeric_parse_errors_as_spanner_words_them() {
        let e = |s| numeric_parse_error(s);
        assert_eq!(e("abc").as_deref(), Some("invalidCharacter a found in abc"));
        assert_eq!(
            e("1.2.3").as_deref(),
            Some("1.2.3 has more than one decimal point")
        );
        assert_eq!(
            e("1.0000000001").as_deref(),
            Some("fractional component of NUMERIC 1.0000000001 too large")
        );
        assert_eq!(
            e("100000000000000000000000000000").as_deref(),
            Some("whole component of NUMERIC 100000000000000000000000000000 too large")
        );
        assert_eq!(e("-1.5"), None);
        assert_eq!(e("1e5"), None);
    }
}
