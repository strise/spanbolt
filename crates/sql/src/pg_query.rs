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

/// Production C-escapes a PostgreSQL error that spans lines (`column \"nope\" does not
/// exist\nHint: ...`, backslashes and all); the emulator returns it as the translator words it.
fn prod_message(mut e: Error, emulator: bool) -> Error {
    // A numeric literal spanner_pg folds and its numeric parser refuses (Infinity) is refused by
    // production's own parser first.
    if !emulator
        && e.message.contains("pg_numeric_parse.cc")
        && let Some(text) = e
            .message
            .split_once("Invalid NUMERIC value: ")
            .map(|(_, t)| t.strip_suffix('.').unwrap_or(t))
        && let Some(m) = spanbolt_storage::pg_numeric::prod_invalid_character(text)
    {
        return Error::invalid_argument(m);
    }
    if !emulator {
        e.message = prod_multiline(&e.message);
    }
    e
}

/// Production's form of a PostgreSQL error message: C-escaped when it spans lines.
pub(crate) fn prod_multiline(message: &str) -> String {
    if !message.contains('\n') {
        return message.to_string();
    }
    let mut out = String::with_capacity(message.len() + 8);
    for c in message.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' | '\'' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03o}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The catalog gives the translator the database's own tables only; PostgreSQL's
/// information_schema and pg_catalog views come later (#231).
fn system_relation(e: Error) -> Error {
    let m = &e.message;
    for schema in ["information_schema", "pg_catalog"] {
        if let Some(rest) = m.strip_prefix(&format!("relation \"{schema}."))
            && let Some((name, _)) = rest.split_once('"')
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
        .map_err(|e| system_relation(prod_message(map_error(e), cat.emulator_compat)))?;
    googlesql_sys::with_stack_for(sql.len(), || {
        crate::limits::check(&bytes, cat.emulator_compat)
    })?;
    googlesql_sys::decode_statement_within(&bytes, googlesql_sys::deep::MAX.types)
        .map_err(crate::analyze::map_error)
}
