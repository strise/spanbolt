//! QueryMode PLAN and PROFILE: the `QueryPlan` of a statement and, when profiled, its query stats.
//!
//! The emulator answers both modes with a single plan node, `No query plan`, and PROFILE with
//! `elapsed_time` and `rows_returned`; `--emulator-compat` does the same. Cloud Spanner returns
//! its optimiser's plan. spanbolt's operators aren't Spanner's, so production mode describes
//! spanbolt's own operator tree in Spanner's vocabulary: the node names, metadata keys, child
//! link types and execution statistics that plan printers (spanner-cli `EXPLAIN`, the console)
//! read. Where Spanner distributes work (Distributed Union over split ranges, local and global
//! aggregates) spanbolt runs it once, so those nodes appear only around table scans.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use prost_types::value::Kind;
use spanbolt_proto::spanner as pb;
use spanbolt_storage::catalog::Catalog;

use crate::exec::{Cx, Env, Op, RowIter};

/// Rows and time per operator of one profiled execution, keyed by operator address.
#[derive(Default)]
pub struct Profile {
    nodes: RefCell<HashMap<usize, NodeStats>>,
}

#[derive(Default, Clone, Copy)]
pub struct NodeStats {
    pub rows: u64,
    pub executions: u64,
    pub latency: Duration,
}

impl Profile {
    pub fn get(&self, key: usize) -> Option<NodeStats> {
        self.nodes.borrow().get(&key).copied()
    }

    fn update(&self, key: usize, f: impl FnOnce(&mut NodeStats)) {
        f(self.nodes.borrow_mut().entry(key).or_default());
    }
}

/// The address `Profile` keys an operator by.
pub fn key<T: ?Sized>(op: &T) -> usize {
    op as *const T as *const () as usize
}

/// [`Op::open`], counting the operator's rows and time when the statement is profiled.
pub fn run<'a, T: Op + ?Sized>(
    op: &'a T,
    cx: &'a Cx<'a>,
    env: &'a Env<'a>,
) -> spanbolt_storage::Result<RowIter<'a>> {
    let Some(p) = cx.profile else {
        return op.open(cx, env);
    };
    let k = key(op);
    let start = Instant::now();
    let it = op.open(cx, env);
    p.update(k, |s| {
        s.executions += 1;
        s.latency += start.elapsed();
    });
    let it = it?;
    Ok(Box::new(Counted { it, p, k }))
}

struct Counted<'a> {
    it: RowIter<'a>,
    p: &'a Profile,
    k: usize,
}

impl Iterator for Counted<'_> {
    type Item = spanbolt_storage::Result<crate::exec::Row>;
    fn next(&mut self) -> Option<Self::Item> {
        let start = Instant::now();
        let r = self.it.next();
        let ok = matches!(r, Some(Ok(_)));
        self.p.update(self.k, |s| {
            s.latency += start.elapsed();
            s.rows += u64::from(ok);
        });
        r
    }
}

/// Builds `PlanNode`s in pre-order: a parent's index is below its children's, the root is 0.
pub struct PlanBuilder<'a> {
    pub nodes: Vec<pb::PlanNode>,
    pub catalog: &'a Catalog,
    profile: Option<&'a Profile>,
    /// Rows the Scan nodes produced, for `rows_scanned`.
    pub rows_scanned: u64,
}

impl<'a> PlanBuilder<'a> {
    pub fn new(catalog: &'a Catalog, profile: Option<&'a Profile>) -> Self {
        Self {
            nodes: Vec::new(),
            catalog,
            profile,
            rows_scanned: 0,
        }
    }

    /// A relational node; `op` (an operator's [`key`]) gives it that operator's execution stats.
    pub fn node(&mut self, name: &str, op: Option<usize>, metadata: &[(&str, &str)]) -> usize {
        let stats = op.and_then(|k| self.profile.map(|p| p.get(k).unwrap_or_default()));
        self.push(pb::PlanNode {
            kind: pb::plan_node::Kind::Relational as i32,
            display_name: name.to_string(),
            metadata: Some(strings(
                std::iter::once(("execution_method", "Row"))
                    .chain(metadata.iter().copied())
                    .collect::<Vec<_>>()
                    .as_slice(),
            )),
            execution_stats: stats.map(|s| execution_stats(s, name == "Scan")),
            ..Default::default()
        })
    }

    /// A scalar node described by `description`.
    pub fn scalar(&mut self, name: &str, description: &str) -> usize {
        self.push(pb::PlanNode {
            kind: pb::plan_node::Kind::Scalar as i32,
            display_name: name.to_string(),
            short_representation: Some(pb::plan_node::ShortRepresentation {
                description: description.to_string(),
                subqueries: HashMap::new(),
            }),
            ..Default::default()
        })
    }

    pub fn link(&mut self, parent: usize, child: usize, ty: &str, variable: &str) {
        self.nodes[parent]
            .child_links
            .push(pb::plan_node::ChildLink {
                child_index: child as i32,
                r#type: ty.to_string(),
                variable: variable.to_string(),
            });
    }

    /// Explains `op` and links it under `parent`.
    pub fn child(&mut self, parent: usize, op: &dyn Op, ty: &str) -> usize {
        let c = op.explain(self);
        self.link(parent, c, ty, "");
        c
    }

    /// A Scan node reading `target`, with a Reference per output column.
    pub fn scan(
        &mut self,
        target: &str,
        index: bool,
        full: bool,
        op: Option<usize>,
        columns: &[&str],
    ) -> usize {
        let mut meta = vec![
            ("scan_target", target),
            ("scan_type", if index { "IndexScan" } else { "TableScan" }),
            ("scan_method", if full { "Automatic" } else { "Row" }),
        ];
        if full {
            meta.push(("Full scan", "true"));
        }
        let n = self.node("Scan", op, &meta);
        if let Some(s) = op.and_then(|k| self.profile.and_then(|p| p.get(k))) {
            self.rows_scanned += s.rows;
        }
        for c in columns {
            let r = self.scalar("Reference", c);
            self.link(n, r, "", c);
        }
        n
    }

    /// Execution stats for a node no operator stands for (the root), when profiling.
    pub fn set_stats(&mut self, node: usize, s: NodeStats) {
        if self.profile.is_some() {
            self.nodes[node].execution_stats = Some(execution_stats(s, false));
        }
    }

    /// Execution stats on `node` in PLAN mode too, as Cloud Spanner gives a DML plan's root.
    pub fn set_stats_always(&mut self, node: usize, s: NodeStats) {
        self.nodes[node].execution_stats = Some(execution_stats(s, false));
    }

    fn push(&mut self, mut n: pb::PlanNode) -> usize {
        let i = self.nodes.len();
        n.index = i as i32;
        self.nodes.push(n);
        i
    }

    pub fn finish(self) -> pb::QueryPlan {
        pb::QueryPlan {
            plan_nodes: self.nodes,
            query_advice: None,
        }
    }
}

/// The emulator's plan: one node and nothing else.
pub fn emulator_plan() -> pb::QueryPlan {
    pb::QueryPlan {
        plan_nodes: vec![pb::PlanNode {
            display_name: "No query plan".into(),
            ..Default::default()
        }],
        query_advice: None,
    }
}

fn execution_stats(s: NodeStats, scan: bool) -> prost_types::Struct {
    let total = |v: String, unit: &str| {
        struct_value(&[("total", string(v)), ("unit", string(unit.to_string()))])
    };
    let mut f = vec![
        ("rows", total(s.rows.to_string(), "rows")),
        ("latency", total(msecs_number(s.latency), "msecs")),
        ("cpu_time", total(msecs_number(s.latency), "msecs")),
        (
            "execution_summary",
            struct_value(&[("num_executions", string(s.executions.to_string()))]),
        ),
    ];
    if scan {
        f.push(("scanned_rows", total(s.rows.to_string(), "rows")));
        f.push(("filtered_rows", total("0".into(), "rows")));
        f.push(("deleted_rows", total("0".into(), "rows")));
    }
    prost_types::Struct {
        fields: f.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
    }
}

/// What PROFILE reports about the whole statement.
pub struct QueryStats<'a> {
    pub sql: &'a str,
    pub rows_returned: u64,
    pub rows_scanned: u64,
    pub bytes_returned: u64,
    pub elapsed: Duration,
    pub planning: Duration,
    pub reads_tables: bool,
    pub graph: bool,
}

/// Cloud Spanner's query stats: every key it reports for a statement without literals it
/// auto-parameterises, with values in its formats.
pub fn query_stats(q: &QueryStats) -> prost_types::Struct {
    let ms = |d: Duration| format!("{} msecs", msecs_number(d));
    let mut f: Vec<(&str, String)> = vec![
        ("rows_returned", q.rows_returned.to_string()),
        ("rows_scanned", q.rows_scanned.to_string()),
        ("deleted_rows_scanned", "0".into()),
        ("bytes_returned", q.bytes_returned.to_string()),
        ("elapsed_time", ms(q.elapsed)),
        ("cpu_time", ms(q.elapsed)),
        ("query_plan_creation_time", ms(q.planning)),
        ("runtime_creation_time", "0 msecs".into()),
        ("server_queue_delay", "0 msecs".into()),
        ("locking_delay", "0 msecs".into()),
        ("filesystem_delay_seconds", "0 msecs".into()),
        ("memory_peak_usage_bytes", "0".into()),
        ("total_memory_peak_usage_byte", "0".into()),
        ("memory_usage_percentage", "0.000".into()),
        ("remote_server_calls", "0/0".into()),
        ("is_graph_query", q.graph.to_string()),
        ("statistics_load_time", "0".into()),
        ("optimizer_version", "9".into()),
        ("optimizer_statistics_package", String::new()),
        ("query_text", q.sql.to_string()),
    ];
    if q.reads_tables {
        f.push(("data_bytes_read", "0".into()));
    }
    prost_types::Struct {
        fields: f
            .into_iter()
            .map(|(k, v)| (k.to_string(), string(v)))
            .collect(),
    }
}

/// The emulator's query stats.
pub fn emulator_query_stats(rows_returned: u64, elapsed: Duration) -> prost_types::Struct {
    strings(&[
        ("elapsed_time", &absl_duration(elapsed)),
        ("rows_returned", &rows_returned.to_string()),
    ])
}

/// Milliseconds with at most two decimals and no trailing zeros, as Spanner prints them
/// (`15.83`, `6.4`, `0`).
fn msecs_number(d: Duration) -> String {
    let s = format!("{:.2}", d.as_secs_f64() * 1000.0);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() {
        "0".into()
    } else {
        s.to_string()
    }
}

/// `absl::FormatDuration`: the largest unit first, fractions without trailing zeros
/// (`3.30225ms`, `1m2.5s`).
pub fn absl_duration(d: Duration) -> String {
    let ns = d.as_nanos();
    if ns == 0 {
        return "0".into();
    }
    let frac = |v: u128, unit: u128, suffix: &str| {
        let whole = v / unit;
        let rest = v % unit;
        if rest == 0 {
            return format!("{whole}{suffix}");
        }
        let digits = unit.to_string().len() - 1;
        let r = format!("{rest:0digits$}");
        format!("{whole}.{}{suffix}", r.trim_end_matches('0'))
    };
    if ns < 1_000 {
        return format!("{ns}ns");
    }
    if ns < 1_000_000 {
        return frac(ns, 1_000, "us");
    }
    if ns < 1_000_000_000 {
        return frac(ns, 1_000_000, "ms");
    }
    let mut out = String::new();
    let h = ns / 3_600_000_000_000;
    let m = ns / 60_000_000_000 % 60;
    let s = ns % 60_000_000_000;
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 {
        out.push_str(&frac(s, 1_000_000_000, "s"));
    }
    out
}

fn string(s: String) -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::StringValue(s)),
    }
}

fn struct_value(f: &[(&str, prost_types::Value)]) -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::StructValue(prost_types::Struct {
            fields: f.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
        })),
    }
}

fn strings(f: &[(&str, &str)]) -> prost_types::Struct {
    prost_types::Struct {
        fields: f
            .iter()
            .map(|(k, v)| (k.to_string(), string(v.to_string())))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absl_durations() {
        assert_eq!(absl_duration(Duration::from_nanos(3_302_250)), "3.30225ms");
        assert_eq!(absl_duration(Duration::from_micros(1500)), "1.5ms");
        assert_eq!(absl_duration(Duration::from_nanos(800)), "800ns");
        assert_eq!(absl_duration(Duration::from_micros(12)), "12us");
        assert_eq!(absl_duration(Duration::from_millis(62_500)), "1m2.5s");
        assert_eq!(absl_duration(Duration::from_secs(2)), "2s");
    }

    #[test]
    fn spanner_msecs() {
        assert_eq!(msecs_number(Duration::from_micros(15_830)), "15.83");
        assert_eq!(msecs_number(Duration::from_micros(6_400)), "6.4");
        assert_eq!(msecs_number(Duration::from_micros(1)), "0");
        assert_eq!(msecs_number(Duration::ZERO), "0");
    }
}
