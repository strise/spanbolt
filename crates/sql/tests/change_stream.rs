//! Reading change streams with `READ_<stream>` (#278): partitions, records and the checks before
//! a read, in both modes.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use prost_types::value::Kind;
use spanbolt_ddl::{Dialect, Schema, parse_statement};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Options, RowSink, Txn};
use spanbolt_storage::{DbState, Timestamp};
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
