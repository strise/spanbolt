//! Reading change streams with `READ_<stream>` (#278): partitions, records and the checks before
//! a read, in both modes.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use prost_types::value::Kind;
use serde_json::{Value as Json, json};
use spanbolt_ddl::{Dialect, Schema, parse_statement};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Options, RowSink, Txn};
use spanbolt_storage::{DbState, Mutation, Timestamp, WriteKind};
use spanbolt_txn::{Clock, Database, ReadOnlyTxn, ReadWriteTxn};

fn database(ddl: &[&str]) -> Arc<Database> {
    let mut schema = Schema {
        dialect: Dialect::GoogleSql,
        ..Schema::default()
    };
    for s in ddl {
        schema
            .apply(&parse_statement(s).expect("parse"))
            .expect("ddl applies");
    }
    Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ))
}

fn engine(compat: bool) -> Engine {
    Engine::new(Options {
        emulator_compat: compat,
    })
}

/// Runs DML statements in one transaction; returns its commit timestamp.
fn commit(e: &Engine, db: &Arc<Database>, stmts: &[&str]) -> Timestamp {
    let txn = Arc::new(ReadWriteTxn::new(db.clone()));
    for (i, sql) in stmts.iter().enumerate() {
        let req = pb::ExecuteSqlRequest {
            sql: sql.to_string(),
            seqno: i as i64 + 1,
            ..Default::default()
        };
        e.execute_sql(db, Txn::ReadWrite(&txn), &req)
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
    txn.commit(&txn.catalog(), &[]).expect("commit").ts
}

fn s(v: &str) -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::StringValue(v.into())),
    }
}

fn null() -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::NullValue(0)),
    }
}

fn ty(code: pb::TypeCode) -> pb::Type {
    pb::Type {
        code: code as i32,
        ..Default::default()
    }
}

/// A read of `cs` with `@s`, `@e` and `@t` bound.
fn request(
    sql: &str,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    token: Option<&str>,
) -> pb::ExecuteSqlRequest {
    let ts = |t: Option<Timestamp>| t.map_or_else(null, |t| s(&t.to_rfc3339()));
    let fields = BTreeMap::from([
        ("s".to_string(), ts(start)),
        ("e".to_string(), ts(end)),
        ("t".to_string(), token.map_or_else(null, s)),
    ]);
    pb::ExecuteSqlRequest {
        sql: sql.into(),
        params: Some(prost_types::Struct { fields }),
        param_types: HashMap::from([
            ("s".to_string(), ty(pb::TypeCode::Timestamp)),
            ("e".to_string(), ty(pb::TypeCode::Timestamp)),
            ("t".to_string(), ty(pb::TypeCode::String)),
        ]),
        ..Default::default()
    }
}

const READ: &str = "SELECT ChangeRecord FROM READ_cs(start_timestamp => @s, end_timestamp => @e, \
                    partition_token => @t, heartbeat_milliseconds => 1000)";

#[derive(Default)]
struct Rows(Vec<prost_types::Value>);

impl RowSink for Rows {
    fn metadata(&mut self, _: pb::ResultSetMetadata) -> spanbolt_storage::Result<()> {
        Ok(())
    }
    fn row(&mut self, mut values: Vec<prost_types::Value>) -> spanbolt_storage::Result<()> {
        self.0.push(values.remove(0));
        Ok(())
    }
}

/// Runs a streaming read in a single-use strong transaction.
fn stream(
    e: &Engine,
    db: &Arc<Database>,
    req: &pb::ExecuteSqlRequest,
) -> spanbolt_storage::Result<Vec<prost_types::Value>> {
    let txn = ReadOnlyTxn::new(db.latest());
    let mut rows = Rows::default();
    e.execute_sql_into(db, Txn::ReadOnly(&txn), req, &mut rows)?;
    Ok(rows.0)
}

fn list(v: &prost_types::Value) -> &[prost_types::Value] {
    match &v.kind {
        Some(Kind::ListValue(l)) => &l.values,
        other => panic!("not a list: {other:?}"),
    }
}

fn text(v: &prost_types::Value) -> String {
    match &v.kind {
        Some(Kind::StringValue(s)) => s.clone(),
        Some(Kind::BoolValue(b)) => b.to_string(),
        Some(Kind::NullValue(_)) => "null".into(),
        other => panic!("not a scalar: {other:?}"),
    }
}

/// The (data, heartbeat, child partitions) arrays of a ChangeRecord.
fn parts(v: &prost_types::Value) -> [&[prost_types::Value]; 3] {
    let r = list(&list(v)[0]);
    [list(&r[0]), list(&r[1]), list(&r[2])]
}

/// The tokens of the initial query's child partitions records.
fn partitions(e: &Engine, db: &Arc<Database>, start: Timestamp) -> Vec<String> {
    let rows = stream(e, db, &request(READ, Some(start), None, None)).expect("initial query");
    rows.iter()
        .map(|v| {
            let [data, hb, children] = parts(v);
            assert!(data.is_empty() && hb.is_empty());
            let child = list(&children[0]);
            text(&list(&list(&child[2])[0])[0])
        })
        .collect()
}

/// A data change record, compactly: sequence, last, table, mod type, column names, mods.
fn data(v: &prost_types::Value) -> String {
    let [d, _, _] = parts(v);
    let r = list(&d[0]);
    let cols: Vec<String> = list(&r[5]).iter().map(|c| text(&list(c)[0])).collect();
    let mods: Vec<String> = list(&r[6])
        .iter()
        .map(|m| list(m).iter().map(text).collect::<Vec<_>>().join(" "))
        .collect();
    format!(
        "{} {} {} {} [{}] {}",
        text(&r[1]),
        text(&r[3]),
        text(&r[4]),
        text(&r[7]),
        cols.join(","),
        mods.join(" | ")
    )
}

/// Every data record of the stream between `start` and `end`, from every partition.
fn records(e: &Engine, db: &Arc<Database>, start: Timestamp, end: Timestamp) -> Vec<String> {
    let mut out = Vec::new();
    for tok in partitions(e, db, start) {
        let rows = stream(e, db, &request(READ, Some(start), Some(end), Some(&tok)))
            .expect("partition read");
        out.extend(rows.iter().filter(|v| !parts(v)[0].is_empty()).map(data));
    }
    out
}

fn later(t: Timestamp) -> Timestamp {
    Timestamp::from_nanos(t.as_nanos() + 1_000)
}

#[test]
fn tables_by_name_rows_by_key_runs_by_mod_type_and_columns() {
    let db = database(&[
        "CREATE TABLE Zebra (k INT64 NOT NULL, v STRING(MAX)) PRIMARY KEY (k)",
        "CREATE TABLE Apple (k INT64 NOT NULL, v STRING(MAX), n INT64) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR ALL",
    ]);
    for compat in [false, true] {
        let e = engine(compat);
        let base = if compat { 10 } else { 0 };
        let t = commit(
            &e,
            &db,
            &[
                &format!("INSERT INTO Zebra (k, v) VALUES ({}, 'z')", base + 1),
                &format!(
                    "INSERT INTO Apple (k, v) VALUES ({}, 'b'), ({}, 'a')",
                    base + 2,
                    base + 1
                ),
            ],
        );
        assert_eq!(
            records(&e, &db, t, later(t)),
            [
                format!(
                    r#"00000000 false Apple INSERT [k,v,n] {{"k":"{}"}} {{"n":null,"v":"a"}} {{}} | {{"k":"{}"}} {{"n":null,"v":"b"}} {{}}"#,
                    base + 1,
                    base + 2
                ),
                format!(
                    r#"00000001 true Zebra INSERT [k,v] {{"k":"{}"}} {{"v":"z"}} {{}}"#,
                    base + 1
                ),
            ],
            "compat {compat}"
        );
        let t = commit(
            &e,
            &db,
            &[
                &format!("UPDATE Apple SET n = 5 WHERE k = {}", base + 1),
                &format!("DELETE FROM Zebra WHERE k = {}", base + 1),
            ],
        );
        let recs = records(&e, &db, t, later(t));
        assert_eq!(recs.len(), 2, "{recs:?}");
        assert!(recs[1].contains("Zebra DELETE"), "{recs:?}");
        // The emulator's DML writes whole rows; production records the columns written.
        let update = if compat {
            r#"Apple UPDATE [k,v,n] {"k":"11"} {"n":"5","v":"a"} {"n":null,"v":"a"}"#
        } else {
            r#"Apple UPDATE [k,n] {"k":"1"} {"n":"5"} {"n":null}"#
        };
        assert!(recs[0].contains(update), "{recs:?}");
    }
}

#[test]
fn tracked_columns_only() {
    let db = database(&[
        "CREATE TABLE T (k INT64 NOT NULL, v STRING(MAX), n INT64) PRIMARY KEY (k)",
        "CREATE TABLE U (k INT64 NOT NULL) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR T(v)",
    ]);
    let e = engine(false);
    let t = commit(
        &e,
        &db,
        &[
            "INSERT INTO T (k, v, n) VALUES (1, 'a', 2)",
            "INSERT INTO U (k) VALUES (1)",
        ],
    );
    assert_eq!(
        records(&e, &db, t, later(t)),
        [r#"00000000 true T INSERT [k,v] {"k":"1"} {"v":"a"} {}"#]
    );
    // An update of an untracked column has no record.
    let t = commit(&e, &db, &["UPDATE T SET n = 3 WHERE k = 1"]);
    assert_eq!(records(&e, &db, t, later(t)), Vec::<String>::new());
}

/// Runs DML statements in one transaction sent with `exclude_txn_from_change_streams`.
fn commit_excluded(e: &Engine, db: &Arc<Database>, sql: &str) -> Timestamp {
    let txn = Arc::new(ReadWriteTxn::new(db.clone()).excluding_change_streams(true));
    let req = pb::ExecuteSqlRequest {
        sql: sql.into(),
        seqno: 1,
        ..Default::default()
    };
    e.execute_sql(db, Txn::ReadWrite(&txn), &req)
        .unwrap_or_else(|err| panic!("{sql}: {err}"));
    txn.commit(&txn.catalog(), &[]).expect("commit").ts
}

/// The `value_capture_type` and `transaction_tag` of every data record of the stream.
fn capture_and_tag(
    e: &Engine,
    db: &Arc<Database>,
    start: Timestamp,
    end: Timestamp,
) -> Vec<String> {
    let mut out = Vec::new();
    for tok in partitions(e, db, start) {
        let rows = stream(e, db, &request(READ, Some(start), Some(end), Some(&tok)))
            .expect("partition read");
        for v in rows.iter().filter(|v| !parts(v)[0].is_empty()) {
            let r = list(&parts(v)[0][0]);
            out.push(format!("{} {:?}", text(&r[8]), text(&r[11])));
        }
    }
    out
}

#[test]
fn value_capture_types() {
    for (capture, update, delete) in [
        (
            "NEW_VALUES",
            r#"[k,v] {"k":"1"} {"v":"b"} {}"#,
            r#"[k,v,n] {"k":"1"} {} {}"#,
        ),
        (
            "NEW_ROW",
            r#"[k,v,n] {"k":"1"} {"n":"5","v":"b"} {}"#,
            r#"[k,v,n] {"k":"1"} {} {}"#,
        ),
        (
            "NEW_ROW_AND_OLD_VALUES",
            r#"[k,v,n] {"k":"1"} {"n":"5","v":"b"} {"v":"a"}"#,
            r#"[k,v,n] {"k":"1"} {} {"n":"5","v":"b"}"#,
        ),
    ] {
        let db = database(&[
            "CREATE TABLE T (k INT64 NOT NULL, v STRING(MAX), n INT64) PRIMARY KEY (k)",
            &format!("CREATE CHANGE STREAM cs FOR ALL OPTIONS (value_capture_type = '{capture}')"),
        ]);
        let e = engine(false);
        let t0 = commit(&e, &db, &["INSERT INTO T (k, v, n) VALUES (1, 'a', 5)"]);
        commit(&e, &db, &["UPDATE T SET v = 'b' WHERE k = 1"]);
        let t2 = commit(&e, &db, &["DELETE FROM T WHERE k = 1"]);
        let recs = records(&e, &db, t0, later(t2));
        assert_eq!(recs.len(), 3, "{capture}: {recs:?}");
        assert!(
            recs[0].ends_with(r#"[k,v,n] {"k":"1"} {"n":"5","v":"a"} {}"#),
            "{capture}: {recs:?}"
        );
        assert!(
            recs[1].ends_with(&format!("UPDATE {update}")),
            "{capture}: {recs:?}"
        );
        assert!(
            recs[2].ends_with(&format!("DELETE {delete}")),
            "{capture}: {recs:?}"
        );
        assert!(
            capture_and_tag(&e, &db, t0, later(t2))
                .iter()
                .all(|c| *c == format!("{capture} \"\"")),
            "{capture}"
        );
    }
}

#[test]
fn untracked_update_with_new_row_by_mode() {
    let db = database(&[
        "CREATE TABLE T (k INT64 NOT NULL, v STRING(MAX), n INT64) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR T(v) OPTIONS (value_capture_type = 'NEW_ROW_AND_OLD_VALUES')",
    ]);
    // Production records nothing for an update of untracked columns only; the emulator records
    // the tracked row with old values JSON null.
    for (compat, want) in [
        (false, vec![]),
        (
            true,
            vec![r#"00000000 true T UPDATE [k,v] {"k":"1"} {"v":"a"} null"#.to_string()],
        ),
    ] {
        let e = engine(compat);
        commit(
            &e,
            &db,
            &["INSERT OR UPDATE INTO T (k, v, n) VALUES (1, 'a', 1)"],
        );
        // A mutation writing n only (the emulator's DML would write the whole row).
        let cat = db.latest().state.catalog.clone();
        let m = Mutation::write(
            &cat,
            WriteKind::Update,
            "T",
            &["k".to_string(), "n".to_string()],
            &[prost_types::ListValue {
                values: vec![s("1"), s("7")],
            }],
        )
        .expect("mutation");
        let txn = ReadWriteTxn::new(db.clone());
        let t = txn.commit(&txn.catalog(), &[m]).expect("commit").ts;
        assert_eq!(records(&e, &db, t, later(t)), want, "compat {compat}");
    }
}

#[test]
fn excluded_mod_types() {
    let db = database(&[
        "CREATE TABLE T (k INT64 NOT NULL, v STRING(MAX)) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR ALL OPTIONS (exclude_insert = true, exclude_delete = true)",
    ]);
    let e = engine(false);
    let t0 = commit(&e, &db, &["INSERT INTO T (k, v) VALUES (1, 'a'), (2, 'b')"]);
    let t1 = commit(
        &e,
        &db,
        &[
            "UPDATE T SET v = 'c' WHERE k = 1",
            "DELETE FROM T WHERE k = 2",
        ],
    );
    // The update is the transaction's only record left.
    assert_eq!(
        records(&e, &db, t0, later(t1)),
        [r#"00000000 true T UPDATE [k,v] {"k":"1"} {"v":"c"} {"v":"a"}"#]
    );
}

#[test]
fn transactions_excluded_from_streams_that_allow_it() {
    let db = database(&[
        "CREATE TABLE T (k INT64 NOT NULL) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR ALL OPTIONS (allow_txn_exclusion = true)",
        "CREATE CHANGE STREAM plain FOR ALL",
    ]);
    let e = engine(false);
    let t0 = commit(&e, &db, &["INSERT INTO T (k) VALUES (1)"]);
    commit_excluded(&e, &db, "INSERT INTO T (k) VALUES (2)");
    let t2 = commit(&e, &db, &["INSERT INTO T (k) VALUES (3)"]);
    let keys = |recs: Vec<String>| -> Vec<String> {
        recs.iter()
            .map(|r| r.split_whitespace().nth(5).unwrap_or_default().to_string())
            .collect()
    };
    assert_eq!(
        keys(records(&e, &db, t0, later(t2))),
        [r#"{"k":"1"}"#, r#"{"k":"3"}"#]
    );
    // A stream without allow_txn_exclusion still records the excluded transaction.
    let plain = READ.replace("READ_cs", "READ_plain");
    let mut n = 0;
    let initial = stream(&e, &db, &request(&plain, Some(t0), None, None)).expect("initial");
    for v in &initial {
        let child = list(&parts(v)[2][0]);
        let tok = text(&list(&list(&child[2])[0])[0]);
        let rows = stream(
            &e,
            &db,
            &request(&plain, Some(t0), Some(later(t2)), Some(&tok)),
        )
        .expect("partition");
        n += rows.iter().filter(|v| !parts(v)[0].is_empty()).count();
    }
    assert_eq!(n, 3);
}

#[test]
fn partitioned_dml_is_tagged_in_production() {
    let db = database(&[
        "CREATE TABLE T (k INT64 NOT NULL, n INT64) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR ALL",
    ]);
    for (compat, tag) in [(false, "PartitionedUpdateMutationPoolOnServer"), (true, "")] {
        let e = engine(compat);
        let t0 = commit(&e, &db, &["INSERT OR UPDATE INTO T (k, n) VALUES (1, 0)"]);
        let req = pb::ExecuteSqlRequest {
            sql: "UPDATE T SET n = n + 1 WHERE true".into(),
            ..Default::default()
        };
        e.execute_sql(&db, Txn::PartitionedDml(false), &req)
            .expect("pdml");
        let end = db.clock().now();
        let got = capture_and_tag(&e, &db, t0, end);
        assert_eq!(
            got,
            [
                "OLD_AND_NEW_VALUES \"\"".to_string(),
                format!("OLD_AND_NEW_VALUES {tag:?}")
            ],
            "compat {compat}"
        );
        // Sent with exclude_txn_from_change_streams, it is still recorded by a stream without
        // allow_txn_exclusion.
        e.execute_sql(&db, Txn::PartitionedDml(true), &req)
            .expect("pdml");
        assert_eq!(capture_and_tag(&e, &db, t0, db.clock().now()).len(), 3);
    }
}

#[test]
fn partitions_differ_by_mode() {
    let db = database(&[
        "CREATE TABLE T (k INT64 NOT NULL) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR ALL",
    ]);
    for (compat, seqs, data_partition) in [
        (false, ["00000001", "00000002"], 1),
        (true, ["00000000", "00000001"], 0),
    ] {
        let e = engine(compat);
        let t = commit(
            &e,
            &db,
            &[&format!("INSERT INTO T (k) VALUES ({})", compat as i64)],
        );
        let initial = stream(&e, &db, &request(READ, Some(t), None, None)).expect("initial");
        let got: Vec<String> = initial
            .iter()
            .map(|v| text(&list(&parts(v)[2][0])[1]))
            .collect();
        assert_eq!(got, seqs);
        let tokens = partitions(&e, &db, t);
        for (i, tok) in tokens.iter().enumerate() {
            let rows = stream(&e, &db, &request(READ, Some(t), Some(later(t)), Some(tok)))
                .expect("partition");
            let has_data = rows.iter().any(|v| !parts(v)[0].is_empty());
            assert_eq!(
                has_data,
                i == data_partition,
                "compat {compat} partition {i}"
            );
            // A partition with nothing to report heartbeats once at its end.
            if !has_data {
                assert_eq!(rows.len(), 1);
                assert_eq!(parts(&rows[0])[1].len(), 1);
            }
        }
    }
}

fn error(e: &Engine, db: &Arc<Database>, req: &pb::ExecuteSqlRequest) -> String {
    match stream(e, db, req) {
        Ok(rows) => panic!("{}: no error, {} rows", req.sql, rows.len()),
        Err(err) => format!("{:?}: {}", err.code, err.message),
    }
}

#[test]
fn checks_before_a_read() {
    let db = database(&[
        "CREATE TABLE T (k INT64 NOT NULL) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR ALL",
    ]);
    let now = db.clock().now();
    for compat in [false, true] {
        let e = engine(compat);
        let tail = if compat { "." } else { "" };

        // Unary ExecuteSql.
        let txn = ReadOnlyTxn::new(db.latest());
        let err = e
            .execute_sql(
                &db,
                Txn::ReadOnly(&txn),
                &request(READ, Some(now), None, None),
            )
            .expect_err("unary");
        assert_eq!(
            err.message,
            format!(
                "Change stream queries are not supported for the ExecuteSql API. Change stream \
                 queries must be strong reads executed via single use transactions using the \
                 ExecuteStreamingSql API{tail}"
            )
        );

        // Anything but the read function's one column.
        assert_eq!(
            error(
                &e,
                &db,
                &request(
                    &READ.replace("ChangeRecord FROM", "1 FROM"),
                    None,
                    None,
                    None
                )
            ),
            "Unimplemented: Change stream TVF must not be combined with any other SQL statements. \
             Change stream records should be read using `SELECT ChangeRecord FROM READ_cs(<args>)`."
        );

        // An argument that is neither a literal nor a parameter.
        let computed = READ.replace("=> @s", "=> TIMESTAMP_ADD(@s, INTERVAL 1 SECOND)");
        assert_eq!(
            error(&e, &db, &request(&computed, Some(now), None, None)),
            "InvalidArgument: Invalid argument of change stream TVF READ_cs. Argument 0 is not a \
             literal or parameter. Implicit type conversions are not supported."
        );

        assert_eq!(
            error(&e, &db, &request(READ, None, None, None)),
            "InvalidArgument: start_timestamp must not be null."
        );

        let small = READ.replace("1000)", "99)");
        assert_eq!(
            error(&e, &db, &request(&small, Some(now), None, None)),
            format!(
                "{}: heartbeat_milliseconds must be within min 100 and max 300000. Received \
                 heartbeat_milliseconds: 99.",
                if compat {
                    "OutOfRange"
                } else {
                    "InvalidArgument"
                }
            )
        );

        let ahead = Timestamp::from_nanos(now.as_nanos() + 3_600_000_000_000);
        assert!(
            error(&e, &db, &request(READ, Some(ahead), None, None))
                .starts_with("OutOfRange: Specified start_timestamp is too far in the future.")
        );

        let before = Timestamp::from_nanos(now.as_nanos() - 1_000_000_000);
        assert!(
            error(&e, &db, &request(READ, Some(before), None, None))
                .starts_with("OutOfRange: Specified start_timestamp is too far in the past.")
        );

        assert_eq!(
            error(&e, &db, &request(READ, Some(now), None, Some("bogus"))),
            if compat {
                "InvalidArgument: Specified partition_token is invalid, as it does not belong to \
                 the Change Stream associated with the TVF. Received partition_token: bogus."
            } else {
                "InvalidArgument: Specified partition_token is invalid. Please provide a \
                 partition_token obtained from the ChildPartitionsRecord. Received \
                 partition_token: 'bogus'."
            }
        );

        let options = READ.replace("1000)", "1000, read_options => ['x'])");
        assert_eq!(
            error(&e, &db, &request(&options, Some(now), None, None)),
            format!(
                "{}: read_options must be null.",
                if compat {
                    "Unimplemented"
                } else {
                    "InvalidArgument"
                }
            )
        );

        // A read-write transaction.
        let rw = Arc::new(ReadWriteTxn::new(db.clone()));
        let mut rows = Rows::default();
        let err = e
            .execute_sql_into(
                &db,
                Txn::ReadWrite(&rw),
                &request(READ, Some(now), None, None),
                &mut rows,
            )
            .expect_err("read-write");
        assert_eq!(
            err.message,
            format!(
                "Change stream queries are not supported for multi use transactions. Change \
                 stream queries must be strong reads executed via single use transactions using \
                 the ExecuteStreamingSql API{tail}"
            )
        );
    }
}

/// A PostgreSQL database with `ddl` applied.
fn pg_database(ddl: &[&str]) -> Arc<Database> {
    spanbolt_storage::pg::set_pg_ddl(Some(Arc::new(spanbolt_sql::pg_ddl::PgDdl)));
    let mut schema = Schema {
        dialect: Dialect::PostgreSql,
        ..Schema::default()
    };
    for ddl in ddl {
        let st = spanbolt_sql::pg_ddl::statement(&schema, ddl, false).expect("ddl translates");
        schema.apply(&st).expect("ddl applies");
    }
    Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ))
}

const PG_READ: &str = "SELECT * FROM spanner.read_json_cs($1, $2, $3, 1000, NULL)";

/// A PostgreSQL read with `$1`, `$2` and `$3` bound.
fn pg_request(
    sql: &str,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    token: Option<&str>,
) -> pb::ExecuteSqlRequest {
    let mut req = request(sql, start, end, token);
    for (from, to) in [("s", "p1"), ("e", "p2"), ("t", "p3")] {
        let v = req.params.as_mut().map(|p| p.fields.remove(from));
        req.params
            .as_mut()
            .map(|p| p.fields.insert(to.into(), v.flatten().unwrap_or_else(null)));
        let t = req.param_types.remove(from).expect("type");
        req.param_types.insert(to.into(), t);
    }
    req
}

/// The jsonb records of a PostgreSQL read: each row is one object with one key.
fn pg_records(rows: &[prost_types::Value]) -> Vec<(String, serde_json::Value)> {
    rows.iter()
        .map(|v| {
            let j: serde_json::Value = serde_json::from_str(&text(v)).expect("jsonb");
            let obj = j.as_object().expect("object");
            assert_eq!(obj.len(), 1, "{j}");
            let (k, v) = obj.iter().next().expect("one key");
            (k.clone(), v.clone())
        })
        .collect()
}

#[test]
fn postgresql_records_are_jsonb() {
    let db = pg_database(&[
        "CREATE TABLE t (k bigint NOT NULL PRIMARY KEY, v varchar, n bigint)",
        "CREATE CHANGE STREAM cs FOR ALL",
    ]);
    for compat in [false, true] {
        let e = engine(compat);
        let k = 1 + compat as i64;
        let t = commit(
            &e,
            &db,
            &[&format!("INSERT INTO t (k, v) VALUES ({k}, 'a')")],
        );
        let initial = pg_records(
            &stream(&e, &db, &pg_request(PG_READ, Some(t), None, None)).expect("initial"),
        );
        assert_eq!(initial.len(), 2);
        // Production prints timestamps in the database's time zone, the emulator in UTC.
        let utc = |s: &serde_json::Value| s.as_str().is_some_and(|s| s.ends_with("+00:00"));
        let mut tokens = Vec::new();
        for (i, (kind, r)) in initial.iter().enumerate() {
            assert_eq!(kind, "child_partitions_record");
            assert_eq!(
                r["record_sequence"],
                format!("{:08}", i + usize::from(!compat))
            );
            assert_eq!(utc(&r["start_timestamp"]), compat, "{r}");
            assert_eq!(
                r["child_partitions"][0]["parent_partition_tokens"],
                json!([])
            );
            tokens.push(
                r["child_partitions"][0]["token"]
                    .as_str()
                    .expect("token")
                    .to_string(),
            );
        }
        let mut data = Vec::new();
        for tok in &tokens {
            let rows = stream(
                &e,
                &db,
                &pg_request(PG_READ, Some(t), Some(later(t)), Some(tok)),
            )
            .expect("partition");
            data.extend(
                pg_records(&rows)
                    .into_iter()
                    .filter(|(k, _)| k == "data_change_record")
                    .map(|(_, r)| r),
            );
        }
        assert_eq!(data.len(), 1, "{data:?}");
        let r = &data[0];
        assert_eq!(utc(&r["commit_timestamp"]), compat, "{r}");
        assert_eq!(r["record_sequence"], "00000000");
        assert_eq!(r["is_last_record_in_transaction_in_partition"], true);
        assert_eq!(r["table_name"], "t");
        assert_eq!(r["mod_type"], "INSERT");
        assert_eq!(r["value_capture_type"], "OLD_AND_NEW_VALUES");
        assert_eq!(r["number_of_records_in_transaction"], 1);
        assert_eq!(r["number_of_partitions_in_transaction"], 1);
        assert_eq!(r["transaction_tag"], "");
        assert_eq!(r["is_system_transaction"], false);
        assert_eq!(
            r["column_types"],
            json!([
                {"name": "k", "type": {"code": "INT64"}, "is_primary_key": true, "ordinal_position": 1},
                {"name": "v", "type": {"code": "STRING"}, "is_primary_key": false, "ordinal_position": 2},
                {"name": "n", "type": {"code": "INT64"}, "is_primary_key": false, "ordinal_position": 3},
            ])
        );
        assert_eq!(
            r["mods"],
            json!([{"keys": {"k": k.to_string()}, "new_values": {"n": null, "v": "a"}, "old_values": {}}])
        );
    }
}

#[test]
fn postgresql_checks() {
    let db = pg_database(&[
        "CREATE TABLE t (k bigint NOT NULL PRIMARY KEY)",
        "CREATE CHANGE STREAM cs FOR ALL",
    ]);
    let now = db.clock().now();
    for compat in [false, true] {
        let e = engine(compat);
        let count = PG_READ.replace("SELECT *", "SELECT count(*)");
        assert_eq!(
            error(&e, &db, &pg_request(&count, Some(now), None, None)),
            format!(
                "Unimplemented: Change stream {} must not be combined with any other SQL \
                 statements. Change stream records should be read using `select * from \
                 \"spanner\".\"read_json_cs\"(<args>)`.",
                if compat { "TVF" } else { "function" }
            )
        );
        let options = PG_READ.replace("NULL)", "ARRAY['x'])");
        assert_eq!(
            error(&e, &db, &pg_request(&options, Some(now), None, None)),
            format!(
                "{}: read_options must be null.",
                if compat {
                    "Unimplemented"
                } else {
                    "InvalidArgument"
                }
            )
        );
        // Production refuses a start beyond its longest retention period in the words of its
        // future check; the emulator in those of its too-old check.
        let old = PG_READ.replace("$1", "'2020-01-01T00:00:00Z'");
        let err = error(&e, &db, &pg_request(&old, None, None, None));
        assert!(
            err.starts_with("OutOfRange: Specified start_timestamp is too far in the past."),
            "{err}"
        );
        assert_eq!(
            err.contains("current maximum start timestamp"),
            !compat,
            "{err}"
        );
        let ahead = Timestamp::from_nanos(now.as_nanos() + 3_600_000_000_000);
        let err = error(&e, &db, &pg_request(PG_READ, Some(ahead), None, None));
        assert!(
            err.starts_with("OutOfRange: Specified start_timestamp is too far in the future."),
            "{err}"
        );
        assert_eq!(err.ends_with("+00:00."), compat, "{err}");
    }
}

/// Every data record of `read` (a GoogleSQL read of some stream) between `start` and `end`, as
/// `data` gives it, followed by its transaction tag and whether it is a system transaction.
fn tagged_records(
    e: &Engine,
    db: &Arc<Database>,
    read: &str,
    start: Timestamp,
    end: Timestamp,
) -> Vec<String> {
    let mut out = Vec::new();
    let initial = stream(e, db, &request(read, Some(start), None, None)).expect("initial");
    for v in &initial {
        let child = list(&parts(v)[2][0]);
        let tok = text(&list(&list(&child[2])[0])[0]);
        let rows =
            stream(e, db, &request(read, Some(start), Some(end), Some(&tok))).expect("partition");
        for v in rows.iter().filter(|v| !parts(v)[0].is_empty()) {
            let r = list(&parts(v)[0][0]);
            let system = matches!(r[12].kind, Some(Kind::BoolValue(true)));
            out.push(format!("{} {:?} {system}", data(v), text(&r[11])));
        }
    }
    out
}

/// The capture's schema and rows (#344): `Events` with a one-day row deletion policy, children
/// interleaved with ON DELETE CASCADE, and streams with every delete, without TTL deletes and
/// without deletes.
const TTL_SCHEMA: &[&str] = &[
    "CREATE TABLE Events (Id INT64 NOT NULL, Ts TIMESTAMP, Note STRING(MAX)) PRIMARY KEY (Id), \
     ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 1 DAY))",
    "CREATE TABLE EventChildren (Id INT64 NOT NULL, C INT64 NOT NULL, V STRING(MAX)) \
     PRIMARY KEY (Id, C), INTERLEAVE IN PARENT Events ON DELETE CASCADE",
    "CREATE INDEX EventsByNote ON Events(Note)",
    "CREATE CHANGE STREAM AllCs FOR ALL",
    "CREATE CHANGE STREAM NoTtl FOR ALL OPTIONS (exclude_ttl_deletes = true)",
    "CREATE CHANGE STREAM NoDelete FOR Events OPTIONS (exclude_delete = true)",
];

const TTL_ROWS: &[&str] = &[
    "INSERT INTO Events (Id, Ts, Note) VALUES \
     (1, TIMESTAMP '2020-01-01 00:00:00+00', 'a'), (2, TIMESTAMP '2020-01-02 00:00:00+00', 'b'), \
     (3, TIMESTAMP '2020-01-03 00:00:00+00', 'c'), (4, NULL, 'd'), \
     (5, TIMESTAMP '2999-01-01 00:00:00+00', 'e'), (6, TIMESTAMP '2020-01-06 00:00:00+00', 'f'), \
     (7, TIMESTAMP '2020-01-07 00:00:00+00', NULL)",
    "INSERT INTO EventChildren (Id, C, V) VALUES (1, 1, 'x'), (1, 2, 'y'), (3, 1, 'z'), (6, 1, 'w')",
];

/// TTL deletes (#344) as Cloud Spanner recorded them on 2026-12-06 (spanbolt-oracle-333): one
/// system transaction tagged `RowDeletionPolicy`; each expired row after the interleaved rows its
/// delete cascaded to, those in descending key order; a record per run of one table. Streams with
/// `exclude_ttl_deletes` or `exclude_delete` leave them out.
#[test]
fn ttl_deletes_are_a_system_transaction() {
    let db = database(TTL_SCHEMA);
    for compat in [false, true] {
        let e = engine(compat);
        let t0 = commit(&e, &db, TTL_ROWS);
        assert_eq!(db.delete_expired().expect("ttl"), 5);
        let end = later(db.latest().ts);
        let read = READ.replace("READ_cs", "READ_AllCs");
        let ttl: Vec<String> = tagged_records(&e, &db, &read, t0, end)
            .into_iter()
            .skip(2)
            .collect();
        assert_eq!(
            ttl,
            [
                r#"00000000 false EventChildren DELETE [Id,C,V] {"C":"2","Id":"1"} {} {"V":"y"} | {"C":"1","Id":"1"} {} {"V":"x"} "RowDeletionPolicy" true"#,
                r#"00000001 false Events DELETE [Id,Ts,Note] {"Id":"1"} {} {"Note":"a","Ts":"2020-01-01T00:00:00Z"} | {"Id":"2"} {} {"Note":"b","Ts":"2020-01-02T00:00:00Z"} "RowDeletionPolicy" true"#,
                r#"00000002 false EventChildren DELETE [Id,C,V] {"C":"1","Id":"3"} {} {"V":"z"} "RowDeletionPolicy" true"#,
                r#"00000003 false Events DELETE [Id,Ts,Note] {"Id":"3"} {} {"Note":"c","Ts":"2020-01-03T00:00:00Z"} "RowDeletionPolicy" true"#,
                r#"00000004 false EventChildren DELETE [Id,C,V] {"C":"1","Id":"6"} {} {"V":"w"} "RowDeletionPolicy" true"#,
                r#"00000005 true Events DELETE [Id,Ts,Note] {"Id":"6"} {} {"Note":"f","Ts":"2020-01-06T00:00:00Z"} | {"Id":"7"} {} {"Note":null,"Ts":"2020-01-07T00:00:00Z"} "RowDeletionPolicy" true"#,
            ],
            "compat {compat}"
        );
        for (stream, inserts) in [("READ_NoTtl", 2), ("READ_NoDelete", 1)] {
            let got = tagged_records(&e, &db, &READ.replace("READ_cs", stream), t0, end);
            assert_eq!(got.len(), inserts, "{stream}: {got:?}");
            assert!(
                got.iter().all(|r| r.contains("INSERT")),
                "{stream}: {got:?}"
            );
        }
        // The next round starts from empty tables.
        commit(&e, &db, &["DELETE FROM Events WHERE true"]);
    }
}

/// Every data change record of the PostgreSQL stream read `read` between `start` and `end`.
fn pg_data(
    e: &Engine,
    db: &Arc<Database>,
    read: &str,
    start: Timestamp,
    end: Timestamp,
) -> Vec<Json> {
    let initial =
        pg_records(&stream(e, db, &pg_request(read, Some(start), None, None)).expect("initial"));
    let mut data = Vec::new();
    for (_, r) in &initial {
        let tok = r["child_partitions"][0]["token"].as_str().expect("token");
        let rows =
            stream(e, db, &pg_request(read, Some(start), Some(end), Some(tok))).expect("partition");
        data.extend(
            pg_records(&rows)
                .into_iter()
                .filter(|(k, _)| k == "data_change_record")
                .map(|(_, r)| r),
        );
    }
    data
}

/// The PostgreSQL half of the capture (#344), recorded on 2026-12-07: the same transaction.
#[test]
fn postgresql_ttl_deletes_are_a_system_transaction() {
    let db = pg_database(&[
        "CREATE TABLE events (id bigint NOT NULL PRIMARY KEY, ts timestamptz, note varchar) \
         TTL INTERVAL '1 day' ON ts",
        "CREATE TABLE event_children (id bigint NOT NULL, c bigint NOT NULL, v varchar, \
         PRIMARY KEY (id, c)) INTERLEAVE IN PARENT events ON DELETE CASCADE",
        "CREATE CHANGE STREAM all_cs FOR ALL",
        "CREATE CHANGE STREAM no_ttl FOR ALL WITH (exclude_ttl_deletes = true)",
        "CREATE CHANGE STREAM no_delete FOR events WITH (exclude_delete = true)",
    ]);
    let e = engine(false);
    let t0 = commit(
        &e,
        &db,
        &[
            "INSERT INTO events (id, ts, note) VALUES (1, '2020-01-01T00:00:00Z', 'a'), \
             (2, '2020-01-02T00:00:00Z', 'b'), (3, '2020-01-03T00:00:00Z', 'c'), (4, NULL, 'd'), \
             (5, '2999-01-01T00:00:00Z', 'e'), (6, '2020-01-06T00:00:00Z', 'f'), \
             (7, '2020-01-07T00:00:00Z', NULL)",
            "INSERT INTO event_children (id, c, v) VALUES (1, 1, 'x'), (1, 2, 'y'), (3, 1, 'z'), \
             (6, 1, 'w')",
        ],
    );
    assert_eq!(db.delete_expired().expect("ttl"), 5);
    let end = later(db.latest().ts);
    let read = |cs: &str| PG_READ.replace("read_json_cs", &format!("read_json_{cs}"));
    let data = pg_data(&e, &db, &read("all_cs"), t0, end);
    assert_eq!(data.len(), 8, "{data:?}");
    let ttl: Vec<Json> = data[2..]
        .iter()
        .map(|r| {
            assert_eq!(r["transaction_tag"], "RowDeletionPolicy");
            assert_eq!(r["is_system_transaction"], true);
            assert_eq!(r["mod_type"], "DELETE");
            assert_eq!(r["number_of_records_in_transaction"], 6);
            json!([
                r["record_sequence"],
                r["is_last_record_in_transaction_in_partition"],
                r["table_name"],
                r["mods"]
            ])
        })
        .collect();
    let child = |id: &str, c: &str, v: &str| json!({"keys": {"c": c, "id": id}, "new_values": {}, "old_values": {"v": v}});
    let event = |id: &str, note: Json, ts: &str| json!({"keys": {"id": id}, "new_values": {}, "old_values": {"note": note, "ts": ts}});
    assert_eq!(
        ttl,
        [
            json!([
                "00000000",
                false,
                "event_children",
                [child("1", "2", "y"), child("1", "1", "x")]
            ]),
            json!([
                "00000001",
                false,
                "events",
                [
                    event("1", json!("a"), "2020-01-01T00:00:00Z"),
                    event("2", json!("b"), "2020-01-02T00:00:00Z")
                ]
            ]),
            json!(["00000002", false, "event_children", [child("3", "1", "z")]]),
            json!([
                "00000003",
                false,
                "events",
                [event("3", json!("c"), "2020-01-03T00:00:00Z")]
            ]),
            json!(["00000004", false, "event_children", [child("6", "1", "w")]]),
            json!([
                "00000005",
                true,
                "events",
                [
                    event("6", json!("f"), "2020-01-06T00:00:00Z"),
                    event("7", Json::Null, "2020-01-07T00:00:00Z")
                ]
            ]),
        ]
    );
    for (cs, inserts) in [("no_ttl", 2), ("no_delete", 1)] {
        let got = pg_data(&e, &db, &read(cs), t0, end);
        assert_eq!(got.len(), inserts, "{cs}: {got:?}");
        assert!(
            got.iter().all(|r| r["mod_type"] == "INSERT"),
            "{cs}: {got:?}"
        );
    }
}

/// The child partitions of a child partitions record: each token with its parents' tokens.
fn children(v: &prost_types::Value) -> (String, Vec<(String, Vec<String>)>) {
    let [_, _, c] = parts(v);
    let r = list(&c[0]);
    let kids = list(&r[2])
        .iter()
        .map(|k| {
            let k = list(k);
            (text(&k[0]), list(&k[1]).iter().map(text).collect())
        })
        .collect();
    (text(&r[1]), kids)
}

#[test]
fn churned_partitions_split_merge_and_move() {
    let e = engine(true);
    let every = std::time::Duration::from_millis(300);
    let db = Arc::new(
        Arc::into_inner(database(&[
            "CREATE TABLE A (k INT64 NOT NULL) PRIMARY KEY (k)",
            "CREATE CHANGE STREAM cs FOR ALL",
        ]))
        .expect("one owner")
        .with_change_stream_churn(Some(every)),
    );
    let start = db.changes().read().since();
    // A commit in each of the first four epochs.
    for k in 1..=4 {
        commit(&e, &db, &[&format!("INSERT INTO A (k) VALUES ({k})")]);
        std::thread::sleep(every);
    }
    let end = db.latest().ts;

    let initial = partitions(&e, &db, start);
    assert_eq!(initial.len(), 2);
    // Follow every partition to `end`, as a client does: each one's data, then its children.
    let mut keys = Vec::new();
    let mut ends = Vec::new();
    let mut wave: Vec<(String, Timestamp)> = initial.into_iter().map(|t| (t, start)).collect();
    let mut seen = std::collections::HashSet::new();
    while let Some((tok, from)) = wave.pop() {
        if !seen.insert(tok.clone()) {
            continue;
        }
        let rows = stream(&e, &db, &request(READ, Some(from), Some(end), Some(&tok)))
            .expect("partition read");
        for v in &rows {
            let [d, _, c] = parts(v);
            if !d.is_empty() {
                keys.push(data(v));
            }
            if !c.is_empty() {
                let r = list(&c[0]);
                let at = Timestamp::parse(&text(&r[0])).expect("timestamp");
                let (seq, kids) = children(v);
                assert_eq!(seq, "00000000");
                ends.push((
                    kids.len(),
                    kids.iter().map(|(_, p)| p.len()).collect::<Vec<_>>(),
                ));
                for (k, parents) in kids {
                    assert!(parents.contains(&tok), "{parents:?} has {tok}");
                    wave.push((k, at));
                }
            }
        }
    }
    // Every commit once, whichever partitions it went through.
    keys.sort();
    assert_eq!(keys.len(), 4, "{keys:?}");
    // The moving lineage hands over to one child; the other splits (2 children, 1 parent each)
    // and merges (both parents name the same child, which has 2 parents).
    assert!(ends.contains(&(1, vec![1])), "{ends:?}");
    assert!(ends.contains(&(2, vec![1, 1])), "{ends:?}");
    assert!(ends.contains(&(1, vec![2])), "{ends:?}");

    // The initial query in an odd epoch returns the three partitions live then.
    let odd = Timestamp::from_nanos(start.as_nanos() + every.as_nanos() as i128 * 3 / 2);
    assert_eq!(partitions(&e, &db, odd).len(), 3);
    // A start outside a partition's lifetime is refused.
    let tok = partitions(&e, &db, start).remove(0);
    let err = error(&e, &db, &request(READ, Some(odd), Some(end), Some(&tok)));
    assert!(
        err.contains("Specified start_timestamp is invalid for the partition"),
        "{err}"
    );
}

/// Saves `db` to a snapshot image in memory and loads it back on a fresh clock, as a restart
/// does.
fn reload(db: &Arc<Database>) -> Arc<Database> {
    use spanbolt_storage::snapshot::{self, DatabaseImage, InstanceImage};
    use spanbolt_txn::Version;
    let (v, changes) = db.image();
    let image = InstanceImage {
        name: "projects/p/instances/i".into(),
        databases: vec![DatabaseImage {
            name: "projects/p/instances/i/databases/d".into(),
            commit_ts: v.ts,
            state: v.state.clone(),
            sequences: Vec::new(),
            changes: Some(changes),
        }],
        ..Default::default()
    };
    let mut buf = Vec::new();
    snapshot::write_to(&mut buf, &[image]).expect("save");
    let mut loaded = snapshot::read_from(&buf[..]).expect("load");
    let d = loaded.remove(0).databases.remove(0);
    let version = Arc::new(Version {
        ts: d.commit_ts,
        state: d.state,
    });
    let db = Database::at_version(Arc::new(Clock::default()), version);
    Arc::new(match d.changes {
        Some(c) => db.with_change_log(c),
        None => db,
    })
}

#[test]
fn records_and_tokens_survive_a_snapshot() {
    let e = engine(false);
    let db = database(&[
        "CREATE TABLE A (k INT64 NOT NULL, v STRING(MAX)) PRIMARY KEY (k)",
        "CREATE TABLE B (k STRING(MAX) NOT NULL, n INT64) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR ALL",
    ]);
    let start = db.latest().ts;
    commit(
        &e,
        &db,
        &[
            "INSERT INTO A (k, v) VALUES (1, 'one'), (2, 'two')",
            "INSERT INTO B (k, n) VALUES ('x', 7)",
        ],
    );
    // A schema change between commits: the log keeps the schema each commit applied to.
    db.update_schema(|s| {
        let mut schema = (*s.schema).clone();
        schema.apply(&parse_statement("ALTER TABLE A ADD COLUMN w INT64").expect("parse"))?;
        Ok(schema)
    })
    .expect("alter");
    commit(
        &e,
        &db,
        &[
            "UPDATE A SET v = 'uno', w = 10 WHERE k = 1",
            "DELETE FROM B WHERE k = 'x'",
        ],
    );
    let end = later(db.latest().ts);
    let before = records(&e, &db, start, end);
    assert_eq!(before.len(), 4, "{before:?}");
    let tokens = partitions(&e, &db, start);

    let loaded = reload(&db);
    assert_eq!(records(&e, &loaded, start, end), before);
    // A partition token from before the load still reads.
    let mut again = Vec::new();
    for tok in &tokens {
        let rows = stream(
            &e,
            &loaded,
            &request(READ, Some(start), Some(end), Some(tok)),
        )
        .expect("old token reads");
        again.extend(rows.iter().filter(|v| !parts(v)[0].is_empty()).map(data));
    }
    assert_eq!(again, before);
    // Commits after the load follow on.
    commit(&e, &loaded, &["INSERT INTO A (k, v) VALUES (3, 'three')"]);
    let after = records(&e, &loaded, start, later(loaded.latest().ts));
    assert_eq!(after.len(), 5, "{after:?}");
    assert_eq!(after[..4], before[..]);
}

/// A partition token read a day later, once its records are past the stream's retention (#334).
///
/// Recorded on Cloud Spanner: a stream with `retention_period='1d'`, its two initial partition
/// tokens taken with start 2026-12-05T03:31:02.366385Z and read with that start at
/// 2026-12-06T03:47:16Z. Both answered:
///
/// ```text
/// OutOfRange('Specified start_timestamp is too far in the past. Please specify a start_timestamp
/// within the earliest read timestamp: 2026-12-04T19:47:16.899826-08:00, and the current maximum
/// start timestamp: 2026-12-05T19:57:16.989923155-08:00. Received start_timestamp:
/// 2026-12-04T19:31:02.366385-08:00.')
/// ```
///
/// Earliest is now - 24h and the maximum now + 10m. Cloud Spanner prints the maximum start in
/// nanoseconds (`.989923155`); spanbolt's clock has microseconds, so it prints 6 digits there. The emulator 1.5.59 answers from `ValidateTimeStamps` with
/// `InvalidChangeStreamTvfArgumentStartTimestampTooOld(min_time, start)`, `min_time` being
/// `max(now - retention, creation)`, printed by `absl::FormatTime` in UTC.
#[test]
fn a_token_past_retention_is_too_far_in_the_past() {
    let mut schema = Schema {
        dialect: Dialect::GoogleSql,
        ..Schema::default()
    };
    for ddl in [
        "CREATE TABLE A (k INT64 NOT NULL, v STRING(MAX)) PRIMARY KEY (k)",
        "CREATE CHANGE STREAM cs FOR A",
    ] {
        schema
            .apply(&parse_statement(ddl).expect("parse"))
            .expect("ddl applies");
    }
    let clock = Arc::new(Clock::default());
    // The stream exists before the start, as in the recording.
    clock.set(Some(Timestamp::from_micros(1_796_441_460_000_000))); // 2026-12-05T03:31:00Z
    let db = Arc::new(Database::new(
        clock.clone(),
        DbState::new(schema).expect("state"),
    ));
    let start = Timestamp::from_micros(1_796_441_462_366_385); // 2026-12-05T03:31:02.366385Z
    clock.set(Some(start));
    let tokens = partitions(&engine(false), &db, start);
    assert_eq!(tokens.len(), 2);
    clock.set(Some(Timestamp::from_micros(1_796_528_836_899_826))); // 2026-12-06T03:47:16.899826Z
    for (compat, want) in [
        (
            false,
            "OutOfRange: Specified start_timestamp is too far in the past. Please specify a \
             start_timestamp within the earliest read timestamp: \
             2026-12-04T19:47:16.899826-08:00, and the current maximum start timestamp: \
             2026-12-05T19:57:16.899826-08:00. Received start_timestamp: \
             2026-12-04T19:31:02.366385-08:00.",
        ),
        (
            true,
            "OutOfRange: Specified start_timestamp is too far in the past. Please specify a \
             start_timestamp within the earliest read timestamp: \
             2026-12-05T03:47:16.899826+00:00. Received start_timestamp: \
             2026-12-05T03:31:02.366385+00:00.",
        ),
    ] {
        let e = engine(compat);
        for tok in &tokens {
            let err = error(&e, &db, &request(READ, Some(start), None, Some(tok)));
            assert_eq!(err, want, "compat={compat}");
        }
    }
}
