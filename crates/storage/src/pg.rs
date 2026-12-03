//! The seam to PostgreSQL-dialect DDL. `spanner_pg` (in the GoogleSQL shim, behind the SQL
//! engine) translates PostgreSQL DDL into the schema model and prints it back, so the server and
//! snapshots reach it through the implementation the engine registers here.

use std::sync::{Arc, RwLock};

use spanbolt_ddl::{Schema, Statement};

use crate::error::{Code, Error, Result};

pub trait PgDdl: Send + Sync {
    /// The database id a PostgreSQL `CREATE DATABASE` names (empty for any other statement).
    fn database_id(&self, create_statement: &str) -> Result<String>;
    /// Whether one PostgreSQL DDL statement translates, independent of any schema, with Cloud
    /// Spanner's rules and errors (it rejects the request for a statement that doesn't).
    fn check_syntax(&self, sql: &str) -> Result<()>;
    /// One PostgreSQL DDL statement as a statement of the schema model, against `schema`, with
    /// the emulator's rules and errors when `emulator_compat`, else Cloud Spanner's.
    fn statement(&self, schema: &Schema, sql: &str, emulator_compat: bool) -> Result<Statement>;
    /// After `stmt` applied to `schema`: hands out the oids of the objects it created.
    fn after_apply(&self, _schema: &mut Schema, _stmt: &Statement) {}
    /// After the last statement of a DDL batch applied: hands out the oids Cloud Spanner gives a
    /// batch's objects only once the batch is done.
    fn after_batch(&self, _schema: &mut Schema) {}
    /// GetDatabaseDdl: the emulator's form with `emulator_compat`, else production's.
    fn get_ddl(
        &self,
        schema: &Schema,
        emulator_compat: bool,
        database_id: &str,
    ) -> Result<Vec<String>>;
    /// A schema as snapshots store it, and back.
    fn encode(&self, schema: &Schema) -> Vec<u8>;
    fn decode(&self, bytes: &[u8]) -> Result<Schema>;
}

static PG_DDL: RwLock<Option<Arc<dyn PgDdl>>> = RwLock::new(None);

/// Registers the process-wide implementation (`None` unregisters it).
pub fn set_pg_ddl(p: Option<Arc<dyn PgDdl>>) {
    if let Ok(mut g) = PG_DDL.write() {
        *g = p;
    }
}

/// The registered implementation, or UNIMPLEMENTED without the SQL engine.
pub fn pg_ddl() -> Result<Arc<dyn PgDdl>> {
    PG_DDL.read().ok().and_then(|g| g.clone()).ok_or_else(|| {
        Error::new(
            Code::Unimplemented,
            "The PostgreSQL dialect requires the SQL engine",
        )
    })
}
