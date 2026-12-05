//! APPROX_COSINE_DISTANCE, APPROX_EUCLIDEAN_DISTANCE and APPROX_DOT_PRODUCT.
//!
//! These functions only run as `ORDER BY APPROX_...(column, vector, options => ...) LIMIT n` over
//! a vector index, and spanbolt has none: a call is an error unless Cloud Spanner would scan the
//! base table (`@{FORCE_INDEX=_BASE_TABLE}`), where it computes the exact distance. What matters
//! is which error a statement gets, and the two oracles check in different orders:
//!
//! - The emulator (`ann_functions_rewriter.cc`, `ann_validator.cc`, Apache-2.0) first checks the
//!   `options` of every call, then each call in the one query shape it accepts (its arguments, the
//!   FORCE_INDEX hint, the index lookup), then reports any call outside that shape.
//! - Cloud Spanner (`conformance/cases/sql/approx_distance.case`) first checks the content of
//!   every `options`, then the shape of every call (a column of the scanned table and a vector
//!   that reads no column), then that a call in the shape has `options`, then the index.
//!
//! Calls are checked as the planner lowers them; the errors wait in [`Ann`] until the statement
//! is planned, and [`Planner::finish_ann`] raises the one the oracle would report.

use super::*;

/// A function the checks here apply to.
pub(super) fn is_ann(name: &str) -> bool {
    matches!(
        name,
        "approx_cosine_distance" | "approx_euclidean_distance" | "approx_dot_product"
    )
}

/// The calls in the accepted shape and the errors found so far.
#[derive(Default)]
pub struct Ann {
    /// Calls sorted by an `ORDER BY ... LIMIT` (keyed by the call's address in the resolved AST,
    /// which stays put while the statement is planned).
    claims: HashMap<usize, Claim>,
    /// Errors by check (lower runs first).
    errors: Vec<(Phase, Error)>,
    /// The statement has the hint `@{FORCE_INDEX=_BASE_TABLE}`.
    pub stmt_base_table: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    /// Cloud Spanner: a call sorted by `ORDER BY ... LIMIT` outside the shape (a join, or no
    /// column of the scanned table against a constant).
    ClaimedShape,
    /// The emulator's `options` checks; Cloud Spanner's checks of what `options` holds.
    Options,
    /// Cloud Spanner: a call in the shape without `options`.
    Required,
    /// The emulator's checks of a call in the shape; Cloud Spanner's shape check.
    Shape,
    /// The emulator: a call outside the shape. Cloud Spanner: the FORCE_INDEX hint and the index.
    Last,
}

/// What the scan under a claimed call looks like.
#[derive(Clone)]
struct Claim {
    /// The emulator: the input of the projection (below one filter) is a join.
    join: bool,
    /// The emulator: the FORCE_INDEX hint of that input, when it is a table scan.
    force_index: Option<String>,
    /// Cloud Spanner: the columns of the table scan reached through projections and filters.
    table_columns: Option<Vec<i64>>,
    /// Cloud Spanner: the FORCE_INDEX hint of that table scan.
    table_force_index: Option<String>,
}

/// What `options` holds, for Cloud Spanner.
enum Options {
    /// Absent, NULL JSON, `{}` or `[]`.
    Empty,
    Num,
    Pct,
    Invalid,
}

fn upper(name: &str) -> String {
    name.to_ascii_uppercase()
}

fn exact_name(name: &str) -> &str {
    name.strip_prefix("approx_").unwrap_or(name)
}

fn distance_type(name: &str) -> &'static str {
    match name {
        "approx_cosine_distance" => "COSINE",
        "approx_euclidean_distance" => "EUCLIDEAN",
        _ => "DOT_PRODUCT",
    }
}

fn shape_error(name: &str, emulator: bool) -> Error {
    Error::invalid_argument(format!(
        "The use of function {} is not supported in this query. This function can only be used to \
         sort vectors in a table based solely on their approximate distances to another {}vector \
         with an ORDER BY clause. The ORDER BY must be followed by a mandatory LIMIT clause. \
         Please use {} in all other cases.",
        upper(name),
        if emulator { "constant " } else { "" },
        upper(exact_name(name)),
    ))
}

fn required_error(name: &str) -> Error {
    Error::invalid_argument(format!(
        "Argument `options` is required for function {}.",
        upper(name)
    ))
}

fn invalid_options(name: &str, why: &str) -> Error {
    Error::invalid_argument(format!(
        "Argument `options` of function {} is invalid. {why}",
        upper(name)
    ))
}

fn unusable_error(name: &str, column: &str, pct: bool) -> Error {
    Error::invalid_argument(format!(
        "No usable vector index can be found for this query that supports {}{} distance type on \
         column {column} for function {}; also make sure that the vector index is not in \
         backfilling, and the query has a filter that matches that of the vector index.",
        if pct {
            "pct_leaves_to_search option and "
        } else {
            ""
        },
        distance_type(name),
        upper(name),
    ))
}

/// Cloud Spanner's wording, as INVALID_ARGUMENT, for an exact distance error from an APPROX_
/// call run on the base table.
fn base_table_error(exact: &str, e: Error) -> Error {
    if e.code != Code::OutOfRange {
        return e;
    }
    let m = e.message.as_str();
    let message = if m.starts_with("NULL array element") {
        format!("{exact}: Unable to read Array value. Null array elements are not supported.")
    } else if m.starts_with("Array length mismatch") {
        format!("{exact}: {m}.")
    } else {
        format!("{m}.")
    };
    Error::invalid_argument(message)
}

/// The fields of a spanner.ApproxDistanceOptions as the shim declares it:
/// `num_leaves_to_search` (1, uint64) and `pct_leaves_to_search` (2, double); the last occurrence
/// wins. None when the bytes are not a message (a BYTES literal can hold anything).
fn approx_options_fields(b: &[u8]) -> Option<(Option<u64>, Option<f64>)> {
    use crate::protos::wire::{Fields, Wire};
    let (mut num, mut pct) = (None, None);
    for field in Fields::new(b) {
        match field.ok()? {
            (1, Wire::Varint(v)) => num = Some(v),
            (2, Wire::Fixed64(v)) => pct = Some(f64::from_bits(v)),
            // Unknown fields, and known ones with another wire type, are skipped.
            _ => {}
        }
    }
    Some((num, pct))
}

fn not_vector_index(index: &str) -> Error {
    Error::invalid_argument(format!(
        "The index {index} cannot be used because it is not a vector index."
    ))
}

fn is_base_table(index: &str) -> bool {
    index.eq_ignore_ascii_case("_BASE_TABLE")
}

fn force_index_of(t: &ResolvedTableScanProto) -> Option<String> {
    let hints = &t.parent.as_ref()?.hint_list;
    match hint_value(hints, "", "FORCE_INDEX").and_then(literal_of)? {
        Value::String(s) => Some(s.to_string()),
        _ => None,
    }
}

fn column_ref(e: &AnyResolvedExprProto) -> Option<&ResolvedColumnProto> {
    match e.node.as_ref()? {
        E::ResolvedColumnRefNode(c) => c.column.as_ref(),
        _ => None,
    }
}

fn literal_or_param(e: &AnyResolvedExprProto) -> bool {
    matches!(
        e.node.as_ref(),
        Some(E::ResolvedLiteralNode(_) | E::ResolvedParameterNode(_))
    )
}

/// Reads no column of the query (Cloud Spanner's "another vector"): literals, parameters and
/// uncorrelated subqueries, and calls, casts and structs of those.
fn reads_no_column(e: &AnyResolvedExprProto) -> bool {
    match e.node.as_ref() {
        Some(E::ResolvedLiteralNode(_) | E::ResolvedParameterNode(_)) => true,
        Some(E::ResolvedFunctionCallBaseNode(_)) => call_base(e).is_some_and(|b| {
            b.generic_argument_list.is_empty() && b.argument_list.iter().all(reads_no_column)
        }),
        Some(E::ResolvedCastNode(c)) => c.expr.as_deref().is_some_and(reads_no_column),
        Some(E::ResolvedMakeStructNode(m)) => m.field_list.iter().all(reads_no_column),
        Some(E::ResolvedGetStructFieldNode(g)) => g.expr.as_deref().is_some_and(reads_no_column),
        Some(E::ResolvedSubqueryExprNode(s)) => s.parameter_list.is_empty() && s.in_expr.is_none(),
        _ => false,
    }
}

fn input(s: &AnyResolvedScanProto) -> Option<&AnyResolvedScanProto> {
    match s.node.as_ref()? {
        S::ResolvedProjectScanNode(p) => p.input_scan.as_deref(),
        S::ResolvedFilterScanNode(f) => f.input_scan.as_deref(),
        _ => None,
    }
}

impl Claim {
    fn of(project: &ResolvedProjectScanProto) -> Option<Claim> {
        let scan = project.input_scan.as_deref()?;
        let direct = match scan.node.as_ref()? {
            S::ResolvedFilterScanNode(f) => f.input_scan.as_deref()?,
            _ => scan,
        };
        let (join, force_index) = match direct.node.as_ref()? {
            S::ResolvedJoinScanNode(_) => (true, None),
            S::ResolvedTableScanNode(t) => (false, force_index_of(t)),
            _ => (false, None),
        };
        let mut cur = scan;
        let mut table = None;
        loop {
            match cur.node.as_ref()? {
                S::ResolvedTableScanNode(t) => {
                    table = Some(t);
                    break;
                }
                S::ResolvedProjectScanNode(_) | S::ResolvedFilterScanNode(_) => match input(cur) {
                    Some(next) => cur = next,
                    None => break,
                },
                _ => break,
            }
        }
        Some(Claim {
            join,
            force_index,
            table_columns: table.map(|t| {
                t.parent
                    .as_ref()
                    .map(|b| {
                        b.column_list
                            .iter()
                            .map(|c| c.column_id.unwrap_or(-1))
                            .collect()
                    })
                    .unwrap_or_default()
            }),
            table_force_index: table.and_then(|t| force_index_of(t)),
        })
    }
}

impl Planner<'_> {
    /// Reads the statement's hints: `@{FORCE_INDEX=_BASE_TABLE}` lets a call scan the table.
    pub fn ann_statement_hints(&mut self, hints: &[ResolvedOptionProto]) {
        self.ann.stmt_base_table = hint_value(hints, "", "FORCE_INDEX")
            .and_then(literal_of)
            .is_some_and(|v| matches!(&v, Value::String(s) if is_base_table(s)));
    }

    /// Before a LIMIT's input is planned: the call its ORDER BY sorts on, in the one shape both
    /// oracles accept (`GetAnnFunctionCall`): one ORDER BY item, computed by the projection
    /// under it as an APPROX_ call, and nothing else computed there.
    pub(super) fn claim_ann(&mut self, l: &ResolvedLimitOffsetScanProto) {
        let Some(S::ResolvedOrderByScanNode(o)) =
            l.input_scan.as_deref().and_then(|s| s.node.as_ref())
        else {
            return;
        };
        let [item] = o.order_by_item_list.as_slice() else {
            return;
        };
        let col = item.column_ref.as_ref().map(|c| nid(&c.column));
        let Some(S::ResolvedProjectScanNode(p)) =
            o.input_scan.as_deref().and_then(|s| s.node.as_ref())
        else {
            return;
        };
        if p.expr_list.iter().any(|cc| Some(nid(&cc.column)) != col) {
            return;
        }
        let Some(b) = p
            .expr_list
            .first()
            .and_then(|cc| cc.expr.as_deref())
            .and_then(call_base)
        else {
            return;
        };
        if !is_ann(fn_name(b)) {
            return;
        }
        if let Some(claim) = Claim::of(p) {
            self.ann
                .claims
                .insert(b as *const ResolvedFunctionCallBaseProto as usize, claim);
        }
    }

    /// An APPROX_ call: checked as the oracle would, then compiled as the exact distance.
    pub(super) fn ann_call(
        &mut self,
        b: &ResolvedFunctionCallBaseProto,
        name: &str,
        ret: &Type,
        scope: &Scope,
    ) -> Result<Eval> {
        let claim = self
            .ann
            .claims
            .get(&(b as *const ResolvedFunctionCallBaseProto as usize))
            .cloned();
        let args = &b.argument_list;
        let (Some(a0), Some(a1)) = (args.first(), args.get(1)) else {
            return Err(Error::internal("APPROX_ call without two arguments"));
        };
        if self.opts.emulator_compat {
            self.ann_emulator(name, args, claim.as_ref());
        } else {
            self.ann_production(name, args, claim.as_ref());
        }
        let types = [type_of(a0)?, type_of(a1)?];
        let e0 = self.expr(a0, scope)?;
        let e1 = self.expr(a1, scope)?;
        let sig = Sig {
            name: exact_name(name),
            args: &types,
            ret,
            emulator_compat: self.opts.emulator_compat,
            time_zone: &crate::time::default_time_zone(&self.cat.schema),
        };
        let f =
            func::lookup(&sig).ok_or_else(|| unimplemented(format!("Function {}", upper(name))))?;
        let production = !self.opts.emulator_compat;
        let exact = upper(exact_name(name));
        Ok(Arc::new(move |cx: &Cx, env: &Env| {
            let v = [e0(cx, env)?, e1(cx, env)?];
            f(cx, &v).map_err(|e| {
                if production {
                    base_table_error(&exact, e)
                } else {
                    e
                }
            })
        }))
    }

    fn ann_error(&mut self, phase: Phase, e: Error) {
        self.ann.errors.push((phase, e));
    }

    fn ann_emulator(&mut self, name: &str, args: &[AnyResolvedExprProto], claim: Option<&Claim>) {
        // ANNFunctionsRewriter.
        match args.get(2) {
            None => return self.ann_error(Phase::Options, required_error(name)),
            Some(o) if is_null_literal(o) => {
                return self.ann_error(
                    Phase::Options,
                    Error::internal(
                        "GOOGLESQL_RET_CHECK failure (backend/query/ann_functions_rewriter.cc:65) \
                         placeholder_value.has_content()",
                    ),
                );
            }
            Some(o) => {
                let ok = match literal_of(o) {
                    Some(Value::Json(text)) => serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .and_then(|j| j.get("num_leaves_to_search").map(|v| v.is_u64()))
                        .unwrap_or(false),
                    _ => false,
                };
                if !ok {
                    return self.ann_error(
                        Phase::Options,
                        invalid_options(
                            name,
                            "It must have a single `num_leaves_to_search` field with an unsigned \
                             integer value.",
                        ),
                    );
                }
            }
        }
        // ANNValidator, then the check that it saw every call.
        let e = match claim {
            None => return self.ann_error(Phase::Last, shape_error(name, true)),
            Some(c) => self.emulator_validate(name, args, c),
        };
        self.ann_error(Phase::Shape, e);
    }

    /// `ANNValidator::VisitResolvedLimitOffsetScan` for a schema without vector indexes: always
    /// an error.
    fn emulator_validate(&self, name: &str, args: &[AnyResolvedExprProto], c: &Claim) -> Error {
        if c.join {
            return shape_error(name, true);
        }
        if let Some(forced) = &c.force_index {
            let schema = &self.cat.schema;
            let index = schema
                .indexes
                .values()
                .map(|i| &i.name)
                .chain(schema.search_indexes.values().map(|i| &i.name))
                .find(|n| n.eq_ignore_ascii_case(forced));
            return match index {
                Some(n) => not_vector_index(n),
                None => Error::internal(
                    "GOOGLESQL_RET_CHECK failure (backend/query/ann_validator.cc:336) \
                     indexes.size() == 1",
                ),
            };
        }
        let (column, vector) = match (column_ref(&args[0]), column_ref(&args[1])) {
            (Some(c), _) if literal_or_param(&args[1]) => (c, &args[1]),
            (Some(_), _) => return shape_error(name, true),
            (None, Some(c)) if literal_or_param(&args[0]) => (c, &args[0]),
            _ => return shape_error(name, true),
        };
        if matches!(vector.node.as_ref(), Some(E::ResolvedLiteralNode(_))) {
            let Some(Value::Array(elems)) = literal_of(vector) else {
                return shape_error(name, true);
            };
            let mut zero = true;
            for v in elems.iter() {
                let x = match v {
                    Value::Float64(x) => *x,
                    Value::Float32(x) => f64::from(*x),
                    _ => return shape_error(name, true),
                };
                zero &= x == 0.0;
            }
            if zero && name == "approx_cosine_distance" {
                return Error::invalid_argument(
                    "Cannot compute cosine distance against zero vector.",
                );
            }
        }
        unusable_error(name, column.name.as_deref().unwrap_or(""), false)
    }

    fn ann_production(&mut self, name: &str, args: &[AnyResolvedExprProto], claim: Option<&Claim>) {
        let options = match args.get(2) {
            None => Options::Empty,
            Some(o) => self.production_options(name, o),
        };
        let column = claim.and_then(|c| {
            let cols = c.table_columns.as_ref()?;
            fn in_table<'a>(
                e: &'a AnyResolvedExprProto,
                cols: &[i64],
            ) -> Option<&'a ResolvedColumnProto> {
                column_ref(e).filter(|c| cols.contains(&c.column_id.unwrap_or(-1)))
            }
            match (in_table(&args[0], cols), in_table(&args[1], cols)) {
                (Some(_), Some(_)) => None,
                (Some(c), None) if reads_no_column(&args[1]) => Some(c),
                (None, Some(c)) if reads_no_column(&args[0]) => Some(c),
                _ => None,
            }
        });
        let Some(c) = claim else {
            return self.ann_error(Phase::Shape, shape_error(name, false));
        };
        let Some(column) = column else {
            return self.ann_error(Phase::ClaimedShape, shape_error(name, false));
        };
        let pct = match options {
            Options::Empty => return self.ann_error(Phase::Required, required_error(name)),
            Options::Invalid => return,
            Options::Num => false,
            Options::Pct => true,
        };
        match &c.table_force_index {
            Some(i) if is_base_table(i) => {}
            Some(i) => {
                let schema = &self.cat.schema;
                let shown = schema
                    .indexes
                    .values()
                    .map(|x| &x.name)
                    .find(|n| n.eq_ignore_ascii_case(i))
                    .unwrap_or(i);
                self.ann_error(Phase::Last, not_vector_index(shown));
            }
            None if self.ann.stmt_base_table => {}
            None => self.ann_error(
                Phase::Last,
                unusable_error(name, column.name.as_deref().unwrap_or(""), pct),
            ),
        }
    }

    /// Cloud Spanner's checks of what `options` holds: each field's value, then that it names
    /// exactly one of the two fields.
    fn production_options(&mut self, name: &str, o: &AnyResolvedExprProto) -> Options {
        if is_null_literal(o) || !matches!(o.node.as_ref(), Some(E::ResolvedLiteralNode(_))) {
            self.ann_error(
                Phase::Options,
                Error::invalid_argument(format!(
                    "Argument `options` of function {} must be a literal.",
                    upper(name)
                )),
            );
            return Options::Invalid;
        }
        let json = match literal_of(o) {
            Some(Value::Json(text)) => serde_json::from_str::<serde_json::Value>(&text).ok(),
            Some(Value::Bytes(proto)) => return self.proto_options(name, &proto),
            _ => None,
        };
        use serde_json::Value as J;
        let mut errors = Vec::new();
        let kind = match json {
            Some(J::Null) => Options::Empty,
            Some(J::Array(a)) if a.is_empty() => Options::Empty,
            Some(J::Object(m)) if m.is_empty() => Options::Empty,
            Some(J::Object(m)) => {
                let num = m.get("num_leaves_to_search");
                let pct = m.get("pct_leaves_to_search");
                if num.is_some_and(|v| v.as_u64().is_none_or(|n| n == 0)) {
                    errors
                        .push("The field `num_leaves_to_search` must be a positive integer value.");
                }
                if pct.is_some_and(|v| v.as_f64().is_none_or(|p| !(0.0..=100.0).contains(&p))) {
                    errors.push(
                        "The field `pct_leaves_to_search` must be a double value between 0 and 100.",
                    );
                }
                match (num, pct, m.len()) {
                    (Some(_), None, 1) => Options::Num,
                    (None, Some(_), 1) => Options::Pct,
                    _ => {
                        errors.push(
                            "Specify one of `num_leaves_to_search` and `pct_leaves_to_search`.",
                        );
                        Options::Invalid
                    }
                }
            }
            _ => {
                errors.push("Specify one of `num_leaves_to_search` and `pct_leaves_to_search`.");
                Options::Invalid
            }
        };
        match errors.first() {
            Some(why) => {
                self.ann_error(Phase::Options, invalid_options(name, why));
                Options::Invalid
            }
            None => kind,
        }
    }

    /// `options` as spanner.ApproxDistanceOptions (a STRING literal cast as text format): unlike
    /// JSON, the set of fields is checked before their values.
    fn proto_options(&mut self, name: &str, proto: &[u8]) -> Options {
        // A BYTES literal is taken as the message's wire format; Cloud Spanner fails on bytes
        // that don't parse.
        let Some((num, pct)) = approx_options_fields(proto) else {
            self.ann_error(
                Phase::Options,
                Error::internal("Internal error encountered."),
            );
            return Options::Invalid;
        };
        let why = match (num, pct) {
            // Only an empty message is missing: one holding only other fields runs.
            (None, None) if proto.is_empty() => return Options::Empty,
            (None, None) => return Options::Num,
            (Some(_), Some(_)) => {
                "Specify one of `num_leaves_to_search` and `pct_leaves_to_search`."
            }
            (Some(0), None) => "The field `num_leaves_to_search` must be a positive integer value.",
            (None, Some(p)) if !(0.0..=100.0).contains(&p) => {
                "The field `pct_leaves_to_search` must be a double value between 0 and 100."
            }
            (Some(_), None) => return Options::Num,
            (None, Some(_)) => return Options::Pct,
        };
        self.ann_error(Phase::Options, invalid_options(name, why));
        Options::Invalid
    }

    /// After the statement is planned: the error the oracle reports for its APPROX_ calls.
    /// Cloud Spanner names the last call outside the shape, the emulator the first.
    pub fn finish_ann(&mut self) -> Result<()> {
        let errors = std::mem::take(&mut self.ann.errors);
        let Some(min) = errors.iter().map(|(p, _)| *p).min() else {
            return Ok(());
        };
        let mut of_min = errors.into_iter().filter(|(p, _)| *p == min);
        let picked = if !self.opts.emulator_compat && min == Phase::Shape {
            of_min.next_back()
        } else {
            of_min.next()
        };
        match picked {
            Some((_, e)) => Err(e),
            None => Ok(()),
        }
    }
}
