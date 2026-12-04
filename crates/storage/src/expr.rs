//! The seam through which the SQL engine evaluates schema expressions: DEFAULT values, generated
//! columns and CHECK constraints.

use std::sync::{Arc, RwLock};

use spanbolt_ddl::ColumnType;

use crate::catalog::TableMeta;
use crate::error::{Code, Error, Result};
use crate::sequence::SeqCx;
use crate::state::WriteKind;
use crate::value::{Timestamp, Value};

/// Evaluates a schema expression against one row.
pub trait ExprEvaluator: Send + Sync {
    /// Evaluates `expr` (GoogleSQL text as written in the DDL) with the columns of `table` bound
    /// to `row` (one value per column, in schema order), and coerces the result to `ty`
    /// (`BOOL` for CHECK constraints). `now` is what `CURRENT_TIMESTAMP()` returns: the commit
    /// timestamp of a write, or the database clock for a schema change, so a clock fixed through
    /// `spanbolt.v1.Control` applies to DEFAULT values too. `seq` is where
    /// `GET_NEXT_SEQUENCE_VALUE` draws from.
    fn eval(
        &self,
        expr: &str,
        table: &TableMeta,
        row: &[Value],
        ty: &ColumnType,
        now: Timestamp,
        seq: &SeqCx,
    ) -> Result<Value>;

    /// Checks a schema expression when DDL declares it (names resolve, the type fits) in `schema`,
    /// the schema the statement makes. The error message is the one the DDL statement fails with.
    fn validate(
        &self,
        _expr: &str,
        _table: &TableMeta,
        _kind: &ExprKind,
        _schema: &spanbolt_ddl::Schema,
    ) -> Result<()> {
        Ok(())
    }

    /// The type of the expression index key `expr` (GoogleSQL text) of the index `index` on
    /// `table`, checked as Cloud Spanner (or, under `--emulator-compat`, the emulator) checks it
    /// when `CREATE INDEX` declares it. `written` is the key as the statement wrote it.
    fn expression_index_type(
        &self,
        _expr: &str,
        _table: &TableMeta,
        _index: &str,
        _written: &str,
        _schema: &spanbolt_ddl::Schema,
    ) -> Result<ColumnType> {
        Err(no_evaluator("Expression index keys"))
    }

    /// Whether the generated column expression `expr` of `table` can yield different values for
    /// the same row: it calls a function such as `CURRENT_TIMESTAMP()`, directly or through
    /// another generated column it reads.
    fn non_deterministic(&self, _expr: &str, _table: &TableMeta) -> bool {
        false
    }

    /// Checks the view `name` of `schema` when DDL creates or replaces it; `replaced` is the
    /// schema before the statement when the view existed in it.
    fn validate_view(
        &self,
        _schema: &Arc<spanbolt_ddl::Schema>,
        _name: &str,
        _replaced: Option<&Arc<spanbolt_ddl::Schema>>,
    ) -> Result<()> {
        Ok(())
    }

    /// Checks the views that read the view `name` after `CREATE OR REPLACE` took `before` to
    /// `after`, where the view's own query is already checked (a PostgreSQL database's).
    fn check_replaced_view(
        &self,
        _before: &Arc<spanbolt_ddl::Schema>,
        _after: &Arc<spanbolt_ddl::Schema>,
        _name: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// Checks the property graph `name` of `schema` when DDL creates or replaces it, and returns
    /// the definition to keep for it: Cloud Spanner's printed form, `PROPERTIES ALL COLUMNS`
    /// written out as the columns there are now.
    fn validate_property_graph(
        &self,
        _schema: &Arc<spanbolt_ddl::Schema>,
        _name: &str,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// The property graphs of `state` as emulator 1.5.59's GetDatabaseDdl prints them, by name
    /// (`--emulator-compat`).
    fn emulator_graph_ddl(&self, _state: &crate::state::DbState) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Rejects `change`, which took `before` to `after`, when a property graph of `before` uses
    /// what it drops or can no longer be defined after it, with Cloud Spanner's error.
    fn check_graph_dependents(
        &self,
        _before: &Arc<spanbolt_ddl::Schema>,
        _after: &Arc<spanbolt_ddl::Schema>,
        _change: &SchemaChange,
    ) -> Result<()> {
        Ok(())
    }

    /// Rejects `change`, which took `before` to `after`, when a view of `after` selects a
    /// dropped column or would change an output column's type, with Cloud Spanner's error.
    fn check_view_dependents(
        &self,
        _before: &Arc<spanbolt_ddl::Schema>,
        _after: &Arc<spanbolt_ddl::Schema>,
        _change: &SchemaChange,
    ) -> Result<()> {
        Ok(())
    }
}

/// A schema change property graphs and views may depend on, with the names the schema spells them with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaChange {
    DropTable(String),
    DropView(String),
    ReplaceView(String),
    DropColumn {
        table: String,
        column: String,
    },
    AlterColumn {
        table: String,
        column: String,
    },
    /// The table now named `table` no longer answers to `name`: a rename, or a dropped synonym.
    TableNameGone {
        table: String,
        name: String,
    },
}

/// Where a schema expression appears.
#[derive(Debug, Clone)]
pub enum ExprKind {
    Default {
        column: String,
        ty: ColumnType,
    },
    Generated {
        column: String,
        ty: ColumnType,
        stored: bool,
        /// Analysed in parentheses, so errors point where the emulator's do for GoogleSQL
        /// (`AS (expr)`); a PostgreSQL database's translated definition is analysed bare.
        parenthesized: bool,
    },
    Check {
        name: String,
    },
}

static EVALUATOR: RwLock<Option<Arc<dyn ExprEvaluator>>> = RwLock::new(None);

/// Registers the process-wide evaluator (`None` unregisters it).
pub fn set_expr_evaluator(e: Option<Arc<dyn ExprEvaluator>>) {
    if let Ok(mut g) = EVALUATOR.write() {
        *g = e;
    }
}

pub fn expr_evaluator() -> Option<Arc<dyn ExprEvaluator>> {
    EVALUATOR.read().ok().and_then(|g| g.clone())
}

pub(crate) fn no_evaluator(what: &str) -> Error {
    Error::new(
        Code::Unimplemented,
        format!("{what} require the SQL engine"),
    )
}

pub(crate) const DEFAULTS: &str = "DEFAULT values";
pub(crate) const GENERATED: &str = "Generated columns";
pub(crate) const CHECKS: &str = "CHECK constraints on existing rows";

/// Fills the defaults of `missing` columns and recomputes the generated columns selected by
/// `regenerate`, in dependency order, then assigns identity values to missing identity columns. A
/// `DEFAULT (PENDING_COMMIT_TIMESTAMP())` is left alone: the writer fills it with the commit
/// timestamp. DEFAULTs and identity columns draw sequence values from `seq`.
pub fn compute_row(
    tm: &TableMeta,
    row: &mut [Value],
    now: Timestamp,
    missing: &dyn Fn(usize) -> bool,
    regenerate: &dyn Fn(usize) -> bool,
    seq: &SeqCx,
) -> Result<()> {
    let mut ev: Option<Arc<dyn ExprEvaluator>> = None;
    let mut get = |what: &str| -> Result<Arc<dyn ExprEvaluator>> {
        if ev.is_none() {
            ev = expr_evaluator();
        }
        ev.clone().ok_or_else(|| no_evaluator(what))
    };
    for (c, cm) in tm.columns.iter().enumerate() {
        if let Some(d) = &cm.default
            && !cm.default_commit_ts
            && missing(c)
        {
            row[c] = get(DEFAULTS)?.eval(d, tm, row, &cm.ty, now, seq)?;
        }
    }
    for &c in &tm.generated_order {
        let cm = &tm.columns[c];
        if let Some(e) = &cm.expr
            && regenerate(c)
        {
            row[c] = get(GENERATED)?.eval(e, tm, row, &cm.ty, now, seq)?;
        }
    }
    for (c, cm) in tm.columns.iter().enumerate() {
        if cm.identity && missing(c) && row[c].is_null() {
            row[c] = Value::Int64(seq.next_identity(tm, c)?);
        }
    }
    Ok(())
}

/// The identifiers `expr` refers to, lowercased. String and bytes literals don't count; when
/// `expr` does not tokenize, every identifier-shaped word does (a conservative over-approximation).
pub fn identifiers(expr: &str) -> Vec<String> {
    match spanbolt_ddl::identifiers(expr) {
        Some(ids) => ids.into_iter().map(|w| w.to_ascii_lowercase()).collect(),
        None => expr
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .map(str::to_ascii_lowercase)
            .collect(),
    }
}

/// The identifiers `expr` may use as column names, lowercased: [`identifiers`] without function
/// names, so a call to `UPPER` doesn't read a column `Upper` (the rule the DDL cycle check uses).
pub fn column_references(expr: &str) -> Vec<String> {
    match spanbolt_ddl::column_references(expr) {
        Some(ids) => ids.into_iter().map(|w| w.to_ascii_lowercase()).collect(),
        None => identifiers(expr),
    }
}

/// Whether `expr` refers to the identifier `name` (case-insensitive; see [`identifiers`]).
pub fn mentions(expr: &str, name: &str) -> bool {
    identifiers(expr)
        .iter()
        .any(|w| w.eq_ignore_ascii_case(name))
}

/// Rejects an Update that leaves out a key column with a DEFAULT, and a write that leaves a
/// generated primary-key column without its inputs, as the emulator does: every column the key's
/// expression reads must be written, or (except in an Update, which may write the key itself
/// instead) have a DEFAULT. A key that reads another generated column can therefore not be
/// inserted at all.
pub fn check_generated_key_inputs(
    tm: &TableMeta,
    kind: WriteKind,
    columns: &[usize],
) -> Result<()> {
    if kind == WriteKind::Update
        && let Some(&k) = tm
            .pk
            .iter()
            .find(|&&k| tm.columns[k].default.is_some() && !columns.contains(&k))
    {
        // An Update names an existing row, so a key DEFAULT can't stand in for the key.
        return Err(Error::failed_precondition(format!(
            "Implicit use of primary key default value for column `{}.{}` is not allowed in UPDATE mutations. The column must have a specific value.",
            tm.name, tm.columns[k].name
        )));
    }
    for &k in &tm.pk {
        let km = &tm.columns[k];
        let Some(e) = km.expr.as_deref() else {
            continue;
        };
        if kind == WriteKind::Update && columns.contains(&k) {
            continue;
        }
        let ids = column_references(e);
        let unset = tm.columns.iter().enumerate().any(|(c, cm)| {
            ids.iter().any(|w| w.eq_ignore_ascii_case(&cm.name))
                && !columns.contains(&c)
                && (kind == WriteKind::Update || (cm.default.is_none() && !cm.identity))
        });
        if unset {
            return Err(Error::failed_precondition(if kind == WriteKind::Update {
                format!(
                    "The value of generated primary key column `{}.{}` must be explicitly specified or else its non-key dependent columns must be specified in Update mutations.",
                    tm.name, km.name
                )
            } else {
                format!(
                    "The value of generated primary key column `{}.{}` cannot be evaluated since value of all its dependent columns is not specified.",
                    tm.name, km.name
                )
            }));
        }
    }
    Ok(())
}

/// Evaluates the table's CHECK constraints when an evaluator is registered; without one they are
/// not enforced.
pub(crate) fn check_row(
    tm: &TableMeta,
    row: &[Value],
    now: Timestamp,
    seq: &SeqCx,
    key_debug: &dyn Fn() -> String,
) -> Result<()> {
    if tm.checks.is_empty() {
        return Ok(());
    }
    let Some(ev) = expr_evaluator() else {
        return Ok(());
    };
    for ck in &tm.checks {
        if ev.eval(&ck.expr, tm, row, &ColumnType::Bool, now, seq)? == Value::Bool(false) {
            return Err(Error::constraint(
                Code::OutOfRange,
                format!(
                    "Check constraint `{}`.`{}` is violated for key {}",
                    tm.name,
                    ck.name,
                    key_debug()
                ),
            ));
        }
    }
    Ok(())
}
