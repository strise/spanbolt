//! PostgreSQL-dialect databases over gRPC: CreateDatabase, DDL, GetDatabaseDdl, clones and
//! snapshots.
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
    let e = env
        .ddl(
            "pgdb",
            &["CREATE TABLE n (id bigint PRIMARY KEY, v numeric)"],
        )
        .await
        .err()
        .map(|e| e.code());
    assert_eq!(e, Some(Code::Unimplemented));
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

#[tokio::test]
async fn sql_on_a_postgresql_database_is_unimplemented() {
    let env = env(false).await;
    env.create("pgdb", &[SINGERS])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let mut sp = SpannerClient::new(env.channel.clone());
    let session = sp
        .create_session(pb::CreateSessionRequest {
            database: format!("{INST}/databases/pgdb"),
            session: None,
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .into_inner()
        .name;
    let e = sp
        .execute_sql(pb::ExecuteSqlRequest {
            session,
            sql: "SELECT 1".into(),
            ..Default::default()
        })
        .await
        .err()
        .map(|e| e.code());
    assert_eq!(e, Some(Code::Unimplemented));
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
