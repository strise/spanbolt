//! Calls the GoogleSQL analyser and maps its errors to Spanner's status codes.

use googlesql_sys::proto::any_resolved_statement_proto::Node as StmtNode;
use googlesql_sys::proto::{AnyResolvedStatementProto, ResolvedQueryStmtProto};
use spanbolt_storage::{Code, Error, Result};

use crate::catalog::SqlCatalog;

pub(crate) fn map_error(e: googlesql_sys::AnalyzeError) -> Error {
    // absl status codes share gRPC numbering.
    let code = match e.code {
        5 => Code::NotFound,
        6 => Code::AlreadyExists,
        8 => Code::ResourceExhausted,
        9 => Code::FailedPrecondition,
        11 => Code::OutOfRange,
        12 => Code::Unimplemented,
        13 => Code::Internal,
        _ => Code::InvalidArgument,
    };
    // The emulator words a missing parameter binding this way.
    if let Some(rest) = e.message.strip_prefix("Query parameter '")
        && let Some((name, tail)) = rest.split_once('\'')
        && tail.starts_with(" not found")
    {
        return Error::invalid_argument(format!("Incomplete query parameters {name}"));
    }
    // Spanner and the emulator suggest no table or function for one that isn't found.
    if (e.message.starts_with("Table not found: ") || e.message.starts_with("Function not found: "))
        && let Some(at) = e.message.find("; Did you mean ")
        && let Some(q) = e.message[at..].find('?')
    {
        let mut message = e.message.clone();
        message.replace_range(at..at + q + 1, "");
        return Error::new(code, message);
    }
    Error::new(code, e.message)
}

/// Analyses one statement and checks it against Spanner's query size limits. Its sequence calls
/// become marker parameters (`crate::seq_calls`) and must name sequences of `sequences` (`None`:
/// not checked, for a schema expression, whose catalog lacks them; DDL checked them). A schema
/// expression of a PostgreSQL database (`sequences` of that dialect, or `None`: DDL accepted it)
/// may name its sequence with a string, as the translated `nextval('seq')` does.
pub fn statement(
    cat: &SqlCatalog,
    sql: &str,
    params: &str,
    sequences: Option<&spanbolt_ddl::Schema>,
) -> Result<AnyResolvedStatementProto> {
    crate::limits::check_query_string(sql)?;
    if cat.schema.dialect == spanbolt_ddl::Dialect::PostgreSql {
        return crate::pg_query::statement(cat, sql, params);
    }
    let strings = sequences.is_none_or(|s| s.dialect == spanbolt_ddl::Dialect::PostgreSql);
    let rewritten = crate::seq_calls::rewrite(sql, strings);
    let (text, params) = match &rewritten {
        Some(r) => (r.sql.as_str(), declare_markers(params, &r.calls)),
        None => (sql, params.to_string()),
    };
    let missing = match (&rewritten, sequences) {
        (Some(r), Some(schema)) => {
            crate::seq_calls::missing(sql, &r.calls, schema, !cat.emulator_compat)
        }
        _ => None,
    };
    let bytes = match cat.gsql.analyze_raw(text, &params) {
        Ok(bytes) => match missing {
            Some((_, e)) => return Err(e),
            None => bytes,
        },
        Err(e) => {
            let e = map_error(e);
            // The analyser resolves a missing sequence where the name is.
            if let Some((at, se)) = missing
                && crate::seq_calls::error_offset(sql, &e.message).is_none_or(|o| at < o)
            {
                return Err(se);
            }
            let e = unsupported(cat, sequence_signature(cat, text, &params, e));
            return Err(if cat.emulator_compat {
                e
            } else {
                prod_analyzer_error(prod_proto_names(e))
            });
        }
    };
    googlesql_sys::with_stack_for(sql.len(), || {
        crate::limits::check(&bytes, cat.emulator_compat)
    })?;
    let types = if cat.emulator_compat {
        googlesql_sys::deep::MAX.types
    } else {
        SPANNER_TYPE_LEVELS
    };
    googlesql_sys::decode_statement_within(&bytes, types).map_err(map_error)
}

/// Cloud Spanner's analyser answers `CAST(NULL AS STRUCT<f STRUCT<...>>)` 1100 levels deep and runs
/// out of stack before 1300 (`struct_depth.case`); the emulator's goes on to about 5000.
const SPANNER_TYPE_LEVELS: u32 = 1200;

/// Production names PROTO_BUNDLE's type `proto2.FileDescriptorSet` in errors too
/// (`No matching signature for function LENGTH ... Argument types: proto2.FileDescriptorSet`).
fn prod_proto_names(mut e: Error) -> Error {
    let name = crate::types::FILE_DESCRIPTOR_SET;
    if e.message.contains(name) {
        e.message = e
            .message
            .replace(name, &crate::types::production_proto_name(name));
    }
    e
}

/// Production Spanner passes the analyser's located errors (`... [at 1:8]`) through absl's
/// `CEscape`: quotes and backslashes escaped, newlines as `\n`, bytes outside printable ASCII as
/// octal (`Unexpected identifier \"SELEC\"`, `No matching signature for function LENGTH\n
/// Argument types: ...`). A syntax error also accepts a `;` where a statement may end.
fn prod_analyzer_error(mut e: Error) -> Error {
    if e.code == Code::Unimplemented {
        return e;
    }
    // Spanner names FORMAT's integer type: `Expected INT64` where GoogleSQL says `integer`.
    if e.message.starts_with("Invalid type for argument ") && e.message.contains(" to FORMAT; ") {
        e.message = e
            .message
            .replacen("; Expected integer;", "; Expected INT64;", 1);
    }
    if let Some(rest) = e.message.strip_prefix("Syntax error: ") {
        let rest = rest.replacen("Expected end of input", "Expected \";\" or end of input", 1);
        e.message = format!("Syntax error: {rest}");
    } else if !has_location(&e.message) {
        return e;
    }
    e.message = spanbolt_storage::wire::c_escape_bytes(e.message.as_bytes());
    e
}

/// True if the message carries the analyser's error location, `[at LINE:COLUMN]`.
fn has_location(message: &str) -> bool {
    message.match_indices("[at ").any(|(i, _)| {
        let rest = &message[i + 4..];
        let Some((pos, _)) = rest.split_once(']') else {
            return false;
        };
        pos.split_once(':').is_some_and(|(line, col)| {
            !line.is_empty()
                && !col.is_empty()
                && line.bytes().all(|b| b.is_ascii_digit())
                && col.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

/// `params` (the shim's JSON, `{"name": "TYPE"}`) with the marker parameters of `calls` declared
/// as INT64.
fn declare_markers(params: &str, calls: &[crate::seq_calls::Call]) -> String {
    let mut map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(params).unwrap_or_default();
    for c in calls {
        map.insert(
            crate::seq_calls::marker(c.f, &c.name),
            serde_json::Value::String("INT64".into()),
        );
    }
    serde_json::Value::Object(map).to_string()
}

/// A sequence function called without a `SEQUENCE` argument (`GET_NEXT_SEQUENCE_VALUE('Seq')`),
/// which the analyser reports as a missing function, gets the signature error Spanner gives.
/// Production names the argument types: those the analyser lists for the same call of
/// `GENERATE_UUID`, which takes none.
fn sequence_signature(cat: &SqlCatalog, sql: &str, params: &str, e: Error) -> Error {
    use crate::seq_calls::{SeqFn, argument_types, as_generate_uuid, error_offset, not_found};
    let Some((f, at)) = not_found(&e.message) else {
        return e;
    };
    let name = match f {
        SeqFn::Next => "GET_NEXT_SEQUENCE_VALUE",
        SeqFn::State => "GET_INTERNAL_SEQUENCE_STATE",
    };
    if cat.emulator_compat {
        let lower = name.to_ascii_lowercase();
        return Error::invalid_argument(format!(
            "No matching signature for function {lower}. Supported signature is {lower}(SEQUENCE)"
        ));
    }
    let types = error_offset(sql, &e.message)
        .and_then(|o| as_generate_uuid(sql, o))
        .and_then(|probe| match cat.gsql.analyze_raw(&probe, params) {
            Err(pe) => argument_types(&map_error(pe).message),
            Ok(_) => None,
        });
    let Some(types) = types.filter(|t| !t.is_empty()) else {
        return e;
    };
    let first = types.split(", ").next().unwrap_or(&types);
    Error::invalid_argument(format!(
        "No matching signature for function SPANNER:{name}\n Argument types: {types}\n Signature: {name}(SEQUENCE)\n Argument 1: expected SEQUENCE, found {first}{at}"
    ))
}

/// Spanner SQL the catalog doesn't register, so the analyser reports it as missing: UNIMPLEMENTED
/// instead of the analyser's INVALID_ARGUMENT, because it is valid on Spanner.
fn unsupported(cat: &SqlCatalog, e: Error) -> Error {
    if e.code != Code::InvalidArgument {
        return e;
    }
    // A change stream's READ_<stream> table-valued function.
    if let Some(rest) = e.message.strip_prefix("Table-valued function not found: ")
        && let Some(tvf) = rest.split([' ', ';']).next()
        && tvf
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("READ_"))
        && let stream = &tvf[5..]
        && cat.schema.opaque.iter().any(|o| {
            o.kind.eq_ignore_ascii_case("CHANGE STREAM") && o.name.eq_ignore_ascii_case(stream)
        })
    {
        return crate::types::unimplemented("Reading a change stream");
    }
    e
}

/// Analyses a stored view's query. Its sequence calls may name the sequence with a string (a
/// PostgreSQL view's translation; CREATE VIEW rejected that form in a GoogleSQL one).
pub fn view(gsql: &googlesql_sys::Catalog, sql: &str) -> Result<ResolvedQueryStmtProto> {
    let stmt = match crate::seq_calls::rewrite(sql, true) {
        Some(r) => gsql.analyze(&r.sql, &declare_markers("{}", &r.calls)),
        None => gsql.analyze(sql, "{}"),
    }
    .map_err(map_error)?;
    match stmt.node {
        Some(StmtNode::ResolvedQueryStmtNode(q)) => Ok(q),
        _ => Err(Error::invalid_argument("View definition is not a query.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn located_errors_are_c_escaped_in_production() {
        let e = prod_analyzer_error(Error::invalid_argument(
            "No matching signature for function F\n  Argument types: 'é' [at 1:8]",
        ));
        assert_eq!(
            e.message,
            "No matching signature for function F\\n  Argument types: \\'\\303\\251\\' [at 1:8]"
        );
        let e = prod_analyzer_error(Error::invalid_argument(
            "Syntax error: Expected end of input but got \"\\\" [at 1:10]",
        ));
        assert_eq!(
            e.message,
            "Syntax error: Expected \\\";\\\" or end of input but got \\\"\\\\\\\" [at 1:10]"
        );
    }

    #[test]
    fn unlocated_errors_are_left_alone() {
        let m = "SEARCH function's first argument must be a TOKENLIST";
        assert_eq!(prod_analyzer_error(Error::invalid_argument(m)).message, m);
        let m = "it's [at x:1]";
        assert_eq!(prod_analyzer_error(Error::invalid_argument(m)).message, m);
    }
}
