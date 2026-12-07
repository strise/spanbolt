//! INSERT, UPDATE and DELETE (with THEN RETURN), applied to the transaction's private view.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
use googlesql_sys::proto::any_resolved_statement_proto::Node as StmtNode;
use googlesql_sys::proto::resolved_insert_stmt_enums::InsertMode;
use googlesql_sys::proto::*;
use spanbolt_proto::spanner as pb;
use spanbolt_storage::key::{encode_key, prefix_end};
use spanbolt_storage::{
    Code, Error, IndexId, KeySet, Mutation, Result, TableId, TableMeta, Timestamp, Value,
    WriteKind, index_prefix,
};
use spanbolt_txn::ReadWriteTxn;

use crate::catalog::SqlCatalog;
use crate::engine::metadata;
use crate::exec::{BoxOp, Cx, Env, Eval, Row};
use crate::plan::{Planner, Scope, call_base, col_type, fn_name};
use crate::prepared::Prepared;
use crate::types::{Type, unimplemented};
use crate::validate::Node;

/// A value written by DML: an expression, the commit timestamp, or NULL (DEFAULT without one).
enum Val {
    Expr(Eval),
    CommitTs,
    /// The DEFAULT keyword: the column's default, or NULL without one.
    Default,
}

enum Source {
    Values(Vec<Vec<Val>>),
    Query { op: BoxOp, positions: Vec<usize> },
}

/// The conflicts an INSERT skips instead of failing (INSERT OR IGNORE, ON CONFLICT DO NOTHING).
#[derive(Default)]
struct Skip {
    /// A row whose primary key exists.
    key: bool,
    /// A row whose key in one of these unique indexes exists.
    indexes: Vec<IndexId>,
}

/// `ON CONFLICT ... DO UPDATE`: a row whose conflict target matches an existing row updates that
/// row instead, as the emulator runs it (an INSERT of the other rows, then an UPDATE).
struct Upsert {
    /// The unique index the conflict target names; `None`: the primary key.
    index: Option<IndexId>,
    /// SET items, over the existing row followed by the excluded (proposed) row.
    sets: Vec<(usize, Val)>,
    /// Per SET item, the excluded column it copies unchanged (`SET c = excluded.d`): a pending
    /// commit timestamp there is written as one.
    copies: Vec<Option<usize>>,
    filter: Option<Eval>,
    /// Excluded columns SET values (other than plain copies) and WHERE read.
    reads: Vec<usize>,
    /// `--emulator-compat`: the statement sets a key column, which the emulator rejects once a
    /// row is updated.
    sets_key: bool,
    /// The statement is an INSERT OR UPDATE in disguise (`translatable`).
    translated: bool,
}

enum Kind {
    Insert {
        mode: WriteKind,
        ignore: Skip,
        upsert: Option<Box<Upsert>>,
        columns: Vec<usize>,
        source: Source,
    },
    Update {
        scan: BoxOp,
        sets: Vec<(usize, Val)>,
        /// `--emulator-compat`: the statement sets a key column, which the emulator rejects only
        /// once a row matches (Cloud Spanner rejects the statement).
        sets_key: bool,
    },
    Delete {
        scan: BoxOp,
    },
}

struct Returning {
    /// The target table's columns the expressions read (pending commit timestamps fail them).
    columns: Vec<usize>,
    exprs: Vec<Eval>,
    /// Positions in `row ++ computed ++ [action]`.
    positions: Vec<usize>,
}

pub struct DmlPlan {
    table: TableId,
    kind: Kind,
    returning: Option<Returning>,
    /// The statement reads other rows through subqueries (not partitionable).
    has_subquery: bool,
    /// `--emulator-compat`: an INSERT ... ON CONFLICT the emulator runs as separate statements,
    /// which returns no row type when RETURNING has no rows.
    bare_empty_returning: bool,
}

impl DmlPlan {
    /// The statement's plan: `Apply Mutations` over the rows it writes. `stats`: the root's
    /// execution stats, which Cloud Spanner reports in PLAN mode too (no rows).
    pub fn explain(
        &self,
        b: &mut crate::query_plan::PlanBuilder,
        stats: crate::query_plan::NodeStats,
    ) -> usize {
        let cat = b.catalog;
        let table = cat.table(self.table).name.clone();
        let operation = match &self.kind {
            Kind::Insert { mode, .. } => match mode {
                WriteKind::Insert => "INSERT",
                WriteKind::Update => "UPDATE",
                WriteKind::InsertOrUpdate => "INSERT_OR_UPDATE",
                WriteKind::Replace => "REPLACE",
            },
            Kind::Update { .. } => "UPDATE",
            Kind::Delete { .. } => "DELETE",
        };
        let root = b.node(
            "Apply Mutations",
            None,
            &[("operation_type", operation), ("table", &table)],
        );
        b.set_stats_always(root, stats);
        let ser = b.node("Serialize Result", None, &[]);
        b.link(root, ser, "", "");
        match &self.kind {
            Kind::Insert {
                source: Source::Values(rows),
                ..
            } => {
                let values_row = |b: &mut crate::query_plan::PlanBuilder| {
                    let c = b.node("Compute", None, &[]);
                    let u = b.node("Unit Relation", None, &[]);
                    b.link(c, u, "", "");
                    c
                };
                if rows.len() == 1 {
                    let c = values_row(b);
                    b.link(ser, c, "", "");
                } else {
                    let u = b.node("Union All", None, &[]);
                    b.link(ser, u, "", "");
                    for _ in rows {
                        let c = values_row(b);
                        b.link(u, c, "", "");
                    }
                }
            }
            Kind::Insert {
                source: Source::Query { op, .. },
                ..
            } => {
                b.child(ser, op.as_ref(), "");
            }
            Kind::Update { scan, .. } | Kind::Delete { scan } => {
                b.child(ser, scan.as_ref(), "");
            }
        }
        root
    }
}

fn nid(c: &Option<ResolvedColumnProto>) -> i64 {
    c.as_ref().and_then(|c| c.column_id).unwrap_or(-1)
}

fn is_pct(e: &AnyResolvedExprProto) -> bool {
    call_base(e).is_some_and(|b| fn_name(b) == "pending_commit_timestamp")
}

fn value(p: &mut Planner, dv: Option<&ResolvedDmlValueProto>, scope: &Scope) -> Result<Val> {
    let e = dv
        .and_then(|d| d.value.as_ref())
        .ok_or_else(|| Error::internal("DML value without expression"))?;
    if is_pct(e) {
        return Ok(Val::CommitTs);
    }
    if let Some(E::ResolvedDmldefaultNode(_)) = e.node {
        return Ok(Val::Default);
    }
    Ok(Val::Expr(p.expr(e, scope)?))
}

fn has_default(p: &Planner, table: TableId, col: usize) -> bool {
    let tm = p.cat.storage.table(table);
    p.cat
        .schema
        .table(&tm.name)
        .and_then(|t| t.columns.get(col))
        .is_some_and(|c| c.default.is_some() || c.generated.is_some())
}

fn table_layout(ts: &ResolvedTableScanProto, n: usize) -> Vec<i64> {
    let mut layout: Vec<i64> = (0..n).map(|c| -1_000_000 - c as i64).collect();
    if let Some(base) = &ts.parent {
        for (c, &i) in base.column_list.iter().zip(&ts.column_index_list) {
            if let Some(slot) = layout.get_mut(i as usize) {
                *slot = c.column_id.unwrap_or(-1);
            }
        }
    }
    layout
}

type Fields = Vec<(String, Type)>;

fn returning(
    p: &mut Planner,
    r: &Option<ResolvedReturningClauseProto>,
    ts: &ResolvedTableScanProto,
    layout: &[i64],
) -> Result<(Option<Returning>, Fields)> {
    let Some(r) = r else {
        return Ok((None, Vec::new()));
    };
    let read: Vec<&AnyResolvedExprProto> = r
        .expr_list
        .iter()
        .filter_map(|cc| cc.expr.as_deref())
        .collect();
    let mut columns = crate::plan::columns_read(&read, ts, layout);
    // Plain column references are output columns without an expression.
    for oc in &r.output_column_list {
        if let Some(c) = layout.iter().position(|&l| l == nid(&oc.column))
            && !columns.contains(&c)
        {
            columns.push(c);
        }
    }
    let scope = Scope {
        cols: layout,
        up: Some(&Scope::TOP),
    };
    let mut ids: Vec<i64> = layout.to_vec();
    let mut exprs = Vec::new();
    for cc in &r.expr_list {
        let e = cc
            .expr
            .as_ref()
            .ok_or_else(|| Error::internal("returning without expr"))?;
        // Cloud Spanner rejects PENDING_COMMIT_TIMESTAMP() in THEN RETURN (as anywhere outside a
        // written value); the emulator returns its placeholder, the minimum timestamp.
        if p.opts.emulator_compat && is_pct(e) {
            let min: Eval = Arc::new(|_: &Cx, _: &Env| Ok(Value::Timestamp(Timestamp::MIN)));
            exprs.push(min);
        } else {
            exprs.push(p.expr(e, &scope)?);
        }
        ids.push(nid(&cc.column));
    }
    if let Some(a) = &r.action_column {
        ids.push(nid(&a.column));
    }
    let mut positions = Vec::new();
    let mut fields = Vec::new();
    for oc in &r.output_column_list {
        let c = oc
            .column
            .as_ref()
            .ok_or_else(|| Error::internal("output without column"))?;
        let id = c.column_id.unwrap_or(-1);
        positions.push(
            ids.iter()
                .position(|&x| x == id)
                .ok_or_else(|| Error::internal("THEN RETURN column not found"))?,
        );
        // Anonymous columns (`$col1`) have no name on the wire.
        let name = oc
            .name
            .clone()
            .filter(|n| !n.starts_with('$'))
            .unwrap_or_default();
        fields.push((name, col_type(c)?));
    }
    Ok((
        Some(Returning {
            columns,
            exprs,
            positions,
        }),
        fields,
    ))
}

fn insert(p: &mut Planner, ins: &ResolvedInsertStmtProto) -> Result<(DmlPlan, Fields)> {
    if let Some(b) = &ins.parent {
        p.statement_hints(Node::Insert, &b.hint_list)?;
    }
    let ts = ins
        .table_scan
        .as_ref()
        .ok_or_else(|| Error::internal("insert without table"))?;
    let (_, _, table) = p.dml_scan(ts, None)?;
    check_queue_insert(p, table, ins)?;
    let ncols = p.cat.storage.table(table).columns.len();
    let layout = table_layout(ts, ncols);
    let columns: Vec<usize> = ins
        .insert_column_list
        .iter()
        .map(|c| {
            let id = c.column_id.unwrap_or(-1);
            layout
                .iter()
                .position(|&l| l == id)
                .ok_or_else(|| Error::internal("insert column not in table"))
        })
        .collect::<Result<_>>()?;
    let (mode, key) = match ins.insert_mode.and_then(|m| InsertMode::try_from(m).ok()) {
        Some(InsertMode::OrIgnore) => (WriteKind::Insert, true),
        Some(InsertMode::OrUpdate) => (WriteKind::InsertOrUpdate, false),
        Some(InsertMode::OrReplace) => (WriteKind::Replace, false),
        _ => (WriteKind::Insert, false),
    };
    let (ignore, upsert) = match &ins.on_conflict_clause {
        Some(oc) => {
            let target = on_conflict(p, oc, table, &layout)?;
            if is_do_update(oc) {
                let up = upsert(p, ins, oc, ts, table, &layout, &columns, target)?;
                (Skip::default(), Some(Box::new(up)))
            } else {
                (target, None)
            }
        }
        None => (
            Skip {
                key,
                indexes: Vec::new(),
            },
            None,
        ),
    };
    let bare_empty_returning = p.opts.emulator_compat
        && ins.on_conflict_clause.is_some()
        && !upsert.as_ref().is_some_and(|u| u.translated);
    let source = if let Some(q) = &ins.query {
        let planned = p.scan(q, &Scope::TOP)?;
        let ids: Vec<i64> = ins
            .query_output_column_list
            .iter()
            .map(|c| c.column_id.unwrap_or(-1))
            .collect();
        let positions = crate::plan::positions(&planned.layout, &ids)?;
        Source::Query {
            op: planned.op,
            positions,
        }
    } else {
        let mut rows = Vec::new();
        for r in &ins.row_list {
            let mut vals = Vec::new();
            for (i, v) in r.value_list.iter().enumerate() {
                let _ = i;
                vals.push(value(p, Some(v), &Scope::TOP)?);
            }
            rows.push(vals);
        }
        Source::Values(rows)
    };
    let (ret, fields) = returning(p, &ins.returning, ts, &layout)?;
    Ok((
        DmlPlan {
            table,
            kind: Kind::Insert {
                mode,
                ignore,
                upsert,
                columns,
                source,
            },
            returning: ret,
            has_subquery: false,
            bare_empty_returning,
        },
        fields,
    ))
}

/// A unique index and the encoded index key (without the primary key suffix) a row would have.
type IndexKey = (IndexId, Vec<u8>);
/// Checks pending rows before a DML statement applies (`ReadWriteTxn::apply_dml_checked`).
type Check<'a> = dyn Fn(&[(TableId, usize)]) -> Result<()> + 'a;

/// The keys each row would have in the unique indexes ON CONFLICT DO NOTHING checks.
fn conflict_index_keys(
    state: &spanbolt_storage::DbState,
    tm: &TableMeta,
    indexes: &[IndexId],
    columns: &[usize],
    rows: &[Vec<Value>],
    defaults: &[(usize, usize)],
) -> Result<Vec<Vec<IndexKey>>> {
    if indexes.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(rows.len());
    for (r, row) in rows.iter().enumerate() {
        let mut full = vec![Value::Null; tm.columns.len()];
        let mut supplied = vec![false; tm.columns.len()];
        for (i, &c) in columns.iter().enumerate() {
            if !defaults.contains(&(r, i)) {
                full[c] = row[i].clone();
                supplied[c] = true;
            }
        }
        let mut keys = Vec::new();
        for &ix in indexes {
            let im = state.catalog.index(ix);
            if let Some(&c) = im.key.iter().find(|&&c| {
                let cm = &tm.columns[c];
                !supplied[c] && (cm.default.is_some() || cm.generated || cm.identity)
            }) {
                return Err(unimplemented(format!(
                    "ON CONFLICT DO NOTHING on index {} with a default or generated value for column {}",
                    im.name, tm.columns[c].name
                )));
            }
            let Some(pf) = index_prefix(im, &full)? else {
                continue;
            };
            keys.push((ix, pf));
        }
        out.push(keys);
    }
    Ok(out)
}

/// The rows ON CONFLICT DO NOTHING drops because an earlier row of the same statement has one of
/// their keys, before any row is checked against the table. With a conflict target the first row
/// in statement order wins; without one Cloud Spanner visits the rows in primary key order. A
/// dropped row claims no key, but a winner skipped later for clashing with the table does.
fn shadowed(ignore: &Skip, encs: &[Vec<u8>], index_keys: &[Vec<IndexKey>]) -> Vec<bool> {
    let mut order: Vec<usize> = (0..encs.len()).collect();
    if ignore.key && !ignore.indexes.is_empty() {
        order.sort_by(|&a, &b| encs[a].cmp(&encs[b]));
    }
    let mut pks: HashSet<&[u8]> = HashSet::new();
    let mut claimed: HashSet<&IndexKey> = HashSet::new();
    let mut out = vec![false; encs.len()];
    for r in order {
        let keys = index_keys.get(r).map(Vec::as_slice).unwrap_or_default();
        if (ignore.key && pks.contains(&encs[r][..])) || keys.iter().any(|k| claimed.contains(k)) {
            out[r] = true;
            continue;
        }
        if ignore.key {
            pks.insert(&encs[r]);
        }
        claimed.extend(keys);
    }
    out
}

/// A queue takes plain INSERTs and INSERT OR IGNORE only: both Spanners refuse ON CONFLICT and
/// the other insert modes, in that order (the emulator's `query_validator.cc`).
fn check_queue_insert(p: &Planner, table: TableId, ins: &ResolvedInsertStmtProto) -> Result<()> {
    use googlesql_sys::proto::resolved_on_conflict_clause_enums::ConflictAction;
    if !p.cat.storage.table(table).queue {
        return Ok(());
    }
    if let Some(oc) = &ins.on_conflict_clause {
        let action = match oc
            .conflict_action
            .and_then(|a| ConflictAction::try_from(a).ok())
        {
            Some(ConflictAction::Update) => "UPDATE",
            _ => "NOTHING",
        };
        return Err(Error::invalid_argument(format!(
            "On conflict action {action} is not supported on queues."
        )));
    }
    let mode = match ins.insert_mode.and_then(|m| InsertMode::try_from(m).ok()) {
        Some(InsertMode::OrUpdate) => "OR UPDATE",
        Some(InsertMode::OrReplace) => "OR REPLACE",
        _ => return Ok(()),
    };
    Err(Error::invalid_argument(format!(
        "Insert mode {mode} is not supported on queues."
    )))
}

fn is_do_update(oc: &ResolvedOnConflictClauseProto) -> bool {
    use googlesql_sys::proto::resolved_on_conflict_clause_enums::ConflictAction;
    oc.conflict_action
        .and_then(|a| ConflictAction::try_from(a).ok())
        == Some(ConflictAction::Update)
}

/// The conflict target of `ON CONFLICT [target] DO NOTHING | DO UPDATE`: without a target Cloud
/// Spanner skips rows that clash on the primary key or any unique index; a target names the
/// primary key or one unique index.
fn on_conflict(
    p: &Planner,
    oc: &ResolvedOnConflictClauseProto,
    table: TableId,
    layout: &[i64],
) -> Result<Skip> {
    let storage = &p.cat.storage;
    let tm = storage.table(table);
    let unique: Vec<IndexId> = tm
        .indexes
        .iter()
        .copied()
        .filter(|&ix| {
            let im = storage.index(ix);
            im.unique && !im.managed
        })
        .collect();
    let compat = p.opts.emulator_compat;
    let no_match = || {
        Error::new(
            if compat {
                Code::FailedPrecondition
            } else {
                Code::InvalidArgument
            },
            "There is no unique constraint matching the ON CONFLICT specification",
        )
    };
    // Neither Spanner nor the emulator takes a null-filtered unique index as the target; Spanner
    // also refuses one named by ON UNIQUE CONSTRAINT, and an empty target when the table has one.
    // PostgreSQL null-filters every key column of a unique index (NULLs are distinct there), and
    // `WHERE c IS NOT NULL` filters an index on any column, NOT NULL ones included.
    let null_filtered = |ix: IndexId| -> Result<()> {
        let im = storage.index(ix);
        let filtered = p
            .cat
            .schema
            .index(&im.name)
            .is_some_and(|i| i.filter.is_some());
        if !im.null_filtered && !filtered {
            return Ok(());
        }
        Err(Error::new(
            Code::Unimplemented,
            if compat {
                format!(
                    "Null filtered index as conflict target is not supported: {}",
                    im.name
                )
            } else {
                format!(
                    "ON CONFLICT clause with null filtering index as conflict target is not supported. Index: {}",
                    im.name
                )
            },
        ))
    };
    if let Some(name) = oc
        .unique_constraint_name
        .as_deref()
        .filter(|n| !n.is_empty())
    {
        let ix = unique
            .iter()
            .copied()
            .find(|&ix| storage.index(ix).name.eq_ignore_ascii_case(name))
            .ok_or_else(no_match)?;
        // The emulator only checks a target column list, not a named constraint.
        if !compat {
            null_filtered(ix)?;
        }
        return Ok(Skip {
            key: false,
            indexes: vec![ix],
        });
    }
    if oc.conflict_target_column_list.is_empty() {
        if compat {
            return Err(Error::new(
                Code::Unimplemented,
                "ON CONFLICT clause with empty conflict target in INSERT statement is not supported in Emulator",
            ));
        }
        for &ix in &unique {
            null_filtered(ix)?;
        }
        return Ok(Skip {
            key: true,
            indexes: unique,
        });
    }
    let mut target: Vec<usize> = oc
        .conflict_target_column_list
        .iter()
        .map(|c| {
            let id = c.column_id.unwrap_or(-1);
            layout
                .iter()
                .position(|&l| l == id)
                .ok_or_else(|| Error::internal("conflict target not in table"))
        })
        .collect::<Result<_>>()?;
    target.sort_unstable();
    target.dedup();
    let same = |cols: &[usize]| {
        let mut c = cols.to_vec();
        c.sort_unstable();
        c == target
    };
    if same(&tm.pk) {
        return Ok(Skip {
            key: true,
            indexes: Vec::new(),
        });
    }
    let ix = unique
        .into_iter()
        .find(|&ix| same(&storage.index(ix).key))
        .ok_or_else(no_match)?;
    null_filtered(ix)?;
    Ok(Skip {
        key: false,
        indexes: vec![ix],
    })
}

/// `ON CONFLICT (key) DO UPDATE SET` every inserted column to its `excluded` value, without a
/// WHERE: Cloud Spanner runs it as INSERT OR UPDATE (which may "set" the key to itself), and so
/// does the emulator in a PostgreSQL database.
fn translatable(ins: &ResolvedInsertStmtProto, oc: &ResolvedOnConflictClauseProto) -> bool {
    if oc.update_where_expression.is_some()
        || oc
            .unique_constraint_name
            .as_deref()
            .is_some_and(|n| !n.is_empty())
        || ins.insert_column_list.len() != oc.update_item_list.len()
    {
        return false;
    }
    let Some(rs) = &oc.insert_row_scan else {
        return false;
    };
    let name = |c: &ResolvedColumnProto| c.name.clone().unwrap_or_default();
    oc.update_item_list.iter().all(|item| {
        let Some(E::ResolvedColumnRefNode(t)) = item.target.as_ref().and_then(|t| t.node.as_ref())
        else {
            return false;
        };
        let Some(target) = t.column.as_ref() else {
            return false;
        };
        let Some(E::ResolvedColumnRefNode(v)) = item
            .set_value
            .as_ref()
            .and_then(|v| v.value.as_ref())
            .and_then(|v| v.node.as_ref())
        else {
            return false;
        };
        ins.insert_column_list
            .iter()
            .any(|c| name(c) == name(target))
            && rs
                .parent
                .iter()
                .flat_map(|b| &b.column_list)
                .any(|c| name(c) == name(target) && c.column_id == Some(nid(&v.column)))
    })
}

#[allow(clippy::too_many_arguments)]
fn upsert(
    p: &mut Planner,
    ins: &ResolvedInsertStmtProto,
    oc: &ResolvedOnConflictClauseProto,
    ts: &ResolvedTableScanProto,
    table: TableId,
    layout: &[i64],
    columns: &[usize],
    target: Skip,
) -> Result<Upsert> {
    let index = match (target.key, target.indexes.as_slice()) {
        (true, []) => None,
        (false, [ix]) => Some(*ix),
        _ => {
            return Err(unimplemented(
                "ON CONFLICT DO UPDATE without a conflict target",
            ));
        }
    };
    let tm = p.cat.storage.table(table).clone();
    let n = layout.len();
    let compat = p.opts.emulator_compat;
    let pg = p.cat.schema.dialect == spanbolt_ddl::Dialect::PostgreSql;
    let translated = index.is_none() && (!compat || pg) && translatable(ins, oc);
    let excluded: Vec<i64> = match &oc.insert_row_scan {
        Some(rs) => table_layout(rs, n),
        None => (0..n).map(|c| -2_000_000 - c as i64).collect(),
    };
    let both: Vec<i64> = layout.iter().chain(&excluded).copied().collect();
    let scope = Scope {
        cols: &both,
        up: Some(&Scope::TOP),
    };
    let mut exprs: Vec<&AnyResolvedExprProto> = Vec::new();
    let mut sets = Vec::new();
    let mut copies = Vec::new();
    let mut sets_key = false;
    for item in &oc.update_item_list {
        if !item.update_item_element_list.is_empty()
            || !item.delete_list.is_empty()
            || !item.update_list.is_empty()
            || !item.insert_list.is_empty()
        {
            return Err(unimplemented("Nested UPDATE items"));
        }
        let Some(E::ResolvedColumnRefNode(t)) = item.target.as_ref().and_then(|t| t.node.as_ref())
        else {
            return Err(unimplemented("ON CONFLICT DO UPDATE of a nested field"));
        };
        let col = layout
            .iter()
            .position(|&l| l == nid(&t.column))
            .ok_or_else(|| Error::internal("update target not in table"))?;
        if tm.is_key_column(col) {
            if translated {
                continue;
            }
            if !compat {
                return Err(Error::invalid_argument(format!(
                    "Key column {} cannot be updated.",
                    tm.columns[col].name
                )));
            }
            sets_key = true;
            continue;
        }
        let e = item.set_value.as_ref().and_then(|v| v.value.as_ref());
        let copy = match e.and_then(|e| e.node.as_ref()) {
            Some(E::ResolvedColumnRefNode(c)) => excluded.iter().position(|&x| x == nid(&c.column)),
            _ => None,
        };
        let val = value(p, item.set_value.as_ref(), &scope)?;
        if matches!(val, Val::Default) && has_default(p, table, col) {
            return Err(unimplemented("DEFAULT values in DML"));
        }
        if let Some(e) = e
            && copy.is_none()
        {
            exprs.push(e);
        }
        if let Some(c) = copy {
            reads_excluded(&tm, columns, c)?;
        }
        sets.push((col, val));
        copies.push(copy);
    }
    let filter = match oc.update_where_expression.as_deref() {
        Some(w) => {
            exprs.push(w);
            Some(p.expr(w, &scope)?)
        }
        None => None,
    };
    let mut table_reads = crate::plan::columns_read(&exprs, ts, layout);
    table_reads.sort_unstable();
    table_reads.dedup();
    p.reads.push(crate::prepared::ScanRead {
        table,
        index: None,
        columns: table_reads,
    });
    let mut reads = match &oc.insert_row_scan {
        Some(rs) => crate::plan::columns_read(&exprs, rs, &excluded),
        None => Vec::new(),
    };
    reads.sort_unstable();
    reads.dedup();
    for &c in &reads {
        reads_excluded(&tm, columns, c)?;
    }
    Ok(Upsert {
        index,
        sets,
        copies,
        filter,
        reads,
        sets_key,
        translated,
    })
}

/// `excluded.c` for a column the INSERT leaves to its DEFAULT or generation: not supported.
fn reads_excluded(tm: &TableMeta, columns: &[usize], c: usize) -> Result<()> {
    let cm = &tm.columns[c];
    if !columns.contains(&c) && (cm.default.is_some() || cm.generated || cm.identity) {
        return Err(unimplemented(format!(
            "ON CONFLICT DO UPDATE reading excluded.{}, which the INSERT leaves to its default or generated value",
            cm.name
        )));
    }
    Ok(())
}

fn update(p: &mut Planner, up: &ResolvedUpdateStmtProto) -> Result<(DmlPlan, Fields)> {
    if let Some(b) = &up.parent {
        p.statement_hints(Node::Update, &b.hint_list)?;
    }
    if up.from_scan.is_some() || up.array_offset_column.is_some() {
        return Err(unimplemented("UPDATE with FROM or nested updates"));
    }
    let ts = up
        .table_scan
        .as_ref()
        .ok_or_else(|| Error::internal("update without table"))?;
    let (scan, layout, table) = p.dml_scan(ts, up.where_expr.as_deref())?;
    let tm = p.cat.storage.table(table).clone();
    if tm.queue {
        return Err(Error::invalid_argument(if p.opts.emulator_compat {
            format!("UPDATE is not supported on Queue {}", tm.name)
        } else {
            "DML not supported for queues.".to_string()
        }));
    }
    let scope = Scope {
        cols: &layout,
        up: Some(&Scope::TOP),
    };
    let mut sets = Vec::new();
    let mut sets_key = false;
    for item in &up.update_item_list {
        if !item.update_item_element_list.is_empty()
            || !item.delete_list.is_empty()
            || !item.update_list.is_empty()
            || !item.insert_list.is_empty()
        {
            return Err(unimplemented("Nested UPDATE items"));
        }
        let target = item
            .target
            .as_ref()
            .ok_or_else(|| Error::internal("update without target"))?;
        let mut val = value(p, item.set_value.as_ref(), &scope)?;
        let id = match target.node.as_ref() {
            Some(E::ResolvedColumnRefNode(c)) => nid(&c.column),
            Some(E::ResolvedGetProtoFieldNode(_)) => {
                let Val::Expr(v) = val else {
                    return Err(unimplemented("UPDATE of a proto field to DEFAULT"));
                };
                let (id, ev) = p.proto_field_update(target, v, &scope)?;
                let read = crate::plan::columns_read(&[target], ts, &layout);
                p.reads.push(crate::prepared::ScanRead {
                    table,
                    index: None,
                    columns: read,
                });
                val = Val::Expr(ev);
                id
            }
            _ => return Err(unimplemented("UPDATE of a nested field")),
        };
        let col = layout
            .iter()
            .position(|&l| l == id)
            .ok_or_else(|| Error::internal("update target not in table"))?;
        if tm.is_key_column(col) {
            if !p.opts.emulator_compat {
                return Err(Error::invalid_argument(format!(
                    "Key column {} cannot be updated.",
                    tm.columns[col].name
                )));
            }
            sets_key = true;
            continue;
        }
        if matches!(val, Val::Default) && has_default(p, table, col) {
            return Err(unimplemented("DEFAULT values in DML"));
        }
        if let Some(e) = item.set_value.as_ref().and_then(|v| v.value.as_ref()) {
            let read = crate::plan::columns_read(&[e], ts, &layout);
            p.reads.push(crate::prepared::ScanRead {
                table,
                index: None,
                columns: read,
            });
        }
        sets.push((col, val));
    }
    let (ret, fields) = returning(p, &up.returning, ts, &layout)?;
    Ok((
        DmlPlan {
            table,
            kind: Kind::Update {
                scan,
                sets,
                sets_key,
            },
            returning: ret,
            has_subquery: false,
            bare_empty_returning: false,
        },
        fields,
    ))
}

fn delete(p: &mut Planner, del: &ResolvedDeleteStmtProto) -> Result<(DmlPlan, Fields)> {
    if let Some(b) = &del.parent {
        p.statement_hints(Node::Delete, &b.hint_list)?;
    }
    if del.using_scan.is_some() || del.array_offset_column.is_some() {
        return Err(unimplemented("DELETE with USING or nested deletes"));
    }
    let ts = del
        .table_scan
        .as_ref()
        .ok_or_else(|| Error::internal("delete without table"))?;
    let (scan, layout, table) = p.dml_scan(ts, del.where_expr.as_deref())?;
    let (ret, fields) = returning(p, &del.returning, ts, &layout)?;
    Ok((
        DmlPlan {
            table,
            kind: Kind::Delete { scan },
            returning: ret,
            has_subquery: false,
            bare_empty_returning: false,
        },
        fields,
    ))
}

pub fn plan(p: &mut Planner, node: &StmtNode) -> Result<(DmlPlan, Fields)> {
    let before = p.subqueries;
    let (mut plan, fields) = match node {
        StmtNode::ResolvedInsertStmtNode(ins) => insert(p, ins)?,
        StmtNode::ResolvedUpdateStmtNode(up) => update(p, up)?,
        StmtNode::ResolvedDeleteStmtNode(del) => delete(p, del)?,
        _ => return Err(unimplemented("This statement kind")),
    };
    plan.has_subquery = p.subqueries > before;
    Ok((plan, fields))
}

/// Cloud Spanner rejects an UPDATE that has to rewrite an index entry holding a column the
/// transaction wrote with PENDING_COMMIT_TIMESTAMP() (the emulator allows it since 1.5.57). The
/// error is a constraint error: the commit fails with it too.
fn check_index_rewrite(
    cat: &spanbolt_storage::Catalog,
    tm: &TableMeta,
    table: TableId,
    sets: &[(usize, Val)],
    pending: &[(TableId, usize)],
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    for &ix in &tm.indexes {
        let im = cat.index(ix);
        if !sets.iter().any(|(c, _)| im.entry_columns.contains(c)) {
            continue;
        }
        if let Some(&c) = im
            .entry_columns
            .iter()
            .find(|&&c| pending.contains(&(table, c)) && !sets.iter().any(|(s, _)| *s == c))
        {
            let e = spanbolt_storage::pending::pending_column_error(cat, table, c, true);
            return Err(Error::constraint(e.code, e.message));
        }
    }
    Ok(())
}

/// A commit timestamp written to a column without `allow_commit_timestamp`. The emulator names
/// the column `Table.Column`; Cloud Spanner (`prod`) names only the column in DML.
fn check_commit_ts(tm: &TableMeta, col: usize, prod: bool) -> Result<()> {
    if tm.columns[col].allow_commit_timestamp {
        return Ok(());
    }
    let column = match prod {
        true => tm.columns[col].name.clone(),
        false => format!("{}.{}", tm.name, tm.columns[col].name),
    };
    Err(Error::constraint(
        Code::FailedPrecondition,
        format!(
            "Cannot write commit timestamp because the allow_commit_timestamp column option is not set to true for column {column}, or for all corresponding shared key columns in this table's interleaved table hierarchy."
        ),
    ))
}

#[allow(clippy::too_many_arguments)]
/// Evaluates one row's written values, appending them to `row` (whose length is the cell
/// offset) and recording commit-timestamp cells as `(r, cell)`.
fn eval_vals(
    cx: &Cx,
    env: &Env,
    vals: &[(usize, &Val)],
    tm: &TableMeta,
    r: usize,
    row: &mut Vec<Value>,
    ts_cells: &mut Vec<(usize, usize)>,
    defaults: &mut Vec<(usize, usize)>,
) -> Result<()> {
    for (col, v) in vals {
        match v {
            Val::Expr(e) => row.push(e(cx, env)?),
            Val::Default => {
                defaults.push((r, row.len()));
                row.push(Value::Null);
            }
            Val::CommitTs => {
                check_commit_ts(tm, *col, cx.state.prod_messages)?;
                ts_cells.push((r, row.len()));
                row.push(Value::Null);
            }
        }
    }
    Ok(())
}

/// An INSERT of a key that exists. `repeated`: an earlier row of the same statement wrote it.
/// Cloud Spanner (`prod`) rejects that as INVALID_ARGUMENT, and a key that existed before the
/// statement (also one this transaction wrote) as ALREADY_EXISTS, both with the key as
/// `[1,x]`; the emulator words both with `{pk#id:1}`.
fn duplicate_key(tm: &TableMeta, key: &[Value], repeated: bool, prod: bool) -> Error {
    if !prod {
        return Error::constraint(
            Code::AlreadyExists,
            format!(
                "Failed to insert row with primary key {} due to previously {} row",
                pk_debug(tm, key),
                if repeated { "inserted" } else { "existing" }
            ),
        );
    }
    let key = spanbolt_storage::state::prod_key(key);
    if repeated {
        Error::constraint(
            Code::InvalidArgument,
            format!(
                "Row {key} in {} was already inserted in this transaction.",
                tm.name
            ),
        )
    } else {
        Error::constraint(
            Code::AlreadyExists,
            format!("Row {key} in table {} already exists", tm.name),
        )
    }
}

fn pk_debug(tm: &TableMeta, key: &[Value]) -> String {
    let parts: Vec<String> = tm
        .pk
        .iter()
        .zip(key)
        .map(|(&c, v)| {
            let shown = match v {
                Value::String(s) => format!("\"{s}\""),
                Value::Null => "NULL".to_string(),
                other => crate::cast::to_string(other)
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
            };
            format!("pk#{}:{shown}", tm.columns[c].name)
        })
        .collect();
    format!("({{{}}})", parts.join(", "))
}

/// An INSERT's rows with their keys. The key columns and the columns their DEFAULT or generation
/// reads are computed per row as storage stores them; those the statement leaves to a DEFAULT or an
/// identity (absent, or written as `DEFAULT`) are written explicitly, so the key checks, THEN RETURN
/// and the stored row agree on one value (`GENERATE_UUID()` differs on every call). Other omitted
/// columns stay omitted: INSERT OR UPDATE keeps them on an existing row.
struct KeyedRows {
    columns: Vec<usize>,
    rows: Vec<Vec<Value>>,
    keys: Vec<Vec<Value>>,
    /// `(row, position in columns)` of the cells written as `DEFAULT` that storage fills.
    defaults: Vec<(usize, usize)>,
}

fn keyed_rows(
    tm: &TableMeta,
    columns: &[usize],
    mut rows: Vec<Vec<Value>>,
    defaults: Vec<(usize, usize)>,
    now: Timestamp,
    seq: &spanbolt_storage::sequence::SeqCx,
) -> Result<KeyedRows> {
    use spanbolt_storage::expr::{compute_row, mentions};
    let fillable = |c: usize| tm.columns[c].default.is_some() || tm.columns[c].identity;
    let key_reads = |c: usize| {
        tm.pk.iter().any(|&k| {
            let km = &tm.columns[k];
            [&km.default, &km.expr]
                .into_iter()
                .flatten()
                .any(|e| mentions(e, &tm.columns[c].name))
        })
    };
    let needed: Vec<bool> = (0..tm.columns.len())
        .map(|c| tm.pk.contains(&c) || key_reads(c))
        .collect();
    let computes = tm.pk.iter().any(|k| !columns.contains(k))
        || defaults.iter().any(|&(_, i)| needed[columns[i]]);
    if !computes {
        let keys = rows
            .iter()
            .map(|row| {
                tm.pk
                    .iter()
                    .map(|k| {
                        columns
                            .iter()
                            .position(|c| c == k)
                            .map_or(Value::Null, |i| row[i].clone())
                    })
                    .collect()
            })
            .collect();
        return Ok(KeyedRows {
            columns: columns.to_vec(),
            rows,
            keys,
            defaults,
        });
    }
    let absent: Vec<usize> = (0..tm.columns.len())
        .filter(|&c| needed[c] && fillable(c) && !columns.contains(&c))
        .collect();
    let mut defaulted: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    for &(r, i) in &defaults {
        defaulted[r].push(i);
    }
    let mut keys = Vec::with_capacity(rows.len());
    for (row, defaulted) in rows.iter_mut().zip(&defaulted) {
        let mut full = vec![Value::Null; tm.columns.len()];
        let mut supplied = vec![false; tm.columns.len()];
        for (i, &c) in columns.iter().enumerate() {
            if !defaulted.contains(&i) {
                full[c] = row[i].clone();
                supplied[c] = true;
            }
        }
        compute_row(
            tm,
            &mut full,
            now,
            &|c| needed[c] && !supplied[c],
            &|c| needed[c],
            seq,
        )?;
        for &i in defaulted.iter().filter(|&&i| needed[columns[i]]) {
            row[i] = full[columns[i]].clone();
        }
        row.extend(absent.iter().map(|&c| full[c].clone()));
        keys.push(tm.pk.iter().map(|&k| full[k].clone()).collect());
    }
    Ok(KeyedRows {
        columns: [columns, &absent].concat(),
        rows,
        keys,
        defaults: defaults
            .into_iter()
            .filter(|&(_, i)| !needed[columns[i]])
            .collect(),
    })
}

/// `Cannot affect a row second time`: two rows of an ON CONFLICT DO UPDATE (or of the INSERT OR
/// UPDATE it stands for) with the same conflict target key.
fn affected_twice(tm: &TableMeta, cols: &[usize], vals: &[Value], prod: bool) -> Error {
    if prod {
        let shown: Vec<String> = vals
            .iter()
            .map(|v| match v {
                Value::Null => "NULL".to_string(),
                Value::String(s) => s.to_string(),
                other => crate::cast::to_string(other)
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
            })
            .collect();
        return Error::new(
            Code::OutOfRange,
            format!(
                "Cannot affect a row second time for key ({})",
                shown.join(", ")
            ),
        );
    }
    let types: Vec<&spanbolt_ddl::ColumnType> = cols.iter().map(|&c| &tm.columns[c].ty).collect();
    Error::invalid_argument(format!(
        "Cannot affect a row second time for key: {}",
        spanbolt_storage::state::key_debug(vals, &types)
    ))
}

/// Runs an INSERT ... ON CONFLICT DO UPDATE over its evaluated rows: rows whose conflict target
/// key exists update that row (when WHERE holds), the others are inserted. Returns the count.
#[allow(clippy::too_many_arguments)]
fn run_upsert(
    cx: &Cx,
    rw: &ReadWriteTxn,
    tm: &TableMeta,
    table: TableId,
    up: &Upsert,
    rows: KeyedRows,
    ts_cells: &[(usize, usize)],
    check: &Check,
    partitioned: bool,
    keys_after: &mut Vec<(Vec<Value>, &'static str)>,
) -> Result<usize> {
    let state = cx.state;
    let n = tm.columns.len();
    let prod = state.prod_messages;
    let KeyedRows {
        columns,
        rows,
        keys,
        defaults,
    } = rows;
    let target_cols: Vec<usize> = match up.index {
        None => tm.pk.clone(),
        Some(ix) => state.catalog.index(ix).key.clone(),
    };
    if let Some(ix) = up.index
        && let Some(&c) = target_cols.iter().find(|&&c| {
            let cm = &tm.columns[c];
            (!columns.contains(&c) || defaults.iter().any(|&(_, i)| columns[i] == c))
                && (cm.default.is_some() || cm.generated || cm.identity)
        })
    {
        return Err(unimplemented(format!(
            "ON CONFLICT DO UPDATE on index {} with a default or generated value for column {}",
            state.catalog.index(ix).name,
            tm.columns[c].name
        )));
    }
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    // (row, the existing row's primary key, the existing row)
    let mut existing: Vec<(usize, Vec<Value>, Vec<Value>)> = Vec::new();
    let mut new_rows: Vec<usize> = Vec::new();
    let mut fulls: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    for (r, (row, key)) in rows.iter().zip(&keys).enumerate() {
        let mut full = vec![Value::Null; n];
        for (i, &c) in columns.iter().enumerate() {
            full[c] = row[i].clone();
        }
        let vals: Vec<Value> = target_cols.iter().map(|&c| full[c].clone()).collect();
        let found = match up.index {
            None => {
                let enc = encode_key(key, &tm.pk_order)?;
                let found = state.tables[table]
                    .get(&enc[..])
                    .map(|row| (key.clone(), row.to_vec()));
                if !seen.insert(enc) {
                    return Err(affected_twice(tm, &target_cols, &vals, prod));
                }
                found
            }
            Some(ix) => {
                let im = state.catalog.index(ix);
                match index_prefix(im, &full)? {
                    None => None,
                    Some(pf) => {
                        let end = prefix_end(&pf);
                        let entry = state.indexes[ix]
                            .range::<_, [u8]>((
                                std::ops::Bound::Included(&pf[..]),
                                std::ops::Bound::Excluded(&end[..]),
                            ))
                            .next()
                            .map(|(_, e)| e.clone());
                        if !seen.insert(pf) {
                            return Err(affected_twice(tm, &target_cols, &vals, prod));
                        }
                        match entry {
                            Some(e) => {
                                let pk = spanbolt_storage::state::entry_pk(im, tm, &e);
                                let enc = encode_key(&pk, &tm.pk_order)?;
                                state.tables[table]
                                    .get(&enc[..])
                                    .map(|row| (pk, row.to_vec()))
                            }
                            None => None,
                        }
                    }
                }
            }
        };
        match found {
            Some((pk, old)) => existing.push((r, pk, old)),
            None => new_rows.push(r),
        }
        fulls.push(full);
    }
    let mut muts = Vec::new();
    // New rows: an INSERT, as the statement wrote them.
    let mut count = 0;
    if !new_rows.is_empty() {
        let any_default = new_rows
            .iter()
            .any(|r| defaults.iter().any(|(dr, _)| dr == r));
        let add = |keep: &[usize], rs: &[usize], muts: &mut Vec<Mutation>| {
            let mut out = Vec::with_capacity(rs.len());
            let mut cells = Vec::new();
            for (k, &r) in rs.iter().enumerate() {
                out.push(keep.iter().map(|&i| rows[r][i].clone()).collect());
                cells.extend(
                    ts_cells
                        .iter()
                        .filter(|(cr, _)| *cr == r)
                        .filter_map(|&(_, c)| keep.iter().position(|&x| x == c).map(|p| (k, p))),
                );
            }
            muts.push(Mutation::Write {
                kind: WriteKind::Insert,
                table,
                columns: keep.iter().map(|&i| columns[i]).collect(),
                rows: out,
                commit_ts_cells: cells,
            });
        };
        if any_default {
            // Rows naming DEFAULT omit those columns so storage fills the defaults.
            for &r in &new_rows {
                let keep: Vec<usize> = (0..columns.len())
                    .filter(|&i| !defaults.contains(&(r, i)))
                    .collect();
                add(&keep, &[r], &mut muts);
            }
        } else {
            let keep: Vec<usize> = (0..columns.len()).collect();
            add(&keep, &new_rows, &mut muts);
        }
        for &r in &new_rows {
            keys_after.push((keys[r].clone(), "INSERT"));
        }
        count += new_rows.len();
    }
    // Existing rows: an UPDATE of the row the conflict target found, over that row followed by
    // the excluded row.
    if !existing.is_empty() {
        let pending_col =
            |r: usize, c: usize| ts_cells.iter().any(|&(cr, i)| cr == r && columns[i] == c);
        let mut update_cols: Vec<usize> = tm.pk.clone();
        update_cols.extend(up.sets.iter().map(|(c, _)| *c));
        let mut out = Vec::new();
        let mut cells = Vec::new();
        for (r, pk, old) in existing {
            if let Some(&(_, i)) = defaults
                .iter()
                .find(|&&(dr, i)| dr == r && up.reads.contains(&columns[i]))
            {
                return Err(unimplemented(format!(
                    "ON CONFLICT DO UPDATE reading excluded.{}, which the INSERT sets to DEFAULT",
                    tm.columns[columns[i]].name
                )));
            }
            if up.reads.iter().any(|&c| pending_col(r, c)) {
                return Err(Error::invalid_argument(
                    crate::plan::PENDING_COMMIT_TIMESTAMP_USE,
                ));
            }
            let mut both = old;
            both.extend(fulls[r].iter().cloned());
            let env = Env {
                row: &both,
                up: Some(&Env::EMPTY),
            };
            if let Some(f) = &up.filter
                && f(cx, &env)? != Value::Bool(true)
            {
                continue;
            }
            if up.sets_key {
                return Err(Error::invalid_argument(
                    "Cannot modify a primary key column with UPDATE",
                ));
            }
            let k = out.len();
            let mut row = pk.clone();
            for ((col, val), copy) in up.sets.iter().zip(&up.copies) {
                if let Some(c) = copy
                    && pending_col(r, *c)
                {
                    check_commit_ts(tm, *col, cx.state.prod_messages)?;
                    cells.push((k, row.len()));
                    row.push(Value::Null);
                    continue;
                }
                match val {
                    Val::Expr(e) => row.push(e(cx, &env)?),
                    Val::Default => row.push(Value::Null),
                    Val::CommitTs => {
                        check_commit_ts(tm, *col, cx.state.prod_messages)?;
                        cells.push((k, row.len()));
                        row.push(Value::Null);
                    }
                }
            }
            keys_after.push((pk, "UPDATE"));
            out.push(row);
        }
        count += out.len();
        if !out.is_empty() {
            if prod {
                check_index_rewrite(&state.catalog, tm, table, &up.sets, &rw.pending_commit_ts())?;
            }
            muts.push(Mutation::Write {
                kind: WriteKind::Update,
                table,
                columns: update_cols,
                rows: out,
                commit_ts_cells: cells,
            });
        }
    }
    if !muts.is_empty() {
        rw.apply_dml_checked(muts, cx.now, check, !partitioned)?;
    }
    Ok(count)
}

/// What partitioned DML can't run. The emulator returns THEN RETURN rows; Cloud Spanner rejects them.
pub fn check_partitioned(d: &DmlPlan, emulator_compat: bool) -> Result<()> {
    if let Kind::Insert { .. } = d.kind {
        return Err(Error::invalid_argument(match emulator_compat {
            true => "INSERT is not supported for Partitioned DML",
            false => "INSERT is not supported for Partitioned DML.",
        }));
    }
    if d.has_subquery {
        return Err(Error::invalid_argument(
            "Partitioned DML only supports fully partitionable statements.",
        ));
    }
    if d.returning.is_some() && !emulator_compat {
        return Err(Error::new(
            Code::Unimplemented,
            "THEN RETURN is not supported in Partitioned DML.",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn execute(
    cat: &SqlCatalog,
    d: &DmlPlan,
    p: &Prepared,
    params: &[Value],
    rw: &ReadWriteTxn,
    now: Timestamp,
    database: &str,
    partitioned: bool,
    profile: Option<&crate::query_plan::Profile>,
) -> Result<pb::ResultSet> {
    let state = rw.current_state()?;
    let tm = state.catalog.table(d.table).clone();
    let draws = rw.database().draws();
    let cx = Cx {
        state: &state,
        cat,
        params,
        now,
        rw: Some(rw),
        database,
        with: RefCell::new(Vec::new()),
        memo: RefCell::new(HashMap::new()),
        seq: spanbolt_storage::sequence::SeqCx::new(&state.schema, Some(&draws)),
        profile,
    };
    // THEN RETURN can't read a column the transaction (this statement included) wrote with
    // PENDING_COMMIT_TIMESTAMP().
    let check = |pending: &[(TableId, usize)]| -> Result<()> {
        match &d.returning {
            Some(ret) if ret.columns.iter().any(|&c| pending.contains(&(d.table, c))) => Err(
                Error::invalid_argument(crate::plan::PENDING_COMMIT_TIMESTAMP_USE),
            ),
            _ => Ok(()),
        }
    };
    let top = Env::EMPTY;
    let pk_of = |row: &[Value]| -> Vec<Value> { tm.pk.iter().map(|&c| row[c].clone()).collect() };
    // THEN RETURN rows: deleted rows as they were; inserted/updated ones read back afterwards.
    let mut affected: Vec<(Vec<Value>, &'static str)> = Vec::new();
    let mut keys_after: Vec<(Vec<Value>, &'static str)> = Vec::new();
    let count;
    match &d.kind {
        Kind::Insert {
            mode,
            ignore,
            upsert,
            columns,
            source,
        } => {
            let mut rows: Vec<Vec<Value>> = Vec::new();
            let mut ts_cells = Vec::new();
            let mut defaults: Vec<(usize, usize)> = Vec::new();
            match source {
                Source::Values(vrows) => {
                    for (r, vr) in vrows.iter().enumerate() {
                        let vals: Vec<(usize, &Val)> =
                            columns.iter().copied().zip(vr.iter()).collect();
                        let mut row = Vec::with_capacity(vals.len());
                        eval_vals(
                            &cx,
                            &top,
                            &vals,
                            &tm,
                            r,
                            &mut row,
                            &mut ts_cells,
                            &mut defaults,
                        )?;
                        rows.push(row);
                    }
                }
                Source::Query { op, positions } => {
                    for r in op.run(&cx, &top)? {
                        let r = r?;
                        rows.push(
                            positions
                                .iter()
                                .map(|&i| r.get(i).cloned().unwrap_or(Value::Null))
                                .collect(),
                        );
                    }
                }
            }
            let keyed = keyed_rows(&tm, columns, rows, defaults, now, &cx.seq)?;
            if let Some(up) = upsert {
                count = run_upsert(
                    &cx,
                    rw,
                    &tm,
                    d.table,
                    up,
                    keyed,
                    &ts_cells,
                    &check,
                    partitioned,
                    &mut keys_after,
                )?;
            } else {
                let KeyedRows {
                    columns,
                    rows,
                    keys,
                    defaults,
                } = keyed;
                let columns = &columns;
                let mut seen: HashSet<Vec<u8>> = HashSet::new();
                let index_keys =
                    conflict_index_keys(&state, &tm, &ignore.indexes, columns, &rows, &defaults)?;
                let encs = keys
                    .iter()
                    .map(|k| encode_key(k, &tm.pk_order))
                    .collect::<Result<Vec<_>>>()?;
                let dropped = shadowed(ignore, &encs, &index_keys);
                let mut kept_rows = Vec::new();
                let mut kept_cells = Vec::new();
                let mut kept_defaults: Vec<Vec<usize>> = Vec::new();
                for (r, ((row, key), enc)) in rows.into_iter().zip(keys).zip(encs).enumerate() {
                    if dropped[r] {
                        continue;
                    }
                    let repeated = seen.contains(&enc);
                    let exists = repeated || state.tables[d.table].get(&enc[..]).is_some();
                    if exists && *mode == WriteKind::Insert {
                        if ignore.key {
                            continue;
                        }
                        return Err(duplicate_key(&tm, &key, repeated, state.prod_messages));
                    }
                    if let Some(pfs) = index_keys.get(r)
                        && pfs.iter().any(|(ix, pf)| {
                            let end = prefix_end(pf);
                            state.indexes[*ix]
                                .range::<_, [u8]>((
                                    std::ops::Bound::Included(&pf[..]),
                                    std::ops::Bound::Excluded(&end[..]),
                                ))
                                .next()
                                .is_some()
                        })
                    {
                        continue;
                    }
                    seen.insert(enc);
                    let action = if exists { "UPDATE" } else { "INSERT" };
                    let new_r = kept_rows.len();
                    kept_cells.extend(
                        ts_cells
                            .iter()
                            .filter(|(cr, _)| *cr == r)
                            .map(|&(_, c)| (new_r, c)),
                    );
                    keys_after.push((key, action));
                    kept_defaults.push(
                        defaults
                            .iter()
                            .filter(|(dr, _)| *dr == r)
                            .map(|&(_, c)| c)
                            .collect(),
                    );
                    kept_rows.push(row);
                }
                count = kept_rows.len();
                if kept_defaults.iter().all(|d| d.is_empty()) {
                    if !kept_rows.is_empty() {
                        rw.apply_dml_checked(
                            vec![Mutation::Write {
                                kind: *mode,
                                table: d.table,
                                columns: columns.clone(),
                                rows: kept_rows,
                                commit_ts_cells: kept_cells,
                            }],
                            cx.now,
                            &check,
                            !partitioned,
                        )?;
                    }
                } else {
                    // Rows naming DEFAULT omit those columns so storage fills the defaults.
                    let mut muts = Vec::new();
                    for (r, (row, defs)) in kept_rows.into_iter().zip(kept_defaults).enumerate() {
                        let keep: Vec<usize> =
                            (0..columns.len()).filter(|i| !defs.contains(i)).collect();
                        let cells = kept_cells
                            .iter()
                            .filter(|(cr, _)| *cr == r)
                            .filter_map(|&(_, c)| keep.iter().position(|&k| k == c).map(|p| (0, p)))
                            .collect();
                        muts.push(Mutation::Write {
                            kind: *mode,
                            table: d.table,
                            columns: keep.iter().map(|&i| columns[i]).collect(),
                            rows: vec![keep.iter().map(|&i| row[i].clone()).collect()],
                            commit_ts_cells: cells,
                        });
                    }
                    rw.apply_dml_checked(muts, cx.now, &check, !partitioned)?;
                }
            }
        }
        Kind::Update {
            scan,
            sets,
            sets_key,
        } => {
            if state.prod_messages {
                check_index_rewrite(&state.catalog, &tm, d.table, sets, &rw.pending_commit_ts())?;
            }
            let olds: Vec<Row> = scan.run(&cx, &top)?.collect::<Result<_>>()?;
            if *sets_key && !olds.is_empty() {
                return Err(Error::invalid_argument(
                    "Cannot modify a primary key column with UPDATE",
                ));
            }
            let mut columns: Vec<usize> = tm.pk.clone();
            columns.extend(sets.iter().map(|(c, _)| *c));
            let vals: Vec<(usize, &Val)> = sets.iter().map(|(c, v)| (*c, v)).collect();
            let mut rows = Vec::with_capacity(olds.len());
            let mut ts_cells = Vec::new();
            for (r, old) in olds.iter().enumerate() {
                let env = Env {
                    row: old,
                    up: Some(&top),
                };
                let mut row = pk_of(old);
                eval_vals(
                    &cx,
                    &env,
                    &vals,
                    &tm,
                    r,
                    &mut row,
                    &mut ts_cells,
                    &mut Vec::new(),
                )?;
                keys_after.push((pk_of(old), "UPDATE"));
                rows.push(row);
            }
            count = rows.len();
            if !rows.is_empty() {
                rw.apply_dml_checked(
                    vec![Mutation::Write {
                        kind: WriteKind::Update,
                        table: d.table,
                        columns,
                        rows,
                        commit_ts_cells: ts_cells,
                    }],
                    cx.now,
                    &check,
                    !partitioned,
                )?;
            }
        }
        Kind::Delete { scan } => {
            let olds: Vec<Row> = scan.run(&cx, &top)?.collect::<Result<_>>()?;
            count = olds.len();
            if !olds.is_empty() {
                let keys = olds.iter().map(|o| pk_of(o)).collect();
                rw.apply_dml_checked(
                    vec![Mutation::Delete {
                        table: d.table,
                        keys: KeySet::keys(keys),
                    }],
                    cx.now,
                    &check,
                    !partitioned,
                )?;
            }
            affected = olds.into_iter().map(|o| (o, "DELETE")).collect();
        }
    }
    let mut out_rows = Vec::new();
    if let Some(ret) = &d.returning {
        if !keys_after.is_empty() {
            let after = rw.current_state()?;
            for (key, action) in keys_after {
                let enc = encode_key(&key, &tm.pk_order)?;
                if let Some(row) = after.tables[d.table].get(&enc[..]) {
                    affected.push((row.to_vec(), action));
                }
            }
        }
        for (row, action) in affected {
            let env = Env {
                row: &row,
                up: Some(&top),
            };
            let mut ext = row.clone();
            for e in &ret.exprs {
                ext.push(e(&cx, &env)?);
            }
            ext.push(Value::String(Arc::from(action)));
            out_rows.push(prost_types::ListValue {
                values: ret
                    .positions
                    .iter()
                    .map(|&i| ext.get(i).cloned().unwrap_or(Value::Null).to_proto())
                    .collect(),
            });
        }
    }
    let metadata = if out_rows.is_empty() && d.bare_empty_returning {
        metadata(&[])
    } else {
        metadata(&p.fields)
    };
    let rc = if partitioned {
        pb::result_set_stats::RowCount::RowCountLowerBound(count as i64)
    } else {
        pb::result_set_stats::RowCount::RowCountExact(count as i64)
    };
    Ok(pb::ResultSet {
        metadata: Some(metadata),
        rows: out_rows,
        stats: Some(pb::ResultSetStats {
            query_plan: None,
            query_stats: None,
            row_count: Some(rc),
        }),
        ..Default::default()
    })
}
