//! What a schema expression uses, read from its resolved AST: the functions it calls, whether it
//! has a subquery, and which columns of its row it reads.

use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
use googlesql_sys::proto::any_resolved_function_call_base_proto::Node as FB;
use googlesql_sys::proto::any_resolved_non_scalar_function_call_base_proto::Node as NS;
use googlesql_sys::proto::any_resolved_scan_proto::Node as S;
use googlesql_sys::proto::any_resolved_statement_proto::Node as StmtNode;
use googlesql_sys::proto::{
    AnyResolvedExprProto, AnyResolvedStatementProto, ResolvedFunctionCallBaseProto,
};

/// Functions whose result can differ between two calls with the same arguments.
const NON_DETERMINISTIC: &[&str] = &[
    "current_timestamp",
    "current_date",
    "current_datetime",
    "current_time",
    "generate_uuid",
    "new_uuid",
    "rand",
];

/// A `GET_NEXT_SEQUENCE_VALUE` call (a marker parameter, `crate::seq_calls`), by the name
/// [`Uses::non_deterministic`] gives it.
pub(crate) const GET_NEXT_SEQUENCE_VALUE: &str = "get_next_sequence_value";

#[derive(Default)]
pub(crate) struct Uses {
    /// Full names (`GoogleSQL:rand`) of the functions called, in the order they appear.
    pub functions: Vec<String>,
    pub subquery: bool,
    /// Positions of the row's columns the expression reads (outside subqueries).
    pub columns: Vec<usize>,
    /// Calls `GET_NEXT_SEQUENCE_VALUE`.
    pub draws_sequence: bool,
}

impl Uses {
    /// The uses of the expression `stmt` analysed as `SELECT (expr) FROM UNNEST(@__row)`.
    pub fn of_row_query(stmt: &AnyResolvedStatementProto) -> Uses {
        let mut uses = Uses::default();
        let Some(StmtNode::ResolvedQueryStmtNode(q)) = &stmt.node else {
            return uses;
        };
        if let Some(S::ResolvedProjectScanNode(p)) = q.query.as_ref().and_then(|s| s.node.as_ref())
        {
            for c in &p.expr_list {
                if let Some(e) = &c.expr {
                    uses.visit(e);
                }
            }
        }
        uses
    }

    /// The first non-deterministic function called, by its bare name (`current_timestamp`).
    pub fn non_deterministic(&self) -> Option<&str> {
        if self.draws_sequence {
            return Some(GET_NEXT_SEQUENCE_VALUE);
        }
        self.functions
            .iter()
            .map(|f| f.rsplit_once(':').map_or(f.as_str(), |(_, n)| n))
            .find(|n| NON_DETERMINISTIC.contains(n))
    }

    fn visit(&mut self, e: &AnyResolvedExprProto) {
        let Some(node) = &e.node else { return };
        match node {
            E::ResolvedFunctionCallBaseNode(b) => {
                if let Some(base) = call_base(b) {
                    if let Some(name) = base.function.as_ref().and_then(|f| f.name.as_deref()) {
                        self.functions.push(name.to_string());
                    }
                    for a in &base.argument_list {
                        self.visit(a);
                    }
                    for a in &base.generic_argument_list {
                        if let Some(x) = &a.expr {
                            self.visit(x);
                        }
                    }
                }
            }
            E::ResolvedSubqueryExprNode(_) => self.subquery = true,
            E::ResolvedParameterNode(p) => {
                if let Some((crate::seq_calls::SeqFn::Next, _)) =
                    p.name.as_deref().and_then(crate::seq_calls::parse_marker)
                {
                    self.draws_sequence = true;
                }
            }
            E::ResolvedGetStructFieldNode(g) => {
                match g.expr.as_deref().and_then(|x| x.node.as_ref()) {
                    Some(E::ResolvedColumnRefNode(_)) => {
                        if let Some(i) = g.field_idx.and_then(|i| usize::try_from(i).ok())
                            && !self.columns.contains(&i)
                        {
                            self.columns.push(i);
                        }
                    }
                    _ => self.visit_opt(g.expr.as_deref()),
                }
            }
            E::ResolvedCastNode(c) => {
                self.visit_opt(c.expr.as_deref());
                self.visit_opt(c.format.as_deref());
            }
            E::ResolvedMakeStructNode(m) => m.field_list.iter().for_each(|x| self.visit(x)),
            E::ResolvedGetJsonFieldNode(g) => self.visit_opt(g.expr.as_deref()),
            E::ResolvedGetProtoFieldNode(g) => self.visit_opt(g.expr.as_deref()),
            E::ResolvedFlattenNode(f) => {
                self.visit_opt(f.expr.as_deref());
                f.get_field_list.iter().for_each(|x| self.visit(x));
            }
            E::ResolvedReplaceFieldNode(r) => {
                self.visit_opt(r.expr.as_deref());
                for item in &r.replace_field_item_list {
                    self.visit_opt(item.expr.as_ref());
                }
            }
            E::ResolvedWithExprNode(w) => {
                for a in &w.assignment_list {
                    self.visit_opt(a.expr.as_deref());
                }
                self.visit_opt(w.expr.as_deref());
            }
            _ => {}
        }
    }

    fn visit_opt(&mut self, e: Option<&AnyResolvedExprProto>) {
        if let Some(e) = e {
            self.visit(e);
        }
    }
}

fn call_base(
    b: &googlesql_sys::proto::AnyResolvedFunctionCallBaseProto,
) -> Option<&ResolvedFunctionCallBaseProto> {
    match b.node.as_ref()? {
        FB::ResolvedFunctionCallNode(f) => f.parent.as_ref(),
        FB::ResolvedNonScalarFunctionCallBaseNode(n) => match n.node.as_ref()? {
            NS::ResolvedAggregateFunctionCallNode(a) => a.parent.as_ref()?.parent.as_ref(),
            NS::ResolvedAnalyticFunctionCallNode(a) => a.parent.as_ref()?.parent.as_ref(),
            NS::ResolvedEstimatorFunctionCallNode(a) => a.parent.as_ref()?.parent.as_ref(),
        },
    }
}
