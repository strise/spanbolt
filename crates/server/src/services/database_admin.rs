use std::sync::Arc;

use spanbolt_ddl::{AlterIndex, AlterTable, DataCheck, Dialect, OnDelete, Schema, Statement};
use spanbolt_proto::database_admin as da;
use spanbolt_proto::database_admin::database_admin_server::DatabaseAdmin;
use spanbolt_proto::google::iam::v1 as iam;
use spanbolt_proto::longrunning::Operation;
use spanbolt_storage::expr::{SchemaChange, expr_evaluator};
use spanbolt_storage::sequence::Draws;
use spanbolt_storage::{DbState, Timestamp};
use tonic::{Request, Response, Status};

use crate::emulator::{DatabaseEntry, Emulator};
use crate::names;
use crate::page::page;
use crate::services::operations::{any, done, failed};
use crate::status::{to_status, unimplemented};

pub struct DatabaseAdminService {
    pub emu: Arc<Emulator>,
}

const TYPE_PREFIX: &str = "type.googleapis.com/google.spanner.admin.database.v1.";

/// Cloud Spanner's error for a PostgreSQL create statement without a valid database id.
const PG_INVALID_CREATE: &str = "Invalid create statement. Database ids should be 2-30 characters long, contain only lowercase letters, numbers, underscores or hyphens, start with a letter and cannot end with an underscore or hyphen. Example of valid create statement: CREATE DATABASE \"my-database\"";

/// `emulator_compat`: the emulator leaves `version_retention_period` empty; production reports
/// the option, or its default of one hour.
fn to_proto(entry: &DatabaseEntry, emulator_compat: bool) -> da::Database {
    let schema = &entry.db.latest().state.schema;
    let version_retention_period = match schema.version_retention_option() {
        _ if emulator_compat => String::new(),
        Some(period) => period.to_string(),
        None => "1h".into(),
    };
    let earliest = entry.db.earliest_version_time().max(entry.create_time);
    da::Database {
        name: entry.name.clone(),
        state: da::database::State::Ready as i32,
        create_time: Some(entry.create_time.to_proto()),
        version_retention_period,
        earliest_version_time: Some(earliest.to_proto()),
        database_dialect: match schema.dialect {
            Dialect::GoogleSql => da::DatabaseDialect::GoogleStandardSql,
            Dialect::PostgreSql => da::DatabaseDialect::Postgresql,
        } as i32,
        enable_drop_protection: entry.drop_protected(),
        ..Default::default()
    }
}

/// Why a DDL batch failed, with the index of the failing statement.
#[derive(Debug)]
pub enum DdlFailure {
    /// The statement is invalid against the schema. The emulator fails the whole request
    /// synchronously and applies nothing; Cloud Spanner commits the statements before it and
    /// reports this one in the operation's error.
    Schema(usize, Status),
    /// The schema change is valid but the existing rows violate it (a unique index over duplicates,
    /// a CHECK the rows fail). The emulator commits the statements before it and reports this one
    /// in the operation's error.
    Data(usize, Status),
}

impl DdlFailure {
    pub fn into_status(self) -> Status {
        match self {
            DdlFailure::Schema(_, s) | DdlFailure::Data(_, s) => s,
        }
    }
}

/// Applies DDL statements in order: first every statement against the schema, then the
/// row-dependent checks and data migration against the rows moved to each intermediate schema.
/// Nothing is applied on failure.
/// `now` is `CURRENT_TIMESTAMP()` for the DEFAULT values backfilled into existing rows.
/// `descriptors` is the request's `proto_descriptors`, for its proto bundle statements. Backfilled
/// DEFAULTs and identity columns draw sequence values from `draws`. `database` is the database's
/// name (`projects/p/instances/i/databases/d`), whose instance some of Cloud Spanner's errors
/// name.
pub fn apply_ddl(
    state: &DbState,
    database: &str,
    statements: &[String],
    descriptors: &Arc<Vec<u8>>,
    now: Timestamp,
    draws: Option<&Draws>,
) -> Result<DbState, DdlFailure> {
    let has_rows = state.row_count() > 0;
    let mut schema = (*state.schema).clone();
    schema.instance = database
        .rsplit_once("/databases/")
        .map(|(instance, _)| instance.to_string());
    // The emulator finds a placement's name clash when the next batch starts.
    if !state.prod_messages && !statements.is_empty() {
        schema
            .check_placement_clashes()
            .map_err(|e| DdlFailure::Schema(0, to_status(e.into())))?;
    }
    // With rows, each statement's schema and checks, for the data phase.
    let mut steps: Vec<(Schema, Vec<DataCheck>)> = Vec::new();
    for (i, sql) in statements.iter().enumerate() {
        let checks = apply_schema(&mut schema, sql, descriptors, !state.prod_messages)
            .map_err(|e| DdlFailure::Schema(i, e))?;
        if has_rows {
            let mut step = schema.clone();
            step.instance = None;
            step.batch_placements = None;
            steps.push((step, checks));
        }
    }
    // Only applying DDL needs these; the stored schema stays independent of where it lives.
    schema.instance = None;
    schema.batch_placements = None;
    if schema.dialect == Dialect::PostgreSql
        && let Ok(pg) = spanbolt_storage::pg::pg_ddl()
    {
        pg.after_batch(&mut schema);
        if let Some(last) = steps.last_mut() {
            last.0 = schema.clone();
        }
    }
    if !has_rows {
        return state
            .with_schema_drawing(schema, now, draws)
            .map_err(|e| DdlFailure::Schema(0, to_status(e)));
    }
    let mut migrated = state.clone();
    for (i, (schema, checks)) in steps.into_iter().enumerate() {
        let next = migrated
            .with_schema_drawing(schema, now, draws)
            .map_err(|e| DdlFailure::Data(i, to_status(e)))?;
        for check in &checks {
            next.run_data_check(check, now)
                .map_err(|e| DdlFailure::Data(i, to_status(e)))?;
        }
        migrated = next;
    }
    Ok(migrated)
}

/// Validates the DEFAULT, generated-column and CHECK expressions a statement declares through
/// the registered SQL evaluator (none without the `googlesql` feature).
/// A property graph is kept as the definition the evaluator prints for it (its `ALL COLUMNS`
/// written out), as Cloud Spanner keeps it.
fn validate_exprs(
    schema: &mut Schema,
    stmt: &Statement,
    emulator_compat: bool,
) -> Result<(), Status> {
    use spanbolt_storage::expr::ExprKind;
    // Cloud Spanner reports a PostgreSQL definition's errors as the GoogleSQL ones; the emulator
    // analyses the translation bare.
    let parenthesized = schema.dialect == Dialect::GoogleSql || !emulator_compat;
    let (table, only): (&str, Option<&str>) = match stmt {
        Statement::Opaque {
            object,
            drop: false,
        } if object.kind == "PROPERTY GRAPH" => {
            let Some(ev) = expr_evaluator() else {
                return Ok(());
            };
            let ddl = ev
                .validate_property_graph(&std::sync::Arc::new(schema.clone()), &object.name)
                .map_err(to_status)?;
            if let Some(ddl) = ddl
                && let Some(o) = schema.opaque.iter_mut().find(|o| {
                    o.kind == "PROPERTY GRAPH" && o.name.eq_ignore_ascii_case(&object.name)
                })
            {
                o.ddl = ddl;
            }
            return Ok(());
        }
        Statement::CreateTable { table, .. } => (&table.name, None),
        Statement::AlterTable { table, action, .. } => match action {
            AlterTable::AddColumn { column, .. } | AlterTable::AlterColumn { column } => {
                (table, Some(column.name.as_str()))
            }
            AlterTable::SetColumnDefault { name, .. } => (table, Some(name.as_str())),
            AlterTable::AddCheck(c) => (table, Some(c.name.as_str())),
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    let Some(t) = schema.table(table) else {
        return Ok(());
    };
    let mut work: Vec<(String, ExprKind)> = Vec::new();
    for c in &t.columns {
        if only.is_some_and(|o| !o.eq_ignore_ascii_case(&c.name)) {
            continue;
        }
        if let Some(d) = &c.default {
            work.push((
                d.clone(),
                ExprKind::Default {
                    column: c.name.clone(),
                    ty: c.ty.clone(),
                },
            ));
        }
        if let Some((e, stored)) = c.generated.as_ref().and_then(|g| g.expr()) {
            work.push((
                e.to_string(),
                ExprKind::Generated {
                    column: c.name.clone(),
                    ty: c.ty.clone(),
                    stored,
                    parenthesized,
                },
            ));
        }
    }
    for ck in &t.checks {
        if only.is_none_or(|o| o.eq_ignore_ascii_case(&ck.name)) {
            // The emulator analyses a CHECK before it names an unnamed one.
            let name = if ck.generated_name {
                "<unnamed>".to_string()
            } else {
                ck.name.clone()
            };
            work.push((ck.expr.clone(), ExprKind::Check { name }));
        }
    }
    // Cloud Spanner analyses the virtual generated columns that read an altered column again
    // (DDL rejects a type change under a stored one outright, and the emulator under either).
    let mut dependents: Vec<(String, ExprKind)> = Vec::new();
    let mut altered = String::new();
    if let Statement::AlterTable {
        action: AlterTable::AlterColumn { column },
        ..
    } = stmt
        && !emulator_compat
    {
        altered = t
            .column(&column.name)
            .map_or_else(|| column.name.clone(), |c| c.name.clone());
        for c in &t.columns {
            let Some((e, false)) = c.generated.as_ref().and_then(|g| g.expr()) else {
                continue;
            };
            if !c.name.eq_ignore_ascii_case(&column.name)
                && spanbolt_storage::expr::column_references(e)
                    .iter()
                    .any(|w| w.eq_ignore_ascii_case(&column.name))
            {
                dependents.push((
                    e.to_string(),
                    ExprKind::Generated {
                        column: c.name.clone(),
                        ty: c.ty.clone(),
                        stored: false,
                        parenthesized,
                    },
                ));
            }
        }
    }
    if work.is_empty() && dependents.is_empty() {
        return Ok(());
    }
    let Some(ev) = expr_evaluator() else {
        return Ok(());
    };
    let catalog = spanbolt_storage::Catalog::build(schema).map_err(to_status)?;
    let Some(tm) = catalog.table_id(&t.name).map(|id| catalog.table(id)) else {
        return Ok(());
    };
    for (expr, kind) in &work {
        ev.validate(expr, tm, kind, schema).map_err(to_status)?;
    }
    for (expr, kind) in &dependents {
        if let Err(e) = ev.validate(expr, tm, kind, schema) {
            if e.code == spanbolt_storage::Code::Unimplemented {
                return Err(to_status(e));
            }
            return Err(Status::failed_precondition(format!(
                "Cannot change the column `{}.{}`. There is a dependent generated column that will become invalid: {}",
                t.name, altered, e.message
            )));
        }
    }
    Ok(())
}

/// Works out the types of a `CREATE INDEX`'s expression keys, which the statement needs to apply
/// (without the SQL engine they stay unknown, and applying it is UNIMPLEMENTED).
fn type_index_expressions(schema: &Schema, stmt: &mut Statement) -> Result<(), Status> {
    let Statement::CreateIndex {
        index,
        if_not_exists,
        expressions,
    } = stmt
    else {
        return Ok(());
    };
    if expressions.is_empty() || *if_not_exists && schema.index(&index.name).is_some() {
        return Ok(());
    }
    let Some(ev) = expr_evaluator() else {
        return Ok(());
    };
    let Some(t) = schema.table(&index.table) else {
        return Ok(());
    };
    let catalog = spanbolt_storage::Catalog::build(schema).map_err(to_status)?;
    let Some(tm) = catalog.table_id(&t.name).map(|id| catalog.table(id)) else {
        return Ok(());
    };
    for e in expressions.iter_mut() {
        let written = e.origin.clone().unwrap_or_else(|| e.expr.clone());
        let ty = ev
            .expression_index_type(&e.expr, tm, &index.name, &written, schema)
            .map_err(to_status)?;
        e.ty = Some(ty);
    }
    Ok(())
}

/// Rejects an index that keys or stores a generated column that is not deterministic, which only
/// a virtual column can be.
fn check_index_determinism(schema: &Schema, stmt: &Statement) -> Result<(), Status> {
    let (name, columns): (&str, Vec<&str>) = match stmt {
        Statement::CreateIndex { index, .. } => (
            &index.name,
            index
                .key
                .iter()
                .map(|k| k.column.as_str())
                .chain(index.storing.iter().map(String::as_str))
                .collect(),
        ),
        Statement::AlterIndex {
            name,
            action: AlterIndex::AddStoredColumn(c),
        } => (name, vec![c.as_str()]),
        _ => return Ok(()),
    };
    let Some(index) = schema.index(name) else {
        return Ok(());
    };
    let Some(t) = schema.table(&index.table) else {
        return Ok(());
    };
    let generated: Vec<&str> = columns
        .iter()
        .filter_map(|c| t.columns.iter().find(|x| x.name.eq_ignore_ascii_case(c)))
        .filter(|c| c.generated.as_ref().and_then(|g| g.expr()).is_some())
        .map(|c| c.name.as_str())
        .collect();
    if generated.is_empty() {
        return Ok(());
    }
    let Some(ev) = expr_evaluator() else {
        return Ok(());
    };
    let catalog = spanbolt_storage::Catalog::build(schema).map_err(to_status)?;
    let Some(tm) = catalog.table_id(&t.name).map(|id| catalog.table(id)) else {
        return Ok(());
    };
    for column in generated {
        if let Some(c) = tm.columns.iter().find(|c| c.name == column)
            && let Some(expr) = c.expr.as_deref()
            && ev.non_deterministic(expr, tm)
        {
            return Err(Status::invalid_argument(format!(
                "Index `{}` references non-deterministic generated column `{column}`. Generated columns that are stored on index must have expressions that yield the same value when data is written or when data is read. So having non-deterministic functions such as COMMIT_TIMESTAMP(), CURRENT_DATE() or CURRENT_TIMESTAMP() inside expressions are not allowed.",
                index.name
            )));
        }
    }
    Ok(())
}

/// Applies one statement to `schema`, returning the data checks the existing rows must pass.
fn apply_schema(
    schema: &mut Schema,
    sql: &str,
    descriptors: &Arc<Vec<u8>>,
    emulator_compat: bool,
) -> Result<Vec<DataCheck>, Status> {
    let ddl = |e: spanbolt_ddl::DdlError| to_status(e.into());
    if schema.dialect == Dialect::PostgreSql {
        return apply_pg_schema(schema, sql, emulator_compat);
    }
    let mut stmt = if emulator_compat {
        spanbolt_ddl::parse_statement_emulator_compat(sql)
    } else {
        spanbolt_ddl::parse_statement(sql)
    }
    .map_err(ddl)?;
    if let Statement::CreateProtoBundle { descriptors: d, .. }
    | Statement::AlterProtoBundle { descriptors: d, .. } = &mut stmt
    {
        *d = Some(descriptors.clone());
    }
    type_index_expressions(schema, &mut stmt)?;
    let checks = schema.data_checks(&stmt);
    reject_not_null_without_default(&stmt, &checks)?;
    // `CREATE OR REPLACE VIEW` of an existing view words a bad query differently, and must
    // keep the views that read it valid.
    let replaced = match &stmt {
        Statement::CreateView {
            view,
            or_replace: true,
        } if schema.views.contains_key(&view.name.to_ascii_lowercase()) => {
            Some(Arc::new(schema.clone()))
        }
        _ => None,
    };
    let graph_change = expr_evaluator()
        .and_then(|ev| Some((ev, graph_change(schema, &stmt)?, Arc::new(schema.clone()))));
    let mut view_changes: Vec<SchemaChange> = view_change(schema, &stmt).into_iter().collect();
    view_changes.extend(table_name_changes(schema, &stmt));
    let view_change = expr_evaluator()
        .filter(|_| !view_changes.is_empty())
        .map(|ev| (ev, Arc::new(schema.clone())));
    if emulator_compat {
        schema.apply_emulator_compat(&stmt).map_err(ddl)?;
    } else {
        schema.apply(&stmt).map_err(ddl)?;
    }
    validate_exprs(schema, &stmt, emulator_compat)?;
    check_index_determinism(schema, &stmt)?;
    if let Statement::CreateView { view, .. } = &stmt
        && let Some(ev) = expr_evaluator()
    {
        ev.validate_view(&Arc::new(schema.clone()), &view.name, replaced.as_ref())
            .map_err(to_status)?;
    }
    if let Some((ev, change, before)) = graph_change {
        ev.check_graph_dependents(&before, &Arc::new(schema.clone()), &change)
            .map_err(to_status)?;
    }
    if let Some((ev, before)) = view_change {
        let after = Arc::new(schema.clone());
        for change in &view_changes {
            ev.check_view_dependents(&before, &after, change)
                .map_err(to_status)?;
        }
    }
    Ok(checks)
}

/// The official emulator rejects ADD COLUMN NOT NULL without a default outright.
fn reject_not_null_without_default(stmt: &Statement, checks: &[DataCheck]) -> Result<(), Status> {
    for check in checks {
        if let DataCheck::TableEmpty { message, .. } = check
            && matches!(
                stmt,
                Statement::AlterTable {
                    action: AlterTable::AddColumn { .. },
                    ..
                }
            )
        {
            return Err(Status::unimplemented(message.clone()));
        }
    }
    Ok(())
}

/// [`apply_schema`] for a PostgreSQL database: spanner_pg translates the statement into the schema
/// model (expressions and view queries with their GoogleSQL translation), which the same schema
/// rules then apply, with the engine checking the translated expressions' types. spanner_pg has
/// already analysed the view queries.
fn apply_pg_schema(
    schema: &mut Schema,
    sql: &str,
    emulator_compat: bool,
) -> Result<Vec<DataCheck>, Status> {
    let ddl = |e: spanbolt_ddl::DdlError| to_status(e.into());
    let pg = spanbolt_storage::pg::pg_ddl().map_err(to_status)?;
    let mut stmt = pg
        .statement(schema, sql, emulator_compat)
        .map_err(|e| to_status(prod_pg_type_error(e, emulator_compat)))?;
    type_index_expressions(schema, &mut stmt)?;
    let checks = schema.data_checks(&stmt);
    reject_not_null_without_default(&stmt, &checks)?;
    // A replaced view must keep the views that read it valid, and a table a view reads by a name
    // it loses must keep them valid too (the emulator; Cloud Spanner refuses the rename).
    let replaced = matches!(&stmt, Statement::CreateView { view, or_replace: true }
        if schema.views.contains_key(&view.name.to_ascii_lowercase()));
    let name_changes = table_name_changes(schema, &stmt);
    let before = expr_evaluator()
        .filter(|_| replaced || !name_changes.is_empty())
        .map(|ev| (ev, Arc::new(schema.clone())));
    if emulator_compat {
        schema.apply_emulator_compat(&stmt).map_err(ddl)?;
    } else {
        reject_ttl_over_no_action(schema, &stmt)?;
        schema
            .apply(&stmt)
            .map_err(|e| production_pg_error(&stmt, ddl(e)))?;
    }
    validate_exprs(schema, &stmt, emulator_compat)?;
    if let Some((ev, before)) = before {
        let after = Arc::new(schema.clone());
        if let Statement::CreateView { view, .. } = &stmt
            && replaced
        {
            ev.check_replaced_view(&before, &after, &view.name)
                .map_err(to_status)?;
        }
        for change in &name_changes {
            ev.check_view_dependents(&before, &after, change)
                .map_err(to_status)?;
        }
    }
    pg.after_apply(schema, &stmt);
    check_index_determinism(schema, &stmt)?;
    Ok(checks)
}

/// spanner_pg refuses a type Spanner lacks (`oid`) or a type modifier (`numeric(10,2)`) with
/// FAILED_PRECONDITION; production with INVALID_ARGUMENT and the same words.
fn prod_pg_type_error(
    e: spanbolt_storage::Error,
    emulator_compat: bool,
) -> spanbolt_storage::Error {
    use spanbolt_storage::Code;
    let m = &e.message;
    let unsupported = (m.starts_with("Type <") && m.ends_with("> is not supported."))
        || m.starts_with("Type modifier is not supported for type <");
    if !emulator_compat && e.code == Code::FailedPrecondition && unsupported {
        return spanbolt_storage::Error::invalid_argument(e.message);
    }
    e
}

/// Cloud Spanner refuses a TTL on a table with an interleaved descendant that doesn't cascade
/// deletes (checked for PostgreSQL databases).
fn reject_ttl_over_no_action(schema: &Schema, stmt: &Statement) -> Result<(), Status> {
    let Statement::AlterTable {
        table,
        action: AlterTable::AddRowDeletionPolicy(_) | AlterTable::ReplaceRowDeletionPolicy(_),
        ..
    } = stmt
    else {
        return Ok(());
    };
    let Some(root) = schema.table(table) else {
        return Ok(());
    };
    let mut parents = vec![root.name.clone()];
    while let Some(parent) = parents.pop() {
        for t in schema.tables.values() {
            let Some(il) = t
                .interleave
                .as_ref()
                .filter(|il| il.parent.eq_ignore_ascii_case(&parent))
            else {
                continue;
            };
            if il.in_parent && il.on_delete == OnDelete::NoAction {
                return Err(Status::invalid_argument(format!(
                    "Cannot create row deletion policy on {} because there is a descendant Table {} with ON DELETE NO ACTION.",
                    root.name, t.name
                )));
            }
            parents.push(t.name.clone());
        }
    }
    Ok(())
}

/// Cloud Spanner's code for dropping an indexed column of a PostgreSQL database, and its wording
/// for a DROP of a sequence or view that doesn't exist and for schemas.
fn production_pg_error(stmt: &Statement, e: Status) -> Status {
    if e.code() == tonic::Code::FailedPrecondition
        && matches!(
            stmt,
            Statement::AlterTable {
                action: AlterTable::DropColumn { .. },
                ..
            }
        )
        && e.message().contains("because it is used by index")
    {
        return Status::invalid_argument(e.message());
    }
    if let Statement::DropSchema { name, .. } = stmt
        && e.code() == tonic::Code::FailedPrecondition
        && e.message().starts_with("Cannot drop schema")
    {
        return Status::invalid_argument(format!(
            "Cannot drop schema {name} because there are still other schema objects defined within it."
        ));
    }
    if e.code() != tonic::Code::NotFound {
        return e;
    }
    if let Some(schema) = e.message().strip_prefix("Schema not found: ") {
        return Status::not_found(format!("Schema `{schema}` not found."));
    }
    match stmt {
        Statement::DropSequence { name, .. } => Status::not_found(name.clone()),
        Statement::DropView { name, .. } => Status::not_found(format!("VIEW not found: {name}")),
        _ => e,
    }
}

/// The column `stmt` drops or alters, when a view of `schema` names its table.
fn view_change(schema: &Schema, stmt: &Statement) -> Option<SchemaChange> {
    let Statement::AlterTable {
        table: t, action, ..
    } = stmt
    else {
        return None;
    };
    let name = match action {
        AlterTable::DropColumn { name } => name,
        AlterTable::AlterColumn { column } => &column.name,
        _ => return None,
    };
    let t = schema.table(t)?;
    let column = t.column(name)?.name.clone();
    let table = t.name.clone();
    if !view_reads(schema, &table) {
        return None;
    }
    Some(match action {
        AlterTable::DropColumn { .. } => SchemaChange::DropColumn { table, column },
        _ => SchemaChange::AlterColumn { table, column },
    })
}

/// Whether a view of `schema` names `name`.
fn view_reads(schema: &Schema, name: &str) -> bool {
    schema
        .views
        .values()
        .any(|v| spanbolt_storage::expr::mentions(&v.sql, name))
}

/// The names a table loses through `stmt` (a rename, a dropped synonym) that a view of `schema`
/// reads by. Cloud Spanner refuses to rename such a table; the emulator renames it and checks the
/// views again.
fn table_name_changes(schema: &Schema, stmt: &Statement) -> Vec<SchemaChange> {
    let gone = |table: &str, name: &str| {
        let name = schema.table(name).map_or(name, |t| t.name.as_str());
        view_reads(schema, name).then(|| SchemaChange::TableNameGone {
            table: table.to_string(),
            name: name.to_string(),
        })
    };
    match stmt {
        Statement::AlterTable { table, action, .. } => match action {
            AlterTable::Rename { to } => gone(to, table).into_iter().collect(),
            AlterTable::RenameWithSynonym { to, synonym }
                if !synonym.eq_ignore_ascii_case(table) =>
            {
                gone(to, table).into_iter().collect()
            }
            AlterTable::DropSynonym(s) => {
                let Some(t) = schema.table(table) else {
                    return Vec::new();
                };
                view_reads(schema, s)
                    .then(|| SchemaChange::TableNameGone {
                        table: t.name.clone(),
                        name: s.clone(),
                    })
                    .into_iter()
                    .collect()
            }
            _ => Vec::new(),
        },
        Statement::RenameTables { renames } => renames
            .iter()
            .filter_map(|(from, to)| gone(to, from))
            .collect(),
        _ => Vec::new(),
    }
}

/// What `stmt` drops or changes that a property graph of `schema` may use: only when a graph's
/// definition names the table or view, so other statements skip the check.
fn graph_change(schema: &Schema, stmt: &Statement) -> Option<SchemaChange> {
    let graphs: Vec<&str> = schema
        .opaque
        .iter()
        .filter(|o| o.kind == "PROPERTY GRAPH")
        .map(|o| o.ddl.as_str())
        .collect();
    if graphs.is_empty() {
        return None;
    }
    let table = |name: &str| schema.table(name).map(|t| t.name.clone());
    let view = |name: &str| {
        schema
            .views
            .values()
            .find(|v| v.name.eq_ignore_ascii_case(name))
            .map(|v| v.name.clone())
    };
    let column = |t: &str, c: &str| {
        let t = schema.table(t)?;
        let c = t.columns.iter().find(|x| x.name.eq_ignore_ascii_case(c))?;
        Some((t.name.clone(), c.name.clone()))
    };
    let change = match stmt {
        Statement::DropTable { name, .. } => SchemaChange::DropTable(table(name)?),
        Statement::DropView { name, .. } => SchemaChange::DropView(view(name)?),
        Statement::CreateView {
            view: v,
            or_replace: true,
        } => SchemaChange::ReplaceView(view(&v.name)?),
        Statement::AlterTable {
            table: t, action, ..
        } => match action {
            AlterTable::DropColumn { name } => {
                let (table, column) = column(t, name)?;
                SchemaChange::DropColumn { table, column }
            }
            AlterTable::AlterColumn { column: c } => {
                let (table, column) = column(t, &c.name)?;
                SchemaChange::AlterColumn { table, column }
            }
            _ => return None,
        },
        _ => return None,
    };
    let object = match &change {
        SchemaChange::DropTable(n) | SchemaChange::DropView(n) | SchemaChange::ReplaceView(n) => n,
        SchemaChange::DropColumn { table, .. }
        | SchemaChange::AlterColumn { table, .. }
        | SchemaChange::TableNameGone { table, .. } => table,
    };
    graphs
        .iter()
        .any(|g| spanbolt_storage::expr::mentions(g, object))
        .then_some(change)
}

#[tonic::async_trait]
impl DatabaseAdmin for DatabaseAdminService {
    async fn list_databases(
        &self,
        req: Request<da::ListDatabasesRequest>,
    ) -> Result<Response<da::ListDatabasesResponse>, Status> {
        let req = req.get_ref();
        let inst = self.emu.instance(&req.parent)?;
        let all: Vec<_> = inst
            .databases
            .read()
            .values()
            .map(|d| to_proto(d, self.emu.emulator_compat))
            .collect();
        let (databases, next_page_token) = page(
            all,
            |d: &da::Database| &d.name,
            req.page_size,
            &req.page_token,
        );
        Ok(Response::new(da::ListDatabasesResponse {
            databases,
            next_page_token,
        }))
    }

    async fn create_database(
        &self,
        req: Request<da::CreateDatabaseRequest>,
    ) -> Result<Response<Operation>, Status> {
        let req = req.into_inner();
        let postgresql = req.database_dialect == da::DatabaseDialect::Postgresql as i32;
        let compat = self.emu.emulator_compat;
        let id = if postgresql {
            let pg = spanbolt_storage::pg::pg_ddl().map_err(to_status)?;
            let id = pg.database_id(&req.create_statement);
            if compat {
                id.map_err(to_status)?
            } else {
                // Cloud Spanner words every bad create statement of a PostgreSQL database alike,
                // and takes its schema only through UpdateDatabaseDdl (the emulator applies it).
                let id = match id {
                    Ok(id) if names::validate_database_id(&id).is_ok() => id,
                    _ => return Err(Status::invalid_argument(PG_INVALID_CREATE)),
                };
                if !req.extra_statements.is_empty() {
                    return Err(Status::invalid_argument(
                        "DDL statements other than <CREATE DATABASE> are not allowed in database creation request for PostgreSQL-enabled databases.",
                    ));
                }
                id
            }
        } else {
            names::parse_create_database(&req.create_statement)?
        };
        names::validate_database_id(&id)?;
        self.emu.instance(&req.parent)?;
        let name = format!("{}/databases/{id}", req.parent);
        let mut empty = DbState::new(Schema {
            dialect: if postgresql {
                Dialect::PostgreSql
            } else {
                Dialect::GoogleSql
            },
            ..Schema::default()
        })
        .map_err(to_status)?;
        // `apply_ddl` takes the DDL rules from the state: `extra_statements` follow the server's
        // mode, as every later UpdateDatabaseDdl does.
        empty.prod_messages = !self.emu.emulator_compat;
        let entry = self.emu.add_database(&name, || {
            let state = apply_ddl(
                &empty,
                &name,
                &req.extra_statements,
                &Arc::new(req.proto_descriptors.clone()),
                self.emu.clock.now(),
                None,
            )
            .map_err(DdlFailure::into_status)?;
            self.emu.new_database((*state.schema).clone())
        })?;
        let proto = to_proto(&entry, self.emu.emulator_compat);
        let meta = da::CreateDatabaseMetadata {
            database: name.clone(),
        };
        let op = done(
            format!("{name}/operations/_auto_op_{}", self.emu.opaque_id()),
            any(&format!("{TYPE_PREFIX}CreateDatabaseMetadata"), &meta),
            any(&format!("{TYPE_PREFIX}Database"), &proto),
        );
        Ok(Response::new(self.emu.put_operation(op)))
    }

    async fn get_database(
        &self,
        req: Request<da::GetDatabaseRequest>,
    ) -> Result<Response<da::Database>, Status> {
        let entry = self.emu.database(&req.get_ref().name)?;
        Ok(Response::new(to_proto(&entry, self.emu.emulator_compat)))
    }

    async fn update_database(
        &self,
        req: Request<da::UpdateDatabaseRequest>,
    ) -> Result<Response<Operation>, Status> {
        // The emulator doesn't implement UpdateDatabase.
        if self.emu.emulator_compat {
            return Err(Status::unimplemented(""));
        }
        let req = req.into_inner();
        let spec = req
            .database
            .ok_or_else(|| Status::invalid_argument("Missing database"))?;
        let entry = self.emu.database(&spec.name)?;
        let masked = req
            .update_mask
            .as_ref()
            .is_none_or(|m| m.paths.iter().any(|p| p == "enable_drop_protection"));
        if masked {
            entry.drop_protection.store(
                spec.enable_drop_protection,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        let proto = to_proto(&entry, self.emu.emulator_compat);
        let meta = da::UpdateDatabaseMetadata {
            request: None,
            progress: None,
            cancel_time: None,
        };
        let op = done(
            format!(
                "{}/operations/_auto_op_{}",
                entry.name,
                self.emu.opaque_id()
            ),
            any(&format!("{TYPE_PREFIX}UpdateDatabaseMetadata"), &meta),
            any(&format!("{TYPE_PREFIX}Database"), &proto),
        );
        Ok(Response::new(self.emu.put_operation(op)))
    }

    async fn update_database_ddl(
        &self,
        req: Request<da::UpdateDatabaseDdlRequest>,
    ) -> Result<Response<Operation>, Status> {
        crate::timing::note(
            req.extensions(),
            || req.get_ref().statements.join(";\n"),
            Some(req.get_ref().statements.len() as u64),
        );
        let req = req.into_inner();
        if !req.operation_id.is_empty() && !valid_operation_id(&req.operation_id) {
            return Err(Status::invalid_argument(format!(
                "Invalid operation id: {}.",
                req.operation_id
            )));
        }
        let entry = self.emu.database(&req.database)?;
        if req.statements.is_empty() {
            return Err(Status::invalid_argument(
                "Missing statements in the request.",
            ));
        }
        let op_name = format!(
            "{}/operations/{}",
            entry.name,
            if req.operation_id.is_empty() {
                format!("_auto_op_{}", self.emu.opaque_id())
            } else {
                req.operation_id.clone()
            }
        );
        if !req.operation_id.is_empty() && self.emu.operation(&op_name).is_ok() {
            return Err(Status::already_exists(format!(
                "Operation already exists: {op_name}"
            )));
        }
        // Cloud Spanner rejects the request when a statement doesn't parse. Past that, a statement
        // that is invalid against the schema, or whose rows violate it, fails the operation and
        // keeps the statements before it. The emulator (`--emulator-compat`) fails the request
        // and applies nothing for an invalid statement, and keeps the statements before one the
        // rows violate. UNIMPLEMENTED always fails the request.
        let compat = self.emu.emulator_compat;
        let postgresql = entry.db.latest().state.schema.dialect == Dialect::PostgreSql;
        if !compat {
            for sql in &req.statements {
                if postgresql {
                    spanbolt_storage::pg::pg_ddl()
                        .and_then(|pg| pg.check_syntax(sql))
                        .map_err(|e| to_status(prod_pg_type_error(e, false)))?;
                } else {
                    spanbolt_ddl::parse_statement(sql).map_err(|e| to_status(e.into()))?;
                }
            }
        }
        let mut schema_error: Option<Status> = None;
        let mut op_error: Option<(usize, Status)> = None;
        let descriptors = Arc::new(req.proto_descriptors.clone());
        let draws = entry.db.draws();
        let result = entry.db.update_state(|s, now| {
            let (mut keep, mut status) = match apply_ddl(
                s,
                &entry.name,
                &req.statements,
                &descriptors,
                now,
                Some(&draws),
            ) {
                Ok(next) => return Ok((next, req.statements.join("; "))),
                Err(DdlFailure::Schema(_, e))
                    if compat || e.code() == tonic::Code::Unimplemented =>
                {
                    let err = spanbolt_storage::Error::new(code_of(&e), e.message());
                    schema_error = Some(e);
                    return Err(err);
                }
                Err(DdlFailure::Schema(i, e) | DdlFailure::Data(i, e)) => (i, e),
            };
            // The statements before the failing one. A schema failure is found before the rows
            // are checked, so they can still fail on the rows of an earlier statement: then that
            // one is the error, and fewer statements are kept.
            let next = loop {
                if keep == 0 {
                    break None;
                }
                match apply_ddl(
                    s,
                    &entry.name,
                    &req.statements[..keep],
                    &descriptors,
                    now,
                    Some(&draws),
                ) {
                    Ok(next) => break Some(next),
                    Err(DdlFailure::Schema(i, e) | DdlFailure::Data(i, e)) => {
                        keep = i;
                        status = e;
                    }
                }
            };
            let err = spanbolt_storage::Error::new(code_of(&status), status.message());
            op_error = Some((keep, status));
            next.map(|next| (next, req.statements[..keep].join("; ")))
                .ok_or(err)
        });
        if let Some(e) = schema_error {
            return Err(e);
        }
        let committed = match (&result, &op_error) {
            (Ok(_), Some((keep, _))) => *keep,
            (Ok(_), None) => req.statements.len(),
            (Err(_), Some(_)) => 0,
            (Err(e), None) => return Err(to_status(e.clone())),
        };
        let meta = da::UpdateDatabaseDdlMetadata {
            database: entry.name.clone(),
            statements: req.statements.clone(),
            commit_timestamps: match &result {
                Ok(ts) => vec![ts.to_proto(); committed],
                Err(_) => Vec::new(),
            },
            ..Default::default()
        };
        let meta = any(&format!("{TYPE_PREFIX}UpdateDatabaseDdlMetadata"), &meta);
        let op = match op_error {
            Some((_, e)) => failed(op_name, meta, &e),
            None => done(
                op_name,
                meta,
                any("type.googleapis.com/google.protobuf.Empty", &()),
            ),
        };
        Ok(Response::new(self.emu.put_operation(op)))
    }

    async fn drop_database(
        &self,
        req: Request<da::DropDatabaseRequest>,
    ) -> Result<Response<()>, Status> {
        self.emu.drop_database(&req.get_ref().database)?;
        Ok(Response::new(()))
    }

    async fn get_database_ddl(
        &self,
        req: Request<da::GetDatabaseDdlRequest>,
    ) -> Result<Response<da::GetDatabaseDdlResponse>, Status> {
        let entry = self.emu.database(&req.get_ref().database)?;
        let schema = &entry.db.latest().state.schema;
        if schema.dialect == Dialect::PostgreSql {
            let id = names::database_name(&entry.name)?.id;
            let statements = spanbolt_storage::pg::pg_ddl()
                .and_then(|pg| pg.get_ddl(schema, self.emu.emulator_compat, id))
                .map_err(to_status)?;
            return Ok(Response::new(da::GetDatabaseDdlResponse {
                statements,
                proto_descriptors: Vec::new(),
            }));
        }
        // The emulator leaves roles and grants out of GetDatabaseDdl.
        let statements = if self.emu.emulator_compat {
            let mut out = schema.to_ddl_emulator_compat();
            // The emulator prints a graph from its analysed form, not as it was written.
            if let Some(ev) = expr_evaluator() {
                let printed = ev.emulator_graph_ddl(&entry.db.latest().state);
                for o in schema.opaque.iter().filter(|o| o.kind == "PROPERTY GRAPH") {
                    let Some((_, p)) = printed
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(&o.name))
                    else {
                        continue;
                    };
                    if let Some(s) = out.iter_mut().find(|s| **s == o.ddl) {
                        s.clone_from(p);
                    }
                }
            }
            out
        } else {
            schema.to_ddl()
        };
        Ok(Response::new(da::GetDatabaseDdlResponse {
            statements,
            proto_descriptors: schema
                .proto_bundle
                .as_ref()
                .map(|b| b.descriptors.to_vec())
                .unwrap_or_default(),
        }))
    }

    async fn set_iam_policy(
        &self,
        _: Request<iam::SetIamPolicyRequest>,
    ) -> Result<Response<iam::Policy>, Status> {
        Err(unimplemented("SetIamPolicy"))
    }

    async fn get_iam_policy(
        &self,
        _: Request<iam::GetIamPolicyRequest>,
    ) -> Result<Response<iam::Policy>, Status> {
        Err(unimplemented("GetIamPolicy"))
    }

    async fn test_iam_permissions(
        &self,
        _: Request<iam::TestIamPermissionsRequest>,
    ) -> Result<Response<iam::TestIamPermissionsResponse>, Status> {
        Err(unimplemented("TestIamPermissions"))
    }

    async fn create_backup(
        &self,
        _: Request<da::CreateBackupRequest>,
    ) -> Result<Response<Operation>, Status> {
        Err(unimplemented("CreateBackup"))
    }

    async fn copy_backup(
        &self,
        _: Request<da::CopyBackupRequest>,
    ) -> Result<Response<Operation>, Status> {
        Err(unimplemented("CopyBackup"))
    }

    async fn get_backup(
        &self,
        _: Request<da::GetBackupRequest>,
    ) -> Result<Response<da::Backup>, Status> {
        Err(unimplemented("GetBackup"))
    }

    async fn update_backup(
        &self,
        _: Request<da::UpdateBackupRequest>,
    ) -> Result<Response<da::Backup>, Status> {
        Err(unimplemented("UpdateBackup"))
    }

    async fn delete_backup(
        &self,
        _: Request<da::DeleteBackupRequest>,
    ) -> Result<Response<()>, Status> {
        Err(unimplemented("DeleteBackup"))
    }

    async fn list_backups(
        &self,
        _: Request<da::ListBackupsRequest>,
    ) -> Result<Response<da::ListBackupsResponse>, Status> {
        Ok(Response::new(da::ListBackupsResponse::default()))
    }

    async fn restore_database(
        &self,
        _: Request<da::RestoreDatabaseRequest>,
    ) -> Result<Response<Operation>, Status> {
        Err(unimplemented("RestoreDatabase"))
    }

    async fn list_database_operations(
        &self,
        req: Request<da::ListDatabaseOperationsRequest>,
    ) -> Result<Response<da::ListDatabaseOperationsResponse>, Status> {
        // The emulator leaves the method unimplemented (an empty message); its longrunning
        // ListOperations on `<database>/operations` lists a database's operations.
        if self.emu.emulator_compat {
            return Err(Status::unimplemented(""));
        }
        let req = req.get_ref();
        names::instance_from_name(&req.parent)?;
        self.emu.instance(&req.parent)?;
        let keep = crate::services::operations::operation_filter(&req.filter)?;
        // Every database's operations, dropped databases' included (production keeps listing
        // them, `Emulator::drop_database`); backups' are ListBackupOperations'.
        let ops = self
            .emu
            .operations_under(&format!("{}/databases/", req.parent))
            .into_iter()
            .filter(|o| {
                o.name
                    .split_once("/databases/")
                    .is_some_and(|(_, rest)| rest.split('/').nth(1) == Some("operations"))
            })
            .filter(|o| keep(o));
        let (operations, next_page_token) =
            page(ops, |o: &Operation| &o.name, req.page_size, &req.page_token);
        Ok(Response::new(da::ListDatabaseOperationsResponse {
            operations,
            next_page_token,
        }))
    }

    async fn list_backup_operations(
        &self,
        _: Request<da::ListBackupOperationsRequest>,
    ) -> Result<Response<da::ListBackupOperationsResponse>, Status> {
        Ok(Response::new(da::ListBackupOperationsResponse::default()))
    }

    async fn list_database_roles(
        &self,
        req: Request<da::ListDatabaseRolesRequest>,
    ) -> Result<Response<da::ListDatabaseRolesResponse>, Status> {
        // The emulator leaves the method unimplemented (an empty message).
        if self.emu.emulator_compat {
            return Err(Status::unimplemented(""));
        }
        let req = req.get_ref();
        let entry = self.emu.database(&req.parent)?;
        let schema = &entry.db.latest().state.schema;
        // Production lists the database's roles and the system roles every database has.
        let roles = schema
            .opaque
            .iter()
            .filter(|o| o.kind == "ROLE")
            .map(|o| o.name.as_str())
            .chain(spanbolt_ddl::SYSTEM_ROLES)
            .map(|r| da::DatabaseRole {
                name: format!("{}/databaseRoles/{r}", entry.name),
            });
        let (database_roles, next_page_token) = page(
            roles,
            |r: &da::DatabaseRole| &r.name,
            req.page_size,
            &req.page_token,
        );
        Ok(Response::new(da::ListDatabaseRolesResponse {
            database_roles,
            next_page_token,
        }))
    }

    async fn add_split_points(
        &self,
        req: Request<da::AddSplitPointsRequest>,
    ) -> Result<Response<da::AddSplitPointsResponse>, Status> {
        self.emu.database(&req.get_ref().database)?;
        Ok(Response::new(da::AddSplitPointsResponse {}))
    }

    async fn create_backup_schedule(
        &self,
        _: Request<da::CreateBackupScheduleRequest>,
    ) -> Result<Response<da::BackupSchedule>, Status> {
        Err(unimplemented("CreateBackupSchedule"))
    }

    async fn get_backup_schedule(
        &self,
        _: Request<da::GetBackupScheduleRequest>,
    ) -> Result<Response<da::BackupSchedule>, Status> {
        Err(unimplemented("GetBackupSchedule"))
    }

    async fn update_backup_schedule(
        &self,
        _: Request<da::UpdateBackupScheduleRequest>,
    ) -> Result<Response<da::BackupSchedule>, Status> {
        Err(unimplemented("UpdateBackupSchedule"))
    }

    async fn delete_backup_schedule(
        &self,
        _: Request<da::DeleteBackupScheduleRequest>,
    ) -> Result<Response<()>, Status> {
        Err(unimplemented("DeleteBackupSchedule"))
    }

    async fn list_backup_schedules(
        &self,
        _: Request<da::ListBackupSchedulesRequest>,
    ) -> Result<Response<da::ListBackupSchedulesResponse>, Status> {
        Ok(Response::new(da::ListBackupSchedulesResponse::default()))
    }

    async fn internal_update_graph_operation(
        &self,
        _: Request<da::InternalUpdateGraphOperationRequest>,
    ) -> Result<Response<da::InternalUpdateGraphOperationResponse>, Status> {
        Err(unimplemented("InternalUpdateGraphOperation"))
    }
}

/// The emulator's operation ids: a lowercase letter, then 1 to 127 lowercase letters, digits or `_`.
fn valid_operation_id(id: &str) -> bool {
    let b = id.as_bytes();
    (2..=128).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn code_of(s: &Status) -> spanbolt_storage::Code {
    use spanbolt_storage::Code;
    match s.code() {
        tonic::Code::NotFound => Code::NotFound,
        tonic::Code::AlreadyExists => Code::AlreadyExists,
        tonic::Code::FailedPrecondition => Code::FailedPrecondition,
        tonic::Code::Unimplemented => Code::Unimplemented,
        tonic::Code::Unavailable => Code::Unavailable,
        _ => Code::InvalidArgument,
    }
}
