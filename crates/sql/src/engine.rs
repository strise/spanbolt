//! The entry point the server calls: ExecuteSql, ExecuteBatchDml and PartitionQuery.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use googlesql_sys::proto::any_resolved_statement_proto::Node as StmtNode;
use prost_types::value::Kind;
use spanbolt_ddl::Schema;
use spanbolt_proto::spanner as pb;
use spanbolt_storage::expr::SchemaChange;
use spanbolt_storage::{Code, DbState, Error, Result, Value};
use spanbolt_txn::{Database, ReadOnlyTxn, ReadWriteTxn};

use crate::catalog::{CatalogCache, SqlCatalog};
use crate::exec::{Cx, Env};
use crate::plan::{Options, Planner, Scope, has_hint, hint_bool, positions};
use crate::prepared::{Body, Prepared, SearchUse, lock_message};
use crate::types::{self, Type};

/// The transaction a statement runs in.
pub enum Txn<'a> {
    ReadOnly(&'a ReadOnlyTxn),
    ReadWrite(&'a Arc<ReadWriteTxn>),
    /// Partitioned DML; true when sent with `exclude_txn_from_change_streams`.
    PartitionedDml(bool),
}

/// Receives a statement's result as the executor produces it: the metadata once, then each row.
/// An error stops execution and is returned from [`Engine::execute_sql_into`].
pub trait RowSink {
    fn metadata(&mut self, m: pb::ResultSetMetadata) -> Result<()>;
    fn row(&mut self, values: Vec<prost_types::Value>) -> Result<()>;
    /// Sends what the sink holds now (at a row boundary), for a read that streams in real time.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
    /// The receiver went away: a read that runs until cancelled stops.
    fn closed(&self) -> bool {
        false
    }
    /// A row of a statement that names its own position (a change stream read): `cursor` is
    /// where it stands after the row, which later resume tokens carry.
    fn row_at(&mut self, values: Vec<prost_types::Value>, _cursor: Vec<u8>) -> Result<()> {
        self.row(values)
    }
    /// The cursor of the resume token the request carried, if any.
    fn resumed_at(&self) -> Option<&[u8]> {
        None
    }
    /// Moves the statement's position without a row (a change stream window with nothing to
    /// send).
    fn position(&mut self, _cursor: Vec<u8>) {}
}

/// Collects a whole result set (unary ExecuteSql).
#[derive(Default)]
struct Collect {
    metadata: Option<pb::ResultSetMetadata>,
    rows: Vec<prost_types::ListValue>,
}

impl RowSink for Collect {
    fn metadata(&mut self, m: pb::ResultSetMetadata) -> Result<()> {
        self.metadata = Some(m);
        Ok(())
    }
    fn row(&mut self, values: Vec<prost_types::Value>) -> Result<()> {
        self.rows.push(prost_types::ListValue { values });
        Ok(())
    }
}

/// Hands a finished result set (DML) to a sink.
fn drain(rs: pb::ResultSet, sink: &mut dyn RowSink) -> Result<Option<pb::ResultSetStats>> {
    sink.metadata(rs.metadata.unwrap_or_default())?;
    for r in rs.rows {
        sink.row(r.values)?;
    }
    Ok(rs.stats)
}

/// Adds `undeclared_parameters` to the metadata a statement hands its sink.
struct WithUndeclared<'a> {
    sink: &'a mut dyn RowSink,
    params: Option<pb::StructType>,
}

impl RowSink for WithUndeclared<'_> {
    fn metadata(&mut self, mut m: pb::ResultSetMetadata) -> Result<()> {
        m.undeclared_parameters = self.params.take();
        self.sink.metadata(m)
    }
    fn row(&mut self, values: Vec<prost_types::Value>) -> Result<()> {
        self.sink.row(values)
    }
    fn flush(&mut self) -> Result<()> {
        self.sink.flush()
    }
    fn closed(&self) -> bool {
        self.sink.closed()
    }
    fn row_at(&mut self, values: Vec<prost_types::Value>, cursor: Vec<u8>) -> Result<()> {
        self.sink.row_at(values, cursor)
    }
    fn resumed_at(&self) -> Option<&[u8]> {
        self.sink.resumed_at()
    }
    fn position(&mut self, cursor: Vec<u8>) {
        self.sink.position(cursor)
    }
}

#[derive(Default)]
pub struct Engine {
    cache: CatalogCache,
    pub opts: Options,
}

/// A statement with its parameters, from ExecuteSql or one ExecuteBatchDml entry.
pub struct Stmt<'a> {
    pub sql: &'a str,
    pub params: Option<&'a prost_types::Struct>,
    pub param_types: &'a HashMap<String, pb::Type>,
    /// The request names an optimizer version (`QueryOptions.optimizer_version`).
    pub optimizer_version: bool,
    /// QueryMode PLAN: parameters the request leaves out are undeclared, and the analyser
    /// infers their types instead of failing.
    pub plan: bool,
}

impl Engine {
    pub fn new(opts: Options) -> Engine {
        Engine {
            cache: CatalogCache::default(),
            opts,
        }
    }

    pub fn catalog(&self, state: &DbState) -> Result<Arc<SqlCatalog>> {
        self.cache.get(
            &state.schema,
            &state.catalog,
            self.opts.extra_features(),
            self.opts.emulator_compat,
        )
    }

    /// The catalog for a PostgreSQL database's schema expressions over `state` (GoogleSQL, with
    /// the emulator's functions: [`crate::Options::pg_expr_features`]).
    pub fn pg_expr_catalog(&self, state: &DbState) -> Result<Arc<SqlCatalog>> {
        self.cache.get(
            &state.schema,
            &state.catalog,
            self.opts.pg_expr_features(),
            self.opts.emulator_compat,
        )
    }

    /// Checks the property graph `name` of `schema` against its tables, as `CREATE PROPERTY GRAPH`
    /// does: the analyser's error is the statement's error. Returns the definition to keep:
    /// Cloud Spanner's printed form, with `ALL COLUMNS` expanded once, now.
    pub fn validate_property_graph(
        &self,
        schema: &Arc<Schema>,
        name: &str,
    ) -> Result<Option<String>> {
        let Some(g) = schema
            .opaque
            .iter()
            .find(|o| o.kind == "PROPERTY GRAPH" && o.name.eq_ignore_ascii_case(name))
        else {
            return Ok(None);
        };
        // Analysed against the other objects, as the graph itself is not defined yet.
        let mut others = (**schema).clone();
        others
            .opaque
            .retain(|o| !(o.kind == "PROPERTY GRAPH" && o.name.eq_ignore_ascii_case(name)));
        let others = Arc::new(others);
        let storage = Arc::new(spanbolt_storage::Catalog::build(&others)?);
        let cat = self.cache.get(
            &others,
            &storage,
            self.opts.extra_features(),
            self.opts.emulator_compat,
        )?;
        let views = |n: &str| cat.view(n);
        let analyse = |ddl: &str| crate::graph::analyse(&cat.gsql, &storage, &views, ddl);
        let compat = self.opts.emulator_compat;
        let input = |t: &str| -> Option<crate::graph_ddl::Input> {
            if let Some(t) = others.table(t) {
                return Some(crate::graph_ddl::Input {
                    columns: t.columns.iter().map(|c| c.name.clone()).collect(),
                    key: t.primary_key.iter().map(|k| k.column.clone()).collect(),
                });
            }
            let v = cat.view(t)?;
            Some(crate::graph_ddl::Input {
                columns: v
                    .query
                    .output_column_list
                    .iter()
                    .map(|o| o.name.clone().unwrap_or_default())
                    .collect(),
                key: Vec::new(),
            })
        };
        let printed = crate::graph_ddl::parse(&g.ddl).map(|p| p.print(!compat, &input));
        if compat {
            // The emulator reports errors in the statement as written.
            analyse(&g.ddl)?;
            return Ok(printed.filter(|p| analyse(p).is_ok()));
        }
        // Cloud Spanner analyses its printed form, and says which graph it was.
        let text = printed.unwrap_or_else(|| g.ddl.clone());
        analyse(&text).map_err(|e| {
            if e.code == spanbolt_storage::Code::Unimplemented {
                return e;
            }
            Error::new(
                e.code,
                format!(
                    "Error analyzing the definition of graph `{}`: {}",
                    g.name, e.message
                ),
            )
        })?;
        Ok(Some(text))
    }

    /// The property graphs of `state` as emulator 1.5.59's GetDatabaseDdl prints them, by name.
    pub fn emulator_graph_ddl(&self, state: &DbState) -> Vec<(String, String)> {
        let Ok(cat) = self.catalog(state) else {
            return Vec::new();
        };
        cat.graphs
            .values()
            .map(|g| (g.name.clone(), crate::graph::emulator_ddl(g)))
            .collect()
    }

    /// Checks the view `name` of `schema` as `CREATE VIEW` does; `replaced` is the schema before
    /// the statement when `CREATE OR REPLACE` changes an existing view. The error is the
    /// statement's.
    pub fn validate_view(
        &self,
        schema: &Arc<Schema>,
        name: &str,
        replaced: Option<&Arc<Schema>>,
    ) -> Result<()> {
        let key = name.to_ascii_lowercase();
        let Some(view) = schema.views.get(&key) else {
            return Ok(());
        };
        let compat = self.opts.emulator_compat;
        let replacing = replaced.is_some();
        let e = match self.analyse_view_columns(schema, &key) {
            Ok(_) => {
                return match replaced {
                    Some(before) => self.check_dependent_views(before, schema, &view.name),
                    None => Ok(()),
                };
            }
            Err(e) => e,
        };
        if e.code == spanbolt_storage::Code::Unimplemented {
            return Err(e);
        }
        let reason = shift_first_line(&e.message, view_prefix(&view.name, compat).chars().count());
        let analysing = format!("Error analyzing the definition of view `{}`: ", view.name);
        Err(match (replacing, compat) {
            (false, _) => Error::invalid_argument(format!("{analysing}{reason}")),
            (true, true) => Error::new(
                spanbolt_storage::Code::FailedPrecondition,
                format!(
                    "Cannot replace VIEW `{}` because new definition is invalid with the \
                     following diagnostic message: {reason}",
                    view.name
                ),
            ),
            // Spanner's message has the two escaped newlines in it.
            (true, false) => Error::new(
                spanbolt_storage::Code::FailedPrecondition,
                format!(
                    "Cannot replace VIEW `{}` because new definition is invalid with the \
                     following diagnostic message:\\n\\n{analysing}{reason}",
                    view.name
                ),
            ),
        })
    }

    /// The output columns of the view `key` of `schema`, analysed as `CREATE VIEW` does against
    /// the other objects, as the view itself is not defined yet. A column whose type spanbolt
    /// has no name for is `None`.
    fn analyse_view_columns(
        &self,
        schema: &Arc<Schema>,
        key: &str,
    ) -> Result<Vec<(String, Option<Type>)>> {
        let Some(view) = schema.views.get(key) else {
            return Ok(Vec::new());
        };
        let mut others = (**schema).clone();
        others.views.remove(key);
        // Cloud Spanner doesn't let a view read a table by its synonym.
        if !self.opts.emulator_compat {
            for t in others.tables.values_mut() {
                t.synonym = None;
            }
        }
        let others = Arc::new(others);
        let storage = Arc::new(spanbolt_storage::Catalog::build(&others)?);
        let cat = self.cache.get(
            &others,
            &storage,
            self.opts.extra_features(),
            self.opts.emulator_compat,
        )?;
        let body = crate::view_check::body(&view.sql);
        crate::view_check::check(&cat, body, !self.opts.emulator_compat)
    }

    /// Rejects replacing the view `name` (`before` to `after`) when a view that reads it no
    /// longer analyses or would change an output column's type. Spanner reports the first such
    /// view by name, the emulator the first one created.
    pub fn check_dependent_views(
        &self,
        before: &Arc<Schema>,
        after: &Arc<Schema>,
        name: &str,
    ) -> Result<()> {
        let compat = self.opts.emulator_compat;
        let mut dependents: Vec<&spanbolt_ddl::View> = after
            .creation_order
            .iter()
            .filter(|(k, _)| *k == spanbolt_ddl::ObjectKind::View)
            .filter_map(|(_, k)| after.views.get(k))
            .filter(|v| {
                !v.name.eq_ignore_ascii_case(name) && spanbolt_storage::expr::mentions(&v.sql, name)
            })
            .collect();
        if !compat {
            dependents.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let head = if compat {
            format!("Cannot alter VIEW `{name}`.")
        } else {
            format!("Cannot replace VIEW `{name}`.")
        };
        for d in dependents {
            let dkey = d.name.to_ascii_lowercase();
            let now = match self.analyse_view_columns(after, &dkey) {
                Ok(cols) => cols,
                Err(e) if e.code == spanbolt_storage::Code::Unimplemented => return Err(e),
                Err(e) => {
                    let reason =
                        shift_first_line(&e.message, view_prefix(&d.name, compat).chars().count());
                    let diagnostic = if compat {
                        format!(" {reason}")
                    } else {
                        // Spanner's message has the two escaped newlines in it.
                        format!(
                            "\\n\\nError analyzing the definition of view `{}`: {reason}",
                            d.name
                        )
                    };
                    return Err(Error::failed_precondition(format!(
                        "{head} The new definition causes the definition of VIEW `{}` to become \
                         invalid with the following diagnostic message:{diagnostic}",
                        d.name
                    )));
                }
            };
            let Ok(was) = self.analyse_view_columns(before, &dkey) else {
                continue;
            };
            for ((_, old), (_, new)) in was.iter().zip(&now) {
                let (Some(old), Some(new)) = (old, new) else {
                    continue;
                };
                if !types::same(old, new) {
                    let tip = if compat { " " } else { "\\n" };
                    return Err(Error::failed_precondition(format!(
                        "{head} Action would implicitly change the type of an output column for \
                         VIEW `{}` from `{}` to `{}`.{tip}Tip: Give explicit type to output \
                         columns in the VIEW definition before making this change by adding \
                         casts/conversions to the intended final output type.",
                        d.name,
                        types::spanner_name(old),
                        types::spanner_name(new)
                    )));
                }
            }
        }
        Ok(())
    }

    /// Rejects `change` (from `before` to `after`) when a property graph depends on it, with
    /// Cloud Spanner's errors. The emulator has no such check and aborts on the next query of
    /// the graph, so `--emulator-compat` rejects it too.
    pub fn check_graph_dependents(
        &self,
        before: &Arc<Schema>,
        after: &Arc<Schema>,
        change: &SchemaChange,
    ) -> Result<()> {
        let storage = Arc::new(spanbolt_storage::Catalog::build(before)?);
        let old = self.cache.get(
            before,
            &storage,
            self.opts.extra_features(),
            self.opts.emulator_compat,
        )?;
        // Graphs in the order the schema created them.
        let graphs: Vec<&Arc<crate::graph::GraphDef>> = before
            .opaque
            .iter()
            .filter(|o| o.kind == "PROPERTY GRAPH")
            .filter_map(|o| old.graphs.get(&o.name.to_ascii_lowercase()))
            .collect();
        let reads = |g: &crate::graph::GraphDef, view: bool, name: &str| {
            g.nodes.iter().chain(&g.edges).any(|e| {
                matches!(e.input, crate::graph::ElementInput::View(_)) == view
                    && e.table.eq_ignore_ascii_case(name)
            })
        };
        let names = |gs: &[&Arc<crate::graph::GraphDef>], sep: &str, quote: bool| {
            gs.iter()
                .map(|g| {
                    if quote {
                        format!("`{}`", g.name)
                    } else {
                        g.name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(sep)
        };
        let (table, view) = match change {
            SchemaChange::DropTable(t) => {
                let using: Vec<_> = graphs.into_iter().filter(|g| reads(g, false, t)).collect();
                if using.is_empty() {
                    return Ok(());
                }
                return Err(Error::failed_precondition(format!(
                    "Cannot drop TABLE `{t}` on which there are dependent property graphs: {}.",
                    names(&using, ", ", false)
                )));
            }
            SchemaChange::DropView(v) => {
                let using: Vec<_> = graphs.into_iter().filter(|g| reads(g, true, v)).collect();
                if using.is_empty() {
                    return Ok(());
                }
                return Err(Error::failed_precondition(format!(
                    "Cannot drop VIEW `{v}` on which there are dependent property_graphs: {}.",
                    names(&using, ", ", false)
                )));
            }
            SchemaChange::DropColumn { table, column } => {
                let using: Vec<_> = graphs
                    .into_iter()
                    .filter(|g| graph_reads_column(g, table, column))
                    .collect();
                if using.is_empty() {
                    return Ok(());
                }
                return Err(Error::failed_precondition(format!(
                    "Cannot drop column `{column}` from the table `{table}` because it is used by the property graph(s) {}.",
                    names(&using, ", ", true)
                )));
            }
            SchemaChange::AlterColumn { table, .. } => (Some(table), None),
            SchemaChange::ReplaceView(v) => (None, Some(v)),
            SchemaChange::TableNameGone { .. } => return Ok(()),
        };
        let using: Vec<_> = graphs
            .into_iter()
            .filter(|g| match (table, view) {
                (Some(t), _) => reads(g, false, t),
                (_, Some(v)) => reads(g, true, v),
                _ => false,
            })
            .collect();
        if using.is_empty() {
            return Ok(());
        }
        // Each graph is analysed again against the changed schema without any graph.
        let mut others = (**after).clone();
        others.opaque.retain(|o| o.kind != "PROPERTY GRAPH");
        let others = Arc::new(others);
        let storage = Arc::new(spanbolt_storage::Catalog::build(&others)?);
        let cat = self.cache.get(
            &others,
            &storage,
            self.opts.extra_features(),
            self.opts.emulator_compat,
        )?;
        for g in using {
            let Some(ddl) = before
                .opaque
                .iter()
                .find(|o| o.kind == "PROPERTY GRAPH" && o.name == g.name)
                .map(|o| o.ddl.as_str())
            else {
                continue;
            };
            let analysed = crate::graph::analyse(&cat.gsql, &storage, &|n| cat.view(n), ddl);
            let message = match analysed {
                Err(e) => {
                    let message = format!(
                        "Error analyzing the definition of graph `{}`: {}",
                        g.name, e.message
                    );
                    match view {
                        Some(_) => message,
                        // The emulator accepts a column change that breaks a graph's key
                        // references (it fails on the graph's next use).
                        None if self.opts.emulator_compat => continue,
                        None => return Err(Error::new(e.code, message)),
                    }
                }
                Ok(new) => {
                    let Some((p, ty)) = g.properties.iter().find_map(|p| {
                        let q = new.property(&p.name)?;
                        (q.ty != p.ty).then_some((p, &q.ty))
                    }) else {
                        continue;
                    };
                    if view.is_none() {
                        // Cloud Spanner answers a column type change that a graph property
                        // can't follow with an empty message.
                        return Err(Error::invalid_argument(String::new()));
                    }
                    format!(
                        "The schema change implicitly changes the type of the property `{}` for property graph `{}` from `{}` to `{}`.\\nTip: Give explicit type to the property definition before making this change by adding casts/conversions to the intended final output type.",
                        p.name,
                        g.name,
                        types::gsql_name(&p.ty),
                        types::gsql_name(ty)
                    )
                }
            };
            let v = view.map(String::as_str).unwrap_or_default();
            return Err(Error::failed_precondition(format!(
                "Cannot replace VIEW `{v}`. The new definition causes the definition of PROPERTY GRAPH `{}` to become invalid with the following diagnostic message:\\n\\n{message}",
                g.name
            )));
        }
        Ok(())
    }

    /// Rejects dropping or altering a column of a table that views select from, when a view no
    /// longer analyses (a dropped column) or one of its output columns changes type, with Cloud
    /// Spanner's and the emulator's errors. Other changes pass.
    pub fn check_view_dependents(
        &self,
        before: &Arc<Schema>,
        after: &Arc<Schema>,
        change: &SchemaChange,
    ) -> Result<()> {
        let (table, column, dropped) = match change {
            SchemaChange::DropColumn { table, column } => (table, column, true),
            SchemaChange::AlterColumn { table, column } => (table, column, false),
            SchemaChange::TableNameGone { table, name } => {
                return self.check_views_by_name(after, table, name);
            }
            _ => return Ok(()),
        };
        let compat = self.opts.emulator_compat;
        let views: Vec<&spanbolt_ddl::View> = after
            .creation_order
            .iter()
            .filter(|(k, _)| *k == spanbolt_ddl::ObjectKind::View)
            .filter_map(|(_, n)| after.views.get(n))
            .filter(|v| spanbolt_storage::expr::mentions(&v.sql, table))
            .collect();
        if views.is_empty() {
            return Ok(());
        }
        let catalog = |schema: &Arc<Schema>| -> Result<Arc<SqlCatalog>> {
            let storage = Arc::new(spanbolt_storage::Catalog::build(schema)?);
            self.cache
                .get(schema, &storage, self.opts.extra_features(), compat)
        };
        let old = catalog(before)?;
        let new = catalog(after)?;
        let mut broken: Vec<&str> = Vec::new();
        for v in views {
            let Some(was) = view_columns(&old, &v.name) else {
                continue;
            };
            let Some(now) = view_columns(&new, &v.name) else {
                if dropped {
                    broken.push(&v.name);
                }
                continue;
            };
            if dropped {
                continue;
            }
            let Some((from, to)) = was.iter().zip(&now).find(|(a, b)| !types::same(a, b)) else {
                continue;
            };
            let what = format!(
                "Action would implicitly change the type of an output column for VIEW `{}` from `{}` to `{}`.",
                v.name,
                types::gsql_name(from),
                types::gsql_name(to)
            );
            let tip = "Tip: Give explicit type to output columns in the VIEW definition before making this change by adding casts/conversions to the intended final output type.";
            return Err(if compat {
                Error::failed_precondition(format!(
                    "Cannot alter column `{table}.{column}`. {what} {tip}"
                ))
            } else {
                // Spanner's message has the escaped newline in it.
                Error::invalid_argument(format!("{what}\\n{tip}"))
            });
        }
        match broken.first() {
            Some(_) if compat => Err(Error::failed_precondition(format!(
                "Cannot drop column `{column}` on which there are dependent views: {}.",
                broken.join(", ")
            ))),
            Some(v) => Err(Error::failed_precondition(format!(
                "Cannot drop column `{column}` from TABLE `{table}` because it is used by VIEW `{v}`."
            ))),
            None => Ok(()),
        }
    }

    /// Rejects a change after which the table `table` no longer answers to `name` (a rename, a
    /// dropped synonym) when a view that reads `name` no longer analyses, with the emulator's
    /// error naming the first such view created. Cloud Spanner refuses such a rename before it
    /// applies, and has no view over a synonym.
    fn check_views_by_name(&self, after: &Arc<Schema>, table: &str, name: &str) -> Result<()> {
        let compat = self.opts.emulator_compat;
        let views: Vec<&spanbolt_ddl::View> = after
            .creation_order
            .iter()
            .filter(|(k, _)| *k == spanbolt_ddl::ObjectKind::View)
            .filter_map(|(_, n)| after.views.get(n))
            .filter(|v| spanbolt_storage::expr::mentions(&v.sql, name))
            .collect();
        for v in views {
            let e = match self.analyse_view_columns(after, &v.name.to_ascii_lowercase()) {
                Ok(_) => continue,
                Err(e) if e.code == spanbolt_storage::Code::Unimplemented => return Err(e),
                Err(e) => e,
            };
            let reason = shift_first_line(&e.message, view_prefix(&v.name, compat).chars().count());
            return Err(Error::failed_precondition(format!(
                "Cannot alter TABLE `{table}`. The new definition causes the definition of VIEW `{}` to become invalid with the following diagnostic message: {reason}",
                v.name
            )));
        }
        Ok(())
    }

    /// GoogleSQL catalogs this engine holds (pruned when the next catalog is looked up).
    pub fn cached_catalogs(&self) -> usize {
        self.cache.len()
    }

    /// Analysis-cache hits and misses across every catalog this engine built.
    pub fn prepare(&self, cat: &SqlCatalog, st: &Stmt) -> Result<Arc<Prepared>> {
        let pg = cat.schema.dialect == spanbolt_ddl::Dialect::PostgreSql;
        // The emulator binds `$1` from a parameter named `1`; production refuses that name.
        let digits = pg && self.opts.emulator_compat;
        // A `param_types` entry without a value names no parameter to check: Cloud Spanner and
        // the emulator ignore one that matches no placeholder (`pg/param_types_unused.case`).
        if pg {
            let names: Vec<&String> = st
                .params
                .map(|p| p.fields.keys().collect())
                .unwrap_or_default();
            if let Some(bad) = names
                .into_iter()
                .find(|n| !pg_param_name(&param_name(n, digits)))
            {
                return Err(Error::invalid_argument(format!(
                    "Invalid parameter name: {bad}. Expected one of 'p1', 'p2', ..., 'p65535'"
                )));
            }
        }
        if !self.opts.emulator_compat
            && let Some(e) = prod_json_param_error(st)
        {
            return Err(e);
        }
        let mut decl: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        if let Some(p) = st.params {
            for name in p.fields.keys() {
                decl.insert(
                    param_name(name, digits).into_owned(),
                    serde_json::Value::Null,
                );
            }
        }
        for (name, t) in st.param_types {
            if pg && !pg_param_name(&param_name(name, digits)) {
                continue;
            }
            decl.insert(
                param_name(name, digits).into_owned(),
                serde_json::Value::String(types::gsql_name(&types::from_spanner(t)?)),
            );
        }
        if st.plan && !pg {
            // An untyped entry lets the GoogleSQL analyser infer every undeclared parameter;
            // no parameter has an empty name. (The PostgreSQL translator always infers them.)
            decl.insert(String::new(), serde_json::Value::Null);
        }
        let params_json = serde_json::to_string(&decl).unwrap_or_else(|_| "{}".into());
        let p = self.prepare_sql(cat, st.sql, params_json, true)?;
        if let Some(e) = &p.needs_optimizer_version
            && !st.optimizer_version
        {
            return Err(e.clone());
        }
        if let Some(e) = &p.search_error {
            return Err(e.clone());
        }
        // Schema expressions (generated TOKENLIST columns) may produce TOKENLIST; queries may not.
        // The emulator refuses the query when it converts the result's metadata, naming the column
        // and the address of its type; Cloud Spanner describes the column as TYPE_CODE_UNSPECIFIED
        // and fails once there is a row to return (`run_query`).
        if self.opts.emulator_compat
            && matches!(p.body, Body::Query { .. })
            && let Some((i, (name, t))) = p
                .fields
                .iter()
                .enumerate()
                .find(|(_, (_, t))| matches!(t, Type::TokenList))
        {
            return Err(Error::invalid_argument(format!(
                "{TOKENLIST_OUTPUT}; when converting column {name} of type {:p} at position {i} in row cursor",
                t as *const Type
            )));
        }
        Ok(p)
    }

    /// Prepares `sql` with parameter types given as the shim's JSON (`{"name": "TYPE"}`).
    /// `check_sequences`: the sequences the statement calls must be in the catalog's schema (not
    /// for schema expressions, whose catalog lacks them; DDL checked their names).
    pub(crate) fn prepare_sql(
        &self,
        cat: &SqlCatalog,
        sql: &str,
        params_json: String,
        check_sequences: bool,
    ) -> Result<Arc<Prepared>> {
        let key = (sql.to_string(), params_json);
        if let Some(p) = cat.cached(&key) {
            return Ok(p);
        }
        let p = Arc::new(
            self.plan(cat, sql, &key.1, check_sequences)
                .map_err(|e| aggregator_position(sql, e))?,
        );
        cat.store(key, p.clone());
        Ok(p)
    }

    fn plan(
        &self,
        cat: &SqlCatalog,
        sql: &str,
        params_json: &str,
        check_sequences: bool,
    ) -> Result<Prepared> {
        let sequences = check_sequences.then_some(&*cat.schema);
        let stmt = crate::analyze::statement(cat, sql, params_json, sequences)?;
        let mut planner = Planner::new(cat, self.opts);
        planner.queue_in_dml = self.opts.emulator_compat
            && !matches!(stmt.node, Some(StmtNode::ResolvedQueryStmtNode(_)));
        match stmt.node {
            Some(StmtNode::ResolvedQueryStmtNode(q)) => {
                let hints = q
                    .parent
                    .as_ref()
                    .map(|p| p.hint_list.as_slice())
                    .unwrap_or(&[]);
                planner.statement_hints(crate::validate::Node::Query, hints)?;
                planner.ann_statement_hints(hints);
                planner.stmt_disable_nf_check = hint_bool(
                    hints,
                    "spanner_emulator",
                    "disable_query_null_filtered_index_check",
                );
                let scan = q
                    .query
                    .as_ref()
                    .ok_or_else(|| Error::internal("query without scan"))?;
                let mut fields = Vec::new();
                let mut ids = Vec::new();
                for oc in &q.output_column_list {
                    let c = oc
                        .column
                        .as_ref()
                        .ok_or_else(|| Error::internal("output column without column"))?;
                    if c.r#type.as_ref().is_some_and(crate::types::has_graph) {
                        return Err(crate::types::unimplemented(
                            "Returning graph elements or paths from a query",
                        ));
                    }
                    // Proto fields of the integer types Spanner lacks: the emulator can't
                    // name the result type, production fails inside.
                    if let Some(name) = c.r#type.as_ref().and_then(crate::types::narrow_int) {
                        return Err(if self.opts.emulator_compat {
                            Error::new(
                                spanbolt_storage::Code::InvalidArgument,
                                format!("Type not found: {name}"),
                            )
                        } else {
                            Error::new(
                                spanbolt_storage::Code::Internal,
                                "Internal error encountered.",
                            )
                        });
                    }
                    ids.push(c.column_id.unwrap_or(-1));
                    // Anonymous columns (`$col1`) have no name on the wire.
                    let name = oc
                        .name
                        .clone()
                        .filter(|n| !n.starts_with('$'))
                        .unwrap_or_default();
                    let ty = crate::plan::col_type(c)?;
                    fields.push((
                        name,
                        crate::types::result_type(ty, self.opts.emulator_compat),
                    ));
                }
                if q.is_value_table == Some(true) {
                    // The emulator runs a top-level SELECT AS VALUE (and rejects AS STRUCT for
                    // its STRUCT column); Spanner rejects both
                    // (`conformance/cases/sql/value_tables_top_level.case`).
                    if !self.opts.emulator_compat {
                        return Err(Error::new(
                            Code::Unimplemented,
                            "Unsupported query shape: Top level queries may not specify value \
                             tables. 'SELECT AS STRUCT' and 'SELECT AS VALUE' are only supported \
                             in subqueries, not at the top level.",
                        ));
                    }
                    for f in &mut fields {
                        f.0.clear();
                    }
                }
                if let Some(read) =
                    crate::change_stream::plan(&mut planner, &q, self.opts.emulator_compat)?
                {
                    return Ok(Prepared {
                        body: Body::ChangeStream(read),
                        params: planner.param_types,
                        fields,
                        search: planner.search,
                        subplans: planner.subplans,
                        reads: planner.reads,
                        reads_info_schema: planner.reads_info_schema,
                        needs_optimizer_version: None,
                        search_error: None,
                        for_update: planner.for_update,
                        draws_sequence: planner.draws_sequence,
                        pg: false,
                        partition: None,
                    });
                }
                check_no_struct_columns(&fields)?;
                planner.queue_allowed = crate::queue::shape_ok(cat, scan);
                let p = planner.scan(scan, &Scope::TOP)?;
                planner.finish_ann()?;
                planner.finish_search()?;
                let needs_optimizer_version = planner.optimizer_version_needed();
                if planner.for_update && has_hint(hints, "", "lock_scanned_ranges") {
                    return Err(Error::invalid_argument(lock_message(
                        self.opts.emulator_compat,
                        "Unexpected lock hint: ",
                        "FOR UPDATE cannot be combined with statement-level lock hints",
                    )));
                }
                if !self.opts.emulator_compat {
                    // Spanner reports a NULL-able or constructed ARRAY<STRUCT> result before a
                    // field read of a returned struct.
                    crate::struct_result::check(&q)?;
                    crate::struct_shape::check(&q)?;
                    check_no_nested_struct_columns(&fields)?;
                }
                let positions = positions(&p.layout, &ids)?;
                // Both partition a queue's RECEIVE_ function (ddl/queues_receive.case).
                let partition = if planner.queue.is_some() {
                    None
                } else if self.opts.emulator_compat {
                    let skip = !planner.table_scanned
                        || hint_bool(
                            hints,
                            "spanner_emulator",
                            "disable_query_partitionability_check",
                        );
                    (!skip)
                        .then(|| crate::partition::emulator_reason(&q, planner.subqueries))
                        .flatten()
                        .map(crate::partition::emulator_error)
                } else {
                    (!crate::partition::production_ok(cat, &q, &planner.partition_subqueries))
                        .then(crate::partition::production_error)
                };
                let body = match planner.queue.take() {
                    Some(call) => Body::Queue {
                        op: p.op,
                        positions,
                        call,
                    },
                    None => Body::Query {
                        op: p.op,
                        positions,
                    },
                };
                Ok(Prepared {
                    body,
                    params: planner.param_types,
                    fields,
                    search: SearchUse {
                        allowed_in_txn: hint_bool(hints, "", "allow_search_indexes_in_transaction"),
                        ..planner.search
                    },
                    subplans: planner.subplans,
                    reads: planner.reads,
                    reads_info_schema: planner.reads_info_schema,
                    needs_optimizer_version,
                    search_error: planner.search_error,
                    for_update: planner.for_update,
                    draws_sequence: planner.draws_sequence,
                    pg: cat.schema.dialect == spanbolt_ddl::Dialect::PostgreSql,
                    partition,
                })
            }
            Some(node) => {
                let (dml, fields) = crate::dml::plan(&mut planner, &node)?;
                planner.finish_ann()?;
                planner.finish_search()?;
                let needs_optimizer_version = planner.optimizer_version_needed();
                check_no_struct_columns(&fields)?;
                Ok(Prepared {
                    body: Body::Dml(dml),
                    params: planner.param_types,
                    fields,
                    search: planner.search,
                    subplans: planner.subplans,
                    reads: planner.reads,
                    reads_info_schema: planner.reads_info_schema,
                    needs_optimizer_version,
                    search_error: planner.search_error,
                    for_update: planner.for_update,
                    draws_sequence: planner.draws_sequence,
                    pg: cat.schema.dialect == spanbolt_ddl::Dialect::PostgreSql,
                    partition: None,
                })
            }
            None => Err(Error::internal("empty statement")),
        }
    }

    /// Decodes the request's parameter values for the prepared statement's parameters.
    pub fn bind(&self, p: &Prepared, st: &Stmt) -> Result<Vec<Value>> {
        self.bind_values(p, st, false)
    }

    /// [`Engine::bind`]; with `plan` (QueryMode PLAN) a parameter the request leaves out is
    /// NULL instead of an error, because a plan never evaluates it.
    fn bind_values(&self, p: &Prepared, st: &Stmt, plan: bool) -> Result<Vec<Value>> {
        let mut out = Vec::with_capacity(p.params.len());
        for param in &p.params {
            let digits = p.pg && self.opts.emulator_compat;
            let named = |k: &String| param_name(k, digits).eq_ignore_ascii_case(&param.name);
            let v = st.params.and_then(|s| {
                s.fields
                    .get(&param.name)
                    .or_else(|| s.fields.iter().find(|(k, _)| named(k)).map(|(_, v)| v))
            });
            let Some(v) = v else {
                if plan {
                    out.push(Value::Null);
                    continue;
                }
                // A parameter that is typed (by the request, or by the PostgreSQL translator) but
                // has no value: the emulator's evaluator reports it missing. Production words it
                // as GoogleSQL.
                let what = if self.opts.emulator_compat {
                    "Incomplete query parameters"
                } else {
                    "No parameter found for binding:"
                };
                return Err(Error::invalid_argument(format!("{what} {}", param.name)));
            };
            let declared = st.param_types.get(&param.name).or_else(|| {
                st.param_types
                    .iter()
                    .find(|(k, _)| named(k))
                    .map(|(_, t)| t)
            });
            // An untyped value decodes as a value of the inferred type would, with its errors:
            // both Cloud Spanner and the emulator refuse `"true"` for BOOL or `"4"` for FLOAT64.
            let val = match declared {
                None if matches!(v.kind, None | Some(Kind::NullValue(_))) => Value::Null,
                _ if !self.opts.emulator_compat && pg_numeric_type(&param.ty) => {
                    if let Some(e) = spanbolt_storage::wire::prod_pg_numeric_error(v) {
                        return Err(e);
                    }
                    Value::from_proto(v, &param.ty).map_err(|m| {
                        prod_param_error(v, &param.ty, &param.name, param_error(v, &param.ty, m))
                    })?
                }
                _ => Value::from_proto(v, &param.ty).map_err(|m| {
                    let e = param_error(v, &param.ty, m);
                    let e = match self.opts.emulator_compat {
                        true => e,
                        false => prod_param_error(v, &param.ty, &param.name, e),
                    };
                    match declared {
                        Some(_) => e,
                        None => untyped_param_error(
                            e,
                            v,
                            &param.ty,
                            &param.name,
                            self.opts.emulator_compat,
                        ),
                    }
                })?,
            };
            let val = match self.opts.emulator_compat {
                true => wrap_pg_oid(val, &param.ty),
                false => val,
            };
            out.push(val);
        }
        Ok(out)
    }

    /// `ResultSetMetadata.undeclared_parameters`, with the types the analyser inferred, by name:
    /// the parameters the request gives no type for. A PostgreSQL database lists every parameter,
    /// typed or not, in every query mode, and so does the emulator for GoogleSQL.
    fn undeclared(&self, p: &Prepared, st: &Stmt) -> Option<pb::StructType> {
        let digits = p.pg && self.opts.emulator_compat;
        let mut fields: Vec<pb::struct_type::Field> = p
            .params
            .iter()
            .filter(|param| {
                p.pg || self.opts.emulator_compat
                    || !st
                        .param_types
                        .iter()
                        .any(|(k, _)| param_name(k, digits).eq_ignore_ascii_case(&param.name))
            })
            .map(|param| pb::struct_type::Field {
                name: param.name.clone(),
                r#type: Some(types::spanner_type(&param.ty)),
            })
            .collect();
        fields.sort_by(|a, b| a.name.cmp(&b.name));
        fields.dedup_by(|a, b| a.name == b.name);
        (!fields.is_empty()).then_some(pb::StructType { fields })
    }

    pub fn execute_sql(
        &self,
        db: &Arc<Database>,
        txn: Txn<'_>,
        req: &pb::ExecuteSqlRequest,
    ) -> Result<pb::ResultSet> {
        let mut c = Collect::default();
        let stats = self.execute(db, txn, req, &mut c, true)?;
        Ok(pb::ResultSet {
            metadata: c.metadata,
            rows: c.rows,
            stats,
            ..Default::default()
        })
    }

    /// Runs a statement, handing a query's rows to `sink` as the executor produces them.
    /// Returns the result's stats.
    pub fn execute_sql_into(
        &self,
        db: &Arc<Database>,
        txn: Txn<'_>,
        req: &pb::ExecuteSqlRequest,
        sink: &mut dyn RowSink,
    ) -> Result<Option<pb::ResultSetStats>> {
        let stats = self.execute(db, txn, req, sink, false)?;
        // The emulator streams PLAN and PROFILE results without a query plan.
        let normal = req.query_mode == pb::execute_sql_request::QueryMode::Normal as i32;
        Ok(stats.map(|mut s| {
            if self.opts.emulator_compat && !normal {
                s.query_plan = None;
            }
            s
        }))
    }

    /// `unary`: the request is ExecuteSql, not ExecuteStreamingSql.
    fn execute(
        &self,
        db: &Arc<Database>,
        txn: Txn<'_>,
        req: &pb::ExecuteSqlRequest,
        sink: &mut dyn RowSink,
        unary: bool,
    ) -> Result<Option<pb::ResultSetStats>> {
        let mode = pb::execute_sql_request::QueryMode::try_from(req.query_mode)
            .unwrap_or(pb::execute_sql_request::QueryMode::Normal);
        let plan = mode == pb::execute_sql_request::QueryMode::Plan;
        let profile = mode == pb::execute_sql_request::QueryMode::Profile;
        let start = std::time::Instant::now();
        let st = Stmt {
            sql: &req.sql,
            params: req.params.as_ref(),
            param_types: &req.param_types,
            optimizer_version: req
                .query_options
                .as_ref()
                .is_some_and(|o| !o.optimizer_version.is_empty()),
            plan,
        };
        match txn {
            Txn::ReadOnly(t) => {
                let state = t.version.state.clone();
                let cat = self.catalog(&state)?;
                let p = self.prepare(&cat, &st)?;
                if let Body::ChangeStream(read) = &p.body {
                    let params = self.bind_values(&p, &st, plan)?;
                    let call = self.change_stream_call(db, &cat, &p, &params, req, false, unary);
                    return crate::change_stream::run(read, &call, sink);
                }
                if let Body::Queue {
                    op,
                    positions,
                    call,
                } = &p.body
                {
                    let params = self.bind_values(&p, &st, plan)?;
                    let q = self.queue_call(db, &cat, &state, &p, &params, req, false, unary);
                    return crate::queue::run(&q, call, op, positions, sink);
                }
                if let Body::Dml(_) = p.body {
                    use pb::transaction_selector::Selector;
                    // Without a selector the emulator treats the request as a read-only
                    // transaction, not a single-use one, and says so.
                    // Cloud Spanner words a read-only transaction's rejection without the
                    // partitioned-dml clause; its answer without a selector is unrecorded.
                    let selector = req.transaction.as_ref().and_then(|t| t.selector.as_ref());
                    return Err(Error::invalid_argument(
                        if matches!(selector, Some(Selector::SingleUse(_))) {
                            "DML statements may not be performed in single-use transactions, to avoid replay."
                        } else if selector.is_some() && !self.opts.emulator_compat {
                            "DML statements can only be performed in a read-write transaction."
                        } else {
                            "DML statements can only be performed in a read-write or partitioned-dml transaction. Current transaction type is ReadOnly."
                        },
                    ));
                }
                p.check_read_only(self.opts.emulator_compat)?;
                t.check_expired()?;
                let params = self.bind_values(&p, &st, plan)?;
                let sink = &mut WithUndeclared {
                    params: self.undeclared(&p, &st),
                    sink,
                };
                self.run_query(
                    db,
                    &cat,
                    &state,
                    &p,
                    &params,
                    None,
                    db.clock().statement_ts(),
                    database_id(&req.session),
                    mode,
                    (start, &req.sql),
                    sink,
                )
            }
            Txn::ReadWrite(rw) => {
                let state = rw.query_state()?;
                let cat = self.catalog(&state)?;
                let p = self.prepare(&cat, &st)?;
                if let Body::ChangeStream(read) = &p.body {
                    let params = self.bind_values(&p, &st, plan)?;
                    let call = self.change_stream_call(db, &cat, &p, &params, req, true, unary);
                    return crate::change_stream::run(read, &call, sink);
                }
                if let Body::Queue {
                    op,
                    positions,
                    call,
                } = &p.body
                {
                    let params = self.bind_values(&p, &st, plan)?;
                    let q = self.queue_call(db, &cat, &state, &p, &params, req, true, unary);
                    return crate::queue::run(&q, call, op, positions, sink);
                }
                if matches!(p.body, Body::Dml(_)) {
                    rw.check_active()?;
                }
                p.check_read_write(self.opts.emulator_compat)?;
                p.check_pending_reads(rw, &state.catalog, self.opts.emulator_compat)?;
                let params = self.bind_values(&p, &st, plan)?;
                let sink = &mut WithUndeclared {
                    params: self.undeclared(&p, &st),
                    sink,
                };
                match &p.body {
                    // A plan of a DML statement changes nothing and counts no rows.
                    Body::Dml(_) if plan => {
                        sink.metadata(metadata(&p.fields))?;
                        Ok(Some(self.plan_stats(
                            &state,
                            &p,
                            None,
                            None,
                            Some(pb::result_set_stats::RowCount::RowCountExact(0)),
                        )))
                    }
                    Body::Query { .. } | Body::ChangeStream(_) | Body::Queue { .. } => self
                        .run_query(
                            db,
                            &cat,
                            &state,
                            &p,
                            &params,
                            Some(rw),
                            db.clock().statement_ts(),
                            database_id(&req.session),
                            mode,
                            (start, &req.sql),
                            sink,
                        ),
                    Body::Dml(d) => {
                        let prof = profile.then(crate::query_plan::Profile::default);
                        let rs = crate::dml::execute(
                            &cat,
                            d,
                            &p,
                            &params,
                            rw,
                            db.clock().statement_ts(),
                            database_id(&req.session),
                            false,
                            prof.as_ref(),
                        )
                        .inspect_err(|e| rw.dml_failed(e))?;
                        self.drain_dml(rs, &state, &p, prof.as_ref(), &req.sql, start, sink)
                    }
                }
            }
            Txn::PartitionedDml(exclude) => {
                let mut last = None;
                for _ in 0..10 {
                    let rw = Arc::new(
                        ReadWriteTxn::new(db.clone())
                            .partitioned_dml()
                            .excluding_change_streams(exclude),
                    );
                    let state = rw.current_state()?;
                    let cat = self.catalog(&state)?;
                    let p = self.prepare(&cat, &st)?;
                    if let Body::ChangeStream(read) = &p.body {
                        let params = self.bind_values(&p, &st, plan)?;
                        let call = self.change_stream_call(db, &cat, &p, &params, req, true, unary);
                        return crate::change_stream::run(read, &call, sink);
                    }
                    if let Body::Queue {
                        op,
                        positions,
                        call,
                    } = &p.body
                    {
                        let params = self.bind_values(&p, &st, plan)?;
                        let q = self.queue_call(db, &cat, &state, &p, &params, req, true, unary);
                        return crate::queue::run(&q, call, op, positions, sink);
                    }
                    let Body::Dml(d) = &p.body else {
                        return Err(Error::invalid_argument(
                            "Partitioned DML transactions can only execute DML statements.",
                        ));
                    };
                    crate::dml::check_partitioned(d, self.opts.emulator_compat)?;
                    let params = self.bind_values(&p, &st, plan)?;
                    let sink = &mut WithUndeclared {
                        params: self.undeclared(&p, &st),
                        sink: &mut *sink,
                    };
                    if plan {
                        sink.metadata(metadata(&p.fields))?;
                        return Ok(Some(self.plan_stats(
                            &state,
                            &p,
                            None,
                            None,
                            Some(pb::result_set_stats::RowCount::RowCountLowerBound(0)),
                        )));
                    }
                    let prof = profile.then(crate::query_plan::Profile::default);
                    let rs = crate::dml::execute(
                        &cat,
                        d,
                        &p,
                        &params,
                        &rw,
                        db.clock().statement_ts(),
                        database_id(&req.session),
                        true,
                        prof.as_ref(),
                    )?;
                    match rw.commit(&state.catalog, &[]) {
                        Ok(_) => {
                            return self.drain_dml(
                                rs,
                                &state,
                                &p,
                                prof.as_ref(),
                                &req.sql,
                                start,
                                sink,
                            );
                        }
                        Err(e) if e.code == Code::Aborted => last = Some(e),
                        Err(e) => return Err(e),
                    }
                }
                Err(last.unwrap_or_else(|| Error::aborted("Partitioned DML aborted")))
            }
        }
    }

    /// What a change stream read runs against; `read_write`: in a read-write or partitioned DML
    /// transaction.
    #[allow(clippy::too_many_arguments)]
    fn change_stream_call<'a>(
        &self,
        db: &'a Database,
        cat: &'a SqlCatalog,
        p: &'a Prepared,
        params: &'a [Value],
        req: &pb::ExecuteSqlRequest,
        read_write: bool,
        unary: bool,
    ) -> crate::change_stream::Call<'a> {
        let compat = self.opts.emulator_compat;
        crate::change_stream::Call {
            db,
            schema: &cat.schema,
            params,
            txn: crate::change_stream::TxnUse::of(req.transaction.as_ref(), read_write, compat),
            unary,
            plan: req.query_mode == pb::execute_sql_request::QueryMode::Plan as i32,
            compat,
            fields: &p.fields,
        }
    }

    /// What a queue function call runs against; `read_write`: in a read-write or partitioned
    /// DML transaction.
    #[allow(clippy::too_many_arguments)]
    fn queue_call<'a>(
        &self,
        db: &'a Database,
        cat: &'a SqlCatalog,
        state: &'a Arc<DbState>,
        p: &'a Prepared,
        params: &'a [Value],
        req: &'a pb::ExecuteSqlRequest,
        read_write: bool,
        unary: bool,
    ) -> crate::queue::Call<'a> {
        let compat = self.opts.emulator_compat;
        crate::queue::Call {
            db,
            cat,
            state,
            params,
            txn: crate::change_stream::TxnUse::of(req.transaction.as_ref(), read_write, compat),
            unary,
            plan: req.query_mode == pb::execute_sql_request::QueryMode::Plan as i32,
            compat,
            fields: &p.fields,
            database: database_id(&req.session),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_query(
        &self,
        db: &Database,
        cat: &SqlCatalog,
        state: &DbState,
        p: &Prepared,
        params: &[Value],
        rw: Option<&ReadWriteTxn>,
        now: spanbolt_storage::Timestamp,
        database: &str,
        mode: pb::execute_sql_request::QueryMode,
        (start, sql): (std::time::Instant, &str),
        sink: &mut dyn RowSink,
    ) -> Result<Option<pb::ResultSetStats>> {
        use pb::execute_sql_request::QueryMode;
        let Body::Query { op, positions } = &p.body else {
            return Err(Error::internal("not a query"));
        };
        sink.metadata(metadata(&p.fields))?;
        if mode == QueryMode::Plan {
            return Ok(Some(self.plan_stats(state, p, None, None, None)));
        }
        // Cloud Spanner returns a TOKENLIST column's metadata and fails on the first row.
        let tokenlist = p.fields.iter().any(|(_, t)| matches!(t, Type::TokenList));
        let planning = start.elapsed();
        let profile = (mode == QueryMode::Profile).then(crate::query_plan::Profile::default);
        let (mut rows, mut bytes) = (0u64, 0u64);
        let draws = db.draws();
        let cx = Cx {
            state,
            cat,
            params,
            now,
            rw,
            database,
            with: RefCell::new(Vec::new()),
            memo: RefCell::new(HashMap::new()),
            seq: spanbolt_storage::sequence::SeqCx::new(&state.schema, Some(&draws)),
            profile: profile.as_ref(),
        };
        for r in op.run(&cx, &Env::EMPTY)? {
            let r = r?;
            if tokenlist {
                return Err(tokenlist_output_error(p.pg));
            }
            let row: Vec<prost_types::Value> = positions
                .iter()
                .map(|&i| {
                    r.get(i).map_or(
                        prost_types::Value {
                            kind: Some(Kind::NullValue(0)),
                        },
                        Value::to_proto,
                    )
                })
                .collect();
            if profile.is_some() {
                rows += 1;
                bytes += row
                    .iter()
                    .map(|v| prost::Message::encoded_len(v) as u64)
                    .sum::<u64>();
            }
            sink.row(row)?;
        }
        drop(cx);
        Ok(profile.as_ref().map(|prof| {
            self.plan_stats(
                state,
                p,
                Some(prof),
                Some(Run {
                    sql,
                    rows,
                    bytes,
                    elapsed: start.elapsed(),
                    planning,
                }),
                None,
            )
        }))
    }

    /// Drains a DML result into `sink`; profiled (`profile`), its stats carry the plan and the
    /// query stats.
    #[allow(clippy::too_many_arguments)]
    fn drain_dml(
        &self,
        rs: pb::ResultSet,
        state: &DbState,
        p: &Prepared,
        profile: Option<&crate::query_plan::Profile>,
        sql: &str,
        start: std::time::Instant,
        sink: &mut dyn RowSink,
    ) -> Result<Option<pb::ResultSetStats>> {
        let Some(prof) = profile else {
            return drain(rs, sink);
        };
        // Both the emulator and Cloud Spanner count no rows returned for DML, THEN RETURN too.
        let rows = 0;
        let bytes = rs
            .rows
            .iter()
            .map(|r| prost::Message::encoded_len(r) as u64)
            .sum();
        let row_count = rs.stats.as_ref().and_then(|s| s.row_count);
        drain(rs, sink)?;
        Ok(Some(self.plan_stats(
            state,
            p,
            Some(prof),
            Some(Run {
                sql,
                rows,
                bytes,
                elapsed: start.elapsed(),
                planning: std::time::Duration::ZERO,
            }),
            row_count,
        )))
    }

    /// The stats of a PLAN (`run` None) or PROFILE result: the emulator's under
    /// `--emulator-compat`, else the statement's plan and Cloud Spanner's query stats.
    fn plan_stats(
        &self,
        state: &DbState,
        p: &Prepared,
        profile: Option<&crate::query_plan::Profile>,
        run: Option<Run>,
        row_count: Option<pb::result_set_stats::RowCount>,
    ) -> pb::ResultSetStats {
        use crate::query_plan::{NodeStats, PlanBuilder};
        if self.opts.emulator_compat {
            return pb::ResultSetStats {
                query_plan: Some(crate::query_plan::emulator_plan()),
                query_stats: run
                    .map(|r| crate::query_plan::emulator_query_stats(r.rows, r.elapsed)),
                row_count,
            };
        }
        let mut b = PlanBuilder::new(&state.catalog, profile);
        let root_stats = NodeStats {
            rows: run.as_ref().map_or(0, |r| r.rows),
            executions: 1,
            latency: run.as_ref().map_or(Default::default(), |r| r.elapsed),
        };
        let root = match &p.body {
            Body::Query { op, .. } => {
                let n = b.node("Serialize Result", None, &[]);
                b.set_stats(n, root_stats);
                b.child(n, op.as_ref(), "");
                for (name, _) in &p.fields {
                    let r = b.scalar("Reference", name);
                    b.link(n, r, "", "");
                }
                n
            }
            Body::Dml(d) => {
                let rows = match row_count {
                    Some(pb::result_set_stats::RowCount::RowCountExact(n))
                    | Some(pb::result_set_stats::RowCount::RowCountLowerBound(n)) => n as u64,
                    None => 0,
                };
                d.explain(&mut b, NodeStats { rows, ..root_stats })
            }
            Body::Queue { op, .. } => {
                let n = b.node("Serialize Result", None, &[]);
                b.set_stats(n, root_stats);
                b.child(n, op.as_ref(), "");
                n
            }
            Body::ChangeStream(read) => b.node(
                "Change Stream Read",
                None,
                &[("change_stream", read.stream.as_str())],
            ),
        };
        for (kind, sub) in &p.subplans {
            let s = b.scalar("Subquery", kind);
            b.link(root, s, "Scalar", "");
            b.child(s, sub.as_ref().as_ref(), "");
        }
        let rows_scanned = b.rows_scanned;
        let plan = b.finish();
        let query_stats = run.map(|r| {
            let has = |name: &str| plan.plan_nodes.iter().any(|n| n.display_name == name);
            crate::query_plan::query_stats(&crate::query_plan::QueryStats {
                sql: r.sql,
                rows_returned: r.rows,
                rows_scanned,
                bytes_returned: r.bytes,
                elapsed: r.elapsed,
                planning: r.planning,
                reads_tables: has("Scan"),
                graph: has("Graph Match"),
            })
        });
        pb::ResultSetStats {
            query_plan: Some(plan),
            query_stats,
            row_count,
        }
    }

    pub fn execute_batch_dml(
        &self,
        db: &Arc<Database>,
        rw: &Arc<ReadWriteTxn>,
        req: &pb::ExecuteBatchDmlRequest,
    ) -> Result<pb::ExecuteBatchDmlResponse> {
        if req.statements.is_empty() {
            return Err(Error::invalid_argument(
                "No statements in batch DML request.",
            ));
        }
        let mut result_sets = Vec::new();
        for (n, s) in req.statements.iter().enumerate() {
            let st = Stmt {
                sql: &s.sql,
                params: s.params.as_ref(),
                param_types: &s.param_types,
                // ExecuteBatchDmlRequest carries no QueryOptions.
                optimizer_version: false,
                plan: false,
            };
            let run = || -> Result<pb::ResultSet> {
                if !looks_like_dml(&s.sql) {
                    return Err(Error::invalid_argument(format!(
                        "Statement {n}: '{}' is not valid DML.",
                        s.sql
                    )));
                }
                let state = rw.current_state()?;
                let cat = self.catalog(&state)?;
                let p = self.prepare(&cat, &st)?;
                p.check_read_write(self.opts.emulator_compat)?;
                p.check_pending_reads(rw, &state.catalog, self.opts.emulator_compat)?;
                let params = self.bind(&p, &st)?;
                match &p.body {
                    Body::Dml(d) => crate::dml::execute(
                        &cat,
                        d,
                        &p,
                        &params,
                        rw,
                        db.clock().statement_ts(),
                        database_id(&req.session),
                        false,
                        None,
                    ),
                    Body::Query { .. } | Body::ChangeStream(_) | Body::Queue { .. } => Err(
                        Error::invalid_argument("ExecuteBatchDml only supports DML statements."),
                    ),
                }
            };
            match run() {
                Ok(mut rs) => {
                    rs.rows.clear();
                    if !result_sets.is_empty() {
                        rs.metadata = None;
                    }
                    result_sets.push(rs);
                }
                Err(e) => {
                    rw.dml_failed(&e);
                    return Ok(pb::ExecuteBatchDmlResponse {
                        result_sets,
                        status: Some(rpc_status(&e)),
                        precommit_token: None,
                    });
                }
            }
        }
        Ok(pb::ExecuteBatchDmlResponse {
            result_sets,
            status: Some(spanbolt_proto::google::rpc::Status::default()),
            precommit_token: None,
        })
    }

    /// The physical plan of a query, one operator per line (for tests and debugging).
    pub fn explain(&self, state: &DbState, req: &pb::ExecuteSqlRequest) -> Result<String> {
        let cat = self.catalog(state)?;
        let st = Stmt {
            sql: &req.sql,
            params: req.params.as_ref(),
            param_types: &req.param_types,
            optimizer_version: req
                .query_options
                .as_ref()
                .is_some_and(|o| !o.optimizer_version.is_empty()),
            plan: false,
        };
        let p = self.prepare(&cat, &st)?;
        match &p.body {
            Body::Query { op, .. } => Ok(crate::plan::explain(op.as_ref(), &p.subplans)),
            Body::Dml(_) => Ok("DML".into()),
            Body::ChangeStream(read) => Ok(format!("ChangeStream({})", read.stream)),
            Body::Queue { op, call, .. } => Ok(format!(
                "{call:?}\n{}",
                crate::plan::explain(op.as_ref(), &p.subplans)
            )),
        }
    }

    /// Validates the query, refuses one that isn't root partitionable (`crate::partition`), and
    /// returns it as a single partition.
    pub fn partition_query(
        &self,
        db: &Arc<Database>,
        req: &pb::PartitionQueryRequest,
    ) -> Result<Vec<pb::Partition>> {
        let state = db.latest().state.clone();
        let cat = self.catalog(&state)?;
        let st = Stmt {
            sql: &req.sql,
            params: req.params.as_ref(),
            param_types: &req.param_types,
            // PartitionQueryRequest carries no QueryOptions.
            optimizer_version: false,
            plan: false,
        };
        let p = self.prepare(&cat, &st)?;
        if let Body::Dml(_) = p.body {
            return Err(Error::invalid_argument(
                "PartitionQuery only supports queries, not DML statements.",
            ));
        }
        // Cloud Spanner can't partition a change stream read function (sql/ and
        // pg/change_stream_partition_query.case); the emulator partitions it as one.
        if let Body::ChangeStream(_) = p.body
            && !self.opts.emulator_compat
        {
            return Err(Error::invalid_argument(
                "Queries with more than one non-Local Distributed Union or Distributed Apply are \
                 currently considered not partitionable. Please check the conditions for a query \
                 to be root-partitionable.",
            ));
        }
        if let Some(e) = &p.partition {
            return Err(e.clone());
        }
        p.search.check_partitioned()?;
        Ok(vec![pb::Partition {
            partition_token: b"spanbolt:query".to_vec(),
        }])
    }

    /// Entry counts of the process's SQL caches, for soak tests.
    pub fn cache_sizes(&self) -> Vec<(&'static str, usize)> {
        let (catalogs, plans) = self.cache.sizes();
        let (postings, queries) = crate::search::cache_sizes();
        vec![
            ("catalogs", catalogs),
            ("plans", plans),
            ("gsql_tables", self.cache.table_count()),
            ("search_postings", postings),
            ("search_queries", queries),
        ]
    }

    /// Analysis-cache counters, summed over live catalogs.
    pub fn cache_stats(&self, state: &DbState) -> (u64, u64) {
        match self.catalog(state) {
            Ok(c) => (
                c.hits.load(std::sync::atomic::Ordering::Relaxed),
                c.misses.load(std::sync::atomic::Ordering::Relaxed),
            ),
            Err(_) => (0, 0),
        }
    }
}

/// The database id in a session name (`projects/p/instances/i/databases/<id>/sessions/s`).
fn database_id(session: &str) -> &str {
    session
        .split_once("/databases/")
        .map_or("", |(_, rest)| rest.split('/').next().unwrap_or(""))
}

pub fn rpc_status(e: &Error) -> spanbolt_proto::google::rpc::Status {
    let code = match e.code {
        Code::InvalidArgument => 3,
        Code::NotFound => 5,
        Code::AlreadyExists => 6,
        Code::FailedPrecondition => 9,
        Code::OutOfRange => 11,
        Code::Aborted => 10,
        Code::Unimplemented => 12,
        Code::Internal => 13,
        Code::DeadlineExceeded => 4,
        Code::ResourceExhausted => 8,
        Code::Unavailable => 14,
        Code::PermissionDenied => 7,
    };
    spanbolt_proto::google::rpc::Status {
        code,
        message: e.message.clone(),
        details: Vec::new(),
    }
}

const TOKENLIST_OUTPUT: &str =
    "TOKENLIST is an internal-only type and cannot be returned to the user by SQL query.";

/// Cloud Spanner's error for a query (or a PostgreSQL read) returning a TOKENLIST value.
pub fn tokenlist_output_error(pg: bool) -> Error {
    Error::invalid_argument(if pg {
        format!(
            "{TOKENLIST_OUTPUT} Please use DEBUG_TOKENLIST(<tokenlist_column>) to inspect the content of TOKENLIST for diagnostic purposes."
        )
    } else {
        TOKENLIST_OUTPUT.to_string()
    })
}

/// A result's metadata. Cloud Spanner gives a TOKENLIST column no type
/// (the emulator refuses such a query before this).
pub fn metadata(fields: &[(String, Type)]) -> pb::ResultSetMetadata {
    pb::ResultSetMetadata {
        row_type: Some(pb::StructType {
            fields: fields
                .iter()
                .map(|(n, t)| pb::struct_type::Field {
                    name: n.clone(),
                    r#type: Some(if matches!(t, Type::TokenList) {
                        pb::Type::default()
                    } else {
                        types::spanner_type(t)
                    }),
                })
                .collect(),
        }),
        ..Default::default()
    }
}

/// What a profiled statement did.
struct Run<'a> {
    sql: &'a str,
    rows: u64,
    bytes: u64,
    elapsed: std::time::Duration,
    planning: std::time::Duration,
}

pub fn stats(row_count: Option<pb::result_set_stats::RowCount>) -> pb::ResultSetStats {
    pb::ResultSetStats {
        query_plan: Some(pb::QueryPlan::default()),
        query_stats: Some(prost_types::Struct::default()),
        row_count,
    }
}

/// Whether the statement starts with INSERT, UPDATE or DELETE (after comments and hints).
fn looks_like_dml(sql: &str) -> bool {
    let mut rest = sql.trim_start();
    loop {
        if let Some(r) = rest.strip_prefix("--").or_else(|| rest.strip_prefix('#')) {
            rest = r.split_once('\n').map_or("", |(_, t)| t).trim_start();
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map_or("", |(_, t)| t).trim_start();
        } else if let Some(r) = rest.strip_prefix("@{") {
            rest = r.split_once('}').map_or("", |(_, t)| t).trim_start();
        } else {
            break;
        }
    }
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    matches!(word.as_str(), "INSERT" | "UPDATE" | "DELETE")
}

/// A request's parameter name as the statement sees it. In PostgreSQL an all-digit name `1`
/// names `$1`, which the translator calls `p1` (the emulator's `NormalizeParameterNames`).
/// A PostgreSQL parameter name: `p` (either case) and digits. `p01` is a name `$1` doesn't bind.
fn pg_param_name(name: &str) -> bool {
    name.strip_prefix(['p', 'P'])
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|c| c.is_ascii_digit()))
}

/// The emulator's name for a parameter: `1` is `p1` when `digits`.
fn param_name(name: &str, digits: bool) -> std::borrow::Cow<'_, str> {
    if digits && !name.is_empty() && name.bytes().all(|c| c.is_ascii_digit()) {
        format!("p{name}").into()
    } else {
        name.into()
    }
}

/// An untyped parameter's decode error is INVALID_ARGUMENT where a typed one's is
/// FAILED_PRECONDITION, on Cloud Spanner and on the emulator alike. Cloud Spanner words a NUMERIC
/// string its parser rejects as its mutations do (OUT_OF_RANGE), and a JSON value of the wrong kind
/// for a STRING or NUMERIC names the type it expected, as the other scalar types' errors do.
fn untyped_param_error(
    e: Error,
    v: &prost_types::Value,
    ty: &Type,
    name: &str,
    compat: bool,
) -> Error {
    if let (false, Type::Numeric, Some(Kind::StringValue(s))) = (compat, ty, &v.kind)
        && let Some(why) = spanbolt_storage::wire::prod_numeric_parse_error(s)
    {
        return Error::new(Code::OutOfRange, format!("Invalid NUMERIC value: {why}"));
    }
    let wrong_kind = e.message.starts_with("Could not parse ") && e.message.contains("_value: ");
    if !compat && wrong_kind && matches!(ty, Type::String(_) | Type::Numeric) {
        return Error::invalid_argument(format!(
            "Invalid value for bind parameter {name}: Expected {}.",
            spanbolt_storage::value::type_name(ty)
        ));
    }
    Error::new(Code::InvalidArgument, e.message)
}

/// Parameter decode errors; INT64 is worded differently from mutations.
fn param_error(v: &prost_types::Value, ty: &Type, msg: String) -> Error {
    match (ty, &v.kind) {
        (Type::Int64, Some(Kind::StringValue(s))) => {
            Error::failed_precondition(format!("Could not parse {s} as an integer"))
        }
        _ => Error::failed_precondition(msg),
    }
}

/// Cloud Spanner parses every JSON value among the request's parameters, used or not, before the
/// query, as its JSON type does: a value that doesn't parse, or holds a number the type can't hold
/// exactly (`69.83048462`), fails. The emulator rounds such numbers, and words the rest as a decode
/// error when it binds the parameter.
fn prod_json_param_error(st: &Stmt) -> Option<Error> {
    fn check(v: &prost_types::Value, ty: &Type) -> Option<String> {
        match (ty, &v.kind) {
            (Type::Json, Some(Kind::StringValue(s))) => crate::func_json::strict_parse_error(s),
            (Type::Array(t), Some(Kind::ListValue(l))) => l.values.iter().find_map(|v| check(v, t)),
            (Type::Struct(fields), Some(Kind::ListValue(l))) => fields
                .iter()
                .zip(&l.values)
                .find_map(|((_, t), v)| check(v, t)),
            _ => None,
        }
    }
    let params = st.params?;
    let mut names: Vec<&String> = params.fields.keys().collect();
    names.sort();
    names.into_iter().find_map(|name| {
        let ty = types::from_spanner(st.param_types.get(name)?).ok()?;
        let e = check(&params.fields[name], &ty)?;
        Some(Error::new(
            Code::OutOfRange,
            format!("Error parsing JSON: {e}"),
        ))
    })
}

/// The emulator keeps a PG.OID parameter as a uint32, so it wraps modulo 2^32 (`-1` is
/// 4294967295). Production keeps the INT64 it was sent.
fn wrap_pg_oid(v: Value, ty: &Type) -> Value {
    match (v, ty) {
        (Value::Int64(i), Type::PgOid) => Value::Int64(i64::from(i as u32)),
        (Value::Array(items), Type::Array(t)) if **t == Type::PgOid => {
            Value::Array(items.iter().map(|v| wrap_pg_oid(v.clone(), t)).collect())
        }
        (v, _) => v,
    }
}

fn pg_numeric_type(ty: &Type) -> bool {
    match ty {
        Type::Array(t) => **t == Type::PgNumeric,
        t => *t == Type::PgNumeric,
    }
}

/// Production Spanner's error for a parameter of a PostgreSQL type that doesn't decode (`e` is the
/// emulator's).
fn prod_param_error(v: &prost_types::Value, ty: &Type, name: &str, e: Error) -> Error {
    let elem = match ty {
        Type::Array(t) => t,
        t => t,
    };
    match elem {
        Type::PgNumeric => spanbolt_storage::wire::prod_pg_numeric_error(v).unwrap_or(e),
        Type::PgJsonb => Error::invalid_argument("Request contains an invalid argument."),
        Type::PgOid => Error::invalid_argument(format!(
            "Invalid value for bind parameter {name}: Expected PG_OID."
        )),
        // A scalar of these types names the type it expected, as a mutation's value does.
        Type::Bool
        | Type::Int64
        | Type::Float32
        | Type::Float64
        | Type::Date
        | Type::Timestamp
        | Type::Bytes(_)
            if elem == ty =>
        {
            Error::invalid_argument(format!(
                "Invalid value for bind parameter {name}: Expected {}.",
                spanbolt_storage::value::type_name(ty)
            ))
        }
        _ => e,
    }
}

/// Spanner cannot return a STRUCT as a result column value (ARRAY<STRUCT> is fine). The emulator and
/// production reject the shape before execution, also for `THEN RETURN` and value tables.
fn check_no_struct_columns(fields: &[(String, Type)]) -> Result<()> {
    if fields.iter().any(|(_, t)| matches!(t, Type::Struct(_))) {
        return Err(struct_column_error());
    }
    Ok(())
}

fn struct_column_error() -> Error {
    Error::new(
        Code::Unimplemented,
        "Unsupported query shape: A struct value cannot be returned as a column value. Rewrite \
         the query to flatten the struct fields in the result.",
    )
}

/// Cloud Spanner returns no STRUCT nested in a returned ARRAY<STRUCT> either, however deep, and
/// says so the same way (`struct_depth.case`); an ARRAY<STRUCT> field is fine. The emulator returns
/// them.
fn check_no_nested_struct_columns(fields: &[(String, Type)]) -> Result<()> {
    /// Whether a STRUCT's fields hold a STRUCT other than as an array element.
    fn nested(fields: &[(Option<String>, Type)]) -> bool {
        fields.iter().any(|(_, t)| match t {
            Type::Struct(_) => true,
            Type::Array(e) => matches!(&**e, Type::Struct(f) if nested(f)),
            _ => false,
        })
    }
    if fields
        .iter()
        .any(|(_, t)| matches!(t, Type::Array(e) if matches!(&**e, Type::Struct(f) if nested(f))))
    {
        return Err(struct_column_error());
    }
    Ok(())
}

/// Moves a trailing `[at 1:C]` position right by `by` columns; other lines keep theirs.
/// The text before a view's query in the statement each prints the view as, which error
/// positions count from: the emulator always quotes the name, Spanner only when it must.
fn view_prefix(name: &str, emulator_compat: bool) -> String {
    let quoted = if emulator_compat {
        format!("`{name}`")
    } else {
        spanbolt_ddl::quote_ident(name)
    };
    format!("CREATE VIEW {quoted} SQL SECURITY INVOKER AS ")
}

fn shift_first_line(msg: &str, by: usize) -> String {
    if let Some(i) = msg.rfind("[at 1:")
        && let Some(end) = msg[i..].find(']')
        && let Ok(col) = msg[i + 6..i + end].parse::<usize>()
    {
        return format!("{}[at 1:{}]{}", &msg[..i], col + by, &msg[i + end + 1..]);
    }
    msg.to_string()
}

/// Whether an element table of `g` over `table` reads `column`: as a key, an edge's source or
/// destination column, a node column an edge references, or in a property definition.
/// The output column types of view `name` in `cat`; `None` when it doesn't analyse there.
fn view_columns(cat: &SqlCatalog, name: &str) -> Option<Vec<Type>> {
    cat.view(name)?
        .query
        .output_column_list
        .iter()
        .map(|oc| types::from_proto(oc.column.as_ref()?.r#type.as_ref()?).ok())
        .collect()
}

fn graph_reads_column(g: &crate::graph::GraphDef, table: &str, column: &str) -> bool {
    let over = |e: &crate::graph::ElementTable| {
        matches!(e.input, crate::graph::ElementInput::Table(_))
            && e.table.eq_ignore_ascii_case(table)
    };
    let named = |e: &crate::graph::ElementTable, cols: &[usize]| {
        cols.iter().any(|&i| {
            e.columns
                .get(i)
                .is_some_and(|c| c.eq_ignore_ascii_case(column))
        })
    };
    let elements = g.nodes.iter().chain(&g.edges);
    for e in elements.filter(|e| over(e)) {
        let refs = [&e.source, &e.destination];
        if named(e, &e.key)
            || refs
                .iter()
                .flat_map(|r| r.iter())
                .any(|r| named(e, &r.edge_columns))
            || e.properties.iter().any(|p| {
                spanbolt_storage::expr::column_references(&p.sql)
                    .iter()
                    .any(|w| w.eq_ignore_ascii_case(column))
            })
        {
            return true;
        }
    }
    // Node columns edges reference.
    g.edges.iter().any(|e| {
        [&e.source, &e.destination]
            .into_iter()
            .flatten()
            .any(|r| over(&g.nodes[r.node]) && named(&g.nodes[r.node], &r.node_columns))
    })
}

/// Adds the `[at line:column]` of the `array_aggregator` argument to Cloud Spanner's error for a
/// non-literal one (the planner has no positions).
fn aggregator_position(sql: &str, mut e: Error) -> Error {
    if e.message != crate::plan::AGGREGATOR_NOT_LITERAL {
        return e;
    }
    if let Some(i) = sql.to_ascii_lowercase().find("array_aggregator") {
        let before = &sql[..i];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        e.message = format!("{} [at {line}:{col}]", e.message);
    }
    e
}
