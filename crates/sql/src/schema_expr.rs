//! Evaluates schema expressions (DEFAULT, stored generated columns, CHECK) for storage, through
//! the same analyser and executor as queries: `SELECT CAST((expr) AS T) FROM UNNEST(@__row)`
//! with the row bound as a one-element array of STRUCT, so column names resolve to its fields.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use spanbolt_ddl::{ColumnType, ProtoBundle};
use spanbolt_storage::expr::{ExprEvaluator, ExprKind, SchemaChange};
use spanbolt_storage::{DbState, Error, Result, TableMeta, Value};

use crate::catalog::SqlCatalog;
use crate::engine::Engine;
use crate::exec::{Cx, Env};
use crate::prepared::Body;
use crate::types;

pub struct SchemaExprs {
    engine: Engine,
    state: DbState,
    cat: Arc<SqlCatalog>,
    /// Catalogs of databases with a proto bundle, most recent last.
    bundles: Mutex<Vec<(Arc<ProtoBundle>, Arc<SqlCatalog>)>>,
}

impl SchemaExprs {
    pub fn new() -> Result<SchemaExprs> {
        SchemaExprs::with_options(crate::Options::default())
    }

    /// With the server's options, so generated TOKENLIST columns follow `--emulator-compat`.
    pub fn with_options(opts: crate::Options) -> Result<SchemaExprs> {
        let engine = Engine::new(opts);
        let state = DbState::default();
        let cat = engine.catalog(&state)?;
        Ok(SchemaExprs {
            engine,
            state,
            cat,
            bundles: Mutex::new(Vec::new()),
        })
    }

    /// The catalog for `table`'s expressions: with the database's proto bundle when it has one.
    fn catalog(&self, table: &TableMeta) -> Result<Arc<SqlCatalog>> {
        const KEEP: usize = 8;
        let Some(bundle) = &table.proto_bundle else {
            return Ok(self.cat.clone());
        };
        let same = |b: &ProtoBundle| {
            Arc::ptr_eq(&b.descriptors, &bundle.descriptors) && b.types == bundle.types
        };
        let mut cache = self.bundles.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, cat)) = cache.iter().find(|(b, _)| same(b)) {
            return Ok(cat.clone());
        }
        let schema = spanbolt_ddl::Schema {
            proto_bundle: Some((**bundle).clone()),
            ..Default::default()
        };
        let state = DbState {
            schema: Arc::new(schema),
            ..DbState::default()
        };
        let cat = self.engine.catalog(&state)?;
        if cache.len() >= KEEP {
            cache.remove(0);
        }
        cache.push((bundle.clone(), cat.clone()));
        Ok(cat)
    }
}

/// A column type as SQL text spells it: PROTO and ENUM types by their names.
fn sql_type(t: &ColumnType) -> String {
    match t {
        ColumnType::Proto(n) | ColumnType::Enum(n) => format!("`{n}`"),
        ColumnType::Array(e) => format!("ARRAY<{}>", sql_type(e)),
        other => types::gsql_name(other),
    }
}

fn row_param(table: &TableMeta) -> String {
    let fields: Vec<(Option<String>, ColumnType)> = table
        .columns
        .iter()
        .map(|c| (Some(c.name.clone()), c.ty.clone()))
        .collect();
    let row_type = types::gsql_name(&ColumnType::Array(Box::new(ColumnType::Struct(fields))));
    serde_json::json!({ "__row": row_type }).to_string()
}

/// Shifts `[at 1:N]` locations in an analyser message by `-offset` columns.
fn relocate(msg: &str, offset: usize) -> String {
    let Some(i) = msg.rfind("[at 1:") else {
        return msg.to_string();
    };
    let rest = &msg[i + 6..];
    let Some(end) = rest.find(']') else {
        return msg.to_string();
    };
    match rest[..end].parse::<usize>() {
        Ok(col) => format!(
            "{}[at 1:{}]{}",
            &msg[..i],
            col.saturating_sub(offset).max(1),
            &rest[end + 1..]
        ),
        Err(_) => msg.to_string(),
    }
}

/// Types a DEFAULT value may have for a column of type `col` (literal coercions).
fn assignable(found: &ColumnType, col: &ColumnType) -> bool {
    types::same(found, col)
        || matches!(
            (found, col),
            (
                ColumnType::Int64,
                ColumnType::Float64 | ColumnType::Float32 | ColumnType::Numeric
            ) | (ColumnType::Float64, ColumnType::Float32)
        )
}

/// GoogleSQL's literal coercions beyond `assignable`: a STRING literal to DATE, TIMESTAMP or an ENUM, and a
/// FLOAT64 literal to NUMERIC. Only a literal coerces (`CONCAT('1970-01-01', '')` doesn't),
/// parentheses around it are fine.
fn literal_coerces(expr: &str, found: &ColumnType, col: &ColumnType) -> bool {
    let mut e = expr.trim();
    while let Some(inner) = e.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        e = inner.trim();
    }
    match (found, col) {
        (ColumnType::String(_), ColumnType::Date | ColumnType::Timestamp | ColumnType::Enum(_)) => {
            is_string_literal(e)
        }
        (ColumnType::Float64, ColumnType::Numeric) => {
            !e.is_empty()
                && e.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        }
        _ => false,
    }
}

fn c_escape_quotes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for c in raw.chars() {
        if matches!(c, '\'' | '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A literal as GoogleSQL prints it in errors: a string in double quotes.
fn literal_text(expr: &str) -> String {
    let mut e = expr.trim();
    while let Some(inner) = e.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        e = inner.trim();
    }
    match e.get(1..e.len().saturating_sub(1)) {
        Some(body) if is_string_literal(e) => format!("\"{body}\""),
        _ => e.to_string(),
    }
}

/// A single quoted string literal: `'...'` or `"..."`, with no unescaped quote of the same kind
/// inside (so `'a' || 'b'` is not one).
fn is_string_literal(e: &str) -> bool {
    let Some(q) = e.chars().next().filter(|c| matches!(c, '\'' | '"')) else {
        return false;
    };
    let body = &e[1..];
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == q {
            return i + 1 == body.len();
        }
    }
    false
}

impl ExprEvaluator for SchemaExprs {
    fn validate_view(
        &self,
        schema: &Arc<spanbolt_ddl::Schema>,
        name: &str,
        replacing: bool,
    ) -> Result<()> {
        self.engine.validate_view(schema, name, replacing)
    }

    fn validate_property_graph(
        &self,
        schema: &Arc<spanbolt_ddl::Schema>,
        name: &str,
    ) -> Result<Option<String>> {
        self.engine.validate_property_graph(schema, name)
    }

    fn emulator_graph_ddl(&self, state: &spanbolt_storage::DbState) -> Vec<(String, String)> {
        self.engine.emulator_graph_ddl(state)
    }

    fn check_graph_dependents(
        &self,
        before: &Arc<spanbolt_ddl::Schema>,
        after: &Arc<spanbolt_ddl::Schema>,
        change: &SchemaChange,
    ) -> Result<()> {
        self.engine.check_graph_dependents(before, after, change)
    }

    fn check_view_dependents(
        &self,
        before: &Arc<spanbolt_ddl::Schema>,
        after: &Arc<spanbolt_ddl::Schema>,
        change: &SchemaChange,
    ) -> Result<()> {
        self.engine.check_view_dependents(before, after, change)
    }

    fn validate(&self, expr: &str, table: &TableMeta, kind: &ExprKind) -> Result<()> {
        // Generated columns are analysed with their parentheses, as the emulator reports them.
        let text = match kind {
            ExprKind::Generated { .. } => format!("({expr})"),
            _ => expr.to_string(),
        };
        const PREFIX: &str = "SELECT ";
        let sql = format!("{PREFIX}{text} FROM UNNEST(@__row)");
        let wrap = |msg: &str| {
            let msg = relocate(msg, PREFIX.len());
            let t = &table.name;
            Error::invalid_argument(match kind {
                ExprKind::Check { name } if self.engine.opts.emulator_compat => format!(
                    "Error parsing expression '{expr}' from check constraint '{name}' in table '{t}': {msg}"
                ),
                // Production escapes these quotes too (`ddl/qualified_columns.case`).
                ExprKind::Check { name } => c_escape_quotes(&format!(
                    "Error parsing expression '{expr}' from check constraint '{name}' in table '{t}': {msg}"
                )),
                ExprKind::Generated { column, .. } => format!(
                    "Error parsing the definition of generated column `{t}`.`{column}`: {msg}"
                ),
                ExprKind::Default { column, .. } if self.engine.opts.emulator_compat => {
                    format!("Error parsing the default value of column `{t}`.`{column}`: {msg}")
                }
                // Production Spanner's wording, with its quotes escaped as Spanner sends them.
                ExprKind::Default { column, .. } => c_escape_quotes(&format!(
                    "Error parsing default value expression '{expr}' from column '{column}' in table '{t}': {msg}"
                )),
            })
        };
        let cat = self.catalog(table)?;
        let stmt = match crate::analyze::statement(&cat, &sql, &row_param(table)) {
            Ok(s) => s,
            Err(e) if e.code == spanbolt_storage::Code::Unimplemented => return Err(e),
            Err(e) => return Err(wrap(&e.message)),
        };
        // PENDING_COMMIT_TIMESTAMP() analyses anywhere; as a DEFAULT it must be the whole value.
        if let ExprKind::Default { column, .. } = kind
            && !spanbolt_ddl::is_pending_commit_timestamp(expr)
            && spanbolt_storage::expr::mentions(expr, "pending_commit_timestamp")
        {
            let msg = crate::plan::PENDING_COMMIT_TIMESTAMP_USE;
            return Err(if self.engine.opts.emulator_compat {
                wrap(msg)
            } else {
                Error::invalid_argument(format!(
                    "Error parsing default value expression '{expr}' from column '{column}' in table '{}': {msg}",
                    table.name
                ))
            });
        }
        // Where the expression starts in the text the analyser saw (`wrap` shifts it back).
        let (ty, at) = match kind {
            ExprKind::Default { ty, .. } => (Some(ty), PREFIX.len() + 1),
            ExprKind::Generated { ty, .. } => (Some(ty), PREFIX.len() + 2),
            ExprKind::Check { .. } => (None, PREFIX.len() + 1),
        };
        if let Some(ty) = ty
            && !expr.trim().eq_ignore_ascii_case("NULL")
        {
            use googlesql_sys::proto::any_resolved_statement_proto::Node as StmtNode;
            let found = match &stmt.node {
                Some(StmtNode::ResolvedQueryStmtNode(q)) => q
                    .output_column_list
                    .first()
                    .and_then(|o| o.column.as_ref())
                    .and_then(|c| c.r#type.as_ref())
                    .and_then(|t| types::from_proto(t).ok()),
                _ => None,
            };
            if let Some(found) = found
                && !assignable(&found, ty)
            {
                if literal_coerces(expr, &found, ty) {
                    // Evaluating the literal checks it: a bad one fails as GoogleSQL's literal
                    // coercion does.
                    let nulls = vec![Value::Null; table.columns.len()];
                    let now = spanbolt_storage::Timestamp::system_now();
                    return match self.eval(expr, table, &nulls, ty, now) {
                        Ok(_) => Ok(()),
                        Err(_) => Err(wrap(&format!(
                            "Could not cast literal {} to type {} [at 1:{at}]",
                            literal_text(expr),
                            types::spanner_name(ty)
                        ))),
                    };
                }
                return Err(wrap(&format!(
                    "Expected type {}; found {} [at 1:{at}]",
                    types::spanner_name(ty),
                    types::spanner_name(&found)
                )));
            }
        }
        Ok(())
    }

    fn eval(
        &self,
        expr: &str,
        table: &TableMeta,
        row: &[Value],
        ty: &ColumnType,
        now: spanbolt_storage::Timestamp,
    ) -> Result<Value> {
        let params = row_param(table);
        let sql = format!(
            "SELECT CAST(({expr}) AS {}) FROM UNNEST(@__row)",
            sql_type(ty)
        );
        let cat = self.catalog(table)?;
        let p = self.engine.prepare_sql(&cat, &sql, params)?;
        let Body::Query { op, positions } = &p.body else {
            return Err(Error::internal("schema expression is not a query"));
        };
        let arg = Value::Array(Arc::from(vec![Value::Struct(Arc::from(row.to_vec()))]));
        let params = vec![arg];
        let cx = Cx {
            state: &self.state,
            cat: &cat,
            params: &params,
            now,
            rw: None,
            with: RefCell::new(Vec::new()),
            memo: RefCell::new(HashMap::new()),
        };
        let mut it = op.open(&cx, &Env::EMPTY)?;
        let first = it.next().transpose()?;
        Ok(first
            .and_then(|r| positions.first().and_then(|&i| r.get(i).cloned()))
            .unwrap_or(Value::Null))
    }
}
