//! PostgreSQL-dialect queries and DML. `spanner_pg` (linked into the shim) translates each
//! statement to a GoogleSQL resolved AST over the database's catalog, the way the emulator does,
//! and the Rust planner runs it like any GoogleSQL statement.

use googlesql_sys::proto::AnyResolvedStatementProto;
use spanbolt_storage::{Code, Error, Result};

use crate::catalog::SqlCatalog;

/// Maps a translator status. The shim already applies the emulator's
/// `MapSpangresQueryErrorToSpannerError`, so codes pass through.
fn map_error(e: googlesql_sys::AnalyzeError) -> Error {
    let code = match e.code {
        12 => Code::Unimplemented,
        13 => Code::Internal,
        14 => Code::Unavailable,
        _ => Code::InvalidArgument,
    };
    // RET_CHECK messages name the source file; ours sits in Bazel's external repository.
    let message = e
        .message
        .replace("external/+http_archive+spanner_emulator/", "");
    Error::new(code, message)
}

/// The catalog leaves out the system relations spanbolt doesn't serve yet (those with `oid`
/// columns, `catalog::pg_served`); the ones this mode doesn't have at all keep the translator's
/// "does not exist".
fn system_relation(e: Error, emulator_compat: bool) -> Error {
    let m = &e.message;
    for schema in ["information_schema", "pg_catalog"] {
        if let Some(rest) = m.strip_prefix(&format!("relation \"{schema}."))
            && let Some((name, _)) = rest.split_once('"')
            && crate::catalog::pg_info_tables(emulator_compat)
                .iter()
                .any(|t| t.key() == format!("{schema}.{name}"))
        {
            return crate::types::unimplemented(format!("The PostgreSQL view {schema}.{name}"));
        }
    }
    e
}

/// Translates one PostgreSQL statement to a resolved AST.
pub fn statement(cat: &SqlCatalog, sql: &str, params: &str) -> Result<AnyResolvedStatementProto> {
    let bytes = cat
        .gsql
        .analyze_pg_raw(sql, params)
        .map_err(|e| system_relation(map_error(e), cat.emulator_compat))?;
    googlesql_sys::with_stack_for(sql.len(), || {
        crate::limits::check(&bytes, cat.emulator_compat)
    })?;
    googlesql_sys::decode_statement_within(&bytes, googlesql_sys::deep::MAX.types)
        .map_err(crate::analyze::map_error)
}
