//! A queue in a PostgreSQL database, in process: its `information_schema` rows, its absence from
//! `pg_catalog`, and DML on it. End to end in `conformance/cases/pg/ddl_queues.case`.

use std::sync::Arc;

use prost_types::value::Kind;
use spanbolt_ddl::{DELIVER_TIME_COLUMN, Dialect, PG_DELIVER_TIME_COLUMN, Schema};
use spanbolt_proto::spanner as pb;
use spanbolt_sql::{Engine, Options, Txn};
use spanbolt_storage::pg::PgDdl;
use spanbolt_storage::{Code, DbState, Error};
use spanbolt_txn::{Clock, Database, ReadOnlyTxn, ReadWriteTxn};

/// `CREATE TABLE a (k bigint PRIMARY KEY, v text); CREATE QUEUE q (id bigint PRIMARY KEY,
/// payload bytea NOT NULL); CREATE TABLE b (k bigint PRIMARY KEY)`. The queue is applied as its
/// GoogleSQL statement with its DeliverTime renamed `deliver_time`, as a PostgreSQL CREATE QUEUE
/// leaves it.
fn database() -> Arc<Database> {
    spanbolt_storage::pg::set_pg_ddl(Some(Arc::new(spanbolt_sql::pg_ddl::PgDdl)));
    spanbolt_storage::expr::set_expr_evaluator(Some(Arc::new(
        spanbolt_sql::SchemaExprs::new().expect("exprs"),
    )));
    let mut schema = Schema {
        dialect: Dialect::PostgreSql,
        ..Schema::default()
    };
    let pg = |schema: &mut Schema, ddl: &str| {
        let st = spanbolt_sql::pg_ddl::statement(schema, ddl, false).expect("ddl translates");
        schema.apply(&st).expect("ddl applies");
        PgDdl::after_apply(&spanbolt_sql::pg_ddl::PgDdl, schema, &st);
        PgDdl::after_batch(&spanbolt_sql::pg_ddl::PgDdl, schema);
    };
    pg(
        &mut schema,
        "CREATE TABLE a (k bigint NOT NULL, v varchar, PRIMARY KEY (k))",
    );
    let st = spanbolt_ddl::parse_statement(
        "CREATE QUEUE q (id INT64 NOT NULL, payload BYTES(MAX) NOT NULL) PRIMARY KEY (id)",
    )
    .expect("queue parses");
    schema.apply(&st).expect("queue applies");
    let q = schema.tables.get_mut("q").expect("queue");
    let last = q.columns.last_mut().expect("deliver time");
    assert_eq!(last.name, DELIVER_TIME_COLUMN);
    last.name = PG_DELIVER_TIME_COLUMN.to_string();
    PgDdl::after_apply(&spanbolt_sql::pg_ddl::PgDdl, &mut schema, &st);
    PgDdl::after_batch(&spanbolt_sql::pg_ddl::PgDdl, &mut schema);
    pg(
        &mut schema,
        "CREATE TABLE b (k bigint NOT NULL, PRIMARY KEY (k))",
    );
    Arc::new(Database::new(
        Arc::new(Clock::default()),
        DbState::new(schema).expect("state"),
    ))
}

fn engine(emulator_compat: bool) -> Engine {
    Engine::new(Options { emulator_compat })
}

fn request(sql: &str) -> pb::ExecuteSqlRequest {
    pb::ExecuteSqlRequest {
        session: "projects/p/instances/i/databases/db7/sessions/s1".into(),
        sql: sql.into(),
        ..Default::default()
    }
}

fn texts(rs: &pb::ResultSet) -> Vec<String> {
    rs.rows
        .iter()
        .map(|r| {
            r.values
                .iter()
                .map(|v| match &v.kind {
                    Some(Kind::StringValue(s)) => s.clone(),
                    Some(Kind::BoolValue(b)) => b.to_string(),
                    _ => "NULL".into(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn query(e: &Engine, db: &Arc<Database>, sql: &str) -> Vec<String> {
    let txn = ReadOnlyTxn::new(db.latest());
    texts(
        &e.execute_sql(db, Txn::ReadOnly(&txn), &request(sql))
            .expect(sql),
    )
}

fn dml(e: &Engine, db: &Arc<Database>, sql: &str) -> Result<Vec<String>, Error> {
    let txn = Arc::new(ReadWriteTxn::new(db.clone()));
    let rs = e.execute_sql(db, Txn::ReadWrite(&txn), &request(sql))?;
    txn.commit(&txn.catalog(), &[]).expect("commit");
    Ok(texts(&rs))
}

#[test]
fn information_schema_shows_a_queue() {
    let db = database();
    for compat in [false, true] {
        let e = engine(compat);
        let rows = query(
            &e,
            &db,
            "SELECT table_name, table_type, spanner_state FROM information_schema.tables \
             WHERE table_schema = 'public' ORDER BY 1",
        );
        assert_eq!(
            rows,
            [
                "a|BASE TABLE|COMMITTED",
                "b|BASE TABLE|COMMITTED",
                "q|QUEUE|NULL"
            ],
            "compat {compat}"
        );
        let rows = query(
            &e,
            &db,
            "SELECT index_name, index_type FROM information_schema.indexes \
             WHERE table_name = 'q'",
        );
        assert_eq!(rows, ["PRIMARY_KEY|PRIMARY_KEY"], "compat {compat}");
        let rows = query(
            &e,
            &db,
            "SELECT table_name, constraint_name FROM information_schema.table_constraints \
             WHERE table_schema = 'public' AND table_name = 'q'",
        );
        assert!(rows.is_empty(), "compat {compat}: {rows:?}");
    }
    // deliver_time comes first; the declared columns from 2 in the emulator, from 9 in Cloud
    // Spanner. Its default isn't shown.
    let sql = "SELECT column_name, ordinal_position, column_default, is_nullable, spanner_type \
               FROM information_schema.columns WHERE table_name = 'q' ORDER BY 2";
    assert_eq!(
        query(&engine(true), &db, sql),
        [
            "deliver_time|1|NULL|NO|timestamp with time zone",
            "id|2|NULL|NO|bigint",
            "payload|3|NULL|NO|bytea"
        ]
    );
    assert_eq!(
        query(&engine(false), &db, sql),
        [
            "deliver_time|1|NULL|NO|timestamp with time zone",
            "id|9|NULL|NO|bigint",
            "payload|10|NULL|NO|bytea"
        ]
    );
}

#[test]
fn pg_catalog_leaves_a_queue_out() {
    let db = database();
    for compat in [false, true] {
        let e = engine(compat);
        let rows = query(
            &e,
            &db,
            "SELECT c.oid, c.relname FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON c.relnamespace = n.oid \
             WHERE n.nspname = 'public' ORDER BY 1",
        );
        // The queue takes no oids: `b` numbers on from `a`.
        let expected = if compat {
            ["100000|a", "100002|PK_a", "100003|b", "100005|PK_b"]
        } else {
            ["100000|a", "100001|PK_a", "100003|b", "100004|PK_b"]
        };
        assert_eq!(rows, expected, "compat {compat}");
        for sql in [
            "SELECT tablename FROM pg_catalog.pg_tables WHERE tablename = 'q'",
            "SELECT indexname FROM pg_catalog.pg_indexes WHERE tablename = 'q'",
        ] {
            assert!(query(&e, &db, sql).is_empty(), "compat {compat}: {sql}");
        }
    }
}

#[test]
fn placements_list_the_default_one() {
    let db = database();
    for compat in [false, true] {
        let e = engine(compat);
        assert_eq!(
            query(&e, &db, "SELECT * FROM information_schema.placements"),
            ["default|YES"]
        );
        assert_eq!(
            query(
                &e,
                &db,
                "SELECT * FROM information_schema.placement_options"
            ),
            ["default|instance_partition|character varying|default"]
        );
    }
}

#[test]
fn dml_on_a_queue() {
    for compat in [false, true] {
        let (e, db) = (engine(compat), database());
        let rows = dml(
            &e,
            &db,
            "INSERT INTO q (id, payload) VALUES (1, 'a'::bytea), (2, 'b'::bytea) RETURNING id",
        )
        .expect("insert");
        assert_eq!(rows, ["1", "2"]);
        let err = dml(&e, &db, "UPDATE q SET payload = 'c'::bytea WHERE id = 1")
            .expect_err("update refused");
        assert_eq!(err.code, Code::InvalidArgument);
        let want = if compat {
            "UPDATE is not supported on Queue q"
        } else {
            "DML not supported for queues."
        };
        assert_eq!(err.message, want);
        let err = dml(
            &e,
            &db,
            "INSERT INTO q (id, payload) VALUES (2, 'x'::bytea) ON CONFLICT DO NOTHING",
        )
        .expect_err("on conflict refused");
        assert_eq!(
            (err.code, err.message.as_str()),
            (
                Code::InvalidArgument,
                "On conflict action NOTHING is not supported on queues."
            )
        );
        dml(&e, &db, "DELETE FROM q WHERE id = 1").expect("delete");
        let rows = query(&e, &db, "SELECT id, deliver_time IS NOT NULL FROM q");
        assert_eq!(rows, ["2|true"]);
    }
}
