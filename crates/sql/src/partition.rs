//! Whether PartitionQuery can partition a query (#397), by Cloud Spanner's rule or the emulator's.
//!
//! Cloud Spanner partitions a query whose plan has a Distributed Union at the root: every table it
//! reads lives in one interleaving family, joined on the family's key, with nothing above the
//! scan that needs all rows at once (aggregation, sorting, LIMIT, set operations). spanbolt has no
//! distributed plans, so it judges that from the resolved AST, as
//! `conformance/cases/sql/partition_query_partitionable.case` recorded it.
//!
//! The emulator accepts a query without a table scan, or one projection over a table scan,
//! optionally filtered, with no subquery (`backend/query/partitionability_validator.cc`), unless
//! the statement has the hint `@{spanner_emulator.disable_query_partitionability_check=true}`.

use std::collections::HashMap;

use googlesql_sys::proto::any_resolved_aggregate_scan_base_proto::Node as AggNode;
use googlesql_sys::proto::any_resolved_expr_proto::Node as E;
use googlesql_sys::proto::any_resolved_scan_proto::Node as S;
use googlesql_sys::proto::{AnyResolvedExprProto, AnyResolvedScanProto, ResolvedQueryStmtProto};

use crate::catalog::{Relation, SqlCatalog};
use crate::plan::{call_base, fn_name, literal_of};
use spanbolt_storage::{Error, Value};

/// The interleaving family a scan reads (its root table, or `index:<name>` for a forced index
/// not interleaved in a table), `None` for a scan that reads no table.
type Family = Option<String>;

/// Cloud Spanner's refusal.
pub fn production_error() -> Error {
    Error::invalid_argument(
        "Query is not root partitionable since it does not have a DistributedUnion at the root. \
         Please check the conditions for a query to be root-partitionable.",
    )
}

/// The emulator's refusal, with its reason.
pub fn emulator_error(reason: &str) -> Error {
    Error::invalid_argument(format!(
        "The emulator is not able to determine whether this query is partitionable. Please test \
         this query against Cloud Spanner and obtain a query execution plan to confirm it is \
         partitionable. A query is partitionable only if the first operator in the query \
         execution plan is a Distributed Union. If you confirm it is partitionable, set the hint \
         @{{spanner_emulator.disable_query_partitionability_check=true}} on the query statement \
         to bypass this check in the emulator. This hint will be ignored by the production Cloud \
         Spanner service and the emulator will accept the query and return a valid result when \
         it is run with the check disabled. Possible reason why the query may not be \
         partitionable: {reason}"
    ))
}

/// The emulator's check of a query that has a table scan and no partitionability hint:
/// `Some(reason)` when it refuses.
pub fn emulator_reason(q: &ResolvedQueryStmtProto, subqueries: usize) -> Option<&'static str> {
    if subqueries > 0 {
        return Some("Query contains subquery.");
    }
    let simple = match node(q.query.as_ref()) {
        Some(S::ResolvedProjectScanNode(p)) => match node(p.input_scan.as_deref()) {
            Some(S::ResolvedTableScanNode(_)) => true,
            Some(S::ResolvedFilterScanNode(f)) => {
                matches!(
                    node(f.input_scan.as_deref()),
                    Some(S::ResolvedTableScanNode(_))
                )
            }
            _ => false,
        },
        _ => false,
    };
    (!simple).then_some("Query is not a simple table scan.")
}

/// A subquery as Cloud Spanner's rule sees it: the family it reads (`None`: not partitionable).
pub struct Subquery {
    family: Option<Family>,
}

impl Subquery {
    /// A correlated subquery runs next to each outer row, so aggregation, sorting and LIMIT in
    /// it stay local; an uncorrelated one needs them over all rows.
    pub fn new(cat: &SqlCatalog, scan: &AnyResolvedScanProto, correlated: bool) -> Self {
        let mut walk = Walk::new(cat);
        walk.local = correlated;
        Subquery {
            family: walk.family(scan),
        }
    }
}

/// Cloud Spanner's rule: the query's scans read one family, joined on its key (any join type),
/// and every subquery reading a table reads the same family, correlated or not.
pub fn production_ok(cat: &SqlCatalog, q: &ResolvedQueryStmtProto, subs: &[Subquery]) -> bool {
    let Some(root) = q.query.as_ref().and_then(|s| Walk::new(cat).family(s)) else {
        return false;
    };
    subs.iter().all(|s| match &s.family {
        None => false,
        Some(None) => true,
        Some(Some(f)) => root.as_deref() == Some(f.as_str()),
    })
}

fn node(s: Option<&AnyResolvedScanProto>) -> Option<&S> {
    s.and_then(|s| s.node.as_ref())
}

struct Walk<'c> {
    cat: &'c SqlCatalog,
    with: HashMap<String, Option<Family>>,
    /// Look through aggregation, sorting and LIMIT (a correlated subquery).
    local: bool,
}

impl<'c> Walk<'c> {
    fn new(cat: &'c SqlCatalog) -> Self {
        Walk {
            cat,
            with: HashMap::new(),
            local: false,
        }
    }

    /// The family `s` reads, or `None` when it isn't root partitionable.
    fn family(&mut self, s: &AnyResolvedScanProto) -> Option<Family> {
        match s.node.as_ref()? {
            S::ResolvedProjectScanNode(x) => self.family(x.input_scan.as_deref()?),
            S::ResolvedFilterScanNode(x) => self.family(x.input_scan.as_deref()?),
            S::ResolvedSampleScanNode(x) => self.family(x.input_scan.as_deref()?),
            S::ResolvedSingleRowScanNode(_) => Some(None),
            S::ResolvedArrayScanNode(x) => match x.input_scan.as_deref() {
                Some(input) => self.family(input),
                None => Some(None),
            },
            S::ResolvedWithScanNode(w) => {
                for e in &w.with_entry_list {
                    let f = e.with_subquery.as_ref().and_then(|q| self.family(q));
                    self.with
                        .insert(e.with_query_name.clone().unwrap_or_default(), f);
                }
                self.family(w.query.as_deref()?)
            }
            S::ResolvedWithRefScanNode(r) => self
                .with
                .get(r.with_query_name.as_deref().unwrap_or_default())
                .cloned()
                .flatten(),
            S::ResolvedTableScanNode(t) => {
                let tref = t.table.as_ref()?;
                let full = tref.full_name.as_deref().or(tref.name.as_deref())?;
                match self.cat.relation(full)? {
                    Relation::View(v) => {
                        let q = v.query.query.as_ref()?;
                        let mut walk = Walk::new(self.cat);
                        walk.local = self.local;
                        walk.family(q)
                    }
                    // Cloud Spanner partitions INFORMATION_SCHEMA queries.
                    Relation::Info(_) => Some(None),
                    Relation::Table(_) => {
                        let hints = t.parent.as_ref().map(|b| b.hint_list.as_slice());
                        let forced = hints
                            .unwrap_or_default()
                            .iter()
                            .find(|h| {
                                h.qualifier.as_deref().unwrap_or("").is_empty()
                                    && h.name
                                        .as_deref()
                                        .is_some_and(|n| n.eq_ignore_ascii_case("force_index"))
                            })
                            .and_then(|h| h.value.as_ref())
                            .and_then(literal_of);
                        let read: Vec<&str> = t
                            .parent
                            .iter()
                            .flat_map(|b| &b.column_list)
                            .filter_map(|c| c.name.as_deref())
                            .collect();
                        match forced {
                            Some(Value::String(ix)) => self.index_family(full, &ix, &read),
                            _ => Some(Some(self.root_table(full))),
                        }
                    }
                }
            }
            S::ResolvedJoinScanNode(j) => {
                let l = self.family(j.left_scan.as_deref()?)?;
                let r = self.family(j.right_scan.as_deref()?)?;
                match (l, r) {
                    (None, f) | (f, None) => Some(f),
                    (Some(a), Some(b))
                        if a == b && self.joins_on_root_key(&a, j.join_expr.as_deref()) =>
                    {
                        Some(Some(a))
                    }
                    _ => None,
                }
            }
            S::ResolvedOrderByScanNode(x) if self.local => self.family(x.input_scan.as_deref()?),
            S::ResolvedLimitOffsetScanNode(x) if self.local => {
                self.family(x.input_scan.as_deref()?)
            }
            S::ResolvedAggregateScanBaseNode(a) if self.local => match a.node.as_ref()? {
                AggNode::ResolvedAggregateScanNode(x) => {
                    self.family(x.parent.as_ref()?.input_scan.as_deref()?)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The root of the interleaving chain `table` belongs to, lowercase.
    fn root_table(&self, table: &str) -> String {
        let schema = &self.cat.schema;
        let mut name = table.to_ascii_lowercase();
        for _ in 0..64 {
            let parent = schema
                .tables
                .values()
                .find(|t| t.name.eq_ignore_ascii_case(&name))
                .and_then(|t| t.interleave.as_ref())
                .map(|i| i.parent.to_ascii_lowercase());
            match parent {
                Some(p) => name = p,
                None => break,
            }
        }
        name
    }

    /// A forced index: `_BASE_TABLE` reads the table; an index must hold every column read
    /// (Cloud Spanner joins back to the table otherwise, under a second Distributed Union).
    fn index_family(&self, table: &str, ix: &str, read: &[&str]) -> Option<Family> {
        if ix.eq_ignore_ascii_case("_BASE_TABLE") || ix.eq_ignore_ascii_case("PRIMARY_KEY") {
            return Some(Some(self.root_table(table)));
        }
        let schema = &self.cat.schema;
        let Some(index) = schema
            .indexes
            .values()
            .find(|i| i.name.eq_ignore_ascii_case(ix))
        else {
            // A search index, or one the planner refuses.
            return Some(Some(self.root_table(table)));
        };
        let t = schema
            .tables
            .values()
            .find(|t| t.name.eq_ignore_ascii_case(table))?;
        let holds = |c: &str| {
            index.key.iter().any(|k| k.column.eq_ignore_ascii_case(c))
                || index.storing.iter().any(|s| s.eq_ignore_ascii_case(c))
                || t.primary_key
                    .iter()
                    .any(|k| k.column.eq_ignore_ascii_case(c))
        };
        if !read.iter().all(|c| holds(c)) {
            return None;
        }
        Some(Some(match &index.interleave_in {
            Some(parent) => self.root_table(parent),
            None => format!("index:{}", index.name.to_ascii_lowercase()),
        }))
    }

    /// Whether the join condition equates the first key column of `root` on both sides.
    fn joins_on_root_key(&self, root: &str, cond: Option<&AnyResolvedExprProto>) -> bool {
        let Some(key) = self
            .cat
            .schema
            .tables
            .values()
            .find(|t| t.name.eq_ignore_ascii_case(root))
            .and_then(|t| t.primary_key.first())
        else {
            return false;
        };
        let is_key = |e: &AnyResolvedExprProto| match e.node.as_ref() {
            Some(E::ResolvedColumnRefNode(c)) => c.column.as_ref().is_some_and(|c| {
                c.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&key.column))
                    && c.table_name
                        .as_deref()
                        .is_some_and(|t| self.root_table(t) == root)
            }),
            _ => false,
        };
        fn conjuncts<'e>(e: &'e AnyResolvedExprProto, out: &mut Vec<&'e AnyResolvedExprProto>) {
            match call_base(e) {
                Some(b) if fn_name(b) == "$and" => {
                    b.argument_list.iter().for_each(|a| conjuncts(a, out))
                }
                _ => out.push(e),
            }
        }
        let mut cs = Vec::new();
        if let Some(c) = cond {
            conjuncts(c, &mut cs);
        }
        cs.iter().any(|c| {
            call_base(c).is_some_and(|b| {
                fn_name(b) == "$equal"
                    && b.argument_list.len() == 2
                    && b.argument_list.iter().all(is_key)
            })
        })
    }
}
