//! PostgreSQL-dialect databases over gRPC: CreateDatabase, DDL, GetDatabaseDdl, clones,
//! snapshots, queries and DML.
#![cfg(feature = "googlesql")]

use std::sync::Arc;

use spanbolt_proto::control as ctl;
use spanbolt_proto::control::control_client::ControlClient;
use spanbolt_proto::database_admin as da;
use spanbolt_proto::database_admin::database_admin_client::DatabaseAdminClient;
use spanbolt_proto::instance_admin as ia;
use spanbolt_proto::instance_admin::instance_admin_client::InstanceAdminClient;
use spanbolt_proto::longrunning::operation;
use spanbolt_proto::spanner as pb;
use spanbolt_proto::spanner::spanner_client::SpannerClient;
use spanbolt_server::{Emulator, Running};
use tonic::Code;
use tonic::transport::Channel;

const INST: &str = "projects/p/instances/inst";

struct Env {
    _server: Running,
    channel: Channel,
}

impl Env {
    fn admin(&self) -> DatabaseAdminClient<Channel> {
        DatabaseAdminClient::new(self.channel.clone())
    }

    /// CreateDatabase with `extra_statements` (Cloud Spanner rejects them for PostgreSQL).
    async fn create_with(
        &self,
        create_statement: &str,
        extra: &[&str],
    ) -> Result<da::Database, tonic::Status> {
        let op = self
            .admin()
            .create_database(da::CreateDatabaseRequest {
                parent: INST.into(),
                create_statement: create_statement.into(),
                extra_statements: extra.iter().map(|s| s.to_string()).collect(),
                database_dialect: da::DatabaseDialect::Postgresql as i32,
                ..Default::default()
            })
            .await?
            .into_inner();
        match op.result {
            Some(operation::Result::Response(r)) => {
                use prost::Message;
                Ok(da::Database::decode(r.value.as_slice()).unwrap_or_else(|e| panic!("{e}")))
            }
            other => panic!("{other:?}"),
        }
    }

    /// Creates the database `id`, then applies `schema` as Cloud Spanner requires.
    async fn create(&self, id: &str, schema: &[&str]) -> Result<da::Database, tonic::Status> {
        self.create_with(&format!("CREATE DATABASE \"{id}\""), &[])
            .await?;
        if !schema.is_empty() {
            self.ddl(id, schema).await?;
        }
        self.get(id).await
    }

    async fn get(&self, id: &str) -> Result<da::Database, tonic::Status> {
        self.admin()
            .get_database(da::GetDatabaseRequest {
                name: format!("{INST}/databases/{id}"),
            })
            .await
            .map(|r| r.into_inner())
    }

    /// Applies `statements`; the operation's error, if any, as a status.
    async fn ddl(&self, id: &str, statements: &[&str]) -> Result<(), tonic::Status> {
        let op = self
            .admin()
            .update_database_ddl(da::UpdateDatabaseDdlRequest {
                database: format!("{INST}/databases/{id}"),
                statements: statements.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            })
            .await?
            .into_inner();
        match op.result {
            Some(operation::Result::Error(e)) => {
                Err(tonic::Status::new(Code::from(e.code), e.message))
            }
            _ => Ok(()),
        }
    }

    async fn get_ddl(&self, id: &str) -> Vec<String> {
        self.admin()
            .get_database_ddl(da::GetDatabaseDdlRequest {
                database: format!("{INST}/databases/{id}"),
            })
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .into_inner()
            .statements
    }
}

async fn env(emulator_compat: bool) -> Env {
    let mut emu = Emulator::default();
    emu.emulator_compat = emulator_compat;
    let server = spanbolt_server::spawn("127.0.0.1:0", Arc::new(emu))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let channel = Channel::from_shared(format!("http://{}", server.addr))
        .unwrap_or_else(|e| panic!("{e}"))
        .connect()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    InstanceAdminClient::new(channel.clone())
        .create_instance(ia::CreateInstanceRequest {
            parent: "projects/p".into(),
            instance_id: "inst".into(),
            instance: Some(ia::Instance {
                config: "projects/p/instanceConfigs/emulator-config".into(),
                node_count: 1,
                ..Default::default()
            }),
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    Env {
        _server: server,
        channel,
    }
}

const SINGERS: &str = "CREATE TABLE singers (id bigint PRIMARY KEY, name varchar(100) NOT NULL, \
     score bigint DEFAULT 1 + 1, CHECK (score > 0))";

#[tokio::test]
async fn create_ddl_and_get_ddl() {
    let env = env(true).await;
    let db = env
        .create("pgdb", &[SINGERS])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(db.database_dialect, da::DatabaseDialect::Postgresql as i32);
    env.ddl(
        "pgdb",
        &["CREATE INDEX singers_by_name ON singers (name DESC)"],
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    let ddl = env.get_ddl("pgdb").await;
    assert_eq!(
        ddl,
        [
            "CREATE TABLE singers (\n  id bigint NOT NULL,\n  name character varying(100) NOT NULL,\n  score bigint DEFAULT ('1'::bigint + '1'::bigint),\n  PRIMARY KEY(id),\n  CHECK((score > '0'::bigint))\n)",
            "CREATE INDEX singers_by_name ON singers (name DESC)",
        ],
        "{ddl:#?}"
    );
    // A GoogleSQL database next to it keeps its dialect.
    let gsql = env
        .admin()
        .create_database(da::CreateDatabaseRequest {
            parent: INST.into(),
            create_statement: "CREATE DATABASE `gdb`".into(),
            ..Default::default()
        })
        .await
        .map(|_| ());
    assert!(gsql.is_ok(), "{gsql:?}");
    let gdb = env.get("gdb").await.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        gdb.database_dialect,
        da::DatabaseDialect::GoogleStandardSql as i32
    );
}

#[tokio::test]
async fn create_statement_and_extra_statements_follow_the_mode() {
    let prod = env(false).await;
    let e = prod
        .create_with("CREATE DATABASE \"pgdb\"", &[SINGERS])
        .await
        .err();
    assert_eq!(
        e.as_ref().map(|e| (e.code(), e.message())),
        Some((
            Code::InvalidArgument,
            "DDL statements other than <CREATE DATABASE> are not allowed in database creation request for PostgreSQL-enabled databases."
        ))
    );
    for bad in [
        "CREATE DATABASE \"Bad Id\"",
        "CREATE TABLE t (id bigint PRIMARY KEY)",
    ] {
        let e = prod.create_with(bad, &[]).await.err();
        assert!(
            e.as_ref().is_some_and(|e| e.code() == Code::InvalidArgument
                && e.message().starts_with("Invalid create statement.")),
            "{bad}: {e:?}"
        );
    }
    // The emulator applies extra statements.
    let emu = env(true).await;
    let db = emu
        .create_with("CREATE DATABASE \"pgdb\"", &[SINGERS])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(db.database_dialect, da::DatabaseDialect::Postgresql as i32);
    assert_eq!(emu.get_ddl("pgdb").await.len(), 1);
}

#[tokio::test]
async fn invalid_statements_fail_with_the_translator_error() {
    let env = env(false).await;
    env.create("pgdb", &[SINGERS])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    // GoogleSQL DDL doesn't translate: the request fails.
    let e = env
        .ddl("pgdb", &["CREATE TABLE t (id INT64) PRIMARY KEY (id)"])
        .await
        .err()
        .map(|e| e.code());
    assert_eq!(e, Some(Code::InvalidArgument));
    // A type Spanner lacks: the translator's FAILED_PRECONDITION is INVALID_ARGUMENT in production.
    let e = env
        .ddl("pgdb", &["CREATE TABLE n (id bigint PRIMARY KEY, v oid)"])
        .await
        .err()
        .map(|e| (e.code(), e.message().to_string()));
    assert_eq!(
        e,
        Some((Code::InvalidArgument, "Type <oid> is not supported.".into()))
    );
}

#[tokio::test]
async fn clone_and_snapshot_keep_the_dialect_and_schema() {
    let env = env(true).await;
    env.create(
        "pgdb",
        &[
            SINGERS,
            "CREATE INDEX singers_by_name ON singers (name)",
            "CREATE VIEW names SQL SECURITY INVOKER AS SELECT name FROM singers",
            "CREATE SEQUENCE seq BIT_REVERSED_POSITIVE",
        ],
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    let before = env.get_ddl("pgdb").await;
    let mut ctl = ControlClient::new(env.channel.clone());
    ctl.clone_database(ctl::CloneDatabaseRequest {
        source: format!("{INST}/databases/pgdb"),
        target: format!("{INST}/databases/copy"),
    })
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    let file = std::env::temp_dir().join(format!("spanbolt-pg-{}.snap", std::process::id()));
    let path = file.to_string_lossy().to_string();
    ctl.save_snapshot(ctl::SaveSnapshotRequest { path: path.clone() })
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let loaded = ctl
        .load_snapshot(ctl::LoadSnapshotRequest { path })
        .await
        .map(|r| r.into_inner().databases);
    let _ = std::fs::remove_file(&file);
    assert_eq!(loaded.ok(), Some(2));
    for id in ["pgdb", "copy"] {
        let db = env.get(id).await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(db.database_dialect, da::DatabaseDialect::Postgresql as i32);
        assert_eq!(env.get_ddl(id).await, before, "{id}");
    }
    // The loaded schema still takes DDL that reads its expressions' columns.
    env.ddl(
        "copy",
        &["ALTER TABLE singers ADD COLUMN bonus bigint DEFAULT 2"],
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
}

impl Env {
    async fn session(&self, db: &str) -> String {
        SpannerClient::new(self.channel.clone())
            .create_session(pb::CreateSessionRequest {
                database: format!("{INST}/databases/{db}"),
                session: None,
            })
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .into_inner()
            .name
    }
}

fn begin_rw() -> Option<pb::TransactionSelector> {
    Some(pb::TransactionSelector {
        selector: Some(pb::transaction_selector::Selector::Begin(
            pb::TransactionOptions {
                mode: Some(pb::transaction_options::Mode::ReadWrite(Default::default())),
                ..Default::default()
            },
        )),
    })
}

fn text(v: &prost_types::Value) -> String {
    use prost_types::value::Kind;
    match &v.kind {
        Some(Kind::StringValue(s)) => s.clone(),
        Some(Kind::NumberValue(n)) => n.to_string(),
        Some(Kind::BoolValue(b)) => b.to_string(),
        Some(Kind::ListValue(l)) => {
            format!(
                "{{{}}}",
                l.values.iter().map(text).collect::<Vec<_>>().join(",")
            )
        }
        _ => "NULL".into(),
    }
}

fn rows(rows: &[prost_types::ListValue]) -> Vec<String> {
    rows.iter()
        .map(|r| r.values.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect()
}

#[tokio::test]
async fn queries_dml_streaming_and_partitions() {
    let env = env(false).await;
    // Production takes no schema with CreateDatabase on a PostgreSQL database.
    env.create("pgdb", &[])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    env.ddl("pgdb", &[SINGERS])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let session = env.session("pgdb").await;
    let mut sp = SpannerClient::new(env.channel.clone());
    let rs = sp
        .execute_sql(pb::ExecuteSqlRequest {
            session: session.clone(),
            transaction: begin_rw(),
            sql: "INSERT INTO singers (id, name) VALUES ($1, 'Ann'), (2, 'Bob') \
                  RETURNING id, score"
                .into(),
            params: Some(prost_types::Struct {
                fields: [(
                    "p1".to_string(),
                    prost_types::Value {
                        kind: Some(prost_types::value::Kind::StringValue("1".into())),
                    },
                )]
                .into(),
            }),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner();
    assert_eq!(rows(&rs.rows), ["1|2", "2|2"]);
    let txn = rs.metadata.and_then(|m| m.transaction).map(|t| t.id);
    sp.commit(pb::CommitRequest {
        session: session.clone(),
        transaction: txn.map(pb::commit_request::Transaction::TransactionId),
        ..Default::default()
    })
    .await
    .unwrap_or_else(|e| panic!("{e}"));

    let sql = "SELECT id, name FROM singers ORDER BY name DESC NULLS LAST";
    let mut stream = sp
        .execute_streaming_sql(pb::ExecuteSqlRequest {
            session: session.clone(),
            sql: sql.into(),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner();
    let mut values = Vec::new();
    while let Some(part) = stream.message().await.unwrap_or_else(|e| panic!("{e}")) {
        assert!(!part.chunked_value);
        values.extend(part.values.iter().map(text));
    }
    assert_eq!(values, ["2", "Bob", "1", "Ann"]);

    let ro = sp
        .begin_transaction(pb::BeginTransactionRequest {
            session: session.clone(),
            options: Some(pb::TransactionOptions {
                mode: Some(pb::transaction_options::Mode::ReadOnly(Default::default())),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner()
        .id;
    let selector = Some(pb::TransactionSelector {
        selector: Some(pb::transaction_selector::Selector::Id(ro)),
    });
    let parts = sp
        .partition_query(pb::PartitionQueryRequest {
            session: session.clone(),
            transaction: selector.clone(),
            sql: "SELECT name FROM singers WHERE id = 2".into(),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner()
        .partitions;
    assert_eq!(parts.len(), 1);
    let rs = sp
        .execute_sql(pb::ExecuteSqlRequest {
            session,
            transaction: selector,
            sql: "SELECT name FROM singers WHERE id = 2".into(),
            partition_token: parts[0].partition_token.clone(),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner();
    assert_eq!(rows(&rs.rows), ["Bob"]);
}

/// Queries on two databases that share a table name but not its columns translate in parallel,
/// each against its own schema (#240: database state goes only in the per-call catalog). Each
/// statement text is new, so every query is translated rather than served from the plan cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn parallel_queries_on_two_databases_see_their_own_schema() {
    let env = Arc::new(env(false).await);
    for (db, table) in [
        (
            "qa",
            "CREATE TABLE t (id bigint PRIMARY KEY, v bigint, only_a bigint)",
        ),
        (
            "qb",
            "CREATE TABLE t (id bigint PRIMARY KEY, v text, only_b bool)",
        ),
    ] {
        env.create(db, &[]).await.unwrap_or_else(|e| panic!("{e}"));
        env.ddl(db, &[table])
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }
    for (db, row) in [("qa", "(1, 7, 8)"), ("qb", "(1, 'seven', true)")] {
        let session = env.session(db).await;
        let mut sp = SpannerClient::new(env.channel.clone());
        let rs = sp
            .execute_sql(pb::ExecuteSqlRequest {
                session: session.clone(),
                transaction: begin_rw(),
                sql: format!("INSERT INTO t VALUES {row}"),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .into_inner();
        sp.commit(pb::CommitRequest {
            session,
            transaction: rs
                .metadata
                .and_then(|m| m.transaction)
                .map(|t| pb::commit_request::Transaction::TransactionId(t.id)),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    }
    let mut tasks = Vec::new();
    for i in 0..32 {
        let env = env.clone();
        tasks.push(tokio::spawn(async move {
            let a = i % 2 == 0;
            let db = if a { "qa" } else { "qb" };
            let session = env.session(db).await;
            let mut sp = SpannerClient::new(env.channel.clone());
            let mut failures = Vec::new();
            for j in 0..8 {
                let (mine, other) = if a {
                    ("only_a", "only_b")
                } else {
                    ("only_b", "only_a")
                };
                let rs = sp
                    .execute_sql(pb::ExecuteSqlRequest {
                        session: session.clone(),
                        sql: format!("SELECT v, {mine}, {i} * 100 + {j} AS k FROM t WHERE id = 1"),
                        ..Default::default()
                    })
                    .await;
                match rs {
                    Ok(rs) => {
                        let rs = rs.into_inner();
                        let code = rs
                            .metadata
                            .and_then(|m| m.row_type)
                            .and_then(|t| t.fields.first().and_then(|f| f.r#type.clone()))
                            .map(|t| t.code);
                        let want = if a {
                            (pb::TypeCode::Int64, format!("7|8|{}", i * 100 + j))
                        } else {
                            (pb::TypeCode::String, format!("seven|true|{}", i * 100 + j))
                        };
                        if code != Some(want.0 as i32) || rows(&rs.rows) != [want.1.clone()] {
                            failures.push(format!("{db}: {code:?} {:?}", rows(&rs.rows)));
                        }
                    }
                    Err(e) => failures.push(format!("{db}: {e}")),
                }
                let wrong = sp
                    .execute_sql(pb::ExecuteSqlRequest {
                        session: session.clone(),
                        sql: format!("SELECT {other}, {i} * 100 + {j} FROM t"),
                        ..Default::default()
                    })
                    .await
                    .err()
                    .map(|e| e.code());
                if wrong != Some(Code::InvalidArgument) {
                    failures.push(format!("{db} saw {other}: {wrong:?}"));
                }
            }
            failures
        }));
    }
    for t in tasks {
        let failures = t.await.unwrap_or_else(|e| panic!("{e}"));
        assert!(failures.is_empty(), "{failures:?}");
    }
}

/// spanner_pg keeps a process-wide "latest schema" in its function catalog. Translations against
/// two databases at once must each see their own tables.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_ddl_on_two_databases_stays_apart() {
    let env = Arc::new(env(true).await);
    env.create(
        "db_a",
        &["CREATE TABLE t (id bigint PRIMARY KEY, only_a bigint)"],
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    env.create(
        "db_b",
        &["CREATE TABLE t (id bigint PRIMARY KEY, only_b bigint)"],
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    let mut tasks = Vec::new();
    for i in 0..16 {
        let env = env.clone();
        tasks.push(tokio::spawn(async move {
            let (db, mine, other) = if i % 2 == 0 {
                ("db_a", "only_a", "only_b")
            } else {
                ("db_b", "only_b", "only_a")
            };
            let ok = env
                .ddl(
                    db,
                    &[
                        &format!("ALTER TABLE t ADD COLUMN c{i} bigint DEFAULT 1"),
                        &format!("ALTER TABLE t ADD CHECK (c{i} > {mine})"),
                    ],
                )
                .await;
            let ok = ok.and(
                env.ddl(
                    db,
                    &[&format!(
                        "CREATE VIEW v{i} SQL SECURITY INVOKER AS SELECT {mine} FROM t"
                    )],
                )
                .await,
            );
            let wrong = env
                .ddl(
                    db,
                    &[&format!(
                        "CREATE VIEW w{i} SQL SECURITY INVOKER AS SELECT {other} FROM t"
                    )],
                )
                .await
                .err()
                .map(|e| e.code());
            (ok, wrong)
        }));
    }
    for t in tasks {
        let (ok, wrong) = t.await.unwrap_or_else(|e| panic!("{e}"));
        assert!(ok.is_ok(), "{ok:?}");
        assert_eq!(wrong, Some(Code::InvalidArgument));
    }
}

/// numeric and jsonb values survive a snapshot: NaN, scales and normalised jsonb text, in scalar
/// and array columns, and an index that stores a numeric column.
#[tokio::test]
async fn snapshot_keeps_numeric_and_jsonb_values() {
    let env = env(false).await;
    env.create("pgdb", &[])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    env.ddl(
        "pgdb",
        &[
            "CREATE TABLE vals (id bigint PRIMARY KEY, n numeric, ns numeric[], j jsonb, \
             js jsonb[])",
            "CREATE INDEX vals_by_id ON vals (id) INCLUDE (n)",
        ],
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    let session = env.session("pgdb").await;
    let mut sp = SpannerClient::new(env.channel.clone());
    let rs = sp
        .execute_sql(pb::ExecuteSqlRequest {
            session: session.clone(),
            transaction: begin_rw(),
            sql: "INSERT INTO vals (id, n, ns, j, js) VALUES \
                  (1, 1.50, ARRAY[-0.000100, 'NaN'::numeric, NULL], \
                   '{\"b\": 1, \"a\": [2.50]}', ARRAY['[]'::jsonb, NULL]), \
                  (2, 'NaN', NULL, 'null', NULL), (3, NULL, ARRAY[]::numeric[], NULL, NULL)"
                .into(),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner();
    let txn = rs.metadata.and_then(|m| m.transaction).map(|t| t.id);
    sp.commit(pb::CommitRequest {
        session: session.clone(),
        transaction: txn.map(pb::commit_request::Transaction::TransactionId),
        ..Default::default()
    })
    .await
    .unwrap_or_else(|e| panic!("{e}"));

    let sql = "SELECT id, n, ns, j, js FROM vals ORDER BY n, id";
    let query = |mut sp: SpannerClient<Channel>, session: String| async move {
        let rs = sp
            .execute_sql(pb::ExecuteSqlRequest {
                session,
                sql: sql.into(),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .into_inner();
        rows(&rs.rows)
    };
    let before = query(sp.clone(), session).await;
    assert_eq!(
        before,
        [
            "1|1.50|{-0.000100,NaN,NULL}|{\"a\": [2.50], \"b\": 1}|{[],NULL}",
            "2|NaN|NULL|null|NULL",
            "3|NULL|{}|NULL|NULL",
        ]
    );

    let mut ctl = ControlClient::new(env.channel.clone());
    let file = std::env::temp_dir().join(format!("spanbolt-pg-vals-{}.snap", std::process::id()));
    let path = file.to_string_lossy().to_string();
    ctl.save_snapshot(ctl::SaveSnapshotRequest { path: path.clone() })
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let loaded = ctl
        .load_snapshot(ctl::LoadSnapshotRequest { path })
        .await
        .map(|r| r.into_inner().databases);
    let _ = std::fs::remove_file(&file);
    assert_eq!(loaded.ok(), Some(1));
    let session = env.session("pgdb").await;
    assert_eq!(query(sp.clone(), session.clone()).await, before);
    let rs = sp
        .execute_sql(pb::ExecuteSqlRequest {
            session,
            sql: "SELECT n FROM vals /*@ FORCE_INDEX=vals_by_id */ WHERE id = 1".into(),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner();
    assert_eq!(rows(&rs.rows), ["1.50"]);
}
