//! What `explain` and `profile` steps record of a query plan and query stats.
//!
//! Plans can't be compared node for node: Cloud Spanner's optimiser distributes work over split
//! ranges, picks indexes by cost and auto-parameterises literals, the emulator returns a single
//! `No query plan` node, and spanbolt describes its own operators. A step records a summary
//! instead, which every faithful answer shares:
//!
//! - `plan:` the plan is well formed (node `i` has index `i`, child links point at nodes, every
//!   node is reachable from the root at 0); the root's kind, or its name for the emulator's single
//!   node, and for DML `Apply Mutations` with its operation and table; the scanned tables and
//!   indexes with their scan type (not Cloud Spanner's `BatchScan`s of the batches a join
//!   applies to its other side, an operator of its own); and the root's row count when profiled.
//! - `stats:` the query stats keys, each with the class of its value (`msecs`, `int`, ...), and
//!   `rows_returned` exactly. Timings and byte counts can't match; their presence and format can.
//!   Keys Spanner reports only for some statements are left out ([`SITUATIONAL`]).

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use prost_types::value::Kind;
use regex::Regex;
use spanbolt_proto::spanner as pb;

/// Query stats keys Cloud Spanner reports for some statements only: `auto_parameters` when it
/// turned literals into parameters, `data_bytes_read` when the statement reads table data,
/// `time_to_first_row` for some DML.
pub const SITUATIONAL: &[&str] = &["auto_parameters", "data_bytes_read", "time_to_first_row"];

/// The `plan:` summary of a result's stats.
pub fn plan_summary(stats: Option<&pb::ResultSetStats>) -> String {
    let nodes = match stats.and_then(|s| s.query_plan.as_ref()) {
        Some(p) if !p.plan_nodes.is_empty() => &p.plan_nodes,
        _ => return "(none)".into(),
    };
    if let Err(e) = well_formed(nodes) {
        return format!("malformed: {e}");
    }
    let root = &nodes[0];
    let meta = |n: &pb::PlanNode, k: &str| -> String {
        n.metadata
            .as_ref()
            .and_then(|m| m.fields.get(k))
            .and_then(|v| match &v.kind {
                Some(Kind::StringValue(s)) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_default()
    };
    let mut parts = vec![match pb::plan_node::Kind::try_from(root.kind) {
        _ if root.display_name == "Apply Mutations" => format!(
            "Apply Mutations {} {}",
            meta(root, "operation_type"),
            meta(root, "table")
        ),
        Ok(pb::plan_node::Kind::Relational) => "relational".into(),
        Ok(pb::plan_node::Kind::Scalar) => "scalar".into(),
        _ => root.display_name.clone(),
    }];
    let scans: BTreeSet<String> = nodes
        .iter()
        .filter(|n| n.display_name == "Scan" && meta(n, "scan_type") != "BatchScan")
        .map(|n| format!("{} {}", meta(n, "scan_target"), meta(n, "scan_type")))
        .collect();
    if !scans.is_empty() {
        parts.push(format!(
            "scans: {}",
            scans.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(rows) = root
        .execution_stats
        .as_ref()
        .and_then(|s| s.fields.get("rows"))
        .and_then(|v| match &v.kind {
            Some(Kind::StructValue(s)) => s.fields.get("total"),
            _ => None,
        })
        .and_then(|v| match &v.kind {
            Some(Kind::StringValue(s)) => Some(s.clone()),
            _ => None,
        })
    {
        parts.push(format!("root rows: {rows}"));
    }
    parts.join("; ")
}

fn well_formed(nodes: &[pb::PlanNode]) -> Result<(), String> {
    for (i, n) in nodes.iter().enumerate() {
        if n.index as usize != i {
            return Err(format!("node {i} has index {}", n.index));
        }
        if let Some(c) = n
            .child_links
            .iter()
            .find(|c| c.child_index < 0 || c.child_index as usize >= nodes.len())
        {
            return Err(format!("node {i} links to missing node {}", c.child_index));
        }
    }
    let mut seen = HashSet::from([0usize]);
    let mut todo = vec![0usize];
    while let Some(i) = todo.pop() {
        for c in &nodes[i].child_links {
            if seen.insert(c.child_index as usize) {
                todo.push(c.child_index as usize);
            }
        }
    }
    match (0..nodes.len()).find(|i| !seen.contains(i)) {
        Some(i) => Err(format!("node {i} is not reachable from the root")),
        None => Ok(()),
    }
}

/// The `stats:` summary of a result's query stats, `None` without any. `sql`: the statement,
/// which `query_text` echoes.
pub fn stats_summary(stats: Option<&pb::ResultSetStats>, sql: &str) -> Option<String> {
    let qs = stats.and_then(|s| s.query_stats.as_ref())?;
    let mut keys: Vec<&String> = qs
        .fields
        .keys()
        .filter(|k| !SITUATIONAL.contains(&k.as_str()))
        .collect();
    keys.sort();
    Some(
        keys.into_iter()
            .map(|k| {
                let v = &qs.fields[k];
                match (&v.kind, k.as_str()) {
                    (Some(Kind::StringValue(s)), "rows_returned") => format!("{k}={s}"),
                    _ => format!("{k}={}", class(v, sql)),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

static ABSL_DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d+h)?(\d+m)?(\d+(\.\d+)?(ns|us|ms|s))?$").expect("valid regex")
});

fn class(v: &prost_types::Value, sql: &str) -> &'static str {
    let s = match &v.kind {
        Some(Kind::StringValue(s)) => s.as_str(),
        Some(Kind::StructValue(_)) => return "struct",
        Some(Kind::NumberValue(_)) => return "number",
        Some(Kind::BoolValue(_)) => return "bool",
        Some(Kind::ListValue(_)) => return "list",
        Some(Kind::NullValue(_)) | None => return "null",
    };
    let all_digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let decimal = |t: &str| match t.split_once('.') {
        Some((a, b)) => all_digits(a) && all_digits(b),
        None => all_digits(t),
    };
    if s.is_empty() {
        "empty"
    } else if s == sql {
        "sql"
    } else if all_digits(s.strip_prefix('-').unwrap_or(s)) {
        "int"
    } else if s == "true" || s == "false" {
        "bool"
    } else if s.strip_suffix(" msecs").is_some_and(decimal) {
        "msecs"
    } else if s
        .split_once('/')
        .is_some_and(|(a, b)| all_digits(a) && all_digits(b))
    {
        "ratio"
    } else if decimal(s) {
        "decimal"
    } else if ABSL_DURATION.is_match(s) {
        "duration"
    } else {
        "text"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(i: i32, name: &str, kind: pb::plan_node::Kind, children: &[i32]) -> pb::PlanNode {
        pb::PlanNode {
            index: i,
            kind: kind as i32,
            display_name: name.into(),
            child_links: children
                .iter()
                .map(|&c| pb::plan_node::ChildLink {
                    child_index: c,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn stats(nodes: Vec<pb::PlanNode>) -> pb::ResultSetStats {
        pb::ResultSetStats {
            query_plan: Some(pb::QueryPlan {
                plan_nodes: nodes,
                query_advice: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn summaries() {
        use pb::plan_node::Kind::*;
        let emulator = stats(vec![pb::PlanNode {
            display_name: "No query plan".into(),
            ..Default::default()
        }]);
        assert_eq!(plan_summary(Some(&emulator)), "No query plan");
        assert_eq!(plan_summary(None), "(none)");
        let s = stats(vec![
            node(0, "Serialize Result", Relational, &[1]),
            node(1, "Scan", Relational, &[]),
        ]);
        assert_eq!(plan_summary(Some(&s)), "relational; scans:  ");
        let bad = stats(vec![
            node(0, "Serialize Result", Relational, &[]),
            node(1, "Scan", Relational, &[]),
        ]);
        assert_eq!(
            plan_summary(Some(&bad)),
            "malformed: node 1 is not reachable from the root"
        );
        let dangling = stats(vec![node(0, "Serialize Result", Relational, &[4])]);
        assert_eq!(
            plan_summary(Some(&dangling)),
            "malformed: node 0 links to missing node 4"
        );
    }

    #[test]
    fn classes() {
        let s = |v: &str| prost_types::Value {
            kind: Some(Kind::StringValue(v.into())),
        };
        assert_eq!(class(&s("15.83 msecs"), ""), "msecs");
        assert_eq!(class(&s("0 msecs"), ""), "msecs");
        assert_eq!(class(&s("3.30225ms"), ""), "duration");
        assert_eq!(class(&s("0/0"), ""), "ratio");
        assert_eq!(class(&s("0.000"), ""), "decimal");
        assert_eq!(class(&s("9"), ""), "int");
        assert_eq!(class(&s(""), ""), "empty");
        assert_eq!(class(&s("SELECT 1"), "SELECT 1"), "sql");
        assert_eq!(class(&s("false"), ""), "bool");
    }
}
