//! Runs cases against a Spanner gRPC endpoint and collects one observation per step.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use prost::Message as _;
use prost_types::{ListValue, Timestamp};
use serde_json::Value as Json;
use spanbolt_proto::control::{self as ctl, control_client::ControlClient};
use spanbolt_proto::database_admin::{self as da, database_admin_client::DatabaseAdminClient};
use spanbolt_proto::instance_admin::{self as ia, instance_admin_client::InstanceAdminClient};
use spanbolt_proto::longrunning::{self as lro, operations_client::OperationsClient};
use spanbolt_proto::spanner::{
    self as pb, spanner_client::SpannerClient, transaction_options as topts,
    transaction_selector::Selector,
};
use tokio::sync::{Mutex, OnceCell};
use tonic::metadata::MetadataValue;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, ClientTlsConfig};
use tonic::{Code, Request, Status};

use crate::case::{Case, Dialect, Step, Verb, WriteKind, split_statements};
use crate::observe::{DB_ID, Observation};
use crate::token::Tokens;
use crate::{change_stream, value};

const PROJECT: &str = "projects/conformance";
const INSTANCE: &str = "projects/conformance/instances/conformance";
const SPANNER_ENDPOINT: &str = "https://spanner.googleapis.com";
/// Spanner database ids are at most 30 characters; `spanbolt-oracle-YYYYMMDD-` takes 25.
const ORACLE_PREFIX: &str = "spanbolt-oracle-";

pub(crate) type Chan = InterceptedService<Channel, Auth>;

/// Adds `authorization: Bearer <token>` when talking to real Spanner.
#[derive(Clone, Default)]
pub struct Auth(Option<Arc<Tokens>>);

impl Auth {
    /// The token calls send now, for [`Target::reauthenticate`] after one is refused.
    fn token(&self) -> Option<String> {
        self.0.as_ref().map(|t| t.value())
    }
}

impl tonic::service::Interceptor for Auth {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        if let Some(token) = self.token() {
            let value = MetadataValue::try_from(format!("Bearer {token}"))
                .map_err(|_| Status::unauthenticated("bad access token"))?;
            req.metadata_mut().insert("authorization", value);
        }
        Ok(req)
    }
}

/// Real Cloud Spanner: an existing instance where the harness may only create, use and drop
/// databases named `spanbolt-oracle-<mmdd><run>-<n>`.
#[derive(Clone, Debug)]
pub struct SpannerOracle {
    pub project: String,
    pub instance: String,
    /// Append-only log of every database created and dropped.
    pub db_log: std::path::PathBuf,
}

/// `YYYYMMDD` (UTC) for a unix time.
fn yyyymmdd(secs: i64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}")
}
pub(crate) const MAX_MSG: usize = 256 << 20;

type TemplateCell = Arc<OnceCell<Result<String, SetupError>>>;

pub struct Target {
    channel: Channel,
    auth: Auth,
    /// `projects/<p>/instances/<i>` the case databases live in.
    instance: String,
    spanner: Option<SpannerOracle>,
    /// `spanbolt-oracle-<mmdd><run>-` for real Spanner (see `oracle_db_prefix`).
    db_prefix: String,
    log: std::sync::Mutex<()>,
    run_id: String,
    /// Between `run_id` and the counter in a database id: `x`, or `-` (see
    /// [`Target::spanner_like_ids`]).
    id_sep: char,
    counter: AtomicUsize,
    /// Whether the endpoint has spanbolt's `Control.CloneDatabase`.
    pub can_clone: bool,
    templates: Mutex<HashMap<String, TemplateCell>>,
}

/// Why a case could not reach its first step.
#[derive(Debug, Clone)]
pub struct SetupError {
    pub code: Option<Code>,
    pub message: String,
}

impl SetupError {
    fn harness(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }
    fn status(context: &str, s: &Status) -> Self {
        Self {
            code: Some(s.code()),
            message: format!(
                "{context}: {}: {}",
                crate::observe::code_name(s.code()),
                s.message()
            ),
        }
    }
}

pub struct CaseRun {
    pub setup: Result<(), SetupError>,
    /// One entry per case step; `Err` is a harness problem (bad case), not a target error.
    pub steps: Vec<Result<Observation, String>>,
}

impl Target {
    pub async fn connect(addr: &str) -> Result<Self, String> {
        let url = if addr.contains("://") {
            addr.to_string()
        } else {
            format!("http://{addr}")
        };
        let channel = Channel::from_shared(url)
            .map_err(|e| e.to_string())?
            .connect_timeout(Duration::from_secs(10))
            .connect()
            .await
            .map_err(|e| format!("cannot connect to {addr}: {e}"))?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let run_id = to_base36((nanos / 1000) as u64 % 60_466_176, 5);
        let mut t = Self {
            channel,
            auth: Auth::default(),
            instance: INSTANCE.into(),
            spanner: None,
            db_prefix: String::new(),
            log: std::sync::Mutex::new(()),
            run_id,
            id_sep: 'x',
            counter: AtomicUsize::new(0),
            can_clone: false,
            templates: Mutex::new(HashMap::new()),
        };
        t.ensure_instance().await?;
        t.can_clone = t.probe_clone().await;
        Ok(t)
    }

    /// Connects to real Cloud Spanner with local gcloud credentials ([`Tokens`]). Never
    /// creates instances and never touches databases outside `spanbolt-oracle-<mmdd><run>-<n>`.
    pub async fn connect_spanner(oracle: SpannerOracle) -> Result<Self, String> {
        let tokens = Tokens::start()?;
        let channel = Channel::from_static(SPANNER_ENDPOINT)
            .tls_config(ClientTlsConfig::new().with_native_roots())
            .map_err(|e| e.to_string())?
            .connect_timeout(Duration::from_secs(20))
            .connect()
            .await
            .map_err(|e| format!("cannot connect to {SPANNER_ENDPOINT}: {e}"))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let db_prefix = oracle_db_prefix(now, std::process::id());
        let instance = format!("projects/{}/instances/{}", oracle.project, oracle.instance);
        Ok(Self {
            channel,
            auth: Auth(Some(tokens)),
            instance,
            spanner: Some(oracle),
            db_prefix,
            log: std::sync::Mutex::new(()),
            run_id: String::new(),
            id_sep: 'x',
            counter: AtomicUsize::new(1),
            can_clone: false,
            templates: Mutex::new(HashMap::new()),
        })
    }

    pub fn is_spanner(&self) -> bool {
        self.spanner.is_some()
    }

    fn chan(&self) -> Chan {
        InterceptedService::new(self.channel.clone(), self.auth.clone())
    }

    fn spanner(&self) -> SpannerClient<Chan> {
        SpannerClient::new(self.chan())
            .max_decoding_message_size(MAX_MSG)
            .max_encoding_message_size(MAX_MSG)
    }
    fn db_admin(&self) -> DatabaseAdminClient<Chan> {
        DatabaseAdminClient::new(self.chan()).max_decoding_message_size(MAX_MSG)
    }

    /// Appends `<event> <database id>` to the Spanner database log.
    fn log_db(&self, event: &str, id: &str) {
        let Some(o) = &self.spanner else { return };
        let _guard = self.log.lock();
        let line = format!("{event} {id}\n");
        let res = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&o.db_log)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        if let Err(e) = res {
            eprintln!("{}: {e}", o.db_log.display());
        }
    }

    async fn ensure_instance(&self) -> Result<(), String> {
        let mut client = InstanceAdminClient::new(self.channel.clone());
        let req = ia::CreateInstanceRequest {
            parent: PROJECT.into(),
            instance_id: "conformance".into(),
            instance: Some(ia::Instance {
                name: INSTANCE.into(),
                config: format!("{PROJECT}/instanceConfigs/emulator-config"),
                display_name: "conformance".into(),
                node_count: 1,
                ..Default::default()
            }),
        };
        match client.create_instance(req).await {
            Ok(op) => self
                .wait(op.into_inner())
                .await
                .map(|_| ())
                .map_err(|s| format!("CreateInstance: {s}")),
            Err(s) if s.code() == Code::AlreadyExists => Ok(()),
            Err(s) => Err(format!("CreateInstance: {s}")),
        }
    }

    async fn probe_clone(&self) -> bool {
        let req = ctl::CloneDatabaseRequest {
            source: format!("{INSTANCE}/databases/probe-missing"),
            target: format!("{INSTANCE}/databases/probe-target"),
        };
        match ControlClient::new(self.channel.clone())
            .clone_database(req)
            .await
        {
            Err(s) => s.code() != Code::Unimplemented,
            Ok(_) => true,
        }
    }

    async fn wait(&self, mut op: lro::Operation) -> Result<lro::Operation, Status> {
        let (mut delay, max) = if self.is_spanner() {
            (Duration::from_millis(500), Duration::from_secs(3))
        } else {
            (Duration::from_millis(5), Duration::from_millis(200))
        };
        loop {
            if op.done {
                if let Some(lro::operation::Result::Error(e)) = &op.result {
                    return Err(Status::new(Code::from(e.code), e.message.clone()));
                }
                return Ok(op);
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(max);
            op = OperationsClient::new(self.chan())
                .get_operation(lro::GetOperationRequest {
                    name: op.name.clone(),
                })
                .await?
                .into_inner();
        }
    }

    fn next_db_id(&self, prefix: char) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        if self.is_spanner() {
            return format!("{}{n}", self.db_prefix);
        }
        format!("{prefix}{}{}{n}", self.run_id, self.id_sep)
    }

    /// Names case databases with a `-`, as the Cloud Spanner recordings' ids have, so that
    /// GetDatabaseDdl quotes them the same way (`ALTER DATABASE \`<dbid>\``): for checks
    /// against `expect@spanner:`.
    pub fn spanner_like_ids(mut self) -> Self {
        self.id_sep = '-';
        self
    }

    async fn create_db(
        &self,
        dialect: Dialect,
        schema: &[String],
        descriptors: Option<&[u8]>,
    ) -> Result<String, Status> {
        let id = self.next_db_id('c');
        let name = format!("{}/databases/{id}", self.instance);
        let (create, schema_ddl) =
            create_requests(&self.instance, &name, &id, dialect, schema, descriptors);
        // Logged before the request: a create that times out on our side may still finish.
        self.log_db("create", &id);
        let op = match self.db_admin().create_database(create).await {
            Ok(op) => op.into_inner(),
            Err(s) => {
                self.log_db("failed", &id);
                return Err(s);
            }
        };
        if let Err(s) = self.wait(op).await {
            // The database may exist (e.g. the operation failed on a schema statement).
            self.drop_db(&name).await;
            return Err(s);
        }
        if let Some(req) = schema_ddl {
            let res = match self.db_admin().update_database_ddl(req).await {
                Ok(op) => self.wait(op.into_inner()).await.map(|_| ()),
                Err(s) => Err(s),
            };
            if let Err(s) = res {
                self.drop_db(&name).await;
                return Err(s);
            }
        }
        Ok(name)
    }

    /// `UpdateDatabase` setting `enable_drop_protection` on `db`.
    async fn set_drop_protection(&self, db: &str, protect: bool) -> Result<lro::Operation, Status> {
        self.db_admin()
            .update_database(da::UpdateDatabaseRequest {
                database: Some(da::Database {
                    name: db.to_string(),
                    enable_drop_protection: protect,
                    ..Default::default()
                }),
                update_mask: Some(prost_types::FieldMask {
                    paths: vec!["enable_drop_protection".into()],
                }),
            })
            .await
            .map(|r| r.into_inner())
    }

    async fn drop_db(&self, db: &str) {
        let drop = || async {
            self.db_admin()
                .drop_database(da::DropDatabaseRequest {
                    database: db.to_string(),
                })
                .await
        };
        let token = self.auth.token();
        let mut res = drop().await;
        if matches!(&res, Err(s) if s.code() == Code::Unauthenticated)
            && self.reauthenticate(token).await
        {
            res = drop().await;
        }
        // A case that turned drop protection on (`update_database drop_protection=true`) leaves
        // a database DropDatabase refuses: turn it off and drop again.
        if matches!(&res, Err(s) if s.code() == Code::FailedPrecondition)
            && let Ok(op) = self.set_drop_protection(db, false).await
            && self.wait(op).await.is_ok()
        {
            res = drop().await;
        }
        let id = db.rsplit('/').next().unwrap_or(db);
        match res {
            Ok(_) => self.log_db("dropped", id),
            Err(s) if s.code() == Code::NotFound => self.log_db("absent", id),
            Err(s) => {
                self.log_db("drop-failed", id);
                if self.is_spanner() {
                    eprintln!("DropDatabase {db}: {s}");
                }
            }
        }
    }

    /// A fresh database holding the case's schema and prelude.
    async fn fresh_db(&self, case: &Case) -> Result<String, SetupError> {
        if !self.can_clone {
            return self.build_db(case).await;
        }
        let cell = {
            let mut map = self.templates.lock().await;
            map.entry(case.template_key()).or_default().clone()
        };
        let template = cell
            .get_or_init(|| async { self.build_db(case).await })
            .await
            .clone()?;
        let target = format!("{}/databases/{}", self.instance, self.next_db_id('k'));
        ControlClient::new(self.chan())
            .clone_database(ctl::CloneDatabaseRequest {
                source: template,
                target: target.clone(),
            })
            .await
            .map_err(|s| SetupError::status("CloneDatabase", &s))?;
        Ok(target)
    }

    /// Drops every template database this run built and forgets them. Templates still being
    /// built are left alone (only reachable on Ctrl-C).
    pub async fn drop_templates(&self) {
        let cells: Vec<TemplateCell> = self
            .templates
            .lock()
            .await
            .drain()
            .map(|(_, c)| c)
            .collect();
        for cell in cells {
            if let Some(Ok(db)) = cell.get() {
                self.drop_db(db).await;
            }
        }
    }

    async fn build_db(&self, case: &Case) -> Result<String, SetupError> {
        let db = self
            .create_db(
                case.dialect,
                &case.schema,
                case.descriptors.as_deref().map(Vec::as_slice),
            )
            .await
            .map_err(|s| SetupError::status("CreateDatabase", &s))?;
        let res = self.run_prelude(case, &db).await;
        if res.is_err() {
            self.drop_db(&db).await;
        }
        res.map(|()| db)
    }

    async fn run_prelude(&self, case: &Case, db: &str) -> Result<(), SetupError> {
        let mut ctx = Ctx::new(self, db)
            .await
            .map_err(|s| SetupError::status("CreateSession", &s))?;
        for step in case.prelude.iter() {
            let obs = match ctx.run(step).await {
                Ok(obs) => obs,
                Err(e) => {
                    ctx.close().await;
                    return Err(SetupError::harness(format!(
                        "prelude line {}: {e}",
                        step.line + 1
                    )));
                }
            };
            if let Some(code) = &obs.error {
                ctx.close().await;
                let msg = match &obs.message {
                    Some(crate::observe::MessageRule::Exact(m)) => m.clone(),
                    _ => String::new(),
                };
                return Err(SetupError {
                    code: Some(code_from_name(code)),
                    message: format!("prelude line {}: {code}: {msg}", step.line + 1),
                });
            }
        }
        ctx.close().await;
        Ok(())
    }

    pub async fn run_case(&self, case: &Case) -> CaseRun {
        // Real Cloud Spanner occasionally cancels or resets RPCs during a multi-hour recording
        // run (`CreateDatabase`, `CreateSession`, or prelude writes). Retry transient setup
        // failures on a fresh database before counting the case as a harness problem.
        const RETRY_DELAYS: &[Duration] = &[Duration::from_secs(1), Duration::from_secs(3)];
        let mut attempt = 0;
        let mut reauthenticated = false;
        let mut rerun_transient = false;
        loop {
            let token = self.auth.token();
            let run = self.run_case_once(case).await;
            // A refused token (expired, say, while the machine slept) fails setup or steps
            // alike: get a new one and run the whole case again, once.
            if !reauthenticated && unauthenticated(&run) && self.reauthenticate(token).await {
                reauthenticated = true;
                continue;
            }
            // A step the client's connection dropped is no answer from Spanner, and a plain
            // `Transaction was aborted.` is Spanner asking the client to retry: run it again, once.
            if self.is_spanner()
                && !rerun_transient
                && (cancelled_by_transport(&run) || aborted_for_retry(&run))
            {
                rerun_transient = true;
                tokio::time::sleep(RETRY_DELAYS[0]).await;
                continue;
            }
            let retryable = self.is_spanner()
                && matches!(&run.setup, Err(e) if is_transient_setup_error(e))
                && attempt < RETRY_DELAYS.len();
            if !retryable {
                return run;
            }
            tokio::time::sleep(RETRY_DELAYS[attempt]).await;
            attempt += 1;
        }
    }

    /// After a call with `token` came back UNAUTHENTICATED, replaces it with a new token (unless
    /// another call already has). False when the target takes no token.
    async fn reauthenticate(&self, token: Option<String>) -> bool {
        let (Some(tokens), Some(token)) = (&self.auth.0, token) else {
            return false;
        };
        if let Err(e) = tokens.refresh(&token).await {
            eprintln!("token refresh failed: {e}");
        }
        true
    }

    async fn run_case_once(&self, case: &Case) -> CaseRun {
        let db = match self.fresh_db(case).await {
            Ok(db) => db,
            Err(e) => {
                return CaseRun {
                    setup: Err(e),
                    steps: Vec::new(),
                };
            }
        };
        let mut ctx = match Ctx::new(self, &db).await {
            Ok(c) => c,
            Err(s) => {
                self.drop_db(&db).await;
                return CaseRun {
                    setup: Err(SetupError::status("CreateSession", &s)),
                    steps: Vec::new(),
                };
            }
        };
        let mut steps = Vec::with_capacity(case.steps.len());
        for step in &case.steps {
            steps.push(ctx.run(step).await);
        }
        ctx.close().await;
        self.drop_db(&db).await;
        CaseRun {
            setup: Ok(()),
            steps,
        }
    }
}

/// The `CreateDatabase` request for a case database `id` (full name `name`), and the
/// `UpdateDatabaseDdl` that loads its schema afterwards, if it needs one. A GoogleSQL database
/// takes the schema as `extra_statements`. A PostgreSQL `CreateDatabase` rejects
/// `extra_statements`, so its schema (and `proto:` descriptors) go in with a separate
/// `UpdateDatabaseDdl` once the database exists.
fn create_requests(
    instance: &str,
    name: &str,
    id: &str,
    dialect: Dialect,
    schema: &[String],
    descriptors: Option<&[u8]>,
) -> (
    da::CreateDatabaseRequest,
    Option<da::UpdateDatabaseDdlRequest>,
) {
    let descriptors = descriptors.map(<[u8]>::to_vec).unwrap_or_default();
    match dialect {
        Dialect::GoogleSql => (
            da::CreateDatabaseRequest {
                parent: instance.to_string(),
                create_statement: format!("CREATE DATABASE `{id}`"),
                extra_statements: schema.to_vec(),
                proto_descriptors: descriptors,
                ..Default::default()
            },
            None,
        ),
        Dialect::PostgreSql => (
            da::CreateDatabaseRequest {
                parent: instance.to_string(),
                create_statement: format!("CREATE DATABASE \"{id}\""),
                database_dialect: da::DatabaseDialect::Postgresql as i32,
                ..Default::default()
            },
            (!schema.is_empty()).then(|| da::UpdateDatabaseDdlRequest {
                database: name.to_string(),
                statements: schema.to_vec(),
                proto_descriptors: descriptors,
                ..Default::default()
            }),
        ),
    }
}

fn is_transient_setup_error(e: &SetupError) -> bool {
    match e.code {
        Some(Code::Cancelled | Code::Unavailable | Code::DeadlineExceeded | Code::Aborted) => true,
        // A connection reset (the network going away, as when the machine sleeps) surfaces as
        // `UNKNOWN: transport error`.
        Some(Code::Unknown) => e.message.contains("transport error"),
        _ => false,
    }
}

/// Whether the target refused the token during the case's setup or any of its steps.
fn unauthenticated(run: &CaseRun) -> bool {
    match &run.setup {
        Err(e) => e.code == Some(Code::Unauthenticated),
        Ok(()) => run
            .steps
            .iter()
            .any(|s| matches!(s, Ok(o) if o.error_code() == Some("UNAUTHENTICATED"))),
    }
}

/// Whether a step came back `CANCELLED: operation was canceled`, the client transport's error for
/// a request whose connection went away (hyper), not a status the server sent.
fn cancelled_by_transport(run: &CaseRun) -> bool {
    run.steps.iter().any(|s| {
        matches!(s, Ok(o) if o.error_code() == Some("CANCELLED")
            && matches!(&o.message, Some(crate::observe::MessageRule::Exact(m)) if m == "operation was canceled"))
    })
}

/// Whether a step came back `ABORTED: Transaction was aborted.`, Cloud Spanner's signal that a
/// read-write transaction lost a lock or was idle and the client should retry it. Recorded once,
/// it makes a case churn from week to week (the 2026-W52 re-record had it in 6 cases).
fn aborted_for_retry(run: &CaseRun) -> bool {
    run.steps.iter().any(|s| {
        matches!(s, Ok(o) if o.error_code() == Some("ABORTED")
            && matches!(&o.message, Some(crate::observe::MessageRule::Exact(m)) if m == "Transaction was aborted."))
    })
}

/// One more than the highest `<n>` the log has for `prefix` (1 for an empty log).
/// `spanbolt-oracle-<mmdd><run>-`: the UTC date, then four base-36 characters from the clock and
/// the process id, so recorders running at the same time (in other worktrees, with other logs)
/// don't pick the same names. Leaves room for a five-digit case number.
fn oracle_db_prefix(now: Duration, pid: u32) -> String {
    let date = yyyymmdd(now.as_secs() as i64);
    let mix = (now.as_nanos() as u64 / 1000) ^ u64::from(pid).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let run = to_base36(mix % 36u64.pow(4), 4);
    format!("{ORACLE_PREFIX}{}{run}-", &date[4..])
}

fn to_base36(mut n: u64, width: usize) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    for _ in 0..width {
        out.push(digits[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn code_from_name(name: &str) -> Code {
    (0..17)
        .map(Code::from)
        .find(|c| crate::observe::code_name(*c) == name)
        .unwrap_or(Code::Unknown)
}

#[derive(Clone)]
struct Txn {
    id: Vec<u8>,
    session: String,
    seqno: i64,
    mutations: Vec<pb::Mutation>,
    /// From a multiplexed session's BeginTransaction; sent back on Commit.
    precommit_token: Option<pb::MultiplexedSessionPrecommitToken>,
}

struct Ctx<'a> {
    t: &'a Target,
    db: String,
    session: String,
    sessions: Vec<String>,
    txns: HashMap<String, Txn>,
    timestamps: HashMap<String, Timestamp>,
    /// Operation names saved by `ddl op=NAME`.
    ops: HashMap<String, String>,
    /// Session names saved by `create_session session=NAME`.
    named_sessions: HashMap<String, String>,
}

impl Ctx<'_> {
    /// The case database's id, the last segment of its name.
    fn db_id(&self) -> &str {
        self.db.rsplit('/').next().unwrap_or(&self.db)
    }
}

/// Read-write options; with the step flag `exclude_txn`, `exclude_txn_from_change_streams`.
fn rw_options(step: &Step) -> pb::TransactionOptions {
    pb::TransactionOptions {
        mode: Some(topts::Mode::ReadWrite(Default::default())),
        exclude_txn_from_change_streams: step.has_flag("exclude_txn"),
        ..Default::default()
    }
}

/// Read-only options; `return_read_timestamp` when the step saves the read timestamp (`save=`).
fn ro_options(bound: topts::read_only::TimestampBound, step: &Step) -> pb::TransactionOptions {
    pb::TransactionOptions {
        mode: Some(topts::Mode::ReadOnly(topts::ReadOnly {
            timestamp_bound: Some(bound),
            return_read_timestamp: step.opts.contains_key("save"),
        })),
        ..Default::default()
    }
}

fn parse_duration(s: &str) -> Result<prost_types::Duration, String> {
    let (num, unit) = s
        .find(|c: char| c.is_ascii_alphabetic())
        .map(|i| s.split_at(i))
        .ok_or_else(|| format!("duration `{s}` needs a unit"))?;
    let n: f64 = num.parse().map_err(|_| format!("bad duration `{s}`"))?;
    let secs = match unit {
        "ms" => n / 1000.0,
        "s" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        _ => return Err(format!("bad duration unit in `{s}`")),
    };
    Ok(prost_types::Duration {
        seconds: secs.trunc() as i64,
        nanos: ((secs.fract()) * 1e9).round() as i32,
    })
}

/// [`obs_of`] for a `query` or `dml` step: a `plan` or `undeclared` step also reports the
/// undeclared parameters.
fn sql_obs_of(rs: &pb::ResultSet, is_query: bool, step: &Step) -> Observation {
    let mut obs = obs_of(rs, is_query);
    if step.has_flag("plan") || step.has_flag("undeclared") {
        obs.undeclared = rs
            .metadata
            .as_ref()
            .and_then(|m| m.undeclared_parameters.as_ref())
            .filter(|u| !u.fields.is_empty())
            .map(value::fields_text);
    }
    if step.has_flag("explain") || step.has_flag("profile") {
        obs.plan = Some(crate::plan::plan_summary(rs.stats.as_ref()));
    }
    if step.has_flag("profile") {
        obs.stats = crate::plan::stats_summary(rs.stats.as_ref(), &step.sql());
    }
    obs
}

fn obs_of(rs: &pb::ResultSet, is_query: bool) -> Observation {
    let mut obs = Observation::default();
    let fields = rs
        .metadata
        .as_ref()
        .and_then(|m| m.row_type.as_ref())
        .cloned()
        .unwrap_or_default();
    if is_query || !fields.fields.is_empty() {
        obs.columns = Some(value::fields_text(&fields));
        obs.row_types = fields
            .fields
            .iter()
            .map(|f| f.r#type.clone().unwrap_or_default())
            .collect();
        obs.rows = rs.rows.iter().map(value::row_json).collect();
    }
    if !is_query {
        obs.count = rs.stats.as_ref().and_then(|s| match s.row_count {
            Some(pb::result_set_stats::RowCount::RowCountExact(n)) => Some(n),
            Some(pb::result_set_stats::RowCount::RowCountLowerBound(n)) => Some(n),
            None => None,
        });
    }
    obs
}

impl<'a> Ctx<'a> {
    async fn new(t: &'a Target, db: &str) -> Result<Self, Status> {
        let session = Self::create_session(t, db).await?;
        Ok(Self {
            t,
            db: db.to_string(),
            session: session.clone(),
            sessions: vec![session],
            txns: HashMap::new(),
            timestamps: HashMap::new(),
            ops: HashMap::new(),
            named_sessions: HashMap::new(),
        })
    }

    async fn create_session(t: &Target, db: &str) -> Result<String, Status> {
        Ok(t.spanner()
            .create_session(pb::CreateSessionRequest {
                database: db.to_string(),
                session: None,
            })
            .await?
            .into_inner()
            .name)
    }

    async fn close(&mut self) {
        for (_, txn) in self.txns.drain() {
            let _ = self
                .t
                .spanner()
                .rollback(pb::RollbackRequest {
                    session: txn.session,
                    transaction_id: txn.id,
                })
                .await;
        }
        for s in self.sessions.drain(..) {
            let _ = self
                .t
                .spanner()
                .delete_session(pb::DeleteSessionRequest { name: s })
                .await;
        }
    }

    fn bound(&self, step: &Step) -> Result<topts::read_only::TimestampBound, String> {
        use topts::read_only::TimestampBound as B;
        let Some(spec) = step.opts.get("bound") else {
            return Ok(B::Strong(true));
        };
        let (kind, arg) = spec.split_once(':').unwrap_or((spec.as_str(), ""));
        let ts = |name: &str| {
            self.timestamps
                .get(name)
                .copied()
                .ok_or_else(|| format!("unknown saved timestamp `{name}`"))
        };
        Ok(match kind {
            "strong" => B::Strong(true),
            "read_timestamp" => B::ReadTimestamp(ts(arg)?),
            "min_read_timestamp" => B::MinReadTimestamp(ts(arg)?),
            "exact_staleness" => B::ExactStaleness(parse_duration(arg)?),
            "max_staleness" => B::MaxStaleness(parse_duration(arg)?),
            other => return Err(format!("unknown bound `{other}`")),
        })
    }

    /// Selector and session for a read/query step.
    fn read_selector(&mut self, step: &Step) -> Result<(String, Selector, i64), String> {
        match step.txn() {
            Some(name) => {
                let txn = self
                    .txns
                    .get_mut(name)
                    .ok_or_else(|| format!("no open transaction `{name}`"))?;
                txn.seqno += 1;
                Ok((txn.session.clone(), Selector::Id(txn.id.clone()), txn.seqno))
            }
            None => Ok((
                match step.opts.get("session") {
                    Some(label) => self.named_session(label)?,
                    None => self.session.clone(),
                },
                Selector::SingleUse(ro_options(self.bound(step)?, step)),
                0,
            )),
        }
    }

    fn params(
        &self,
        step: &Step,
    ) -> Result<(prost_types::Struct, HashMap<String, pb::Type>), String> {
        let mut fields = std::collections::BTreeMap::new();
        let mut types = HashMap::new();
        for p in &step.params {
            let Some(value) = &p.value else {
                types.insert(p.name.clone(), value::parse_type(&p.type_text)?);
                continue;
            };
            if p.type_text == "?" {
                fields.insert(p.name.clone(), value::json_untyped(value));
                continue;
            }
            let t = value::parse_type(&p.type_text)?;
            let resolved = self.saved_timestamp_param(value, &t)?;
            let v = resolved.as_ref().unwrap_or(value);
            fields.insert(p.name.clone(), value::json_to_typed(v, &t)?);
            types.insert(p.name.clone(), t);
        }
        Ok((prost_types::Struct { fields }, types))
    }

    /// A TIMESTAMP parameter written `"$NAME"`, `"$NAME+2s"` or `"$now-1h"`: a timestamp saved
    /// by `save=NAME` (or the harness's clock), plus or minus a duration.
    fn saved_timestamp_param(&self, v: &Json, t: &pb::Type) -> Result<Option<Json>, String> {
        let Some(spec) = v.as_str().and_then(|s| s.strip_prefix('$')) else {
            return Ok(None);
        };
        if t.code != pb::TypeCode::Timestamp as i32 {
            return Ok(None);
        }
        let (name, offset) = match spec.find(['+', '-']) {
            Some(i) => (&spec[..i], Some(&spec[i..])),
            None => (spec, None),
        };
        let base = if name == "now" {
            let d = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?;
            prost_types::Timestamp {
                seconds: d.as_secs() as i64,
                nanos: d.subsec_nanos() as i32,
            }
        } else {
            self.timestamps
                .get(name)
                .copied()
                .ok_or_else(|| format!("unknown saved timestamp `{name}`"))?
        };
        let mut nanos = i128::from(base.seconds) * 1_000_000_000 + i128::from(base.nanos);
        if let Some(off) = offset {
            let d = parse_duration(&off[1..])?;
            let d = i128::from(d.seconds) * 1_000_000_000 + i128::from(d.nanos);
            nanos += if off.starts_with('-') { -d } else { d };
        }
        let ts = prost_types::Timestamp {
            seconds: nanos.div_euclid(1_000_000_000) as i64,
            nanos: nanos.rem_euclid(1_000_000_000) as i32,
        };
        Ok(Some(Json::String(value::timestamp_text(&ts))))
    }

    fn sql_request(
        &self,
        step: &Step,
        session: String,
        selector: Selector,
        seqno: i64,
    ) -> Result<pb::ExecuteSqlRequest, String> {
        let (params, param_types) = self.params(step)?;
        let query_mode = if step.has_flag("plan") || step.has_flag("explain") {
            pb::execute_sql_request::QueryMode::Plan
        } else if step.has_flag("profile") {
            pb::execute_sql_request::QueryMode::Profile
        } else {
            pb::execute_sql_request::QueryMode::Normal
        };
        Ok(pb::ExecuteSqlRequest {
            query_mode: query_mode as i32,
            session,
            transaction: Some(pb::TransactionSelector {
                selector: Some(selector),
            }),
            sql: step.sql(),
            params: (!params.fields.is_empty()).then_some(params),
            param_types,
            seqno,
            data_boost_enabled: step.has_flag("data_boost"),
            ..Default::default()
        })
    }

    async fn begin(
        &self,
        session: &str,
        options: pb::TransactionOptions,
    ) -> Result<Vec<u8>, Status> {
        Ok(self.begin_txn(session, options).await?.id)
    }

    async fn begin_txn(
        &self,
        session: &str,
        options: pb::TransactionOptions,
    ) -> Result<pb::Transaction, Status> {
        Ok(self
            .t
            .spanner()
            .begin_transaction(pb::BeginTransactionRequest {
                session: session.to_string(),
                options: Some(options),
                ..Default::default()
            })
            .await?
            .into_inner())
    }

    async fn commit_id(
        &self,
        session: &str,
        id: Vec<u8>,
        mutations: Vec<pb::Mutation>,
        precommit_token: Option<pb::MultiplexedSessionPrecommitToken>,
    ) -> Result<pb::CommitResponse, Status> {
        Ok(self
            .t
            .spanner()
            .commit(pb::CommitRequest {
                session: session.to_string(),
                transaction: Some(pb::commit_request::Transaction::TransactionId(id)),
                mutations,
                precommit_token,
                ..Default::default()
            })
            .await?
            .into_inner())
    }

    async fn rollback_id(&self, session: &str, id: Vec<u8>) {
        let _ = self
            .t
            .spanner()
            .rollback(pb::RollbackRequest {
                session: session.to_string(),
                transaction_id: id,
            })
            .await;
    }

    fn save_ts(&mut self, step: &Step, resp: &pb::CommitResponse) {
        if let (Some(name), Some(ts)) = (step.opts.get("save"), resp.commit_timestamp) {
            self.timestamps.insert(name.clone(), ts);
        }
    }

    /// `save=TS` on a single-use read or query: the read timestamp from the result metadata.
    fn save_read_ts(&mut self, step: &Step, rs: &pb::ResultSet) {
        let ts = rs
            .metadata
            .as_ref()
            .and_then(|m| m.transaction.as_ref())
            .and_then(|t| t.read_timestamp);
        if let (Some(name), Some(ts)) = (step.opts.get("save"), ts) {
            self.timestamps.insert(name.clone(), ts);
        }
    }

    /// `change_stream [token=NAME]:` runs its SQL with the parameter `NAME` (`t` by default; `p3`
    /// for PostgreSQL's `$3`) NULL, then once per partition token the results name, recursively,
    /// each in a single-use strong read-only transaction over `ExecuteStreamingSql`, and observes
    /// the records (see [`change_stream::observe`]). The first error ends the step. With `ends` it
    /// reads only the initial query's partitions and observes how each ends
    /// ([`change_stream::observe_ends`]).
    async fn change_stream(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        let token_param = step
            .opts
            .get("token")
            .map_or("t", String::as_str)
            .to_string();
        let string_type = pb::Type {
            code: pb::TypeCode::String as i32,
            ..Default::default()
        };
        let mut client = self.t.spanner();
        let mut initial = Vec::new();
        let mut partitions = Vec::new();
        if step.has_flag("resume") {
            return self.change_stream_resumed(step).await;
        }
        let mut queue: std::collections::VecDeque<Option<String>> = [None].into();
        let mut seen = std::collections::HashSet::new();
        let mut read = 0;
        let ends = step.has_flag("ends");
        while let Some(token) = queue.pop_front() {
            if !change_stream::under_limit(read) {
                return Err(format!("more than {read} partitions"));
            }
            read += 1;
            let selector = Selector::SingleUse(ro_options(
                topts::read_only::TimestampBound::Strong(true),
                step,
            ));
            let mut req = self.sql_request(step, self.session.clone(), selector, 0)?;
            let params = req.params.get_or_insert_with(Default::default);
            params.fields.insert(
                token_param.clone(),
                match &token {
                    Some(t) => value::string(t.clone()),
                    None => value::null(),
                },
            );
            req.param_types
                .insert(token_param.clone(), string_type.clone());
            let rs = match change_stream::streaming(&mut client, req).await {
                Ok(rs) => rs,
                Err(s) => return Ok(Err(s)),
            };
            let recs = change_stream::records(&rs);
            // `ends` reads the initial query's partitions only, and keeps how each ends.
            if token.is_none() || !ends {
                for t in change_stream::child_tokens(&recs) {
                    if seen.insert(t.clone()) {
                        queue.push_back(Some(t));
                    }
                }
            }
            match token {
                None => initial = recs,
                Some(_) => partitions.extend(recs),
            }
        }
        let mut obs = change_stream::observe(&initial, &partitions);
        if ends {
            change_stream::observe_ends(&mut obs, &partitions);
        }
        Ok(Ok(obs))
    }

    /// The request of a `change_stream` step for `token` (the initial query without one).
    fn change_stream_request(
        &self,
        step: &Step,
        token: Option<&str>,
    ) -> Result<pb::ExecuteSqlRequest, String> {
        let token_param = step.opts.get("token").map_or("t", String::as_str);
        let selector = Selector::SingleUse(ro_options(
            topts::read_only::TimestampBound::Strong(true),
            step,
        ));
        let mut req = self.sql_request(step, self.session.clone(), selector, 0)?;
        req.params
            .get_or_insert_with(Default::default)
            .fields
            .insert(
                token_param.to_string(),
                token.map_or_else(value::null, |t| value::string(t.to_string())),
            );
        req.param_types.insert(
            token_param.to_string(),
            pb::Type {
                code: pb::TypeCode::String as i32,
                ..Default::default()
            },
        );
        Ok(req)
    }

    /// `change_stream resume:` reads the partitions at the same time, each cut once and resumed
    /// from its resume token ([`change_stream::read_with_cut`]), committing the step's `between:`
    /// mutations while the partition that carries data is cut. A faithful resume observes what a
    /// read without the cut would: every record once.
    async fn change_stream_resumed(
        &mut self,
        step: &Step,
    ) -> Result<Result<Observation, Status>, String> {
        let between = crate::case::mutation_groups(&step.between)?
            .concat()
            .iter()
            .map(mutation)
            .collect::<Result<Vec<_>, _>>()?;
        let between = std::sync::Arc::new(tokio::sync::Mutex::new(Some(between)));
        let req = self.change_stream_request(step, None)?;
        let rs = match change_stream::streaming(&mut self.t.spanner(), req).await {
            Ok(rs) => rs,
            Err(s) => return Ok(Err(s)),
        };
        let initial = change_stream::records(&rs);
        let mut seen = std::collections::HashSet::new();
        let mut wave: Vec<String> = change_stream::child_tokens(&initial);
        let mut partitions = Vec::new();
        let mut committed = false;
        let mut read = 0;
        while !wave.is_empty() {
            read += wave.len();
            if !change_stream::under_limit(read) {
                return Err(format!("more than {read} partitions"));
            }
            let mut tasks = Vec::new();
            for t in wave.drain(..) {
                seen.insert(t.clone());
                let req = self.change_stream_request(step, Some(&t))?;
                tasks.push(tokio::spawn(change_stream::read_with_cut(
                    self.t.spanner(),
                    req,
                    between.clone(),
                )));
            }
            for task in tasks {
                let (recs, c) = match task.await.map_err(|e| e.to_string())? {
                    Ok(r) => r,
                    Err(s) => return Ok(Err(s)),
                };
                committed |= c;
                for t in change_stream::child_tokens(&recs) {
                    if !seen.contains(&t) && !wave.contains(&t) {
                        wave.push(t);
                    }
                }
                partitions.extend(recs);
            }
        }
        if !step.between.is_empty() && !committed {
            return Err("change_stream resume: no read was cut after a data change record".into());
        }
        Ok(Ok(change_stream::observe(&initial, &partitions)))
    }

    /// `compare_ts A B`: `counts: [1]` when saved timestamp A is at least 0.5 s after B,
    /// `[-1]` when at least 0.5 s before, `[0]` when within 0.5 s of it.
    fn compare_ts(&self, step: &Step) -> Result<Observation, String> {
        let get = |name: &String| {
            self.timestamps
                .get(name)
                .map(|t| i128::from(t.seconds) * 1_000_000_000 + i128::from(t.nanos))
                .ok_or_else(|| format!("unknown saved timestamp `{name}`"))
        };
        let gap = get(&step.flags[0])? - get(&step.flags[1])?;
        let sign = if gap >= 500_000_000 {
            1
        } else if gap <= -500_000_000 {
            -1
        } else {
            0
        };
        Ok(Observation {
            counts: Some(vec![sign]),
            ..Default::default()
        })
    }

    /// Runs a step. `<dbid>` stands for the case database's id in `ddl:` bodies (e.g.
    /// `ALTER DATABASE <dbid> SET OPTIONS`) and in everything a step observes.
    async fn run(&mut self, step: &Step) -> Result<Observation, String> {
        let obs = match self.run_inner(step).await? {
            Ok(o) => o,
            Err(s) if step.has_flag("resource_info") => {
                // A saved session's name changes from run to run.
                let s = match step.opts.get("session") {
                    Some(label) => {
                        let name = self.named_session(label)?;
                        self.session_status(s, Some(&name))
                    }
                    None => s,
                };
                Observation {
                    resource: Some(Observation::resource_info(&s)),
                    ..Observation::from_status(&s)
                }
            }
            Err(s) => Observation::from_status(&s),
        };
        Ok(obs.mask_db_id(self.db_id()))
    }

    async fn run_inner(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        match &step.verb {
            Verb::Query if step.has_flag("stream") => {
                let (session, sel, seqno) = self.read_selector(step)?;
                let req = self.sql_request(step, session, sel, seqno)?;
                Self::wait(step).await?;
                let mut client = self.t.spanner();
                Ok(change_stream::streaming(&mut client, req).await.map(|rs| {
                    self.save_read_ts(step, &rs);
                    sql_obs_of(&rs, true, step)
                }))
            }
            Verb::ChangeStream => self.change_stream(step).await,
            Verb::Query => {
                let (session, sel, seqno) = self.read_selector(step)?;
                let req = self.sql_request(step, session, sel, seqno)?;
                Self::wait(step).await?;
                Ok(crate::deep::execute_sql(self.t.chan(), req).await.map(|r| {
                    let rs = r.into_inner();
                    self.save_read_ts(step, &rs);
                    sql_obs_of(&rs, true, step)
                }))
            }
            Verb::Dml => self.dml(step).await,
            Verb::Pdml => {
                let session = self.session.clone();
                let opts = pb::TransactionOptions {
                    mode: Some(topts::Mode::PartitionedDml(Default::default())),
                    exclude_txn_from_change_streams: step.has_flag("exclude_txn"),
                    ..Default::default()
                };
                let id = match self.begin(&session, opts).await {
                    Ok(id) => id,
                    Err(s) => return Ok(Err(s)),
                };
                let req = self.sql_request(step, session, Selector::Id(id), 1)?;
                Ok(self
                    .t
                    .spanner()
                    .execute_sql(req)
                    .await
                    .map(|r| obs_of(&r.into_inner(), false)))
            }
            Verb::Batch => self.batch(step).await,
            Verb::BatchWrite => self.batch_write(step).await,
            Verb::PartitionQuery => self.partition_query(step).await,
            Verb::Write(_) | Verb::Delete | Verb::Send | Verb::Ack => {
                let ms = mutations(step)?;
                if let Some(name) = step.txn() {
                    let txn = self
                        .txns
                        .get_mut(name)
                        .ok_or_else(|| format!("no open transaction `{name}`"))?;
                    txn.mutations.extend(ms);
                    return Ok(Ok(Observation::default()));
                }
                let resp = self
                    .t
                    .spanner()
                    .commit(pb::CommitRequest {
                        session: self.session.clone(),
                        transaction: Some(pb::commit_request::Transaction::SingleUseTransaction(
                            rw_options(step),
                        )),
                        mutations: ms,
                        ..Default::default()
                    })
                    .await;
                Ok(match resp {
                    Ok(r) => {
                        self.save_ts(step, r.get_ref());
                        Ok(Observation::default())
                    }
                    Err(s) => Err(s),
                })
            }
            Verb::Read => {
                let (session, sel, _) = self.read_selector(step)?;
                let req = pb::ReadRequest {
                    session,
                    transaction: Some(pb::TransactionSelector {
                        selector: Some(sel),
                    }),
                    table: step.table.clone().unwrap_or_default(),
                    index: step.opts.get("index").cloned().unwrap_or_default(),
                    columns: cols(step),
                    key_set: Some(key_set(&step.body)?),
                    limit: match step.opts.get("limit") {
                        Some(l) => l.parse().map_err(|_| format!("bad limit `{l}`"))?,
                        None => 0,
                    },
                    data_boost_enabled: step.has_flag("data_boost"),
                    ..Default::default()
                };
                Self::wait(step).await?;
                let res = if step.has_flag("stream") {
                    change_stream::streaming_read(&mut self.t.spanner(), req).await
                } else {
                    self.t.spanner().read(req).await.map(|r| r.into_inner())
                };
                Ok(res.map(|rs| {
                    self.save_read_ts(step, &rs);
                    obs_of(&rs, true)
                }))
            }
            Verb::Begin => {
                let name = step.txn().unwrap_or("default").to_string();
                if self.txns.contains_key(&name) {
                    return Err(format!("transaction `{name}` is already open"));
                }
                let options = if step.has_flag("ro") {
                    ro_options(self.bound(step)?, step)
                } else {
                    rw_options(step)
                };
                // Each transaction gets its own session: a session runs one transaction at a time.
                // `session=S` begins it in a session saved by `create_session` (multiplexed ones
                // run many).
                let session = match step.opts.get("session") {
                    Some(label) => self.named_session(label)?,
                    None => match Self::create_session(self.t, &self.db).await {
                        Ok(s) => {
                            self.sessions.push(s.clone());
                            s
                        }
                        Err(s) => return Ok(Err(s)),
                    },
                };
                let mutation_key = match step.body.iter().any(|l| !l.trim().is_empty()) {
                    true => {
                        let groups = crate::case::mutation_groups(&step.body)?;
                        Some(mutation(&groups[0][0])?)
                    }
                    false => None,
                };
                Self::wait(step).await?;
                let begun = self
                    .t
                    .spanner()
                    .begin_transaction(pb::BeginTransactionRequest {
                        session: session.clone(),
                        options: Some(options),
                        mutation_key,
                        ..Default::default()
                    })
                    .await
                    .map(|r| r.into_inner());
                match begun {
                    Ok(t) => {
                        if let (Some(save), Some(ts)) = (step.opts.get("save"), t.read_timestamp) {
                            self.timestamps.insert(save.clone(), ts);
                        }
                        let id = t.id;
                        self.txns.insert(
                            name,
                            Txn {
                                id,
                                session,
                                seqno: 0,
                                mutations: Vec::new(),
                                precommit_token: t.precommit_token,
                            },
                        );
                        Ok(Ok(Observation::default()))
                    }
                    Err(s) => Ok(Err(s)),
                }
            }
            Verb::Commit => {
                let name = step.txn().unwrap_or("default");
                // `keep` leaves the transaction open, so a later `commit` retries it as clients do.
                let txn = if step.has_flag("keep") {
                    self.txns.get(name).cloned()
                } else {
                    self.txns.remove(name)
                }
                .ok_or_else(|| format!("no open transaction `{name}`"))?;
                Ok(
                    match self
                        .commit_id(&txn.session, txn.id, txn.mutations, txn.precommit_token)
                        .await
                    {
                        Ok(r) => {
                            self.save_ts(step, &r);
                            Ok(Observation::default())
                        }
                        Err(s) => Err(s),
                    },
                )
            }
            Verb::Rollback => {
                let name = step.txn().unwrap_or("default");
                let txn = self
                    .txns
                    .remove(name)
                    .ok_or_else(|| format!("no open transaction `{name}`"))?;
                Ok(self
                    .t
                    .spanner()
                    .rollback(pb::RollbackRequest {
                        session: txn.session,
                        transaction_id: txn.id,
                    })
                    .await
                    .map(|_| Observation::default()))
            }
            Verb::Ddl => {
                let id = self.db_id().to_string();
                let req = da::UpdateDatabaseDdlRequest {
                    database: self.db.clone(),
                    statements: split_statements(&step.body)
                        .into_iter()
                        .map(|s| s.replace(DB_ID, &id))
                        .collect(),
                    proto_descriptors: step.descriptors.as_deref().cloned().unwrap_or_default(),
                    ..Default::default()
                };
                let res = match self.t.db_admin().update_database_ddl(req).await {
                    Ok(op) => {
                        let op = op.into_inner();
                        if let Some(label) = step.opts.get("op") {
                            self.ops.insert(label.clone(), op.name.clone());
                        }
                        self.t.wait(op).await.map(|_| ())
                    }
                    Err(s) => {
                        // An empty name: the request itself failed, so there is no operation.
                        if let Some(label) = step.opts.get("op") {
                            self.ops.insert(label.clone(), String::new());
                        }
                        Err(s)
                    }
                };
                Ok(res.map(|()| Observation::default()))
            }
            Verb::GetDdl => {
                // `ALTER DATABASE <id> SET OPTIONS (...)` names the case database; `run` masks it.
                Ok(self
                    .t
                    .db_admin()
                    .get_database_ddl(da::GetDatabaseDdlRequest {
                        database: self.database_name(step),
                    })
                    .await
                    .map(|r| Observation {
                        statements: Some(r.into_inner().statements),
                        ..Default::default()
                    }))
            }
            Verb::GetDatabase => Ok(self
                .t
                .db_admin()
                .get_database(da::GetDatabaseRequest {
                    name: self.database_name(step),
                })
                .await
                .map(|r| Observation {
                    columns: Some("version_retention_period STRING".into()),
                    rows: vec![Json::Array(vec![Json::String(
                        r.into_inner().version_retention_period,
                    )])],
                    ..Default::default()
                })),
            Verb::ListSessions => self.list_sessions(step).await,
            Verb::CreateSession => self.create_named_session(step).await,
            Verb::GetSession => self.get_session(step).await,
            Verb::SessionLastUse => self.session_last_use(step).await,
            Verb::DeleteSession => self.delete_session(step).await,
            Verb::GetOperation => self.get_operation(step).await,
            Verb::ListDatabaseOperations => self.list_saved_operations(false).await,
            Verb::ListOperations => self.list_saved_operations(true).await,
            Verb::ListDatabaseRoles => Ok(self.list_database_roles().await),
            Verb::CompareTs => Ok(Ok(self.compare_ts(step)?)),
            Verb::UpdateDatabase => self.update_database(step).await,
            Verb::DropDatabase => Ok(self
                .t
                .db_admin()
                .drop_database(da::DropDatabaseRequest {
                    database: self.database_name(step),
                })
                .await
                .map(|_| Observation::default())),
        }
    }

    /// `update_database drop_protection=true|false`: `UpdateDatabase` setting
    /// `enable_drop_protection` (the only field in its update mask), then waits for the
    /// operation.
    async fn update_database(
        &mut self,
        step: &Step,
    ) -> Result<Result<Observation, Status>, String> {
        let protect = match step.opts.get("drop_protection").map(String::as_str) {
            Some("true") => true,
            Some("false") => false,
            other => return Err(format!("bad drop_protection {other:?}")),
        };
        let res = match self.t.set_drop_protection(&self.db, protect).await {
            Ok(op) => self.t.wait(op).await.map(|_| Observation::default()),
            Err(s) => Err(s),
        };
        Ok(res)
    }

    /// `GetOperation` on an operation saved by `ddl op=NAME`. Observes `counts: [1]` when it is
    /// found and done (`[0]` when not done); the operation and database names in an error message
    /// become `<op>` and `<db>`. With the `meta` flag it observes `counts: [done, failed,
    /// statements, commit_timestamps]` from the `UpdateDatabaseDdlMetadata`, and `counts: [-1]`
    /// when the `UpdateDatabaseDdl` request itself failed, so there is no operation.
    async fn get_operation(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        let label = &step.opts["op"];
        let name = self
            .ops
            .get(label)
            .ok_or_else(|| format!("unknown saved operation `{label}`"))?
            .clone();
        let meta = step.has_flag("meta");
        if name.is_empty() {
            if !meta {
                return Err(format!("the request behind operation `{label}` failed"));
            }
            return Ok(Ok(Observation {
                counts: Some(vec![-1]),
                ..Default::default()
            }));
        }
        let res = OperationsClient::new(self.t.chan())
            .get_operation(lro::GetOperationRequest { name: name.clone() })
            .await;
        Ok(match res {
            Ok(op) if meta => {
                let op = op.into_inner();
                let md = op
                    .metadata
                    .as_ref()
                    .map(|m| <da::UpdateDatabaseDdlMetadata as prost::Message>::decode(&*m.value))
                    .transpose()
                    .map_err(|e| format!("operation `{label}`: bad metadata: {e}"))?
                    .unwrap_or_default();
                let failed = matches!(op.result, Some(lro::operation::Result::Error(_)));
                Ok(Observation {
                    counts: Some(vec![
                        i64::from(op.done),
                        i64::from(failed),
                        md.statements.len() as i64,
                        md.commit_timestamps.len() as i64,
                    ]),
                    ..Default::default()
                })
            }
            Ok(op) => Ok(Observation {
                counts: Some(vec![i64::from(op.get_ref().done)]),
                ..Default::default()
            }),
            Err(s) => {
                let msg = s.message().replace(&name, "<op>").replace(&self.db, "<db>");
                Err(Status::new(s.code(), msg))
            }
        })
    }

    /// Pages through `ListDatabaseOperations` on the instance (`longrunning`: `ListOperations` on
    /// `<db>/operations`) and observes, as `counts: [n]`, how many of the operations saved by
    /// `ddl op=NAME` it lists. Only saved operations count: on spanbolt a case database is a clone,
    /// so it has no CreateDatabase operation of its own.
    /// Pages through `ListDatabaseRoles` on the case database. Observes one row per role, its
    /// name without the `<database>/databaseRoles/` prefix.
    async fn list_database_roles(&mut self) -> Result<Observation, Status> {
        let prefix = format!("{}/databaseRoles/", self.db);
        let mut rows = Vec::new();
        let mut page_token = String::new();
        for _ in 0..10_000 {
            let r = self
                .t
                .db_admin()
                .list_database_roles(da::ListDatabaseRolesRequest {
                    parent: self.db.clone(),
                    page_token: page_token.clone(),
                    ..Default::default()
                })
                .await?
                .into_inner();
            rows.extend(r.database_roles.into_iter().map(|role| {
                let name = role.name.strip_prefix(&prefix).unwrap_or(&role.name);
                Json::Array(vec![Json::String(name.to_string())])
            }));
            if r.next_page_token.is_empty() {
                break;
            }
            page_token = r.next_page_token;
        }
        Ok(Observation {
            columns: Some("name STRING".into()),
            rows,
            ..Default::default()
        })
    }

    async fn list_saved_operations(
        &mut self,
        longrunning: bool,
    ) -> Result<Result<Observation, Status>, String> {
        let instance = self
            .db
            .split("/databases/")
            .next()
            .unwrap_or_default()
            .to_string();
        let mut found = 0i64;
        let mut page_token = String::new();
        for _ in 0..10_000 {
            let resp = if longrunning {
                let req = lro::ListOperationsRequest {
                    name: format!("{}/operations", self.db),
                    page_token: page_token.clone(),
                    ..Default::default()
                };
                OperationsClient::new(self.t.chan())
                    .list_operations(req)
                    .await
                    .map(|r| {
                        let r = r.into_inner();
                        (r.operations, r.next_page_token)
                    })
            } else {
                let req = da::ListDatabaseOperationsRequest {
                    parent: instance.clone(),
                    page_token: page_token.clone(),
                    ..Default::default()
                };
                self.t
                    .db_admin()
                    .list_database_operations(req)
                    .await
                    .map(|r| {
                        let r = r.into_inner();
                        (r.operations, r.next_page_token)
                    })
            };
            let (operations, next) = match resp {
                Ok(r) => r,
                // The database's name, like get_operation's, as `<db>`.
                Err(s) => {
                    let msg = s.message().replace(&self.db, "<db>");
                    return Ok(Err(Status::new(s.code(), msg)));
                }
            };
            found += operations
                .iter()
                .filter(|o| self.ops.values().any(|n| *n == o.name))
                .count() as i64;
            if next.is_empty() {
                break;
            }
            page_token = next;
        }
        Ok(Ok(Observation {
            counts: Some(vec![found]),
            ..Default::default()
        }))
    }

    fn named_session(&self, label: &str) -> Result<String, String> {
        self.named_sessions
            .get(label)
            .cloned()
            .ok_or_else(|| format!("unknown session `{label}`"))
    }

    /// Sleeps for the step's `wait=DURATION`, if any.
    async fn wait(step: &Step) -> Result<(), String> {
        if let Some(w) = step.opts.get("wait") {
            let d = parse_duration(w)?;
            let d = Duration::new(d.seconds.max(0) as u64, d.nanos.max(0) as u32);
            tokio::time::sleep(d).await;
        }
        Ok(())
    }

    /// A saved session's name in an error message becomes `<session>`, the database's `<db>`.
    fn session_status(&self, s: Status, saved: Option<&str>) -> Status {
        let mask = |text: &str| {
            let text = match saved {
                Some(name) => text.replace(name, "<session>"),
                None => text.to_string(),
            };
            text.replace(&self.db, "<db>")
        };
        // The `ResourceInfo` trailer names the session too.
        let mut metadata = tonic::metadata::MetadataMap::new();
        if let Some(info) = s
            .metadata()
            .get_bin(crate::observe::RESOURCE_INFO_TRAILER)
            .and_then(|v| v.to_bytes().ok())
            .and_then(|b| spanbolt_proto::google::rpc::ResourceInfo::decode(&*b).ok())
        {
            let info = spanbolt_proto::google::rpc::ResourceInfo {
                resource_name: mask(&info.resource_name),
                description: mask(&info.description),
                ..info
            };
            metadata.insert_bin(
                crate::observe::RESOURCE_INFO_TRAILER,
                tonic::metadata::MetadataValue::from_bytes(&info.encode_to_vec()),
            );
        }
        // So do the status details.
        let details = spanbolt_proto::google::rpc::Status::decode(s.details())
            .ok()
            .filter(|st| !st.details.is_empty())
            .map(|mut st| {
                for a in &mut st.details {
                    if let Ok(i) = spanbolt_proto::google::rpc::ResourceInfo::decode(&*a.value)
                        && a.type_url.ends_with("/google.rpc.ResourceInfo")
                    {
                        let i = spanbolt_proto::google::rpc::ResourceInfo {
                            resource_name: mask(&i.resource_name),
                            description: mask(&i.description),
                            ..i
                        };
                        a.value = i.encode_to_vec();
                    }
                }
                st.message = mask(&st.message);
                st.encode_to_vec()
            });
        match details {
            Some(d) => {
                Status::with_details_and_metadata(s.code(), mask(s.message()), d.into(), metadata)
            }
            None => Status::with_metadata(s.code(), mask(s.message()), metadata),
        }
    }

    /// `name=TEXT` of a database step, else the case database. In TEXT `<db>` stands for the
    /// case database, `<instance>` for its instance (`projects/P/instances/I`) and `<project>` for
    /// its project (`projects/P`).
    fn database_name(&self, step: &Step) -> String {
        let instance = self
            .db
            .split_once("/databases/")
            .map_or(self.db.as_str(), |(i, _)| i);
        step.opts.get("name").map_or_else(
            || self.db.clone(),
            |n| {
                n.replace("<db>", &self.db)
                    .replace("<instance>", instance)
                    .replace(
                        "<project>",
                        instance.split_once("/instances/").map_or("", |(p, _)| p),
                    )
            },
        )
    }

    /// `create_session session=NAME [multiplexed]`: CreateSession, saving the name under NAME.
    async fn create_named_session(
        &mut self,
        step: &Step,
    ) -> Result<Result<Observation, Status>, String> {
        let label = step.opts["session"].clone();
        let req = pb::CreateSessionRequest {
            database: self.db.clone(),
            session: Some(pb::Session {
                multiplexed: step.has_flag("multiplexed"),
                ..Default::default()
            }),
        };
        Ok(match self.t.spanner().create_session(req).await {
            Ok(r) => {
                let name = r.into_inner().name;
                self.sessions.push(name.clone());
                self.named_sessions.insert(label, name);
                Ok(Observation::default())
            }
            Err(s) => Err(s),
        })
    }

    /// `counts: [1]` when the session's `approximate_last_use_time` is at least half a second
    /// after its `create_time` (it has moved with use), else `[0]`. A coarse comparison: the
    /// targets report these times at different resolutions.
    fn last_use_observation(s: &pb::Session) -> Observation {
        let micros = |t: &Option<prost_types::Timestamp>| {
            t.as_ref()
                .map_or(0, |t| t.seconds * 1_000_000 + i64::from(t.nanos) / 1000)
        };
        let advanced = micros(&s.approximate_last_use_time) - micros(&s.create_time) >= 500_000;
        Observation {
            counts: Some(vec![i64::from(advanced)]),
            ..Default::default()
        }
    }

    /// `get_session session=NAME [wait=DURATION]`: GetSession (itself a use of the session),
    /// observed as in `last_use_observation`.
    async fn get_session(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        let name = self.named_session(&step.opts["session"])?;
        Self::wait(step).await?;
        let req = pb::GetSessionRequest { name: name.clone() };
        Ok(match self.t.spanner().get_session(req).await {
            Ok(r) => Ok(Self::last_use_observation(&r.into_inner())),
            Err(s) => Err(self.session_status(s, Some(&name))),
        })
    }

    /// `session_last_use session=NAME [wait=DURATION]`: finds the session in ListSessions (which
    /// does not count as a use) and observes it as in `last_use_observation`; `counts: [-1]` when
    /// it is not listed.
    async fn session_last_use(
        &mut self,
        step: &Step,
    ) -> Result<Result<Observation, Status>, String> {
        let name = self.named_session(&step.opts["session"])?;
        Self::wait(step).await?;
        let mut page_token = String::new();
        for _ in 0..1000 {
            let req = pb::ListSessionsRequest {
                database: self.db.clone(),
                page_size: 0,
                page_token: page_token.clone(),
                filter: String::new(),
            };
            let resp = match self.t.spanner().list_sessions(req).await {
                Ok(r) => r.into_inner(),
                Err(s) => return Ok(Err(s)),
            };
            if let Some(s) = resp.sessions.iter().find(|s| s.name == name) {
                return Ok(Ok(Self::last_use_observation(s)));
            }
            if resp.next_page_token.is_empty() {
                break;
            }
            page_token = resp.next_page_token;
        }
        Ok(Ok(Observation {
            counts: Some(vec![-1]),
            ..Default::default()
        }))
    }

    /// `delete_session session=NAME` (a saved session) or `delete_session name=TEXT` (a literal
    /// name in which `<db>` stands for the case database).
    async fn delete_session(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        let (name, saved) = match (step.opts.get("session"), step.opts.get("name")) {
            (Some(label), _) => (self.named_session(label)?, true),
            (None, Some(text)) => (text.replace("<db>", &self.db), false),
            (None, None) => return Err("`delete_session` needs session= or name=".into()),
        };
        let req = pb::DeleteSessionRequest { name: name.clone() };
        Ok(match self.t.spanner().delete_session(req).await {
            Ok(_) => Ok(Observation::default()),
            Err(s) => Err(self.session_status(s, saved.then_some(name.as_str()))),
        })
    }

    /// Creates `create=K` sessions, then pages through ListSessions with `page_size=N`; observes
    /// the size of each page as `counts:`.
    async fn list_sessions(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        let opt = |k: &str| -> Result<i32, String> {
            step.opts
                .get(k)
                .map_or(Ok(0), |v| v.parse().map_err(|_| format!("bad {k}={v}")))
        };
        let (create, page_size) = (opt("create")?, opt("page_size")?);
        for _ in 0..create {
            match Self::create_session(self.t, &self.db).await {
                Ok(s) => self.sessions.push(s),
                Err(s) => return Ok(Err(s)),
            }
        }
        let mut counts = Vec::new();
        let mut page_token = String::new();
        loop {
            let req = pb::ListSessionsRequest {
                database: self.db.clone(),
                page_size,
                page_token: page_token.clone(),
                filter: String::new(),
            };
            let resp = match self.t.spanner().list_sessions(req).await {
                Ok(r) => r.into_inner(),
                Err(s) => return Ok(Err(s)),
            };
            counts.push(resp.sessions.len() as i64);
            if resp.next_page_token.is_empty() || counts.len() > 1000 {
                break;
            }
            page_token = resp.next_page_token;
        }
        Ok(Ok(Observation {
            counts: Some(counts),
            ..Default::default()
        }))
    }

    async fn dml(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        if let Some(name) = step.txn() {
            let txn = self
                .txns
                .get_mut(name)
                .ok_or_else(|| format!("no open transaction `{name}`"))?;
            txn.seqno += 1;
            let (session, id, seqno) = (txn.session.clone(), txn.id.clone(), txn.seqno);
            let req = self.sql_request(step, session, Selector::Id(id), seqno)?;
            return Ok(crate::deep::execute_sql(self.t.chan(), req)
                .await
                .map(|r| sql_obs_of(&r.into_inner(), false, step)));
        }
        let session = self.session.clone();
        let id = match self.begin(&session, rw_options(step)).await {
            Ok(id) => id,
            Err(s) => return Ok(Err(s)),
        };
        let req = self.sql_request(step, session.clone(), Selector::Id(id.clone()), 1)?;
        let obs = match crate::deep::execute_sql(self.t.chan(), req).await {
            Ok(r) => sql_obs_of(&r.into_inner(), false, step),
            Err(s) => {
                self.rollback_id(&session, id).await;
                return Ok(Err(s));
            }
        };
        Ok(match self.commit_id(&session, id, Vec::new(), None).await {
            Ok(r) => {
                self.save_ts(step, &r);
                Ok(obs)
            }
            Err(s) => Err(s),
        })
    }

    /// `batch_write [exclude_txn] [save=TS]:` sends one `BatchWrite` with the body's mutation
    /// groups and observes one row per group, `[index, "CODE"]`, sorted by index: how a server
    /// splits the groups into responses is its own choice, so only each group's status counts.
    /// `save=TS` keeps the latest commit timestamp of a successful response.
    async fn batch_write(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        let mut mutation_groups = Vec::new();
        for group in crate::case::mutation_groups(&step.body)? {
            let mutations = group.iter().map(mutation).collect::<Result<_, _>>()?;
            mutation_groups.push(pb::batch_write_request::MutationGroup { mutations });
        }
        let req = pb::BatchWriteRequest {
            session: self.session.clone(),
            mutation_groups,
            exclude_txn_from_change_streams: step.has_flag("exclude_txn"),
            ..Default::default()
        };
        let mut stream = match self.t.spanner().batch_write(req).await {
            Ok(r) => r.into_inner(),
            Err(s) => return Ok(Err(s)),
        };
        let mut responses = Vec::new();
        loop {
            match stream.message().await {
                Ok(Some(r)) => responses.push(r),
                Ok(None) => break,
                Err(s) => return Ok(Err(s)),
            }
        }
        let (obs, latest) = observe_batch_write(responses);
        if let (Some(name), Some(ts)) = (step.opts.get("save"), latest) {
            self.timestamps.insert(name.clone(), ts);
        }
        Ok(Ok(obs))
    }

    /// `partition_query [txn=NAME] [bound=]:` sends `PartitionQuery` with the SQL and params, in
    /// the read-only transaction `NAME` or one it begins inline, and observes `counts: [1]` when
    /// it returns at least one partition (`[0]` for none): the number is the server's choice.
    async fn partition_query(
        &mut self,
        step: &Step,
    ) -> Result<Result<Observation, Status>, String> {
        let (session, selector) = match step.txn() {
            Some(name) => {
                let txn = self
                    .txns
                    .get(name)
                    .ok_or_else(|| format!("no open transaction `{name}`"))?;
                (txn.session.clone(), Selector::Id(txn.id.clone()))
            }
            None => (
                self.session.clone(),
                Selector::Begin(ro_options(self.bound(step)?, step)),
            ),
        };
        let (params, param_types) = self.params(step)?;
        let req = pb::PartitionQueryRequest {
            session,
            transaction: Some(pb::TransactionSelector {
                selector: Some(selector),
            }),
            sql: step.sql(),
            params: (!params.fields.is_empty()).then_some(params),
            param_types,
            ..Default::default()
        };
        Ok(self
            .t
            .spanner()
            .partition_query(req)
            .await
            .map(|r| Observation {
                counts: Some(vec![i64::from(!r.get_ref().partitions.is_empty())]),
                ..Default::default()
            }))
    }

    async fn batch(&mut self, step: &Step) -> Result<Result<Observation, Status>, String> {
        let statements = split_statements(&step.body)
            .into_iter()
            .map(|sql| pb::execute_batch_dml_request::Statement {
                sql,
                ..Default::default()
            })
            .collect();
        let (session, id, seqno, auto) = match step.txn() {
            Some(name) => {
                let txn = self
                    .txns
                    .get_mut(name)
                    .ok_or_else(|| format!("no open transaction `{name}`"))?;
                txn.seqno += 1;
                (txn.session.clone(), txn.id.clone(), txn.seqno, false)
            }
            None => {
                let session = self.session.clone();
                match self.begin(&session, rw_options(step)).await {
                    Ok(id) => (session, id, 1, true),
                    Err(s) => return Ok(Err(s)),
                }
            }
        };
        let req = pb::ExecuteBatchDmlRequest {
            session: session.clone(),
            transaction: Some(pb::TransactionSelector {
                selector: Some(Selector::Id(id.clone())),
            }),
            statements,
            seqno,
            ..Default::default()
        };
        let resp = match self.t.spanner().execute_batch_dml(req).await {
            Ok(r) => r.into_inner(),
            Err(s) => {
                if auto {
                    self.rollback_id(&session, id).await;
                }
                return Ok(Err(s));
            }
        };
        let counts = resp
            .result_sets
            .iter()
            .map(|rs| obs_of(rs, false).count.unwrap_or(-1))
            .collect();
        let mut obs = Observation {
            counts: Some(counts),
            ..Default::default()
        };
        let failed = resp.status.as_ref().is_some_and(|s| s.code != 0);
        if let Some(st) = resp.status.as_ref().filter(|s| s.code != 0) {
            let e = Observation::error(crate::observe::code_name(Code::from(st.code)), &st.message);
            obs.error = e.error;
            obs.message = e.message;
        }
        if auto {
            if failed {
                self.rollback_id(&session, id).await;
            } else if let Err(s) = self.commit_id(&session, id, Vec::new(), None).await {
                return Ok(Err(s));
            }
        }
        Ok(Ok(obs))
    }
}

/// A `batch_write` step's observation, one row `[index, "CODE"]` per mutation group sorted by
/// index (which groups share a response is the server's choice), and the latest commit timestamp
/// of a successful response.
fn observe_batch_write(responses: Vec<pb::BatchWriteResponse>) -> (Observation, Option<Timestamp>) {
    let mut latest: Option<Timestamp> = None;
    let mut groups = Vec::new();
    for r in &responses {
        let code = r.status.as_ref().map_or(0, |s| s.code);
        if code == 0
            && let Some(ts) = r.commit_timestamp
            && latest.is_none_or(|l| (ts.seconds, ts.nanos) > (l.seconds, l.nanos))
        {
            latest = Some(ts);
        }
        groups.extend(r.indexes.iter().map(|&i| (i, code)));
    }
    groups.sort_unstable();
    let rows = groups
        .into_iter()
        .map(|(i, code)| serde_json::json!([i, crate::observe::code_name(Code::from(code))]))
        .collect();
    let obs = Observation {
        rows,
        ..Default::default()
    };
    (obs, latest)
}

fn cols(step: &Step) -> Vec<String> {
    step.opts
        .get("cols")
        .map(|c| c.split(',').map(|s| s.trim().to_string()).collect())
        .unwrap_or_default()
}

/// The step's mutations: one for a write or delete, one per line for `send` and `ack`.
/// A `send` step's `deliver_time`: RFC 3339, or `now`, `now+2s`, `now-1h` from the harness's clock
/// when the step is built (a mutation reaches the server only when its transaction commits).
fn deliver_time(t: &str) -> Result<prost_types::Timestamp, String> {
    let Some(offset) = t.strip_prefix("now") else {
        return parse_rfc3339(t);
    };
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    let mut nanos = i128::from(d.as_secs() as i64) * 1_000_000_000 + i128::from(d.subsec_nanos());
    if !offset.is_empty() {
        let o = parse_duration(&offset[1..])?;
        let o = i128::from(o.seconds) * 1_000_000_000 + i128::from(o.nanos);
        nanos += match offset.as_bytes()[0] {
            b'+' => o,
            b'-' => -o,
            _ => return Err(format!("deliver_time `{t}`: expected now, now+D or now-D")),
        };
    }
    Ok(prost_types::Timestamp {
        seconds: nanos.div_euclid(1_000_000_000) as i64,
        nanos: nanos.rem_euclid(1_000_000_000) as i32,
    })
}

fn mutations(step: &Step) -> Result<Vec<pb::Mutation>, String> {
    use pb::mutation::Operation as Op;
    let queue = step.table.clone().unwrap_or_default();
    let lines = step.body.iter().map(|l| l.trim()).filter(|l| !l.is_empty());
    let one = |op| pb::Mutation {
        operation: Some(op),
    };
    match &step.verb {
        Verb::Send => {
            let deliver_time = match step.opts.get("deliver_time") {
                Some(t) => Some(deliver_time(t)?),
                None => None,
            };
            lines
                .map(|line| {
                    let j: serde_json::Value =
                        serde_json::from_str(line).map_err(|e| format!("message `{line}`: {e}"))?;
                    let (key, payload) = match j.as_array().map(Vec::as_slice) {
                        Some([key, payload]) => {
                            (value::json_row(key)?, value::json_to_proto(payload))
                        }
                        _ => return Err(format!("message `{line}`: expected [[key...], payload]")),
                    };
                    Ok(one(Op::Send(pb::mutation::Send {
                        queue: queue.clone(),
                        key: Some(key),
                        deliver_time,
                        payload: Some(payload),
                    })))
                })
                .collect()
        }
        Verb::Ack => lines
            .map(|line| {
                let j: serde_json::Value =
                    serde_json::from_str(line).map_err(|e| format!("key `{line}`: {e}"))?;
                Ok(one(Op::Ack(pb::mutation::Ack {
                    queue: queue.clone(),
                    key: Some(value::json_row(&j)?),
                    ignore_not_found: step.flags.iter().any(|f| f == "ignore_not_found"),
                })))
            })
            .collect(),
        _ => Ok(vec![mutation(step)?]),
    }
}

/// `2026-01-01T00:00:00Z` (whole seconds).
fn parse_rfc3339(s: &str) -> Result<prost_types::Timestamp, String> {
    let seconds = value::parse_timestamp_secs(s).ok_or_else(|| format!("bad timestamp `{s}`"))?;
    Ok(prost_types::Timestamp { seconds, nanos: 0 })
}

fn mutation(step: &Step) -> Result<pb::Mutation, String> {
    use pb::mutation::Operation as Op;
    let table = step.table.clone().unwrap_or_default();
    let op = match &step.verb {
        Verb::Delete => Op::Delete(pb::mutation::Delete {
            table,
            key_set: Some(key_set(&step.body)?),
        }),
        Verb::Write(kind) => {
            let mut values = Vec::new();
            for line in step.body.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
                let j: serde_json::Value =
                    serde_json::from_str(line).map_err(|e| format!("row `{line}`: {e}"))?;
                values.push(value::json_row(&repeat(j)?)?);
            }
            let w = pb::mutation::Write {
                table,
                columns: cols(step),
                values,
            };
            match kind {
                WriteKind::Insert => Op::Insert(w),
                WriteKind::Update => Op::Update(w),
                WriteKind::InsertOrUpdate => Op::InsertOrUpdate(w),
                WriteKind::Replace => Op::Replace(w),
            }
        }
        _ => return Err("not a mutation".into()),
    };
    Ok(pb::Mutation {
        operation: Some(op),
    })
}

/// A mutation value `"$repeat(TEXT,N)"` is TEXT N times, for rows too large to write out
/// (`"$repeat(YWFh,4000000)"` is 12 MB of `a` in BYTES).
fn repeat(j: serde_json::Value) -> Result<serde_json::Value, String> {
    use serde_json::Value as J;
    Ok(match j {
        J::String(s) => match s.strip_prefix("$repeat(").and_then(|r| r.strip_suffix(')')) {
            Some(args) => {
                let (text, n) = args
                    .rsplit_once(',')
                    .ok_or_else(|| format!("`{s}`: expected $repeat(TEXT,N)"))?;
                let n: usize = n.trim().parse().map_err(|e| format!("`{s}`: {e}"))?;
                J::String(text.repeat(n))
            }
            None => J::String(s),
        },
        J::Array(a) => J::Array(a.into_iter().map(repeat).collect::<Result<_, _>>()?),
        other => other,
    })
}

/// Key set lines: `all`, `[k1, k2]`, or `range [a] .. [b]` with `..`, `..<`, `<..`, `<..<`.
pub fn key_set(body: &[String]) -> Result<pb::KeySet, String> {
    use pb::key_range::{EndKeyType, StartKeyType};
    let mut ks = pb::KeySet::default();
    let parse_key = |s: &str| -> Result<ListValue, String> {
        let j: serde_json::Value =
            serde_json::from_str(s.trim()).map_err(|e| format!("key `{s}`: {e}"))?;
        value::json_row(&j)
    };
    for line in body.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        if line == "all" {
            ks.all = true;
        } else if let Some(r) = line.strip_prefix("range ") {
            let (op, (start, end)) = [" <..< ", " <.. ", " ..< ", " .. "]
                .iter()
                .find_map(|op| r.split_once(op).map(|p| (op.trim(), p)))
                .ok_or_else(|| format!("bad range `{line}`"))?;
            let (start, end) = (parse_key(start)?, parse_key(end)?);
            let start_open = op.starts_with('<');
            let end_open = op.ends_with('<');
            ks.ranges.push(pb::KeyRange {
                start_key_type: Some(if start_open {
                    StartKeyType::StartOpen(start)
                } else {
                    StartKeyType::StartClosed(start)
                }),
                end_key_type: Some(if end_open {
                    EndKeyType::EndOpen(end)
                } else {
                    EndKeyType::EndClosed(end)
                }),
            });
        } else {
            ks.keys.push(parse_key(line)?);
        }
    }
    Ok(ks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclude_txn_flag() {
        let text = "schema:\n  CREATE TABLE T (k INT64) PRIMARY KEY (k)\n\ncase c\n\
                    insert T cols=k exclude_txn:\n  [1]\nbegin txn=w exclude_txn\n\
                    dml:\n  DELETE FROM T WHERE true\n";
        let cases = crate::case::parse(text, "x.case", 0).unwrap();
        let steps = &cases[0].steps;
        assert!(rw_options(&steps[0]).exclude_txn_from_change_streams);
        assert!(rw_options(&steps[1]).exclude_txn_from_change_streams);
        assert!(!rw_options(&steps[2]).exclude_txn_from_change_streams);
    }

    #[test]
    fn batch_write_groups() {
        let text = "schema:\n  CREATE TABLE T (k INT64, v STRING(MAX)) PRIMARY KEY (k)\n\ncase c\n\
                    batch_write exclude_txn save=B:\n  insert T cols=k,v\n  [1, \"a\"]\n  [2, \"b\"]\n\
                    \x20 delete T\n  [3]\n  group\n  replace T cols=k:\n  [4]\n";
        let cases = crate::case::parse(text, "x.case", 0).unwrap();
        let step = &cases[0].steps[0];
        assert_eq!(step.verb, Verb::BatchWrite);
        assert!(step.has_flag("exclude_txn"));
        let groups = crate::case::mutation_groups(&step.body).unwrap();
        assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1]);
        let m = mutation(&groups[0][0]).unwrap();
        let Some(pb::mutation::Operation::Insert(w)) = m.operation else {
            panic!("{m:?}")
        };
        assert_eq!(
            (w.table.as_str(), w.columns.len(), w.values.len()),
            ("T", 2, 2)
        );
        assert!(matches!(
            mutation(&groups[0][1]).unwrap().operation,
            Some(pb::mutation::Operation::Delete(_))
        ));
        for bad in [
            "batch_write:\n  [1]\n",
            "batch_write:\n  group\n",
            "batch_write:\n  insert T cols=k\n",
            "batch_write:\n  insert T cols=k txn=w\n  [1]\n",
        ] {
            let text = format!("case c\n{bad}");
            assert!(crate::case::parse(&text, "x.case", 0).is_err(), "{bad}");
        }
    }

    #[test]
    fn batch_write_responses_by_shape() {
        let ts = |seconds| Some(Timestamp { seconds, nanos: 0 });
        let status = |code| {
            Some(spanbolt_proto::google::rpc::Status {
                code,
                ..Default::default()
            })
        };
        let responses = vec![
            pb::BatchWriteResponse {
                indexes: vec![2],
                status: status(6),
                commit_timestamp: None,
            },
            pb::BatchWriteResponse {
                indexes: vec![0, 1],
                status: status(0),
                commit_timestamp: ts(7),
            },
        ];
        let obs = observe_batch_write(responses);
        assert_eq!(
            obs.0.rows,
            [
                serde_json::json!([0, "OK"]),
                serde_json::json!([1, "OK"]),
                serde_json::json!([2, "ALREADY_EXISTS"])
            ]
        );
        assert_eq!(obs.1, ts(7));
    }

    #[test]
    fn create_requests_by_dialect() {
        let schema = vec!["CREATE TABLE t (id bigint PRIMARY KEY)".to_string()];
        let (create, ddl) = create_requests(
            INSTANCE,
            "x/databases/c1",
            "c1",
            Dialect::GoogleSql,
            &schema,
            Some(b"d"),
        );
        assert_eq!(create.create_statement, "CREATE DATABASE `c1`");
        assert_eq!(create.extra_statements, schema);
        assert_eq!(create.database_dialect, 0);
        assert_eq!(create.proto_descriptors, b"d");
        assert!(ddl.is_none());

        let (create, ddl) = create_requests(
            INSTANCE,
            "x/databases/c1",
            "c1",
            Dialect::PostgreSql,
            &schema,
            Some(b"d"),
        );
        assert_eq!(create.create_statement, "CREATE DATABASE \"c1\"");
        assert!(create.extra_statements.is_empty());
        assert!(create.proto_descriptors.is_empty());
        assert_eq!(
            create.database_dialect,
            da::DatabaseDialect::Postgresql as i32
        );
        let ddl = ddl.unwrap_or_else(|| panic!("no schema DDL"));
        assert_eq!(ddl.database, "x/databases/c1");
        assert_eq!(ddl.statements, schema);
        assert_eq!(ddl.proto_descriptors, b"d");

        let (_, ddl) = create_requests(INSTANCE, "x", "c1", Dialect::PostgreSql, &[], None);
        assert!(ddl.is_none(), "no UpdateDatabaseDdl without a schema");
    }

    #[test]
    fn key_sets() {
        let body: Vec<String> = ["[1, \"a\"]", "range [1] ..< [5]", "range [] <.. [\"x\"]"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let ks = key_set(&body).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ks.keys.len(), 1);
        assert!(matches!(
            ks.ranges[0].end_key_type,
            Some(pb::key_range::EndKeyType::EndOpen(_))
        ));
        assert!(matches!(
            ks.ranges[1].start_key_type,
            Some(pb::key_range::StartKeyType::StartOpen(_))
        ));
        assert!(!ks.all);
    }

    #[test]
    fn oracle_db_names_fit_and_differ_per_run() {
        let now = Duration::from_secs(1_795_553_832);
        let a = oracle_db_prefix(now, 100);
        let b = oracle_db_prefix(now, 101);
        assert!(a.starts_with("spanbolt-oracle-1124"), "{a}");
        assert_ne!(a, b);
        // Spanner allows database ids of at most 30 characters.
        assert!(format!("{a}99999").len() <= 30, "{a}");
    }

    #[test]
    fn durations() {
        let d = parse_duration("1500ms").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((d.seconds, d.nanos), (1, 500_000_000));
        assert!(parse_duration("10").is_err());
    }

    #[test]
    fn transient_setup_errors_retry_only_transient_codes() {
        for code in [
            Code::Cancelled,
            Code::Unavailable,
            Code::DeadlineExceeded,
            Code::Aborted,
        ] {
            let err = SetupError::status("CreateSession", &Status::new(code, "transient"));
            assert!(is_transient_setup_error(&err), "{code:?}");
        }
        for code in [
            Code::InvalidArgument,
            Code::FailedPrecondition,
            Code::PermissionDenied,
        ] {
            let err = SetupError::status("CreateDatabase", &Status::new(code, "permanent"));
            assert!(!is_transient_setup_error(&err), "{code:?}");
        }
        assert!(!is_transient_setup_error(&SetupError::harness("bad case")));
        let reset = Status::new(Code::Unknown, "transport error");
        assert!(is_transient_setup_error(&SetupError::status(
            "CreateDatabase",
            &reset
        )));
        let unknown = Status::new(Code::Unknown, "boom");
        assert!(!is_transient_setup_error(&SetupError::status(
            "CreateDatabase",
            &unknown
        )));
    }

    #[test]
    fn unauthenticated_in_setup_or_steps() {
        let refused = Status::new(Code::Unauthenticated, "expired");
        let run = |setup, steps| CaseRun { setup, steps };
        assert!(unauthenticated(&run(
            Err(SetupError::status("CreateDatabase", &refused)),
            vec![]
        )));
        assert!(unauthenticated(&run(
            Ok(()),
            vec![
                Ok(Observation::default()),
                Ok(Observation::from_status(&refused))
            ]
        )));
        let denied = Status::new(Code::PermissionDenied, "no");
        assert!(!unauthenticated(&run(
            Ok(()),
            vec![
                Ok(Observation::from_status(&denied)),
                Err("bad case".into())
            ]
        )));
        assert!(!unauthenticated(&run(
            Err(SetupError::status("CreateDatabase", &denied)),
            vec![]
        )));
    }

    #[test]
    fn cancelled_by_transport_only_for_the_clients_own_cancel() {
        let run = |s: Status| CaseRun {
            setup: Ok(()),
            steps: vec![Ok(Observation::default()), Ok(Observation::from_status(&s))],
        };
        assert!(cancelled_by_transport(&run(Status::new(
            Code::Cancelled,
            "operation was canceled"
        ))));
        assert!(!cancelled_by_transport(&run(Status::new(
            Code::Cancelled,
            "Query was cancelled by the client"
        ))));
        assert!(!cancelled_by_transport(&run(Status::new(
            Code::NotFound,
            "operation was canceled"
        ))));
    }

    #[test]
    fn aborted_for_retry_only_for_spanners_plain_abort() {
        let run = |s: Status| CaseRun {
            setup: Ok(()),
            steps: vec![Ok(Observation::from_status(&s)), Ok(Observation::default())],
        };
        assert!(aborted_for_retry(&run(Status::new(
            Code::Aborted,
            "Transaction was aborted."
        ))));
        assert!(!aborted_for_retry(&run(Status::new(
            Code::Aborted,
            "Transaction 1 aborted due to active transaction 2. The emulator only supports one transaction at a time."
        ))));
        assert!(!aborted_for_retry(&run(Status::new(
            Code::FailedPrecondition,
            "Transaction was aborted."
        ))));
    }
}
