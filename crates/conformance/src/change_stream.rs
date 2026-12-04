//! Change stream reads: `ExecuteStreamingSql` with its partial result sets merged, and the
//! `change_stream` step, which follows a stream's partitions and observes its records by shape.
//!
//! Commit timestamps, server transaction ids and partition tokens differ on every run, and
//! heartbeats depend on timing, so the step observes one row per record with those masked:
//! commit timestamps become `t1`, `t2`, ... in commit order and server transaction ids `x1`,
//! `x2`, ... in the same order. A case then asserts which records a transaction produced and what
//! they hold, but not when. Records are gathered from every partition and sorted, so which
//! partition carries the data doesn't matter. GoogleSQL's `ChangeRecord` STRUCTs and
//! PostgreSQL's jsonb rows turn into the same rows.

use std::collections::BTreeMap;

use serde_json::{Value as Json, json};
use spanbolt_proto::spanner as pb;
use tonic::Status;

use crate::observe::{self, Observation};
use crate::runner::Chan;
use crate::value;

/// The most partitions one step reads, against a stream that never stops splitting.
const MAX_PARTITIONS: usize = 64;

/// Runs `req` with `ExecuteStreamingSql` and merges the partial result sets into one result.
pub async fn streaming(
    client: &mut pb::spanner_client::SpannerClient<Chan>,
    req: pb::ExecuteSqlRequest,
) -> Result<pb::ResultSet, Status> {
    let mut stream = client.execute_streaming_sql(req).await?.into_inner();
    let mut parts = Vec::new();
    while let Some(prs) = stream.message().await? {
        parts.push(prs);
    }
    Ok(merged(None, parts))
}

/// Runs `req` with `StreamingRead` and merges the partial result sets into one result.
pub async fn streaming_read(
    client: &mut pb::spanner_client::SpannerClient<Chan>,
    req: pb::ReadRequest,
) -> Result<pb::ResultSet, Status> {
    let mut stream = client.streaming_read(req).await?.into_inner();
    let mut parts = Vec::new();
    while let Some(prs) = stream.message().await? {
        parts.push(prs);
    }
    Ok(merged(None, parts))
}

/// Merges partial result sets into one result; `metadata`: the result's metadata when the first
/// partial has none (a resumed stream).
fn merged(
    mut metadata: Option<pb::ResultSetMetadata>,
    parts: Vec<pb::PartialResultSet>,
) -> pb::ResultSet {
    let mut stats = None;
    let mut values: Vec<prost_types::Value> = Vec::new();
    let mut chunked = false;
    for prs in parts {
        if metadata.is_none() {
            metadata = prs.metadata;
        }
        if prs.stats.is_some() {
            stats = prs.stats;
        }
        let mut incoming = prs.values.into_iter();
        if chunked && let (Some(last), Some(first)) = (values.pop(), incoming.next()) {
            values.push(merge(last, first));
        }
        values.extend(incoming);
        chunked = prs.chunked_value;
    }
    let width = metadata
        .as_ref()
        .and_then(|m| m.row_type.as_ref())
        .map_or(0, |t| t.fields.len());
    let rows = if width == 0 {
        Vec::new()
    } else {
        values
            .chunks(width)
            .map(|c| prost_types::ListValue { values: c.to_vec() })
            .collect()
    };
    pb::ResultSet {
        metadata,
        rows,
        stats,
        ..Default::default()
    }
}

/// Reads a partition with a cut, for `change_stream resume`: at the first partial that ends with
/// a heartbeat, after a resume token, the read is dropped; if a data change record came before,
/// `between` commits (once a step, whichever partition gets there first) in `session`; then the
/// read resumes from the token and runs to its end. Returns the records of both halves, and
/// whether it committed.
pub async fn read_with_cut(
    mut client: pb::spanner_client::SpannerClient<Chan>,
    req: pb::ExecuteSqlRequest,
    between: std::sync::Arc<tokio::sync::Mutex<Option<Vec<pb::Mutation>>>>,
) -> Result<(Vec<Record>, bool), Status> {
    let mut stream = client
        .execute_streaming_sql(req.clone())
        .await?
        .into_inner();
    let mut first: Vec<pb::PartialResultSet> = Vec::new();
    let mut cut = None;
    while let Some(prs) = stream.message().await? {
        let token =
            (!prs.chunked_value && !prs.resume_token.is_empty()).then(|| prs.resume_token.clone());
        first.push(prs);
        let Some(token) = token else { continue };
        let recs = records(&merged(None, first.clone()));
        if recs.last().is_some_and(|(k, _)| k == "heartbeat_record") {
            let data = recs.iter().any(|(k, _)| k == "data_change_record");
            cut = Some((token, data));
            break;
        }
    }
    drop(stream);
    let metadata = first.first().and_then(|p| p.metadata.clone());
    let mut out = records(&merged(None, first));
    let Some((token, data)) = cut else {
        return Ok((out, false));
    };
    let mut committed = false;
    if data && let Some(mutations) = between.lock().await.take() {
        client
            .commit(pb::CommitRequest {
                session: req.session.clone(),
                transaction: Some(pb::commit_request::Transaction::SingleUseTransaction(
                    pb::TransactionOptions {
                        mode: Some(pb::transaction_options::Mode::ReadWrite(Default::default())),
                        ..Default::default()
                    },
                )),
                mutations,
                ..Default::default()
            })
            .await?;
        committed = true;
    }
    let mut resumed = req;
    resumed.resume_token = token;
    let mut stream = client.execute_streaming_sql(resumed).await?.into_inner();
    let mut rest = Vec::new();
    while let Some(prs) = stream.message().await? {
        rest.push(prs);
    }
    out.extend(records(&merged(metadata, rest)));
    Ok((out, committed))
}

/// Joins a value split across two partial result sets: strings concatenate; lists concatenate,
/// merging the last element of the first with the first of the second when both are strings or
/// lists.
fn merge(a: prost_types::Value, b: prost_types::Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let chunkable = |v: &prost_types::Value| {
        matches!(
            v.kind,
            Some(Kind::StringValue(_)) | Some(Kind::ListValue(_))
        )
    };
    let kind = match (a.kind, b.kind) {
        (Some(Kind::StringValue(x)), Some(Kind::StringValue(y))) => Kind::StringValue(x + &y),
        (Some(Kind::ListValue(mut x)), Some(Kind::ListValue(y))) => {
            let mut rest = y.values.into_iter();
            match (x.values.pop(), rest.next()) {
                (Some(last), Some(first)) if chunkable(&last) && chunkable(&first) => {
                    x.values.push(merge(last, first));
                }
                (last, first) => x.values.extend(last.into_iter().chain(first)),
            }
            x.values.extend(rest);
            Kind::ListValue(x)
        }
        (_, b) => return prost_types::Value { kind: b },
    };
    prost_types::Value { kind: Some(kind) }
}

/// One change record: its kind (`data_change_record`, `heartbeat_record`,
/// `child_partitions_record`) and its fields.
pub type Record = (String, Json);

/// The records of a change stream query's result, in either dialect.
pub fn records(rs: &pb::ResultSet) -> Vec<Record> {
    let fields = rs
        .metadata
        .as_ref()
        .and_then(|m| m.row_type.as_ref())
        .map(|t| t.fields.clone())
        .unwrap_or_default();
    let Some(col) = fields.first().and_then(|f| f.r#type.clone()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in &rs.rows {
        let Some(v) = row.values.first() else {
            continue;
        };
        let j = to_json(v, &col);
        // PostgreSQL: one jsonb object per row; GoogleSQL: an array of ChangeRecord STRUCTs.
        let change_records = match j {
            Json::Array(items) => items,
            other => vec![other],
        };
        for cr in change_records {
            let Json::Object(kinds) = cr else { continue };
            for (kind, recs) in kinds {
                match recs {
                    Json::Array(items) => out.extend(items.into_iter().map(|r| (kind.clone(), r))),
                    Json::Object(_) => out.push((kind, recs)),
                    _ => {}
                }
            }
        }
    }
    out
}

/// A result value as JSON: STRUCTs as objects by field name, JSON text parsed, INT64 as numbers.
fn to_json(v: &prost_types::Value, t: &pb::Type) -> Json {
    use pb::TypeCode;
    use prost_types::value::Kind;
    match (
        &v.kind,
        TypeCode::try_from(t.code).unwrap_or(TypeCode::Unspecified),
    ) {
        (Some(Kind::NullValue(_)) | None, _) => Json::Null,
        (Some(Kind::ListValue(l)), TypeCode::Struct) => {
            let names = t
                .struct_type
                .as_ref()
                .map(|s| s.fields.as_slice())
                .unwrap_or_default();
            Json::Object(
                names
                    .iter()
                    .zip(&l.values)
                    .map(|(f, v)| {
                        let ft = f.r#type.clone().unwrap_or_default();
                        (f.name.clone(), to_json(v, &ft))
                    })
                    .collect(),
            )
        }
        (Some(Kind::ListValue(l)), TypeCode::Array) => {
            let et = t.array_element_type.as_deref().cloned().unwrap_or_default();
            Json::Array(l.values.iter().map(|v| to_json(v, &et)).collect())
        }
        (Some(Kind::StringValue(s)), TypeCode::Json) => {
            serde_json::from_str(s).unwrap_or_else(|_| Json::String(s.clone()))
        }
        (Some(Kind::StringValue(s)), TypeCode::Int64) => s
            .parse::<i64>()
            .map_or_else(|_| Json::String(s.clone()), |n| json!(n)),
        _ => value::proto_to_json(v),
    }
}

/// The partition tokens of the child partitions records among `recs`.
pub fn child_tokens(recs: &[Record]) -> Vec<String> {
    recs.iter()
        .filter(|(k, _)| k == "child_partitions_record")
        .flat_map(|(_, r)| {
            r["child_partitions"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|c| c["token"].as_str().map(str::to_string))
        .collect()
}

/// Nanoseconds since the epoch of an RFC 3339 timestamp with any offset
/// (`...Z`, `...+00:00`, `...-08:00`), for ordering commit timestamps.
fn timestamp_nanos(s: &str) -> Option<i128> {
    let (date, rest) = s.split_once('T')?;
    let days = value::parse_date_days(date)?;
    let (time, offset_secs) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0)
    } else {
        let at = rest.rfind(['+', '-'])?;
        let (t, off) = rest.split_at(at);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let (h, m) = off[1..].split_once(':')?;
        (
            t,
            sign * (h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60),
        )
    };
    let mut parts = time.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let s = parts.next()?;
    let (sec, frac) = s.split_once('.').unwrap_or((s, ""));
    let sec: i64 = sec.parse().ok()?;
    let mut nanos: i64 = 0;
    for (i, c) in frac.chars().take(9).enumerate() {
        nanos += i64::from(c.to_digit(10)?) * 10i64.pow(8 - i as u32);
    }
    let secs = days * 86_400 + h * 3600 + m * 60 + sec - offset_secs;
    Some(i128::from(secs) * 1_000_000_000 + i128::from(nanos))
}

/// The observation of a `change_stream` step: the initial query's child partitions records, then
/// the data change records of every partition in commit order. Heartbeats and the child partitions
/// records partitions end with are left out: the emulator splits and merges partitions on a timer,
/// so whether a read sees one depends on timing, not on behaviour.
pub fn observe(initial: &[Record], partitions: &[Record]) -> Observation {
    let child_row = |r: &Json| {
        let children = r["child_partitions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        json!([
            "child_partitions",
            r["record_sequence"],
            children.len(),
            children
                .iter()
                .map(|c| c["parent_partition_tokens"].as_array().map_or(0, Vec::len))
                .collect::<Vec<_>>(),
        ])
    };
    let mut rows: Vec<Json> = Vec::new();
    let mut initial_children: Vec<&Json> = initial
        .iter()
        .filter(|(k, _)| k == "child_partitions_record")
        .map(|(_, r)| r)
        .collect();
    initial_children.sort_by(|a, b| {
        a["record_sequence"]
            .as_str()
            .cmp(&b["record_sequence"].as_str())
    });
    rows.extend(initial_children.into_iter().map(child_row));

    let data: Vec<&Json> = partitions
        .iter()
        .filter(|(k, _)| k == "data_change_record")
        .map(|(_, r)| r)
        .collect();
    let commit = |r: &Json| {
        let ts = r["commit_timestamp"].as_str().unwrap_or_default();
        timestamp_nanos(ts).unwrap_or_default()
    };
    let mut commits: Vec<i128> = data.iter().map(|r| commit(r)).collect();
    commits.sort_unstable();
    commits.dedup();
    let mut txn_ids: BTreeMap<i128, BTreeMap<String, usize>> = BTreeMap::new();
    let mut next_x = 0;
    let mut sorted = data;
    sorted.sort_by(|a, b| {
        (commit(a), a["record_sequence"].as_str()).cmp(&(commit(b), b["record_sequence"].as_str()))
    });
    for r in sorted {
        let c = commit(r);
        let t = commits.partition_point(|x| *x < c) + 1;
        let id = r["server_transaction_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let ids = txn_ids.entry(c).or_default();
        let x = *ids.entry(id).or_insert_with(|| {
            next_x += 1;
            next_x
        });
        let column_types: Vec<Json> = r["column_types"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|c| {
                json!([
                    c["name"],
                    c["type"],
                    c["is_primary_key"],
                    c["ordinal_position"]
                ])
            })
            .collect();
        let mods: Vec<Json> = r["mods"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|m| json!([m["keys"], m["new_values"], m["old_values"]]))
            .collect();
        rows.push(json!([
            "data",
            format!("t{t}"),
            format!("x{x}"),
            r["record_sequence"],
            r["is_last_record_in_transaction_in_partition"],
            r["table_name"],
            r["mod_type"],
            r["value_capture_type"],
            r["number_of_records_in_transaction"],
            r["number_of_partitions_in_transaction"],
            r["transaction_tag"],
            r["is_system_transaction"],
            column_types,
            mods,
        ]));
    }
    Observation {
        columns: Some("change_records".into()),
        rows,
        ..Default::default()
    }
}

/// `change_stream ends:` adds to `o` how the initial query's partitions ended: a row
/// `["partition_end", children, [parents per child]]` for each child partitions record one of them
/// returned (a move, split or merge), none for one that ran to the end timestamp. Sorted, as which
/// partition moves and which splits follows the emulator's random partition tokens.
pub fn observe_ends(o: &mut Observation, ends: &[Record]) {
    let mut rows: Vec<Json> = ends
        .iter()
        .filter(|(k, _)| k == "child_partitions_record")
        .map(|(_, r)| {
            let children = r["child_partitions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let parents: Vec<usize> = children
                .iter()
                .map(|c| c["parent_partition_tokens"].as_array().map_or(0, Vec::len))
                .collect();
            json!(["partition_end", children.len(), parents])
        })
        .collect();
    rows.sort_by_key(|r| r.to_string());
    o.rows.extend(rows);
}

/// The step option that compares a transaction's data change records without regard to their
/// order, against the emulator's expectations only (the emulator orders tables in a transaction by
/// hash, which is unspecified; spanbolt orders them as production does in both modes).
pub const ANY_RECORD_ORDER: &str = "any_record_order";

/// `o` with its data change records sorted by commit, table, mod type and keys, and their
/// `record_sequence` and `is_last_record_in_transaction_in_partition` masked: what of a
/// [`observe`] observation doesn't depend on the order of records within a transaction.
pub fn without_record_order(o: &Observation) -> Observation {
    let mut o = o.clone();
    if o.error.is_some() || o.columns.as_deref() != Some("change_records") {
        return o;
    }
    let is_data = |r: &Json| r[0] == "data";
    let start = o.rows.iter().position(is_data).unwrap_or(o.rows.len());
    let key = |r: &Json| {
        let keys: Vec<String> = r[13]
            .as_array()
            .map(|m| m.iter().map(|m| m[0].to_string()).collect())
            .unwrap_or_default();
        (r[1].to_string(), r[5].to_string(), r[6].to_string(), keys)
    };
    let data = &mut o.rows[start..];
    for r in data.iter_mut().filter(|r| is_data(r)) {
        r[3] = json!(observe::ANY);
        r[4] = json!(observe::ANY);
    }
    data.sort_by_key(|r| key(r));
    o
}

/// Whether more partitions may be read.
pub fn under_limit(read: usize) -> bool {
    read < MAX_PARTITIONS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_with_offsets_order_by_instant() {
        let utc = timestamp_nanos("2026-12-04T10:26:40.100655Z").unwrap();
        let la = timestamp_nanos("2026-12-04T02:26:40.100655-08:00").unwrap();
        let plus = timestamp_nanos("2026-12-04T10:26:40.100655+00:00").unwrap();
        assert_eq!(utc, la);
        assert_eq!(utc, plus);
        assert!(timestamp_nanos("2026-12-04T10:26:40Z").unwrap() < utc);
    }

    #[test]
    fn chunked_values_merge() {
        use prost_types::value::Kind;
        let s = |x: &str| prost_types::Value {
            kind: Some(Kind::StringValue(x.into())),
        };
        let l = |v: Vec<prost_types::Value>| prost_types::Value {
            kind: Some(Kind::ListValue(prost_types::ListValue { values: v })),
        };
        let m = merge(l(vec![s("a"), s("b")]), l(vec![s("c"), s("d")]));
        assert_eq!(m, l(vec![s("a"), s("bc"), s("d")]));
    }

    #[test]
    fn data_records_are_masked_and_ordered_by_commit() {
        let rec = |ts: &str, id: &str, seq: &str| {
            (
                "data_change_record".to_string(),
                json!({"commit_timestamp": ts, "server_transaction_id": id, "record_sequence": seq,
                       "table_name": "T", "mods": [], "column_types": []}),
            )
        };
        let obs = observe(
            &[],
            &[
                rec("2026-12-04T10:00:02Z", "b", "00000000"),
                rec("2026-12-04T10:00:01Z", "a", "00000001"),
                rec("2026-12-04T10:00:01Z", "a", "00000000"),
            ],
        );
        let heads: Vec<_> = obs
            .rows
            .iter()
            .map(|r| (r[1].clone(), r[2].clone(), r[3].clone()))
            .collect();
        assert_eq!(
            heads,
            vec![
                (json!("t1"), json!("x1"), json!("00000000")),
                (json!("t1"), json!("x1"), json!("00000001")),
                (json!("t2"), json!("x2"), json!("00000000")),
            ]
        );
    }

    #[test]
    fn record_order_is_masked_only_within_a_commit() {
        let row = |t: &str, seq: &str, last: bool, table: &str, k: i64| json!(["data", t, "x1", seq, last, table, "INSERT", "OLD_AND_NEW_VALUES", 2, 1, "", false, [], [[{"k": k}, {}, {}]]]);
        let obs = |rows| Observation {
            columns: Some("change_records".into()),
            rows,
            ..Default::default()
        };
        let child = json!(["child_partitions", "00000000", 1, [0]]);
        let emulator = obs(vec![
            child.clone(),
            row("t1", "00000000", false, "U", 1),
            row("t1", "00000001", true, "T", 2),
            row("t2", "00000000", true, "T", 3),
        ]);
        let spanbolt = obs(vec![
            child.clone(),
            row("t1", "00000000", false, "T", 2),
            row("t1", "00000001", true, "U", 1),
            row("t2", "00000000", true, "T", 3),
        ]);
        assert_eq!(
            without_record_order(&emulator).rows,
            without_record_order(&spanbolt).rows
        );
        let other_commit = obs(vec![
            child,
            row("t2", "00000000", false, "U", 1),
            row("t1", "00000001", true, "T", 2),
            row("t2", "00000000", true, "T", 3),
        ]);
        assert_ne!(
            without_record_order(&emulator).rows,
            without_record_order(&other_commit).rows
        );
    }
}
