//! Expression index keys in key ranges (#316). An index on `(LOWER(S))` keys its entries on a
//! hidden generated column (`_ExpressionIndex_<index>_<k>`) that a query can't name, so a filter
//! `LOWER(S) = 'x'` narrows that index only when the planner recognises its operand as the key's
//! expression. Each key's expression is analysed once per catalog, as a query over its table
//! (`SELECT (expr) FROM table`, in the database's dialect), and compared node by node with the
//! filter's operand, columns by their position in the table.

use std::collections::HashMap;
use std::sync::Arc;

use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
use googlesql_sys::proto::any_resolved_scan_proto::Node as S;
use googlesql_sys::proto::any_resolved_statement_proto::Node as StmtNode;
use googlesql_sys::proto::{AnyResolvedExprProto, AnyResolvedScanProto};
use spanbolt_storage::TableId;

use crate::catalog::SqlCatalog;
use crate::plan::{call_base, full_fn_name, literal_of, type_of};
use crate::types;

/// The analysed expression of one expression index key.
#[derive(Debug)]
pub(crate) struct ExpressionKey {
    expr: AnyResolvedExprProto,
    /// The table column position of each column id `expr` reads.
    columns: HashMap<i64, usize>,
}

impl ExpressionKey {
    /// Whether `e`, an expression over a scan of the same table whose column ids `column_of`
    /// maps to table column positions, computes this key.
    pub(crate) fn matches(
        &self,
        e: &AnyResolvedExprProto,
        column_of: &dyn Fn(i64) -> Option<usize>,
    ) -> bool {
        same(e, column_of, &self.expr, &self.columns, 0)
    }
}

/// The analysed key of the hidden column at position `column` of table `tid`, when it is an
/// expression index key the analyser accepts as a query over its table. Cached in the catalog.
pub(crate) fn expression_key(
    cat: &SqlCatalog,
    tid: TableId,
    column: usize,
) -> Option<Arc<ExpressionKey>> {
    if let Some(k) = cat.expression_key_cached(tid, column) {
        return k;
    }
    let k = analyse(cat, tid, column).map(Arc::new);
    cat.store_expression_key(tid, column, k.clone());
    k
}

fn analyse(cat: &SqlCatalog, tid: TableId, column: usize) -> Option<ExpressionKey> {
    let tm = cat.storage.tables.get(tid)?;
    let name = &tm.columns.get(column)?.name;
    let t = cat.schema.table(&tm.name)?;
    let c = t
        .column_exact(name)
        .filter(|c| c.is_expression_index_key())?;
    let pg = cat.schema.dialect == spanbolt_ddl::Dialect::PostgreSql;
    let text = if pg {
        c.origin.as_deref()?
    } else {
        c.generated.as_ref()?.expr()?.0
    };
    let quote = |part: &str| {
        if pg {
            format!("\"{}\"", part.replace('"', "\"\""))
        } else {
            format!("`{}`", part.replace('`', "\\`"))
        }
    };
    let table: Vec<String> = tm.name.split('.').map(quote).collect();
    let sql = format!("SELECT ({text}) FROM {}", table.join("."));
    let stmt = crate::analyze::statement(cat, &sql, "{}", None).ok()?;
    let Some(StmtNode::ResolvedQueryStmtNode(q)) = stmt.node else {
        return None;
    };
    let [out] = q.output_column_list.as_slice() else {
        return None;
    };
    let scan = q.query.as_ref()?;
    let mut id = out.column.as_ref()?.column_id?;
    let mut expr = None;
    // Follow column references through computed columns (spanner_pg may project in steps).
    for _ in 0..8 {
        match definition(scan, id) {
            Some(e) => match e.node.as_ref()? {
                E::ResolvedColumnRefNode(r) => {
                    id = r.column.as_ref()?.column_id?;
                    expr = Some(e);
                }
                _ => {
                    expr = Some(e);
                    break;
                }
            },
            None => break,
        }
    }
    let mut columns = HashMap::new();
    table_columns(scan, &mut columns);
    Some(ExpressionKey {
        expr: expr?.clone(),
        columns,
    })
}

/// The expression a project scan below `s` computes column `id` with.
fn definition(s: &AnyResolvedScanProto, id: i64) -> Option<&AnyResolvedExprProto> {
    match s.node.as_ref()? {
        S::ResolvedProjectScanNode(p) => p
            .expr_list
            .iter()
            .find(|c| c.column.as_ref().and_then(|c| c.column_id) == Some(id))
            .and_then(|c| c.expr.as_deref())
            .or_else(|| definition(p.input_scan.as_deref()?, id)),
        S::ResolvedFilterScanNode(f) => definition(f.input_scan.as_deref()?, id),
        _ => None,
    }
}

/// The table column positions of the columns the table scan below `s` reads.
fn table_columns(s: &AnyResolvedScanProto, out: &mut HashMap<i64, usize>) {
    match s.node.as_ref() {
        Some(S::ResolvedTableScanNode(t)) => {
            if let Some(b) = &t.parent {
                for (c, &i) in b.column_list.iter().zip(&t.column_index_list) {
                    out.insert(c.column_id.unwrap_or(-1), i as usize);
                }
            }
        }
        Some(S::ResolvedProjectScanNode(p)) => {
            if let Some(i) = p.input_scan.as_deref() {
                table_columns(i, out);
            }
        }
        Some(S::ResolvedFilterScanNode(f)) => {
            if let Some(i) = f.input_scan.as_deref() {
                table_columns(i, out);
            }
        }
        _ => {}
    }
}

/// Whether `q` and `k` compute the same value: the same column references, literals, casts and
/// scalar function calls. Anything else doesn't match, which only leaves a range unnarrowed.
fn same(
    q: &AnyResolvedExprProto,
    q_column: &dyn Fn(i64) -> Option<usize>,
    k: &AnyResolvedExprProto,
    k_columns: &HashMap<i64, usize>,
    depth: usize,
) -> bool {
    if depth > 64 {
        return false;
    }
    let same_type = match (type_of(q), type_of(k)) {
        (Ok(a), Ok(b)) => types::same(&a, &b),
        _ => false,
    };
    if !same_type {
        return false;
    }
    let (Some(qn), Some(kn)) = (q.node.as_ref(), k.node.as_ref()) else {
        return false;
    };
    match (qn, kn) {
        (E::ResolvedColumnRefNode(a), E::ResolvedColumnRefNode(b)) => {
            let id = |c: &Option<googlesql_sys::proto::ResolvedColumnProto>| {
                c.as_ref().and_then(|c| c.column_id)
            };
            !a.is_correlated.unwrap_or(false)
                && match (id(&a.column).and_then(q_column), id(&b.column)) {
                    (Some(x), Some(y)) => k_columns.get(&y) == Some(&x),
                    _ => false,
                }
        }
        (E::ResolvedLiteralNode(_), E::ResolvedLiteralNode(_)) => {
            matches!((literal_of(q), literal_of(k)), (Some(a), Some(b)) if a == b)
        }
        (E::ResolvedCastNode(a), E::ResolvedCastNode(b)) => {
            a.return_null_on_error == b.return_null_on_error
                && a.extended_cast == b.extended_cast
                && a.type_modifiers == b.type_modifiers
                && a.format.is_none()
                && b.format.is_none()
                && a.time_zone.is_none()
                && b.time_zone.is_none()
                && match (a.expr.as_deref(), b.expr.as_deref()) {
                    (Some(x), Some(y)) => same(x, q_column, y, k_columns, depth + 1),
                    _ => false,
                }
        }
        (E::ResolvedFunctionCallBaseNode(_), E::ResolvedFunctionCallBaseNode(_)) => {
            let (Some(a), Some(b)) = (call_base(q), call_base(k)) else {
                return false;
            };
            full_fn_name(a) == full_fn_name(b)
                && a.signature == b.signature
                && a.error_mode == b.error_mode
                && a.collation_list == b.collation_list
                && a.generic_argument_list.is_empty()
                && b.generic_argument_list.is_empty()
                && a.hint_list.is_empty()
                && b.hint_list.is_empty()
                && a.argument_list.len() == b.argument_list.len()
                && a.argument_list
                    .iter()
                    .zip(&b.argument_list)
                    .all(|(x, y)| same(x, q_column, y, k_columns, depth + 1))
        }
        _ => false,
    }
}
