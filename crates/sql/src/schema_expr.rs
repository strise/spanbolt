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
use crate::expr_uses::Uses;
use crate::prepared::Body;
use crate::types;

/// A schema expression catalog's key: the database's proto bundle, whether it is a PostgreSQL
/// database, and the time zone its expressions read.
type CatalogKey = (Option<Arc<ProtoBundle>>, bool, Option<Arc<str>>);

pub struct SchemaExprs {
    engine: Engine,
    state: DbState,
    cat: Arc<SqlCatalog>,
    /// Catalogs of databases with a proto bundle, in the PostgreSQL dialect or with a
    /// `default_time_zone`, most recent last.
    bundles: Mutex<Vec<(CatalogKey, Arc<SqlCatalog>)>>,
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

    /// The catalog for `table`'s expressions: with the database's proto bundle when it has one,
    /// the emulator's functions in a PostgreSQL database, and the database's time zone. Cloud
    /// Spanner reads a PostgreSQL database's schema expressions in America/Los_Angeles
    /// (`pg/time_zone.case`), the emulator in the database's zone.
    fn catalog(&self, table: &TableMeta) -> Result<Arc<SqlCatalog>> {
        const KEEP: usize = 8;
        let bundle = table.proto_bundle.as_ref();
        let tz = table
            .time_zone
            .as_ref()
            .filter(|_| !table.postgresql || self.engine.opts.emulator_compat);
        if bundle.is_none() && !table.postgresql && tz.is_none() {
            return Ok(self.cat.clone());
        }
        let same = |(b, pg, z): &CatalogKey| {
            *pg == table.postgresql
                && z.as_ref() == tz
                && match (b, bundle) {
                    (None, None) => true,
                    (Some(b), Some(bundle)) => {
                        Arc::ptr_eq(&b.descriptors, &bundle.descriptors) && b.types == bundle.types
                    }
                    _ => false,
                }
        };
        let mut cache = self.bundles.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, cat)) = cache.iter().find(|(k, _)| same(k)) {
            return Ok(cat.clone());
        }
        let schema = spanbolt_ddl::Schema {
            proto_bundle: bundle.map(|b| (**b).clone()),
            options: tz
                .map(|z| vec![("default_time_zone".to_string(), format!("'{z}'"))])
                .unwrap_or_default(),
            ..Default::default()
        };
        let state = DbState {
            schema: Arc::new(schema),
            ..DbState::default()
        };
        let cat = if table.postgresql {
            self.engine.pg_expr_catalog(&state)?
        } else {
            self.engine.catalog(&state)?
        };
        if cache.len() >= KEEP {
            cache.remove(0);
        }
        cache.push((
            (bundle.cloned(), table.postgresql, tz.cloned()),
            cat.clone(),
        ));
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

/// GoogleSQL's literal coercions beyond `assignable`: a STRING literal to DATE, TIMESTAMP, UUID or an ENUM, and a
/// FLOAT64 literal to NUMERIC. Only a literal coerces (`CONCAT('1970-01-01', '')` doesn't),
/// parentheses around it are fine.
fn literal_coerces(expr: &str, found: &ColumnType, col: &ColumnType) -> bool {
    let mut e = expr.trim();
    while let Some(inner) = e.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        e = inner.trim();
    }
    match (found, col) {
        (
            ColumnType::String(_),
            ColumnType::Date | ColumnType::Timestamp | ColumnType::Uuid | ColumnType::Enum(_),
        ) => is_string_literal(e),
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

fn bare_name(full: &str) -> &str {
    full.rsplit_once(':').map_or(full, |(_, n)| n)
}

impl SchemaExprs {
    /// Rejects what a schema expression may not use: functions Spanner lacks,
    /// `PENDING_COMMIT_TIMESTAMP()` outside a DEFAULT, subqueries, non-deterministic functions
    /// where the value is stored or checked, and other columns in a DEFAULT.
    fn check_uses(
        &self,
        table: &TableMeta,
        kind: &ExprKind,
        uses: &Uses,
        wrap: &dyn Fn(&str) -> Error,
    ) -> Result<()> {
        let compat = self.engine.opts.emulator_compat;
        if let Some(f) = uses
            .functions
            .iter()
            .find(|f| crate::validate::function(f, compat, false).is_err())
        {
            let name = bare_name(f).trim_start_matches('$');
            return Err(wrap(&if compat {
                format!(
                    "Unsupported built-in function: {}",
                    name.to_ascii_uppercase()
                )
            } else {
                format!("Unsupported built-in function: {name}.")
            }));
        }
        if !matches!(kind, ExprKind::Default { .. })
            && uses
                .functions
                .iter()
                .any(|f| bare_name(f) == "pending_commit_timestamp")
        {
            return Err(wrap(crate::plan::PENDING_COMMIT_TIMESTAMP_USE));
        }
        let t = &table.name;
        if uses.subquery {
            let inside = match kind {
                ExprKind::Check { .. } => "check constraints",
                ExprKind::Generated { stored: false, .. } if !compat => "generated columns",
                ExprKind::Generated { .. } => "stored generated columns",
                ExprKind::Default { .. } if compat => "column default",
                ExprKind::Default { .. } => "column defaults",
            };
            return Err(wrap(&if compat {
                format!("Cannot use non-scalar expressions inside {inside}.")
            } else {
                format!(
                    "Expression is non-scalar due to the use of non-scalar expression subquery `SELECT`. Cannot use non-scalar expressions inside {inside}."
                )
            }));
        }
        // Production computes a virtual generated column when it is read, so it may be
        // non-deterministic; the emulator stores every generated column.
        let of = match kind {
            ExprKind::Check { .. } => Some("check constraints"),
            ExprKind::Generated { stored, .. } if *stored || compat => {
                Some("stored generated columns")
            }
            _ => None,
        };
        if let Some(of) = of
            && let Some(f) = uses.non_deterministic()
        {
            // The emulator's catalog registers the sequence function under its own namespace.
            let f = if compat && f == crate::expr_uses::GET_NEXT_SEQUENCE_VALUE {
                format!("SPANNER:{f}")
            } else {
                f.to_string()
            };
            return Err(wrap(&format!(
                "Expression is non-deterministic due to the use of non-deterministic function `{}`. Expression of {of} must yield the same value for the same dependent column values. Non-deterministic functions inside the expressions are not allowed.",
                f.to_ascii_uppercase()
            )));
        }
        if let ExprKind::Default { column, .. } = kind
            && !uses.columns.is_empty()
        {
            let msg = format!(
                "Default value expression of column `{column}` has a reference to another column. Default expressions referencing other columns are not supported."
            );
            return Err(if compat {
                wrap(&msg)
            } else {
                Error::invalid_argument(msg)
            });
        }
        if compat {
            return Ok(());
        }
        let depth = table.columns.len();
        let Some(dep) = uses
            .columns
            .iter()
            .filter_map(|&i| table.columns.get(i))
            .find(|c| {
                c.expr
                    .as_deref()
                    .is_some_and(|e| self.non_deterministic_within(e, table, depth))
            })
        else {
            return Ok(());
        };
        let dep = &dep.name;
        match kind {
            ExprKind::Check { name } => Err(wrap(&format!(
                "check constraint `{t}`.`{name}` depends on non-deterministic generated column `{t}`.`{dep}`. check constraint must use expressions that yield the same value with the same input."
            ))),
            ExprKind::Generated {
                column,
                stored: true,
                ..
            } => Err(Error::invalid_argument(format!(
                "stored generated column `{t}`.`{column}` depends on non-deterministic generated column `{t}`.`{dep}`. stored generated column must use expressions that yield the same value with the same input."
            ))),
            _ => Ok(()),
        }
    }

    /// `non_deterministic`, following generated columns at most `depth` deep.
    fn non_deterministic_within(&self, expr: &str, table: &TableMeta, depth: usize) -> bool {
        let Ok(cat) = self.catalog(table) else {
            return false;
        };
        let sql = format!("SELECT ({expr}) FROM UNNEST(@__row)");
        let Ok(stmt) = crate::analyze::statement(&cat, &sql, &row_param(table), None) else {
            return false;
        };
        let uses = Uses::of_row_query(&stmt);
        uses.non_deterministic().is_some()
            || depth > 0
                && uses
                    .columns
                    .iter()
                    .filter_map(|&i| table.columns.get(i)?.expr.as_deref())
                    .any(|e| self.non_deterministic_within(e, table, depth - 1))
    }
}

impl ExprEvaluator for SchemaExprs {
    fn non_deterministic(&self, expr: &str, table: &TableMeta) -> bool {
        self.non_deterministic_within(expr, table, table.columns.len())
    }

    fn validate_view(
        &self,
        schema: &Arc<spanbolt_ddl::Schema>,
        name: &str,
        replaced: Option<&Arc<spanbolt_ddl::Schema>>,
    ) -> Result<()> {
        self.engine.validate_view(schema, name, replaced)
    }

    fn check_replaced_view(
        &self,
        before: &Arc<spanbolt_ddl::Schema>,
        after: &Arc<spanbolt_ddl::Schema>,
        name: &str,
    ) -> Result<()> {
        self.engine.check_dependent_views(before, after, name)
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

    fn expression_index_type(
        &self,
        expr: &str,
        table: &TableMeta,
        index: &str,
        written: &str,
        schema: &spanbolt_ddl::Schema,
    ) -> Result<ColumnType> {
        const PREFIX: &str = "SELECT ";
        let sql = format!("{PREFIX}{expr} FROM UNNEST(@__row)");
        let compat = self.engine.opts.emulator_compat;
        let wrap = |msg: &str| {
            let msg = relocate(msg, PREFIX.len());
            Error::invalid_argument(if compat || table.postgresql {
                msg
            } else {
                format!(
                    "Error parsing the definition of expression index column on table `{}`: {msg}",
                    table.name
                )
            })
        };
        let cat = self.catalog(table)?;
        let stmt = match crate::analyze::statement(&cat, &sql, &row_param(table), Some(schema)) {
            Ok(s) => s,
            Err(e) if e.code == spanbolt_storage::Code::Unimplemented => return Err(e),
            Err(e) => return Err(wrap(&e.message)),
        };
        let uses = Uses::of_row_query(&stmt);
        if let Some(f) = uses.non_deterministic() {
            return Err(if compat {
                Error::failed_precondition(format!(
                    "Expression is non-deterministic due to the use of non-deterministic function `{}`. Expression of expression index columns must yield the same value for the same dependent column values. Non-deterministic functions inside the expressions are not allowed.",
                    f.to_ascii_uppercase()
                ))
            } else {
                Error::invalid_argument(format!(
                    "Index `{index}` has a non-deterministic expression `{written}`. Expression indexes must have expressions that yield the same value when data is written or when data is read. So having non-deterministic functions such as COMMIT_TIMESTAMP(), CURRENT_DATE() or CURRENT_TIMESTAMP() inside expressions are not allowed."
                ))
            });
        }
        let kind = ExprKind::Generated {
            column: String::new(),
            ty: ColumnType::Bool,
            stored: false,
            parenthesized: false,
        };
        self.check_uses(table, &kind, &uses, &|m| wrap(m))?;
        use googlesql_sys::proto::any_resolved_statement_proto::Node as StmtNode;
        let ty = match &stmt.node {
            Some(StmtNode::ResolvedQueryStmtNode(q)) => q
                .output_column_list
                .first()
                .and_then(|o| o.column.as_ref())
                .and_then(|c| c.r#type.as_ref()),
            _ => None,
        };
        let ty = ty.ok_or_else(|| Error::internal("an expression index key without a type"))?;
        types::from_proto(ty)
    }

    fn validate(
        &self,
        expr: &str,
        table: &TableMeta,
        kind: &ExprKind,
        schema: &spanbolt_ddl::Schema,
    ) -> Result<()> {
        // Generated columns are analysed with their parentheses, as the emulator reports them.
        let text = match kind {
            ExprKind::Generated {
                parenthesized: true,
                ..
            } => format!("({expr})"),
            _ => expr.to_string(),
        };
        const PREFIX: &str = "SELECT ";
        let sql = format!("{PREFIX}{text} FROM UNNEST(@__row)");
        let compat = self.engine.opts.emulator_compat;
        let prefixed = |msg: &str| {
            let t = &table.name;
            match kind {
                ExprKind::Check { name } => format!(
                    "Error parsing expression '{expr}' from check constraint '{name}' in table '{t}': {msg}"
                ),
                ExprKind::Generated { column, .. } => format!(
                    "Error parsing the definition of generated column `{t}`.`{column}`: {msg}"
                ),
                ExprKind::Default { column, .. } if compat => {
                    format!("Error parsing the default value of column `{t}`.`{column}`: {msg}")
                }
                ExprKind::Default { column, .. } => format!(
                    "Error parsing default value expression '{expr}' from column '{column}' in table '{t}': {msg}"
                ),
            }
        };
        // Production escapes the quotes of an analyser error in a CHECK or DEFAULT
        // (`ddl/qualified_columns.case`), not those of its own checks.
        let wrap = |msg: &str| {
            let text = prefixed(&relocate(msg, PREFIX.len()));
            Error::invalid_argument(
                if !compat && matches!(kind, ExprKind::Check { .. } | ExprKind::Default { .. }) {
                    c_escape_quotes(&text)
                } else {
                    text
                },
            )
        };
        // A PostgreSQL database's `nextval('nope')`: the error is the DDL's own, unescaped.
        if schema.dialect == spanbolt_ddl::Dialect::PostgreSql
            && let Some(r) = crate::seq_calls::rewrite(expr, true)
            && let Some((_, e)) = crate::seq_calls::missing(expr, &r.calls, schema, !compat)
        {
            return Err(Error::invalid_argument(prefixed(&e.message)));
        }
        let cat = self.catalog(table)?;
        let stmt = match crate::analyze::statement(&cat, &sql, &row_param(table), Some(schema)) {
            Ok(s) => s,
            Err(e) if e.code == spanbolt_storage::Code::Unimplemented => return Err(e),
            Err(e) => return Err(wrap(&e.message)),
        };
        let uses = Uses::of_row_query(&stmt);
        // PostgreSQL: a stored generated column reads no generated column. The emulator stores
        // every generated column; Cloud Spanner lets a VIRTUAL one read any.
        if table.postgresql
            && let ExprKind::Generated {
                column,
                stored: true,
                ..
            } = kind
            && let Some(dep) = uses
                .columns
                .iter()
                .filter_map(|&i| table.columns.get(i))
                .find(|c| c.expr.is_some())
        {
            return Err(Error::invalid_argument(format!(
                "A generated column \"{column}\" cannot reference another generated column \"{}\".",
                dep.name
            )));
        }
        self.check_uses(table, kind, &uses, &|m| {
            Error::invalid_argument(prefixed(m))
        })?;
        // PENDING_COMMIT_TIMESTAMP() analyses anywhere; as a DEFAULT it must be the whole value.
        if let ExprKind::Default { .. } = kind
            && !spanbolt_ddl::is_pending_commit_timestamp(expr)
            && spanbolt_storage::expr::mentions(expr, "pending_commit_timestamp")
        {
            return Err(Error::invalid_argument(prefixed(
                crate::plan::PENDING_COMMIT_TIMESTAMP_USE,
            )));
        }
        // Where the expression starts in the text the analyser saw (`wrap` shifts it back).
        let (ty, at) = match kind {
            ExprKind::Default { ty, .. } => (Some(ty), PREFIX.len() + 1),
            ExprKind::Generated {
                ty, parenthesized, ..
            } => (Some(ty), PREFIX.len() + 1 + usize::from(*parenthesized)),
            ExprKind::Check { .. } => (None, PREFIX.len() + 1),
        };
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
        if let ExprKind::Check { .. } = kind
            && let Some(found) = &found
            && *found != ColumnType::Bool
        {
            return Err(wrap(&format!(
                "Expected type BOOL; found {} [at 1:{at}]",
                types::spanner_name(found)
            )));
        }
        if let Some(ty) = ty
            && !expr.trim().eq_ignore_ascii_case("NULL")
            && let Some(found) = found
            && !assignable(&found, ty)
        {
            if literal_coerces(expr, &found, ty) {
                // Evaluating the literal checks it: a bad one fails as GoogleSQL's literal
                // coercion does.
                let nulls = vec![Value::Null; table.columns.len()];
                // A literal doesn't read the time.
                let now = spanbolt_storage::Timestamp::from_micros(0);
                let seq = spanbolt_storage::sequence::SeqCx::new(&self.state.schema, None);
                return match self.eval(expr, table, &nulls, ty, now, &seq) {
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
        Ok(())
    }

    fn eval(
        &self,
        expr: &str,
        table: &TableMeta,
        row: &[Value],
        ty: &ColumnType,
        now: spanbolt_storage::Timestamp,
        seq: &spanbolt_storage::sequence::SeqCx,
    ) -> Result<Value> {
        let params = row_param(table);
        let sql = format!(
            "SELECT CAST(({expr}) AS {}) FROM UNNEST(@__row)",
            sql_type(ty)
        );
        let cat = self.catalog(table)?;
        let p = self.engine.prepare_sql(&cat, &sql, params, false)?;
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
            database: "",
            with: RefCell::new(Vec::new()),
            memo: RefCell::new(HashMap::new()),
            seq: *seq,
            profile: None,
        };
        let mut it = op.open(&cx, &Env::EMPTY)?;
        let first = it.next().transpose()?;
        Ok(first
            .and_then(|r| positions.first().and_then(|&i| r.get(i).cloned()))
            .unwrap_or(Value::Null))
    }
}
