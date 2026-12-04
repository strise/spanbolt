//! PostgreSQL-dialect DDL. `spanner_pg` (linked into the shim) translates each statement to the
//! emulator's DDL proto, which maps here onto the schema model, so the same `Schema::apply` checks
//! it. DEFAULT, CHECK and generated expressions and view queries keep the PostgreSQL text the
//! emulator deparses (`origin`) next to their GoogleSQL translation. GetDatabaseDdl turns the
//! schema back into DDL protos, as the emulator's `Schema::Dump` does, and prints them with
//! `spanner_pg`'s printer. Snapshots store the same protos.

use googlesql_sys::ddl as pb;
use googlesql_sys::ddl::ddl_statement::Statement as Pb;
use googlesql_sys::pg;
use prost::Message;
use spanbolt_ddl::{
    AlterIndex, AlterQueue, AlterTable, CheckConstraint, Column, ColumnType, CsTarget,
    DEFAULT_LOCALITY_GROUP, Dialect, ForeignKey, Generated, Index, IndexExpression, Interleave,
    KeyPart, LocalityGroup, ObjectKind, OnDelete, Placement, QUEUE_OPTION_ORDER, RowDeletionPolicy,
    Schema, SearchIndex, Sequence, SortOrder, Statement, Table, View, quote_path, quote_string,
    string_literal_value,
};
use spanbolt_storage::{Code, Error, Result};

use crate::types::{gsql_name, unimplemented};

/// Maps a shim status (absl codes share gRPC numbering) to a storage error.
fn map_error(e: googlesql_sys::AnalyzeError) -> Error {
    let code = match e.code {
        5 => Code::NotFound,
        6 => Code::AlreadyExists,
        9 => Code::FailedPrecondition,
        11 => Code::OutOfRange,
        12 => Code::Unimplemented,
        13 => Code::Internal,
        14 => Code::Unavailable,
        _ => Code::InvalidArgument,
    };
    Error::new(code, e.message)
}

/// The database id a PostgreSQL `CREATE DATABASE` names; empty for any other statement, which
/// the id's validation then rejects (as the emulator does).
pub fn database_id(create_statement: &str) -> Result<String> {
    match pg::translate_ddl(create_statement)
        .map_err(map_error)?
        .statement
    {
        Some(Pb::CreateDatabase(c)) => Ok(c.db_name().to_string()),
        _ => Ok(String::new()),
    }
}

/// Translates one PostgreSQL DDL statement into the schema model, against `schema` (the tables
/// its expressions and view queries read, the column an ALTER COLUMN changes).
/// The emulator's rules and errors when `emulator_compat`, else Cloud Spanner's.
pub fn statement(schema: &Schema, sql: &str, emulator_compat: bool) -> Result<Statement> {
    let production = !emulator_compat;
    let proto = match pg::translate_ddl(sql) {
        Ok(p) => p,
        Err(e) => {
            if production && let Some(s) = production_only(sql) {
                return Ok(s);
            }
            return Err(production_code(map_error(e), production));
        }
    };
    let s = proto
        .statement
        .ok_or_else(|| Error::internal("the PostgreSQL translator returned no statement"))?;
    let mut stmt =
        map_statement(schema, s, production).map_err(|e| production_code(e, production))?;
    if production {
        check_database_options(&stmt)?;
    }
    check_identity_options(&stmt, production)?;
    // spanner_pg makes a view that doesn't ask for `security_invoker` an invoker's view, as the
    // emulator keeps it; Cloud Spanner keeps it without.
    if production
        && let Statement::CreateView { view, .. } = &mut stmt
        && !asks_security_invoker(sql)
    {
        view.sql_security_invoker = false;
    }
    translate_expressions(schema, &mut stmt, production)?;
    Ok(stmt)
}

/// Whether a CREATE VIEW names `security_invoker` (`WITH (security_invoker)` or `SQL SECURITY
/// INVOKER`) before its query.
fn asks_security_invoker(sql: &str) -> bool {
    let words: Vec<String> = sql
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .take_while(|w| w != "as" && w != "select")
        .collect();
    words.iter().any(|w| w == "security_invoker")
        || words
            .windows(3)
            .any(|w| w[0] == "sql" && w[1] == "security" && w[2] == "invoker")
}

/// What Cloud Spanner runs and spanner_pg's translator refuses as unsupported (`CREATE ROLE`,
/// `DROP ROLE`, `ANALYZE`), as the GoogleSQL model keeps it.
fn production_only(sql: &str) -> Option<Statement> {
    match spanbolt_ddl::parse_statement(sql) {
        Ok(s @ Statement::Opaque { .. }) if matches!(&s, Statement::Opaque { object, .. } if matches!(object.kind.as_str(), "ROLE" | "ANALYZE")) => {
            Some(s)
        }
        _ => None,
    }
}

/// Cloud Spanner's checks of `ALTER DATABASE` values that the emulator takes as they are: the
/// retention period's range, and the optimizer statistics package, which must exist (spanbolt
/// has none).
fn check_database_options(stmt: &Statement) -> Result<()> {
    let Statement::AlterDatabase { options, .. } = stmt else {
        return Ok(());
    };
    for (k, v) in options {
        let Some(value) = string_literal_value(v) else {
            continue;
        };
        match k.as_str() {
            "version_retention_period"
                if spanbolt_ddl::retention_in_production_range(&value) == Some(false) =>
            {
                return Err(Error::invalid_argument(spanbolt_ddl::RETENTION_RANGE_ERROR));
            }
            "optimizer_statistics_package" if !value.is_empty() => {
                return Err(Error::failed_precondition(format!(
                    "Optimizer statistics package not found: {value}."
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The counter and skip range an `ALTER COLUMN` leaves an identity column with.
fn check_identity_options(stmt: &Statement, production: bool) -> Result<()> {
    let Statement::AlterTable {
        action: AlterTable::AlterColumn { column },
        ..
    } = stmt
    else {
        return Ok(());
    };
    let Some(Generated::Identity { options }) = &column.generated else {
        return Ok(());
    };
    let id = identity_definition(options.as_deref());
    let fail = |option: &str, value: i64, rule: &str| {
        Err(Error::failed_precondition(if production {
            format!(
                "Identity Column {} has invalid {option} option: {value}. {rule}.",
                column.name
            )
        } else {
            rule.to_string()
        }))
    };
    if let Some(n) = id.start_with_counter.filter(|n| *n < 1) {
        return fail(
            "start_with_counter",
            n,
            "`start_with_counter` has to be a positive INT64 number",
        );
    }
    if let (Some(min), Some(max)) = (id.skip_range_min, id.skip_range_max)
        && min > max
    {
        return fail(
            "skip_range_min",
            min,
            "`skip_range_min` has to be lesser than or equal to `skip_range_max`",
        );
    }
    Ok(())
}

/// Cloud Spanner reports as INVALID_ARGUMENT what the emulator's translator reports as
/// FAILED_PRECONDITION.
fn production_code(e: Error, production: bool) -> Error {
    if production && e.code == Code::FailedPrecondition {
        Error::invalid_argument(e.message)
    } else {
        e
    }
}

/// An error message as Cloud Spanner reports it: C-escaped when it spans lines.
fn production_message(raw: String) -> String {
    if raw.contains('\n') {
        c_escape(&raw)
    } else {
        raw
    }
}

fn c_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for c in raw.chars() {
        match c {
            '\'' | '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

fn exists(m: Option<i32>, want: pb::ExistenceModifier) -> bool {
    m == Some(want as i32)
}

fn map_statement(schema: &Schema, s: Pb, production: bool) -> Result<Statement> {
    use pb::ExistenceModifier as E;
    Ok(match s {
        Pb::CreateTable(t) => Statement::CreateTable {
            if_not_exists: exists(t.existence_modifier, E::IfNotExists),
            table: table(&t, production)?,
        },
        Pb::DropTable(t) => Statement::DropTable {
            name: t.table_name().to_string(),
            if_exists: exists(t.existence_modifier, E::IfExists),
        },
        Pb::AlterTable(a) => Statement::AlterTable {
            table: a.table_name().to_string(),
            if_exists: exists(a.existence_modifier, E::IfExists),
            action: alter_table(schema, &a, production)?,
        },
        Pb::CreateIndex(i) => {
            let (index, expressions) = index(&i)?;
            Statement::CreateIndex {
                if_not_exists: exists(i.existence_modifier, E::IfNotExists),
                index,
                expressions,
            }
        }
        Pb::DropIndex(i) => Statement::DropIndex {
            name: i.index_name().to_string(),
            if_exists: exists(i.existence_modifier, E::IfExists),
        },
        Pb::CreateSearchIndex(i) => Statement::CreateSearchIndex {
            index: search_index(&i)?,
        },
        Pb::DropSearchIndex(i) => Statement::DropSearchIndex {
            name: i.index_name().to_string(),
            if_exists: exists(i.existence_modifier, E::IfExists),
        },
        Pb::AlterIndex(a) => {
            use pb::alter_index::AlterType;
            let name = a.index_name().to_string();
            let action = match a.alter_type {
                Some(AlterType::AddStoredColumn(c)) => {
                    AlterIndex::AddStoredColumn(c.column_name().to_string())
                }
                Some(AlterType::DropStoredColumn(c)) => AlterIndex::DropStoredColumn(c),
                Some(AlterType::SetOptions(o)) => match locality_group_option(&o.options)? {
                    Some(g) => AlterIndex::SetLocalityGroup(g),
                    None => return Err(unimplemented("ALTER INDEX ... SET options")),
                },
                _ => {
                    return Err(unimplemented(
                        "ALTER INDEX ... SET on a PostgreSQL database",
                    ));
                }
            };
            Statement::AlterIndex { name, action }
        }
        Pb::CreateFunction(f) => {
            if f.function_kind() != pb::function::Kind::View {
                return Err(unimplemented("CREATE FUNCTION"));
            }
            Statement::CreateView {
                or_replace: f.is_or_replace(),
                view: View {
                    name: f.function_name().to_string(),
                    sql: f.sql_body().to_string(),
                    sql_security_invoker: f.sql_security() != pb::function::SqlSecurity::Definer,
                    origin: f
                        .sql_body_origin
                        .as_ref()
                        .map(|o| o.original_expression().trim().to_string()),
                },
            }
        }
        Pb::DropFunction(f) => {
            if f.function_kind() != pb::function::Kind::View {
                return Err(unimplemented("DROP FUNCTION"));
            }
            Statement::DropView {
                name: f.function_name().to_string(),
                if_exists: exists(f.existence_modifier, E::IfExists),
            }
        }
        Pb::CreateSequence(c) => Statement::CreateSequence {
            if_not_exists: exists(c.existence_modifier, E::IfNotExists),
            sequence: Sequence {
                name: c.sequence_name().to_string(),
                options: c.set_options.iter().map(option).collect(),
            },
        },
        Pb::AlterSequence(a) => {
            use pb::alter_sequence::AlterType;
            let options = match &a.alter_type {
                Some(AlterType::SetOptions(o)) => o.options.iter().map(option).collect(),
                Some(AlterType::SetStartWithCounter(c)) => {
                    vec![("start_with_counter".into(), c.counter_value().to_string())]
                }
                Some(AlterType::SetSkipRange(r)) => vec![
                    ("skip_range_min".into(), r.min_value().to_string()),
                    ("skip_range_max".into(), r.max_value().to_string()),
                ],
                None => Vec::new(),
            };
            Statement::AlterSequence {
                name: a.sequence_name().to_string(),
                options,
                if_exists: exists(a.existence_modifier, E::IfExists),
            }
        }
        Pb::DropSequence(d) => Statement::DropSequence {
            name: d.sequence_name().to_string(),
            if_exists: exists(d.existence_modifier, E::IfExists),
        },
        Pb::CreateSchema(c) => Statement::CreateSchema {
            name: c.schema_name().to_string(),
            if_not_exists: c.existence_modifier
                == Some(pb::create_schema::ExistenceModifier::IfNotExists as i32),
        },
        Pb::DropSchema(d) => Statement::DropSchema {
            name: d.schema_name().to_string(),
            if_exists: d.if_exists(),
        },
        Pb::AlterDatabase(a) => {
            let Some(pb::alter_database::AlterType::SetOptions(o)) = &a.alter_type else {
                return Err(Error::internal("ALTER DATABASE without options"));
            };
            Statement::AlterDatabase {
                name: a.db_name().to_string(),
                options: database_options(&o.options, production)?,
            }
        }
        Pb::CreateChangeStream(c) => {
            let mut sql = format!(
                "CREATE CHANGE STREAM {}",
                quote_path(c.change_stream_name())
            );
            if let Some(f) = &c.for_clause {
                sql.push_str(&format!(" FOR {}", for_clause_sql(f)));
            }
            if !c.set_options.is_empty() {
                sql.push_str(&format!(" OPTIONS ({})", options_sql(&c.set_options)));
            }
            googlesql_ddl(&sql)?
        }
        Pb::AlterChangeStream(a) => {
            use pb::alter_change_stream::AlterType;
            let name = quote_path(a.change_stream_name());
            let sql = match &a.alter_type {
                Some(AlterType::SetForClause(f)) => {
                    format!("ALTER CHANGE STREAM {name} SET FOR {}", for_clause_sql(f))
                }
                Some(AlterType::DropForClause(_)) => {
                    format!("ALTER CHANGE STREAM {name} DROP FOR ALL")
                }
                Some(AlterType::SetOptions(o)) => format!(
                    "ALTER CHANGE STREAM {name} SET OPTIONS ({})",
                    options_sql(&o.options)
                ),
                None => return Err(Error::internal("ALTER CHANGE STREAM without an action")),
            };
            googlesql_ddl(&sql)?
        }
        Pb::DropChangeStream(d) => googlesql_ddl(&format!(
            "DROP CHANGE STREAM {}",
            quote_path(d.change_stream_name())
        ))?,
        Pb::CreateLocalityGroup(c) => Statement::CreateLocalityGroup {
            group: LocalityGroup {
                name: c.locality_group_name().to_string(),
                options: locality_group_options(&c.set_options)?,
            },
            if_not_exists: exists(c.existence_modifier, E::IfNotExists),
        },
        Pb::AlterLocalityGroup(a) => Statement::AlterLocalityGroup {
            name: a.locality_group_name().to_string(),
            options: locality_group_options(
                a.set_options.as_ref().map_or(&[][..], |o| &o.options[..]),
            )?,
            if_exists: exists(a.existence_modifier, E::IfExists),
        },
        Pb::DropLocalityGroup(d) => Statement::DropLocalityGroup {
            name: d.locality_group_name().to_string(),
            if_exists: exists(d.existence_modifier, E::IfExists),
        },
        Pb::SetColumnOptions(s) => {
            let [path] = &s.column_path[..] else {
                return Err(unimplemented("SET options on several columns"));
            };
            let mut allow_commit_timestamp = None;
            for o in &s.options {
                match o.option_name() {
                    "locality_group" => {}
                    "commit_timestamp" => {
                        allow_commit_timestamp = Some(!o.null_value() && o.bool_value());
                    }
                    other => return Err(unimplemented(format!("The column option {other}"))),
                }
            }
            Statement::AlterTable {
                table: path.table_name().to_string(),
                if_exists: false,
                action: AlterTable::SetColumnOptions {
                    name: path.column_name().to_string(),
                    allow_commit_timestamp,
                    locality_group: locality_group_option(&s.options)?,
                },
            }
        }
        Pb::CreateQueue(q) => Statement::CreateQueue {
            if_not_exists: exists(q.existence_modifier, E::IfNotExists),
            table: queue(&q, production)?,
        },
        Pb::AlterQueue(a) => {
            use pb::alter_queue::AlterType;
            let action = match &a.alter_type {
                Some(AlterType::SetOptions(o)) => {
                    AlterQueue::SetOptions(o.options.iter().map(option).collect())
                }
                Some(AlterType::SetOnDelete(d)) => AlterQueue::SetOnDelete {
                    on_delete: if d.action() == pb::interleave_clause::Action::Cascade {
                        OnDelete::Cascade
                    } else {
                        OnDelete::NoAction
                    },
                    explicit: true,
                },
                Some(AlterType::SetInterleaveClause(c)) => {
                    AlterQueue::SetInterleave(interleave(c.interleave_clause.as_ref().ok_or_else(
                        || Error::internal("ALTER QUEUE SET INTERLEAVE without a clause"),
                    )?))
                }
                Some(AlterType::AddRowDeletionPolicy(r)) => {
                    AlterQueue::AddRowDeletionPolicy(row_deletion_policy(r)?)
                }
                Some(AlterType::AlterRowDeletionPolicy(r)) => {
                    AlterQueue::ReplaceRowDeletionPolicy(row_deletion_policy(r)?)
                }
                Some(AlterType::DropRowDeletionPolicy(_)) => AlterQueue::DropRowDeletionPolicy,
                None => return Err(Error::internal("ALTER QUEUE without an action")),
            };
            Statement::AlterQueue {
                name: a.queue_name().to_string(),
                action,
            }
        }
        Pb::DropQueue(d) => Statement::DropQueue {
            name: d.queue_name().to_string(),
            if_exists: exists(d.existence_modifier, E::IfExists),
        },
        // spanner_pg checks the option names and values; the schema model keeps them as SQL
        // literal text, NULLs included.
        Pb::CreatePlacement(c) => Statement::CreatePlacement {
            placement: Placement {
                name: c.placement_name().to_string(),
                options: c.set_options.iter().map(option).collect(),
            },
            if_not_exists: exists(c.existence_modifier, E::IfNotExists),
        },
        Pb::AlterPlacement(a) => Statement::AlterPlacement {
            name: a.placement_name().to_string(),
            options: a.set_options.iter().map(option).collect(),
            if_exists: exists(a.existence_modifier, E::IfExists),
        },
        Pb::DropPlacement(d) => Statement::DropPlacement {
            name: d.placement_name().to_string(),
            if_exists: exists(d.existence_modifier, E::IfExists),
        },
        Pb::CreateDatabase(_) => {
            return Err(Error::failed_precondition(
                "CREATE DATABASE is not a schema change.",
            ));
        }
        _ => return Err(unimplemented("This PostgreSQL DDL statement")),
    })
}

/// A statement spanbolt keeps as GoogleSQL text (change streams), through the GoogleSQL parser.
fn googlesql_ddl(sql: &str) -> Result<Statement> {
    spanbolt_ddl::parse_statement(sql).map_err(|e| {
        Error::internal(format!(
            "cannot parse the GoogleSQL form of a PostgreSQL statement ({e}): {sql}"
        ))
    })
}

/// The `locality_group` among a table's, column's or index's options: `Some(None)` for NULL.
fn locality_group_option(opts: &[pb::SetOption]) -> Result<Option<Option<String>>> {
    let Some(o) = opts.iter().find(|o| o.option_name() == "locality_group") else {
        return Ok(None);
    };
    if o.null_value() {
        return Ok(Some(None));
    }
    match &o.string_value {
        Some(s) => Ok(Some(Some(s.clone()))),
        None => Err(Error::invalid_argument(
            "Option locality_group can only take string_value.",
        )),
    }
}

/// A locality group's options as the schema model keeps them (`storage`,
/// `ssd_to_hdd_spill_timespan`), from spanner_pg's (`inflash`, `age_based_spill_policy`).
fn locality_group_options(opts: &[pb::SetOption]) -> Result<Vec<(String, String)>> {
    opts.iter()
        .map(|o| {
            let null = o.null_value();
            Ok(match o.option_name() {
                "inflash" => (
                    "storage".to_string(),
                    match (null, o.bool_value) {
                        (false, Some(true)) => "'ssd'".to_string(),
                        (false, Some(false)) => "'hdd'".to_string(),
                        _ => "NULL".to_string(),
                    },
                ),
                "age_based_spill_policy" => (
                    "ssd_to_hdd_spill_timespan".to_string(),
                    match o.string_list_value.first().filter(|_| !null) {
                        Some(p) => quote_string(p.strip_prefix("disk:").unwrap_or(p)),
                        None => "NULL".to_string(),
                    },
                ),
                other => {
                    return Err(unimplemented(format!("The locality group option {other}")));
                }
            })
        })
        .collect()
}

/// The inverse of [`locality_group_options`], leaving NULLs out.
fn dump_locality_group_options(opts: &[(String, String)]) -> Vec<pb::SetOption> {
    let mut out = Vec::new();
    for (k, v) in opts {
        let Some(value) = string_literal_value(v) else {
            continue;
        };
        let mut o = pb::SetOption::default();
        if k.eq_ignore_ascii_case("storage") {
            o.option_name = Some("inflash".into());
            o.bool_value = Some(value == "ssd");
        } else if k.eq_ignore_ascii_case("ssd_to_hdd_spill_timespan") {
            o.option_name = Some("age_based_spill_policy".into());
            o.string_list_value = vec![format!("disk:{value}")];
        } else {
            continue;
        }
        out.push(o);
    }
    out
}

/// The `locality_group` option of a table, column or index.
fn locality_group_set_option(group: &Option<String>) -> Option<pb::SetOption> {
    group.as_ref().map(|g| set_option_str("locality_group", g))
}

/// A locality group as `CREATE LOCALITY GROUP`, or, for `default` (which always exists),
/// `ALTER LOCALITY GROUP`. With `options: false`, as the emulator prints it: its name alone.
fn dump_locality_group(g: &LocalityGroup, options: bool) -> Pb {
    let set = if options {
        dump_locality_group_options(&g.options)
    } else {
        Vec::new()
    };
    if options && g.name.eq_ignore_ascii_case(DEFAULT_LOCALITY_GROUP) {
        return Pb::AlterLocalityGroup(pb::AlterLocalityGroup {
            locality_group_name: Some(g.name.clone()),
            set_options: Some(pb::alter_locality_group::SetOptions { options: set }),
            existence_modifier: None,
        });
    }
    Pb::CreateLocalityGroup(pb::CreateLocalityGroup {
        locality_group_name: Some(g.name.clone()),
        set_options: set,
        existence_modifier: None,
    })
}

/// An option value as SQL literal text, as the schema model keeps options.
fn option_value(o: &pb::SetOption) -> String {
    if o.null_value() {
        "NULL".into()
    } else if let Some(b) = o.bool_value {
        b.to_string()
    } else if let Some(i) = o.int64_value {
        i.to_string()
    } else if let Some(d) = o.double_value {
        d.to_string()
    } else if let Some(s) = &o.string_value {
        quote_string(s)
    } else if !o.string_list_value.is_empty() {
        format!(
            "[{}]",
            o.string_list_value
                .iter()
                .map(|s| quote_string(s))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        "NULL".into()
    }
}

fn option(o: &pb::SetOption) -> (String, String) {
    (o.option_name().to_string(), option_value(o))
}

fn options_sql(opts: &[pb::SetOption]) -> String {
    opts.iter()
        .map(|o| format!("{} = {}", o.option_name(), option_value(o)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn for_clause_sql(f: &pb::ChangeStreamForClause) -> String {
    use pb::change_stream_for_clause::ForClauseType;
    use pb::change_stream_for_clause::tracked_tables::entry::TrackType;
    match &f.for_clause_type {
        Some(ForClauseType::TrackedTables(t)) => t
            .table_entry
            .iter()
            .map(|e| match &e.track_type {
                Some(TrackType::TrackedColumns(c)) => format!(
                    "{}({})",
                    quote_path(e.table_name()),
                    c.column_name
                        .iter()
                        .map(|c| spanbolt_ddl::quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                _ => quote_path(e.table_name()),
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => "ALL".into(),
    }
}

/// The emulator's `ValidateAlterDatabaseOptions`, and the option names the schema model uses:
/// `spanner.internal.cloud_default_leader` is `default_leader`,
/// `spanner.internal.minimum_version_retention_period` is `version_retention_period`.
/// The options of `ALTER DATABASE ... SET`, checked as the emulator does; Cloud Spanner
/// (`production`) also resets `default_leader` and `witness_location`, and takes the optimizer
/// options.
fn database_options(opts: &[pb::SetOption], production: bool) -> Result<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(opts.len());
    for o in opts {
        let raw = o.option_name();
        let name = raw.strip_prefix("spanner.internal.cloud_").unwrap_or(raw);
        let name = name.strip_prefix("spanner.internal.").unwrap_or(name);
        let name = match name.strip_prefix("minimum_") {
            Some(rest) if rest == "version_retention_period" => rest,
            _ => name,
        };
        let string_or_null = o.string_value.is_some() || o.null_value();
        let ok = match name {
            "witness_location" | "default_leader" => {
                if o.null_value() && !production {
                    return Err(Error::failed_precondition(
                        "Alter Database Option has null value.",
                    ));
                }
                string_or_null
            }
            "read_lease_regions" | "read_lease_labels" => o.string_value.is_some(),
            "default_sequence_kind"
            | "default_time_zone"
            | "version_retention_period"
            | "columnar_policy" => string_or_null,
            "score_version" => o.int64_value.is_some() || o.null_value(),
            "optimizer_version" if production => o.int64_value.is_some() || o.null_value(),
            "optimizer_statistics_package" if production => string_or_null,
            _ => false,
        };
        if !ok {
            return Err(Error::failed_precondition(format!(
                "Invalid Alter Database Option: {name}. Supported options are witness_location, default_leader, and score_version."
            )));
        }
        out.push((name.to_string(), option_value(o)));
    }
    Ok(out)
}

fn column_type(c: &pb::ColumnDefinition) -> Result<ColumnType> {
    use pb::column_definition::Type as T;
    let len = |l: Option<i64>| l.map(|n| n as u64);
    Ok(match c.r#type() {
        T::Double => ColumnType::Float64,
        T::Float => ColumnType::Float32,
        T::Int64 => ColumnType::Int64,
        T::Bool => ColumnType::Bool,
        T::String => ColumnType::String(len(c.length)),
        T::Bytes => ColumnType::Bytes(len(c.length)),
        T::Timestamp => ColumnType::Timestamp,
        T::Date => ColumnType::Date,
        T::Uuid => ColumnType::Uuid,
        T::Interval => ColumnType::Interval,
        T::Array => {
            let sub = c
                .array_subtype
                .as_deref()
                .ok_or_else(|| Error::internal("ARRAY column without an element type"))?;
            ColumnType::Array(Box::new(column_type(sub)?))
        }
        T::PgNumeric => ColumnType::PgNumeric,
        T::PgJsonb => ColumnType::PgJsonb,
        T::Tokenlist => ColumnType::TokenList,
        other => {
            return Err(unimplemented(format!(
                "The column type {}",
                other.as_str_name()
            )));
        }
    })
}

fn origin(o: &Option<pb::SqlExpressionOrigin>) -> Option<String> {
    o.as_ref()
        .and_then(|o| o.original_expression.as_ref())
        .map(|e| e.trim().to_string())
}

/// `GENERATED BY DEFAULT AS IDENTITY (...)`'s options as GoogleSQL writes them.
fn identity_options(id: &pb::column_definition::IdentityColumnDefinition) -> Option<String> {
    let mut parts = Vec::new();
    if id.r#type.is_some() {
        parts.push("BIT_REVERSED_POSITIVE".to_string());
    }
    if let Some(n) = id.start_with_counter {
        parts.push(format!("START COUNTER WITH {n}"));
    }
    if let (Some(a), Some(b)) = (id.skip_range_min, id.skip_range_max) {
        parts.push(format!("SKIP RANGE {a}, {b}"));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// The inverse of [`identity_options`].
pub(crate) fn identity_definition(
    options: Option<&str>,
) -> pb::column_definition::IdentityColumnDefinition {
    let mut id = pb::column_definition::IdentityColumnDefinition::default();
    let Some(o) = options else {
        return id;
    };
    let words: Vec<String> = o
        .split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')')
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .collect();
    let num = |i: usize| words.get(i).and_then(|w| w.parse::<i64>().ok());
    for (i, w) in words.iter().enumerate() {
        match w.as_str() {
            "BIT_REVERSED_POSITIVE" => id.set_type(
                pb::column_definition::identity_column_definition::Type::BitReversedPositive,
            ),
            "WITH" if i > 0 && words[i - 1] == "COUNTER" => id.start_with_counter = num(i + 1),
            "RANGE" if i > 0 && words[i - 1] == "SKIP" => {
                id.skip_range_min = num(i + 1);
                id.skip_range_max = num(i + 2);
            }
            _ => {}
        }
    }
    id
}

/// PostgreSQL's spelling of the only ON UPDATE expression Spanner takes.
const PG_PENDING_COMMIT_TIMESTAMP: &str = "spanner.pending_commit_timestamp()";

/// An ON UPDATE expression: its GoogleSQL translation when the proto carries one (snapshots),
/// `PENDING_COMMIT_TIMESTAMP()` for `spanner.pending_commit_timestamp()`, else the PostgreSQL
/// text, which [`translate_table`] translates.
fn on_update(u: &pb::column_definition::ColumnOnUpdateDefinition) -> String {
    if let Some(e) = u.expression.as_deref().filter(|e| !e.trim().is_empty()) {
        return e.to_string();
    }
    let text = origin(&u.expression_origin).unwrap_or_default();
    let squeezed: String = text.split_whitespace().collect();
    if squeezed.eq_ignore_ascii_case(PG_PENDING_COMMIT_TIMESTAMP) {
        "PENDING_COMMIT_TIMESTAMP()".to_string()
    } else {
        text
    }
}

fn on_update_needs_default(column: &str) -> Error {
    Error::invalid_argument(format!(
        "Column `{column}` with an ON UPDATE expression must have an identical DEFAULT value expression."
    ))
}

fn on_update_does_not_match(column: &str) -> Error {
    Error::invalid_argument(format!(
        "The ON UPDATE expression of column `{column}` does not match the DEFAULT value expression."
    ))
}

/// `production`: Cloud Spanner keeps a VIRTUAL generated column; the emulator stores every
/// generated column and prints it as STORED.
fn column(c: &pb::ColumnDefinition, production: bool) -> Result<Column> {
    if c.column_on_update.is_some() && c.column_default.is_none() {
        return Err(on_update_needs_default(c.column_name()));
    }
    let mut col = Column {
        name: c.column_name().to_string(),
        ty: column_type(c)?,
        not_null: c.not_null(),
        default: None,
        on_update: c.column_on_update.as_ref().map(on_update),
        generated: None,
        allow_commit_timestamp: c
            .set_options
            .iter()
            .any(|o| o.option_name() == "commit_timestamp" && o.bool_value()),
        hidden: c.hidden(),
        vector_length: c.vector_length.map(|n| n as u64),
        locality_group: locality_group_option(&c.set_options)?.flatten(),
        origin: None,
    };
    if let Some(id) = &c.identity_column {
        col.generated = Some(Generated::Identity {
            options: identity_options(id),
        });
    } else if let Some(d) = &c.column_default {
        col.default = Some(d.expression().to_string());
        col.origin = origin(&d.expression_origin);
    }
    if let Some(g) = &c.generated_column {
        col.generated = Some(Generated::Expr {
            expr: g.expression().to_string(),
            stored: g.stored() || !production,
        });
        col.origin = origin(&g.expression_origin);
    }
    Ok(col)
}

fn key_part(k: &pb::KeyPartClause) -> Result<KeyPart> {
    use pb::key_part_clause::Order;
    Ok(KeyPart {
        column: k.key_name().to_string(),
        order: match k.order() {
            Order::Asc => SortOrder::Asc,
            Order::Desc => SortOrder::Desc,
            Order::AscNullsLast => SortOrder::AscNullsLast,
            Order::DescNullsFirst => SortOrder::DescNullsFirst,
        },
    })
}

fn foreign_key(f: &pb::ForeignKey) -> ForeignKey {
    use pb::foreign_key::Action;
    ForeignKey {
        name: f.constraint_name().to_string(),
        columns: f.constrained_column_name.clone(),
        ref_table: f.referenced_table_name().to_string(),
        ref_columns: f.referenced_column_name.clone(),
        on_delete: if f.on_delete() == Action::Cascade {
            OnDelete::Cascade
        } else {
            OnDelete::NoAction
        },
        enforced: f.enforced.unwrap_or(true),
        generated_name: f.constraint_name.is_none(),
        on_delete_explicit: f.on_delete.is_some() && f.on_delete() != Action::Unspecified,
    }
}

fn check(c: &pb::CheckConstraint) -> CheckConstraint {
    CheckConstraint {
        name: c.name().to_string(),
        expr: c.expression().to_string(),
        generated_name: c.name.is_none(),
        origin: origin(&c.expression_origin),
    }
}

fn row_deletion_policy(r: &pb::RowDeletionPolicy) -> Result<RowDeletionPolicy> {
    let older = r
        .older_than
        .as_ref()
        .ok_or_else(|| Error::internal("TTL without an interval"))?;
    if older.unit() != pb::ddl_time_length_proto::Unit::Days {
        return Err(unimplemented("A TTL in units other than days"));
    }
    Ok(RowDeletionPolicy {
        column: r.column_name().to_string(),
        days: older.count().max(0) as u64,
    })
}

fn interleave(i: &pb::InterleaveClause) -> Interleave {
    Interleave {
        parent: i.table_name().to_string(),
        on_delete: if i.on_delete() == pb::interleave_clause::Action::Cascade {
            OnDelete::Cascade
        } else {
            OnDelete::NoAction
        },
        on_delete_explicit: i.on_delete.is_some(),
        in_parent: i.r#type() == pb::interleave_clause::Type::InParent,
    }
}

fn table(t: &pb::CreateTable, production: bool) -> Result<Table> {
    Ok(Table {
        name: t.table_name().to_string(),
        columns: t
            .column
            .iter()
            .map(|c| column(c, production))
            .collect::<Result<_>>()?,
        primary_key: t.primary_key.iter().map(key_part).collect::<Result<_>>()?,
        interleave: t.interleave_clause.as_ref().map(interleave),
        foreign_keys: t.foreign_key.iter().map(foreign_key).collect(),
        checks: t.check_constraint.iter().map(check).collect(),
        row_deletion_policy: t
            .row_deletion_policy
            .as_ref()
            .map(row_deletion_policy)
            .transpose()?,
        synonym: t.synonym.clone().filter(|s| !s.is_empty()),
        locality_group: locality_group_option(&t.set_options)?.flatten(),
        queue: None,
    })
}

/// A `CREATE QUEUE` as the schema model keeps it: a table marked with its options (applying it
/// adds the `deliver_time` column).
fn queue(q: &pb::CreateQueue, production: bool) -> Result<Table> {
    Ok(Table {
        name: q.queue_name().to_string(),
        columns: q
            .column
            .iter()
            .map(|c| column(c, production))
            .collect::<Result<_>>()?,
        primary_key: q.primary_key.iter().map(key_part).collect::<Result<_>>()?,
        interleave: q.interleave_clause.as_ref().map(interleave),
        foreign_keys: Vec::new(),
        checks: Vec::new(),
        row_deletion_policy: q
            .row_deletion_policy
            .as_ref()
            .map(row_deletion_policy)
            .transpose()?,
        synonym: None,
        locality_group: None,
        queue: Some(q.set_options.iter().map(option).collect()),
    })
}

/// An index and its expression keys, whose PostgreSQL text [`translate_expressions`] translates.
fn index(i: &pb::CreateIndex) -> Result<(Index, Vec<IndexExpression>)> {
    let nulls: Vec<String> = i.null_filtered_column.clone();
    let expressions = i
        .key
        .iter()
        .enumerate()
        .filter_map(|(position, k)| {
            let x = k.expression_index.as_ref()?;
            Some(IndexExpression {
                position,
                expr: String::new(),
                origin: origin(&x.expression_origin),
                ty: None,
            })
        })
        .collect();
    let index = Index {
        name: i.index_name().to_string(),
        table: i.index_base_name().to_string(),
        key: i.key.iter().map(key_part).collect::<Result<_>>()?,
        storing: i
            .stored_column_definition
            .iter()
            .map(|c| c.name().to_string())
            .collect(),
        unique: i.unique(),
        null_filtered: i.null_filtered(),
        interleave_in: i.interleave_in_table.clone().filter(|s| !s.is_empty()),
        filter: (!nulls.is_empty()).then(|| spanbolt_ddl::null_filter_sql(&nulls)),
        locality_group: locality_group_option(&i.set_options)?.flatten(),
    };
    Ok((index, expressions))
}

fn search_index(i: &pb::CreateSearchIndex) -> Result<SearchIndex> {
    let keys = i
        .token_column_definition
        .iter()
        .filter_map(|t| t.token_column.as_ref());
    if keys
        .chain(&i.partition_by)
        .chain(&i.order_by)
        .any(|k| k.expression_index.is_some())
    {
        return Err(unimplemented("A search index on an expression"));
    }
    let mut columns = Vec::with_capacity(i.token_column_definition.len());
    for t in &i.token_column_definition {
        if !t.set_options.is_empty() {
            return Err(unimplemented("Options on a search index column"));
        }
        let k = t
            .token_column
            .as_ref()
            .ok_or_else(|| Error::internal("search index column without a name"))?;
        columns.push(key_part(k)?.column);
    }
    let nulls = &i.null_filtered_column;
    Ok(SearchIndex {
        name: i.index_name().to_string(),
        table: i.index_base_name().to_string(),
        columns,
        storing: i
            .stored_column_definition
            .iter()
            .map(|c| c.name().to_string())
            .collect(),
        partition_by: i
            .partition_by
            .iter()
            .map(|k| k.key_name().to_string())
            .collect(),
        order_by: i.order_by.iter().map(key_part).collect::<Result<_>>()?,
        options: i.set_options.iter().map(option).collect(),
        filter: (!nulls.is_empty()).then(|| spanbolt_ddl::null_filter_sql(nulls)),
        interleave_in: i.interleave_in_table.clone().filter(|s| !s.is_empty()),
    })
}

fn alter_table(schema: &Schema, a: &pb::AlterTable, production: bool) -> Result<AlterTable> {
    use pb::alter_table::AlterType;
    use pb::alter_table::alter_column::AlterColumnOp;
    let existing = |name: &str| -> Result<Column> {
        let Some(t) = schema.table_exact(a.table_name()) else {
            return Err(Error::new(
                Code::NotFound,
                format!("Table not found: {}", a.table_name()),
            ));
        };
        t.column_exact(name).cloned().ok_or_else(|| {
            Error::new(
                Code::NotFound,
                format!("Column not found in table {}: {name}", a.table_name()),
            )
        })
    };
    let Some(action) = &a.alter_type else {
        return Err(Error::internal("ALTER TABLE without an action"));
    };
    Ok(match action {
        AlterType::AddColumn(c) => AlterTable::AddColumn {
            column: column(
                c.column
                    .as_ref()
                    .ok_or_else(|| Error::internal("ADD COLUMN without a column"))?,
                production,
            )?,
            if_not_exists: exists(c.existence_modifier, pb::ExistenceModifier::IfNotExists),
        },
        AlterType::DropColumn(name) => AlterTable::DropColumn { name: name.clone() },
        AlterType::AlterColumn(ac) => {
            let def = ac
                .column
                .as_ref()
                .ok_or_else(|| Error::internal("ALTER COLUMN without a column"))?;
            let name = def.column_name();
            match ac.operation {
                None => {
                    // ALTER COLUMN c TYPE t: the new type, the rest as it was. The type
                    // `spanner.commit_timestamp` turns the option on; `timestamptz` leaves it.
                    let mut col = existing(name)?;
                    col.ty = column_type(def)?;
                    if def
                        .set_options
                        .iter()
                        .any(|o| o.option_name() == "commit_timestamp" && o.bool_value())
                    {
                        col.allow_commit_timestamp = true;
                    }
                    AlterTable::AlterColumn { column: col }
                }
                Some(_) => match ac.operation() {
                    AlterColumnOp::SetDefault => {
                        let mut col = existing(name)?;
                        let d = def.column_default.as_ref();
                        col.default =
                            Some(d.map(|d| d.expression().to_string()).unwrap_or_default());
                        col.origin = d.and_then(|d| origin(&d.expression_origin));
                        AlterTable::AlterColumn { column: col }
                    }
                    AlterColumnOp::DropDefault => {
                        let mut col = existing(name)?;
                        if col.on_update.is_some() {
                            return Err(on_update_needs_default(&col.name));
                        }
                        col.default = None;
                        col.origin = None;
                        AlterTable::AlterColumn { column: col }
                    }
                    AlterColumnOp::SetNotNull | AlterColumnOp::DropNotNull => {
                        let mut col = existing(name)?;
                        col.not_null = ac.operation() == AlterColumnOp::SetNotNull;
                        AlterTable::AlterColumn { column: col }
                    }
                    AlterColumnOp::AlterIdentity => {
                        let mut col = existing(name)?;
                        let Some(Generated::Identity { options }) = &col.generated else {
                            return Err(Error::invalid_argument(if production {
                                format!(
                                    "Cannot alter the identity property on column `{}.{name}` that is not an identity column.",
                                    a.table_name()
                                )
                            } else {
                                format!(
                                    "Column is not an identity column in table {}: {name}",
                                    a.table_name()
                                )
                            }));
                        };
                        let mut id = identity_definition(options.as_deref());
                        let new = def.identity_column.unwrap_or_default();
                        if ac.identity_alter_start_with_counter() {
                            id.start_with_counter = new.start_with_counter;
                        }
                        if ac.identity_alter_skip_range() {
                            id.skip_range_min = new.skip_range_min;
                            id.skip_range_max = new.skip_range_max;
                        }
                        col.generated = Some(Generated::Identity {
                            options: identity_options(&id),
                        });
                        AlterTable::AlterColumn { column: col }
                    }
                    AlterColumnOp::SetOnUpdate => {
                        let col = existing(name)?;
                        // The emulator compares the statement's ON UPDATE with the DEFAULT the
                        // statement carries, which an ALTER COLUMN never does.
                        if !production {
                            return Err(if col.default.is_some() {
                                on_update_does_not_match(&col.name)
                            } else {
                                on_update_needs_default(&col.name)
                            });
                        }
                        AlterTable::SetColumnOnUpdate {
                            name: col.name,
                            on_update: def.column_on_update.as_ref().map(on_update),
                        }
                    }
                    AlterColumnOp::DropOnUpdate => AlterTable::SetColumnOnUpdate {
                        name: existing(name)?.name,
                        on_update: None,
                    },
                },
            }
        }
        AlterType::AddForeignKey(f) => AlterTable::AddForeignKey(foreign_key(
            f.foreign_key
                .as_ref()
                .ok_or_else(|| Error::internal("ADD FOREIGN KEY without a key"))?,
        )),
        AlterType::AddCheckConstraint(c) => AlterTable::AddCheck(check(
            c.check_constraint
                .as_ref()
                .ok_or_else(|| Error::internal("ADD CHECK without a constraint"))?,
        )),
        AlterType::DropConstraint(d) => AlterTable::DropConstraint {
            name: d.name().to_string(),
        },
        AlterType::SetOnDelete(s) => AlterTable::SetOnDelete {
            on_delete: if s.action() == pb::interleave_clause::Action::Cascade {
                OnDelete::Cascade
            } else {
                OnDelete::NoAction
            },
            explicit: true,
        },
        AlterType::SetInterleaveClause(s) => AlterTable::SetInterleave(interleave(
            s.interleave_clause
                .as_ref()
                .ok_or_else(|| Error::internal("SET INTERLEAVE without a clause"))?,
        )),
        AlterType::AddRowDeletionPolicy(r) => {
            AlterTable::AddRowDeletionPolicy(row_deletion_policy(r)?)
        }
        AlterType::AlterRowDeletionPolicy(r) => {
            AlterTable::ReplaceRowDeletionPolicy(row_deletion_policy(r)?)
        }
        AlterType::DropRowDeletionPolicy(_) => AlterTable::DropRowDeletionPolicy,
        AlterType::RenameTo(r) => match r.synonym.as_deref().filter(|s| !s.is_empty()) {
            Some(s) => AlterTable::RenameWithSynonym {
                to: r.name().to_string(),
                synonym: s.to_string(),
            },
            None => AlterTable::Rename {
                to: r.name().to_string(),
            },
        },
        AlterType::AddSynonym(s) => AlterTable::AddSynonym(s.synonym().to_string()),
        AlterType::DropSynonym(s) => AlterTable::DropSynonym(s.synonym().to_string()),
        AlterType::SetOptions(o) => match locality_group_option(&o.options)? {
            Some(locality_group) => AlterTable::SetOptions { locality_group },
            None => return Err(unimplemented("ALTER TABLE ... SET options")),
        },
    })
}

/// The shim catalog JSON of `tables` (column names, GoogleSQL types, primary keys); in
/// `production` the translator takes Cloud Spanner's mappings (`#>>` in a generated column).
fn catalog(tables: &[&Table], production: bool) -> Result<googlesql_sys::Catalog> {
    catalog_of(
        tables.iter().map(|t| table_entry(&t.name, t)).collect(),
        production,
    )
}

/// A table of the catalog for PostgreSQL expressions and views, as `name` (the table's own name
/// or its synonym).
fn table_entry(name: &str, t: &Table) -> serde_json::Value {
    let columns: Vec<serde_json::Value> = t
        .columns
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.name,
                "type": gsql_name(&c.ty),
                "hidden": c.hidden,
            })
        })
        .collect();
    let pk: Vec<usize> = t
        .primary_key
        .iter()
        .filter_map(|k| t.columns.iter().position(|c| c.name == k.column))
        .collect();
    serde_json::json!({"name": name, "columns": columns, "primary_key": pk})
}

fn catalog_of(tables: Vec<serde_json::Value>, production: bool) -> Result<googlesql_sys::Catalog> {
    let features: &[&str] = if production {
        &["SPANBOLT_PRODUCTION"]
    } else {
        &[]
    };
    let json = serde_json::json!({ "tables": tables, "extra_features": features }).to_string();
    googlesql_sys::Catalog::new(&json).map_err(|e| {
        Error::internal(format!(
            "cannot build the catalog for PostgreSQL expressions: {e}"
        ))
    })
}

/// The catalog a view's PostgreSQL `query` translates against, built for this call from the
/// database's state: its tables, the views `query` may read (directly or through other views)
/// with their output columns, and, under `--emulator-compat`, the tables' synonyms, which Cloud
/// Spanner doesn't let a view read. The view being defined, `name`, is left out.
fn view_catalog(
    schema: &Schema,
    name: &str,
    query: &str,
    production: bool,
) -> Result<googlesql_sys::Catalog> {
    let mut entries: Vec<serde_json::Value> = Vec::new();
    for t in schema.tables.values() {
        entries.push(table_entry(&t.name, t));
        if let Some(s) = t.synonym.as_ref().filter(|_| !production) {
            entries.push(table_entry(s, t));
        }
    }
    // The views whose (last) name part some query on the way spells, in creation order, so each
    // one's own views come before it.
    let words = |sql: &str| -> std::collections::HashSet<String> {
        sql.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    };
    let short = |v: &View| {
        let n = v.name.rsplit('.').next().unwrap_or(&v.name);
        n.to_ascii_lowercase()
    };
    let mut needed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pending = vec![query.to_string()];
    while let Some(sql) = pending.pop() {
        let w = words(&sql);
        for v in schema.views.values() {
            let k = v.name.to_ascii_lowercase();
            if !v.sql.is_empty()
                && !v.name.eq_ignore_ascii_case(name)
                && w.contains(&short(v))
                && needed.insert(k)
            {
                pending.push(v.sql.clone());
            }
        }
    }
    let views: Vec<&View> = schema
        .creation_order
        .iter()
        .filter(|(k, n)| *k == ObjectKind::View && needed.contains(n))
        .filter_map(|(_, n)| schema.views.get(n))
        .collect();
    for v in views {
        // A view that no longer analyses is left out, as the query catalog leaves it out.
        let Ok(q) = crate::analyze::view(&catalog_of(entries.clone(), production)?, &v.sql) else {
            continue;
        };
        let mut columns = Vec::new();
        for oc in &q.output_column_list {
            let Some(ty) = oc.column.as_ref().and_then(|c| c.r#type.as_ref()) else {
                continue;
            };
            columns.push(serde_json::json!({
                "name": oc.name.clone().unwrap_or_default(),
                "type": gsql_name(&crate::types::from_proto(ty)?),
                "hidden": false,
            }));
        }
        entries.push(serde_json::json!({"name": v.name, "columns": columns}));
    }
    catalog_of(entries, production)
}

/// Whether a view's deparsed query has a WITH clause at its top, which neither the emulator nor
/// Cloud Spanner allows (one in a subquery spanner_pg refuses on its own).
fn starts_with_with(query: &str) -> bool {
    let q = query.trim_start().trim_start_matches('(').trim_start();
    q.get(..4).is_some_and(|w| w.eq_ignore_ascii_case("with"))
        && q[4..].starts_with(|c: char| c.is_whitespace())
}

/// Translates the expressions `t` declares that have PostgreSQL text and no GoogleSQL yet, over
/// a catalog holding `t` alone (as the emulator does). In `production` a CHECK that doesn't
/// translate fails with Cloud Spanner's message. Timestamp literals fold in `time_zone`
/// (America/Los_Angeles when None).
fn translate_table(t: &mut Table, production: bool, time_zone: Option<&str>) -> Result<()> {
    let pending = t.columns.iter().any(|c| {
        c.origin.is_some() && column_expr(c).is_some_and(str::is_empty)
            || c.on_update.as_deref().is_some_and(pending_on_update)
    }) || t
        .checks
        .iter()
        .any(|c| c.origin.is_some() && c.expr.is_empty());
    if !pending {
        return Ok(());
    }
    let mut cat = catalog(&[t], production)?;
    if let Some(tz) = time_zone {
        cat.set_time_zone(tz).map_err(map_error)?;
    }
    let name = t.name.clone();
    let translate = |text: &str| cat.pg_translate_expression(&name, text).map_err(map_error);
    for c in &mut t.columns {
        let Some(text) = c.origin.clone() else {
            continue;
        };
        if !column_expr(c).is_some_and(str::is_empty) {
            continue;
        }
        // Cloud Spanner C-escapes a translator error that spans lines (an invalid jsonb literal).
        let tr = translate(&text).map_err(|e| {
            if production {
                Error::new(e.code, production_message(e.message))
            } else {
                e
            }
        })?;
        match &mut c.generated {
            Some(Generated::Expr { expr, .. }) => *expr = tr.googlesql,
            _ => c.default = Some(tr.googlesql),
        }
        c.origin = Some(tr.pg);
    }
    for c in &mut t.columns {
        if let Some(u) = c.on_update.as_mut().filter(|u| pending_on_update(u)) {
            *u = translate(u)?.googlesql;
        }
        // The emulator wants the ON UPDATE expression to be the DEFAULT's; Cloud Spanner checks
        // each against PENDING_COMMIT_TIMESTAMP() (`Schema::apply`).
        if !production
            && let (Some(u), Some(d)) = (&c.on_update, &c.default)
            && squeeze(u) != squeeze(d)
        {
            return Err(on_update_does_not_match(&c.name));
        }
    }
    for k in &mut t.checks {
        let Some(text) = k.origin.clone() else {
            continue;
        };
        if !k.expr.is_empty() {
            continue;
        }
        let tr = translate(&text).map_err(|e| {
            if !production {
                return e;
            }
            let name = if k.generated_name || k.name.is_empty() {
                "<unnamed>"
            } else {
                &k.name
            };
            Error::new(
                e.code,
                production_message(format!(
                    "Error parsing expression '' from check constraint '{name}' in table '{}': {}",
                    t.name, e.message
                )),
            )
        })?;
        k.expr = tr.googlesql;
        k.origin = Some(tr.pg);
    }
    Ok(())
}

/// An ON UPDATE expression still in PostgreSQL text: anything but the translated
/// `PENDING_COMMIT_TIMESTAMP()`, which [`on_update`] spells out itself.
fn pending_on_update(u: &str) -> bool {
    !spanbolt_ddl::is_pending_commit_timestamp(u)
}

/// `s` without whitespace, upper-cased: how two translated expressions compare.
fn squeeze(s: &str) -> String {
    s.split_whitespace()
        .collect::<String>()
        .to_ascii_uppercase()
}

/// The DEFAULT or generated expression of `c`.
fn column_expr(c: &Column) -> Option<&str> {
    match &c.generated {
        Some(Generated::Expr { expr, .. }) => Some(expr),
        Some(Generated::Identity { .. }) => None,
        None => c.default.as_deref(),
    }
}

fn translate_expressions(schema: &Schema, stmt: &mut Statement, production: bool) -> Result<()> {
    // The emulator folds timestamp literals in the database's time zone; Cloud Spanner in
    // America/Los_Angeles (`pg/time_zone/database_time_zone_schema_literals`).
    let tz = schema.default_time_zone().filter(|_| !production);
    match stmt {
        Statement::CreateTable { table, .. } => translate_table(table, production, tz),
        Statement::AlterTable {
            table: name,
            action,
            ..
        } => {
            let Some(existing) = schema.table_exact(name) else {
                return Ok(());
            };
            let mut t = existing.clone();
            match action {
                AlterTable::AddColumn { column, .. } => {
                    if column.origin.is_none() {
                        return Ok(());
                    }
                    t.columns.retain(|c| c.name != column.name);
                    t.columns.push(column.clone());
                    t.checks.clear();
                    translate_table(&mut t, production, tz)?;
                    if let Some(c) = t.columns.pop() {
                        *column = c;
                    }
                }
                AlterTable::AlterColumn { column } => {
                    if column.origin.is_none() {
                        return Ok(());
                    }
                    for c in &mut t.columns {
                        c.origin = None;
                    }
                    t.checks.clear();
                    let Some(i) = t.columns.iter().position(|c| c.name == column.name) else {
                        return Ok(());
                    };
                    t.columns[i] = column.clone();
                    translate_table(&mut t, production, tz)?;
                    *column = t.columns.swap_remove(i);
                }
                AlterTable::SetColumnOnUpdate {
                    on_update: Some(u), ..
                } if pending_on_update(u) => {
                    *u = catalog(&[&t], production)?
                        .pg_translate_expression(&t.name, u)
                        .map_err(map_error)?
                        .googlesql;
                }
                AlterTable::AddCheck(check) => {
                    for c in &mut t.columns {
                        c.origin = None;
                    }
                    t.checks = vec![check.clone()];
                    translate_table(&mut t, production, tz)?;
                    if let Some(c) = t.checks.pop() {
                        *check = c;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        Statement::CreateIndex {
            index, expressions, ..
        } => {
            let Some(t) = schema.table_exact(&index.table) else {
                return Ok(());
            };
            let mut cat = None;
            for e in expressions.iter_mut().filter(|e| e.expr.is_empty()) {
                let Some(text) = e.origin.clone() else {
                    continue;
                };
                let cat = match &mut cat {
                    Some(c) => c,
                    None => cat.insert(catalog(&[t], production)?),
                };
                let tr = cat
                    .pg_translate_expression(&t.name, &text)
                    .map_err(map_error)?;
                e.expr = tr.googlesql;
                // Cloud Spanner prints the key as written; the emulator its hidden column with
                // the translation deparsed.
                if !production {
                    e.origin = Some(tr.pg);
                }
            }
            Ok(())
        }
        Statement::CreateView { view, .. } => {
            let Some(text) = view.origin.clone() else {
                return Ok(());
            };
            if !view.sql.is_empty() {
                return Ok(());
            }
            if starts_with_with(&text) {
                return Err(Error::invalid_argument(format!(
                    "Error analyzing the definition of view `{}`: WITH clauses are unsupported in view definitions.",
                    view.name
                )));
            }
            let tr = view_catalog(schema, &view.name, &text, production)?
                .pg_translate_view(&text)
                .map_err(|e| {
                    let msg = if production {
                        production_message(e.message)
                    } else {
                        e.message
                    };
                    Error::invalid_argument(format!(
                        "Error analyzing the definition of view `{}`: {msg}",
                        view.name
                    ))
                })?;
            // The emulator analyses a view as a read-only query, where nextval is not allowed.
            if !production
                && crate::seq_calls::as_null_ints(&tr.googlesql, true)
                    .is_some_and(|r| r.calls.iter().any(|c| c.f == crate::seq_calls::SeqFn::Next))
            {
                return Err(Error::invalid_argument(format!(
                    "Error analyzing the definition of view `{}`: {}",
                    view.name,
                    crate::prepared::read_only_sequence_message(true)
                )));
            }
            view.sql = tr.googlesql;
            view.origin = Some(tr.pg);
            Ok(())
        }
        _ => Ok(()),
    }
}

/// How [`dump`] lays the schema out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// The emulator's `Schema::Dump`: creation order, unnamed CHECKs first, no key order in
    /// primary keys, the last `ALTER DATABASE`'s options.
    Emulator,
    /// Everything the schema holds, in creation order, for snapshots.
    Snapshot,
}

fn set_option_str(name: &str, value: &str) -> pb::SetOption {
    pb::SetOption {
        option_name: Some(name.to_string()),
        string_value: Some(value.to_string()),
        ..Default::default()
    }
}

/// The DDL proto value of an option kept as SQL literal text.
fn set_option(name: &str, value: &str) -> pb::SetOption {
    let mut o = pb::SetOption {
        option_name: Some(name.to_string()),
        ..Default::default()
    };
    let v = value.trim();
    if v.eq_ignore_ascii_case("NULL") {
        o.null_value = Some(true);
    } else if v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false") {
        o.bool_value = Some(v.eq_ignore_ascii_case("true"));
    } else if let Ok(i) = v.parse::<i64>() {
        o.int64_value = Some(i);
    } else if let Some(s) = string_literal_value(v) {
        o.string_value = Some(s);
    } else if let Ok(d) = v.parse::<f64>() {
        o.double_value = Some(d);
    } else {
        o.string_value = Some(v.to_string());
    }
    o
}

fn type_definition(ty: &ColumnType, c: &mut pb::ColumnDefinition) {
    use pb::column_definition::Type as T;
    let t = match ty {
        ColumnType::Bool => T::Bool,
        ColumnType::Int64 => T::Int64,
        ColumnType::Float32 => T::Float,
        ColumnType::Float64 => T::Double,
        ColumnType::Numeric => T::Numeric,
        ColumnType::String(n) => {
            c.length = n.map(|n| n as i64);
            T::String
        }
        ColumnType::Bytes(n) => {
            c.length = n.map(|n| n as i64);
            T::Bytes
        }
        ColumnType::Date => T::Date,
        ColumnType::Timestamp => T::Timestamp,
        ColumnType::Json => T::Json,
        ColumnType::Interval => T::Interval,
        ColumnType::Uuid => T::Uuid,
        ColumnType::TokenList => T::Tokenlist,
        ColumnType::Array(e) => {
            let mut sub = pb::ColumnDefinition::default();
            type_definition(e, &mut sub);
            c.array_subtype = Some(Box::new(sub));
            T::Array
        }
        ColumnType::Struct(_) => T::Struct,
        ColumnType::PgNumeric => T::PgNumeric,
        ColumnType::PgJsonb => T::PgJsonb,
        ColumnType::Proto(_) | ColumnType::Enum(_) | ColumnType::PgOid => T::None,
    };
    c.set_type(t);
}

fn expression_origin(text: &Option<String>) -> Option<pb::SqlExpressionOrigin> {
    text.as_ref().map(|t| pb::SqlExpressionOrigin {
        original_expression: Some(t.clone()),
        serialized_parse_tree: None,
    })
}

/// The emulator's dump leaves ON UPDATE and locality groups out; production and snapshots keep them.
fn dump_column(c: &Column, form: Form) -> pb::ColumnDefinition {
    let mut d = pb::ColumnDefinition {
        column_name: Some(c.name.clone()),
        not_null: Some(c.not_null),
        ..Default::default()
    };
    type_definition(&c.ty, &mut d);
    if c.hidden {
        d.hidden = Some(true);
    }
    if c.allow_commit_timestamp {
        d.set_options.push(pb::SetOption {
            option_name: Some("commit_timestamp".into()),
            bool_value: Some(true),
            ..Default::default()
        });
    }
    if form != Form::Emulator {
        d.set_options
            .extend(locality_group_set_option(&c.locality_group));
    }
    if let Some(u) = c.on_update.as_ref().filter(|_| form != Form::Emulator) {
        d.column_on_update = Some(pb::column_definition::ColumnOnUpdateDefinition {
            expression: Some(u.clone()),
            expression_origin: expression_origin(&Some(PG_PENDING_COMMIT_TIMESTAMP.to_string())),
        });
    }
    match &c.generated {
        Some(Generated::Identity { options }) => {
            d.identity_column = Some(identity_definition(options.as_deref()));
        }
        Some(Generated::Expr { expr, stored }) => {
            // The emulator prints the hidden column of an expression index key as STORED.
            let stored = *stored || form == Form::Emulator && c.is_expression_index_key();
            d.generated_column = Some(pb::column_definition::GeneratedColumnDefinition {
                expression: Some(expr.clone()),
                stored: Some(stored),
                expression_origin: expression_origin(&c.origin),
            });
        }
        None => {
            if let Some(expr) = &c.default {
                d.column_default = Some(pb::column_definition::ColumnDefaultDefinition {
                    expression: Some(expr.clone()),
                    expression_origin: expression_origin(&c.origin),
                });
            }
        }
    }
    d
}

fn dump_check(c: &CheckConstraint) -> pb::CheckConstraint {
    pb::CheckConstraint {
        name: (!c.generated_name).then(|| c.name.clone()),
        expression: Some(c.expr.clone()),
        enforced: Some(true),
        expression_origin: expression_origin(&c.origin),
    }
}

fn dump_order(o: &SortOrder) -> pb::key_part_clause::Order {
    use pb::key_part_clause::Order;
    match o {
        SortOrder::Asc => Order::Asc,
        SortOrder::Desc => Order::Desc,
        SortOrder::AscNullsLast => Order::AscNullsLast,
        SortOrder::DescNullsFirst => Order::DescNullsFirst,
    }
}

fn dump_table(t: &Table, form: Form) -> pb::CreateTable {
    use pb::foreign_key::Action;
    let mut d = pb::CreateTable {
        table_name: Some(t.name.clone()),
        column: t.columns.iter().map(|c| dump_column(c, form)).collect(),
        ..Default::default()
    };
    for fk in &t.foreign_keys {
        d.foreign_key.push(pb::ForeignKey {
            constraint_name: (!fk.generated_name).then(|| fk.name.clone()),
            constrained_column_name: fk.columns.clone(),
            referenced_table_name: Some(fk.ref_table.clone()),
            referenced_column_name: fk.ref_columns.clone(),
            enforced: Some(fk.enforced),
            on_update: None,
            on_delete: fk.on_delete_explicit.then_some(match fk.on_delete {
                OnDelete::Cascade => Action::Cascade as i32,
                OnDelete::NoAction => Action::NoAction as i32,
            }),
        });
    }
    for k in &t.primary_key {
        let mut p = pb::KeyPartClause {
            key_name: Some(k.column.clone()),
            ..Default::default()
        };
        if form == Form::Snapshot {
            p.set_order(dump_order(&k.order));
        }
        d.primary_key.push(p);
    }
    d.interleave_clause = t.interleave.as_ref().map(|il| dump_interleave(il, form));
    let checks: Vec<&CheckConstraint> = if form == Form::Emulator {
        let unnamed = t.checks.iter().filter(|c| c.generated_name);
        unnamed
            .chain(t.checks.iter().filter(|c| !c.generated_name))
            .collect()
    } else {
        t.checks.iter().collect()
    };
    d.check_constraint = checks.into_iter().map(dump_check).collect();
    d.row_deletion_policy = t.row_deletion_policy.as_ref().map(dump_row_deletion_policy);
    // The emulator's dump leaves synonyms and locality groups out.
    if let Some(s) = t.synonym.as_ref().filter(|_| form != Form::Emulator) {
        d.synonym = Some(s.clone());
    }
    if form != Form::Emulator {
        d.set_options
            .extend(locality_group_set_option(&t.locality_group));
    }
    d
}

fn dump_interleave(il: &Interleave, form: Form) -> pb::InterleaveClause {
    let mut c = pb::InterleaveClause {
        table_name: Some(il.parent.clone()),
        ..Default::default()
    };
    if il.in_parent {
        c.set_type(pb::interleave_clause::Type::InParent);
        // The emulator always prints the action; a snapshot keeps whether it was spelt out.
        if form == Form::Emulator || il.on_delete_explicit || il.on_delete == OnDelete::Cascade {
            c.set_on_delete(match il.on_delete {
                OnDelete::Cascade => pb::interleave_clause::Action::Cascade,
                OnDelete::NoAction => pb::interleave_clause::Action::NoAction,
            });
        }
    } else {
        c.set_type(pb::interleave_clause::Type::In);
    }
    c
}

fn dump_row_deletion_policy(r: &RowDeletionPolicy) -> pb::RowDeletionPolicy {
    let len = pb::DdlTimeLengthProto {
        count: Some(r.days as i64),
        unit: Some(pb::ddl_time_length_proto::Unit::Days as i32),
    };
    pb::RowDeletionPolicy {
        column_name: Some(r.column.clone()),
        older_than: Some(len),
        interval: Some(len),
    }
}

/// A queue without its `deliver_time` column, as the emulator's `Schema::Dump` writes it (its
/// interleave always IN PARENT with the action, the options in the order set) or as a snapshot
/// keeps it.
fn dump_queue(t: &Table, form: Form) -> pb::CreateQueue {
    let primary_key = t
        .primary_key
        .iter()
        .map(|k| {
            let mut p = pb::KeyPartClause {
                key_name: Some(k.column.clone()),
                ..Default::default()
            };
            if form == Form::Snapshot {
                p.set_order(dump_order(&k.order));
            } else if k.order.is_desc() {
                p.set_order(pb::key_part_clause::Order::Desc);
            }
            p
        })
        .collect();
    let mut interleave = t.interleave.clone();
    if form == Form::Emulator
        && let Some(il) = &mut interleave
    {
        il.in_parent = true;
    }
    pb::CreateQueue {
        queue_name: Some(t.name.clone()),
        column: t
            .ddl_columns()
            .iter()
            .map(|c| dump_column(c, form))
            .collect(),
        primary_key,
        interleave_clause: interleave.as_ref().map(|il| dump_interleave(il, form)),
        set_options: t
            .queue
            .iter()
            .flatten()
            .map(|(k, v)| set_option(k, v))
            .collect(),
        row_deletion_policy: t.row_deletion_policy.as_ref().map(dump_row_deletion_policy),
        existence_modifier: None,
    }
}

/// A queue as Cloud Spanner's GetDatabaseDdl prints it: no key order, the interleave's action
/// only when spelt out or CASCADE, the options in a fixed order.
fn production_queue(t: &Table) -> pb::CreateQueue {
    let mut q = dump_queue(t, Form::Snapshot);
    for k in &mut q.primary_key {
        k.order = None;
    }
    q.set_options.retain(|o| !o.null_value());
    q.set_options.sort_by_key(|o| {
        QUEUE_OPTION_ORDER
            .iter()
            .position(|n| n.eq_ignore_ascii_case(o.option_name()))
            .unwrap_or(usize::MAX)
    });
    q
}

fn dump_placement(p: &Placement) -> pb::CreatePlacement {
    pb::CreatePlacement {
        placement_name: Some(p.name.clone()),
        existence_modifier: None,
        set_options: p.options.iter().map(|(k, v)| set_option(k, v)).collect(),
    }
}

/// With `table` (Cloud Spanner's form), a key part on the hidden column of an expression key
/// as the expression it holds.
fn dump_index(i: &Index, form: Form, table: Option<&Table>) -> pb::CreateIndex {
    let set_options = if form == Form::Emulator {
        Vec::new()
    } else {
        locality_group_set_option(&i.locality_group)
            .into_iter()
            .collect()
    };
    pb::CreateIndex {
        set_options,
        index_name: Some(i.name.clone()),
        index_base_name: Some(i.table.clone()),
        key: i
            .key
            .iter()
            .map(|k| {
                let mut p = pb::KeyPartClause {
                    key_name: Some(k.column.clone()),
                    ..Default::default()
                };
                if let Some(c) = table
                    .and_then(|t| t.column_exact(&k.column))
                    .filter(|c| c.is_expression_index_key())
                {
                    p.expression_index = Some(pb::key_part_clause::Expression {
                        expression: column_expr(c).map(str::to_string),
                        expression_origin: expression_origin(&c.origin),
                    });
                }
                p.set_order(dump_order(&k.order));
                p
            })
            .collect(),
        null_filtered: i.null_filtered.then_some(true),
        interleave_in_table: i.interleave_in.clone(),
        unique: Some(i.unique),
        stored_column_definition: i
            .storing
            .iter()
            .map(|s| pb::StoredColumnDefinition {
                name: Some(s.clone()),
            })
            .collect(),
        null_filtered_column: i
            .filter
            .as_deref()
            .and_then(|f| spanbolt_ddl::null_filter_columns(f).ok())
            .unwrap_or_default(),
        ..Default::default()
    }
}

fn key_part_clause(k: &KeyPart) -> pb::KeyPartClause {
    let mut p = pb::KeyPartClause {
        key_name: Some(k.column.clone()),
        ..Default::default()
    };
    p.set_order(dump_order(&k.order));
    p
}

fn dump_search_index(i: &SearchIndex) -> pb::CreateSearchIndex {
    let name = |c: &String| pb::KeyPartClause {
        key_name: Some(c.clone()),
        ..Default::default()
    };
    pb::CreateSearchIndex {
        index_name: Some(i.name.clone()),
        index_base_name: Some(i.table.clone()),
        token_column_definition: i
            .columns
            .iter()
            .map(|c| pb::TokenColumnDefinition {
                token_column: Some(name(c)),
                set_options: Vec::new(),
            })
            .collect(),
        // PostgreSQL's default ASC (NULLS LAST), which the deparser prints bare.
        partition_by: i
            .partition_by
            .iter()
            .map(|c| {
                let mut p = name(c);
                p.set_order(pb::key_part_clause::Order::AscNullsLast);
                p
            })
            .collect(),
        order_by: i.order_by.iter().map(key_part_clause).collect(),
        null_filtered_column: i
            .filter
            .as_deref()
            .and_then(|f| spanbolt_ddl::null_filter_columns(f).ok())
            .unwrap_or_default(),
        interleave_in_table: i.interleave_in.clone(),
        stored_column_definition: i
            .storing
            .iter()
            .map(|s| pb::StoredColumnDefinition {
                name: Some(s.clone()),
            })
            .collect(),
        set_options: i.options.iter().map(|(k, v)| set_option(k, v)).collect(),
        null_filtered: None,
    }
}

/// The emulator's GetDatabaseDdl form of a search index: an index keyed on its token columns
/// (NULLS FIRST), without PARTITION BY, ORDER BY or options.
fn search_index_as_index(i: &SearchIndex) -> pb::CreateIndex {
    pb::CreateIndex {
        index_name: Some(i.name.clone()),
        index_base_name: Some(i.table.clone()),
        key: i
            .columns
            .iter()
            .map(|c| {
                let mut p = pb::KeyPartClause {
                    key_name: Some(c.clone()),
                    ..Default::default()
                };
                p.set_order(pb::key_part_clause::Order::Asc);
                p
            })
            .collect(),
        unique: Some(false),
        stored_column_definition: i
            .storing
            .iter()
            .map(|s| pb::StoredColumnDefinition {
                name: Some(s.clone()),
            })
            .collect(),
        null_filtered_column: i
            .filter
            .as_deref()
            .and_then(|f| spanbolt_ddl::null_filter_columns(f).ok())
            .unwrap_or_default(),
        interleave_in_table: i.interleave_in.clone(),
        ..Default::default()
    }
}

/// The database's `default_sequence_kind`, which a sequence created without a kind takes (it
/// can't be unset once set).
fn default_sequence_kind(schema: &Schema) -> Option<String> {
    schema
        .options
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("default_sequence_kind"))
        .and_then(|(_, v)| string_literal_value(v))
}

/// A sequence without a kind of its own takes `default_kind`: the emulator prints it as the
/// sequence's, Cloud Spanner (`production`) prints the options without it.
fn dump_sequence(
    s: &Sequence,
    form: Form,
    default_kind: Option<&str>,
    production: bool,
) -> pb::CreateSequence {
    let mut d = pb::CreateSequence {
        sequence_name: Some(s.name.clone()),
        ..Default::default()
    };
    let get = |k: &str| {
        s.options
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.eq_ignore_ascii_case("NULL"))
    };
    if form == Form::Snapshot {
        d.set_options = s.options.iter().map(|(k, v)| set_option(k, v)).collect();
        return d;
    }
    // Options are printed only for a sequence of a kind.
    let explicit = get("sequence_kind").and_then(string_literal_value);
    let Some(kind) = explicit.as_deref().or(default_kind) else {
        return d;
    };
    if !kind.eq_ignore_ascii_case("bit_reversed_positive") {
        return d;
    }
    if explicit.is_some() || !production {
        d.set_options
            .push(set_option_str("sequence_kind", "bit_reversed_positive"));
    }
    for k in ["start_with_counter", "skip_range_min", "skip_range_max"] {
        if let Some(v) = get(k) {
            d.set_options.push(set_option(k, v));
        }
    }
    d
}

fn dump_change_stream(ddl: &str) -> Option<pb::CreateChangeStream> {
    use pb::change_stream_for_clause::tracked_tables::{Entry, entry};
    use pb::change_stream_for_clause::{ForClauseType, TrackedTables};
    let cs = spanbolt_ddl::ChangeStream::parse(ddl).ok()?;
    let for_clause = match &cs.target {
        CsTarget::None => None,
        CsTarget::All => Some(ForClauseType::All(true)),
        CsTarget::Tables(ts) => Some(ForClauseType::TrackedTables(TrackedTables {
            table_entry: ts
                .iter()
                .map(|(t, cols)| Entry {
                    table_name: Some(t.clone()),
                    track_type: Some(match cols {
                        None => entry::TrackType::AllColumns(true),
                        Some(c) => entry::TrackType::TrackedColumns(entry::TrackedColumns {
                            column_name: c.clone(),
                        }),
                    }),
                })
                .collect(),
        })),
    };
    // The emulator's fixed option order.
    const ORDER: [&str; 8] = [
        "value_capture_type",
        "retention_period",
        "exclude_insert",
        "exclude_update",
        "exclude_delete",
        "exclude_ttl_deletes",
        "allow_txn_exclusion",
        "partition_mode",
    ];
    let mut options: Vec<&(String, String)> = cs
        .options
        .iter()
        .filter(|(_, v)| !v.eq_ignore_ascii_case("NULL"))
        .collect();
    options.sort_by_key(|(k, _)| {
        ORDER
            .iter()
            .position(|o| o.eq_ignore_ascii_case(k))
            .unwrap_or(ORDER.len())
    });
    Some(pb::CreateChangeStream {
        change_stream_name: Some(cs.name.clone()),
        for_clause: for_clause.map(|f| pb::ChangeStreamForClause {
            for_clause_type: Some(f),
        }),
        set_options: options
            .into_iter()
            .map(|(k, v)| set_option(&k.to_ascii_lowercase(), v))
            .collect(),
        existence_modifier: None,
    })
}

/// The DDL proto name of a database option of the schema model.
fn internal_option_name(name: &str) -> String {
    match name {
        "version_retention_period" => "spanner.internal.minimum_version_retention_period".into(),
        "witness_location"
        | "default_leader"
        | "default_sequence_kind"
        | "default_time_zone"
        | "read_lease_regions"
        | "read_lease_labels" => {
            format!("spanner.internal.cloud_{name}")
        }
        _ => name.to_string(),
    }
}

fn alter_database(name: &str, options: &[(String, String)]) -> pb::AlterDatabase {
    pb::AlterDatabase {
        db_name: Some(name.to_string()),
        alter_type: Some(pb::alter_database::AlterType::SetOptions(
            pb::alter_database::SetOptions {
                options: options
                    .iter()
                    .map(|(k, v)| set_option(&internal_option_name(k), v))
                    .collect(),
            },
        )),
    }
}

fn ordered(schema: &Schema, kind: ObjectKind) -> impl Iterator<Item = &str> {
    schema
        .creation_order
        .iter()
        .filter(move |(k, _)| *k == kind)
        .map(|(_, n)| n.as_str())
}

/// The emulator's `Schema::Dump`.
fn dump(schema: &Schema, form: Form) -> Vec<Pb> {
    let mut out = Vec::new();
    for key in ordered(schema, ObjectKind::Schema) {
        if let Some(name) = schema.schemas.get(key) {
            out.push(Pb::CreateSchema(pb::CreateSchema {
                schema_name: Some(name.clone()),
                ..Default::default()
            }));
        }
    }
    for key in ordered(schema, ObjectKind::Sequence) {
        if let Some(s) = schema.sequences.get(key) {
            let kind = default_sequence_kind(schema);
            out.push(Pb::CreateSequence(dump_sequence(
                s,
                form,
                kind.as_deref(),
                false,
            )));
        }
    }
    // Tables and indexes name the locality groups a snapshot creates before them.
    if form == Form::Snapshot {
        out.extend(
            schema
                .locality_groups
                .iter()
                .map(|g| dump_locality_group(g, true)),
        );
    }
    // The emulator dumps its queues after the tables; a snapshot keeps the creation order.
    for key in ordered(schema, ObjectKind::Table) {
        match schema.tables.get(key) {
            Some(t) if !t.is_queue() => out.push(Pb::CreateTable(dump_table(t, form))),
            Some(t) if form == Form::Snapshot => out.push(Pb::CreateQueue(dump_queue(t, form))),
            _ => {}
        }
    }
    if form == Form::Emulator {
        for key in ordered(schema, ObjectKind::Table) {
            if let Some(t) = schema.tables.get(key).filter(|t| t.is_queue()) {
                out.push(Pb::CreateQueue(dump_queue(t, form)));
            }
        }
    }
    // The emulator walks a hash map; name order is as good as any. It prints a search index as
    // an ordinary index over its token columns.
    let mut indexes: Vec<(&String, Pb)> = schema
        .indexes
        .iter()
        .map(|(k, i)| (k, Pb::CreateIndex(dump_index(i, form, None))))
        .collect();
    indexes.extend(schema.search_indexes.iter().map(|(k, i)| {
        let pb = if form == Form::Emulator {
            Pb::CreateIndex(search_index_as_index(i))
        } else {
            Pb::CreateSearchIndex(dump_search_index(i))
        };
        (k, pb)
    }));
    indexes.sort_by(|a, b| a.0.cmp(b.0));
    out.extend(indexes.into_iter().map(|(_, pb)| pb));
    for key in ordered(schema, ObjectKind::View) {
        if let Some(v) = schema.views.get(key) {
            out.push(Pb::CreateFunction(dump_view(v)));
        }
    }
    for o in schema.opaque.iter().filter(|o| o.kind == "CHANGE STREAM") {
        if let Some(cs) = dump_change_stream(&o.ddl) {
            out.push(Pb::CreateChangeStream(cs));
        }
    }
    let name = schema.database_name.as_deref().unwrap_or_default();
    match form {
        Form::Emulator if !schema.last_options.is_empty() => {
            // The emulator prints an option the statement reset as ''.
            let last: Vec<(String, String)> = schema
                .last_options
                .iter()
                .map(|(k, v)| {
                    let v = if v.eq_ignore_ascii_case("NULL") {
                        "''".to_string()
                    } else {
                        v.clone()
                    };
                    (k.clone(), v)
                })
                .collect();
            out.push(Pb::AlterDatabase(alter_database(name, &last)));
        }
        Form::Snapshot if !schema.options.is_empty() => {
            out.push(Pb::AlterDatabase(alter_database(name, &schema.options)));
            if !schema.last_options.is_empty() && schema.last_options != schema.options {
                out.push(Pb::AlterDatabase(alter_database(
                    name,
                    &schema.last_options,
                )));
            }
        }
        _ => {}
    }
    // The emulator prints its locality groups last (after its ALTER DATABASE), by name alone.
    if form == Form::Emulator {
        out.extend(
            schema
                .locality_groups
                .iter()
                .map(|g| dump_locality_group(g, false)),
        );
    }
    // The emulator's dump leaves placements out. A snapshot keeps them last: under the
    // emulator's rules one whose name another object took fails every later statement.
    if form == Form::Snapshot {
        out.extend(
            schema
                .placements
                .iter()
                .map(|p| Pb::CreatePlacement(dump_placement(p))),
        );
    }
    out
}

fn dump_view(v: &View) -> pb::CreateFunction {
    let mut f = pb::CreateFunction {
        function_name: Some(v.name.clone()),
        sql_body: Some(v.sql.clone()),
        sql_body_origin: expression_origin(&v.origin),
        ..Default::default()
    };
    f.set_function_kind(pb::function::Kind::View);
    f.set_sql_security(if v.sql_security_invoker {
        pb::function::SqlSecurity::Invoker
    } else {
        pb::function::SqlSecurity::Definer
    });
    f
}

fn print(statements: Vec<Pb>) -> Result<Vec<String>> {
    let list: Vec<pb::DdlStatement> = statements
        .into_iter()
        .map(|s| pb::DdlStatement { statement: Some(s) })
        .collect();
    pg::print_ddl(&list).map_err(map_error)
}

/// A PostgreSQL string literal.
fn pg_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// A PostgreSQL identifier, double-quoted.
fn pg_quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// GetDatabaseDdl of a PostgreSQL database: the emulator's (`emulator_compat`) or production's.
/// `database_id` names the database in production's `ALTER DATABASE` statements.
pub fn get_ddl(schema: &Schema, emulator_compat: bool, database_id: &str) -> Result<Vec<String>> {
    if emulator_compat {
        return print(dump(schema, Form::Emulator));
    }
    // Production: one ALTER DATABASE per option first, then schemas and sequences by name,
    // tables by name each followed by its indexes and its interleaved children, change streams,
    // and views. A table's foreign keys to tables listed before it (or to itself) stay in its
    // CREATE TABLE, by name; the others are an `ALTER TABLE ... ADD` right after the referenced
    // table's CREATE TABLE, by constraint name (as `Schema::tables_ddl_production` does).
    let mut out: Vec<String> = schema
        .options
        .iter()
        .filter(|(_, v)| !v.eq_ignore_ascii_case("NULL"))
        .map(|(k, v)| {
            let value = match string_literal_value(v) {
                Some(s) => pg_string(&s),
                None => v.clone(),
            };
            format!(
                "ALTER DATABASE {} SET \"spanner.{k}\" = {value}",
                pg_quoted(database_id)
            )
        })
        .collect();
    let mut stmts = Vec::new();
    // Placements by name, `instance_partition` first, then locality groups, before the schemas.
    let mut placements: Vec<&Placement> = schema.placements.iter().collect();
    placements.sort_by(|a, b| a.name.cmp(&b.name));
    stmts.extend(placements.into_iter().map(|p| {
        let mut d = dump_placement(p);
        d.set_options.retain(|o| !o.null_value());
        d.set_options
            .sort_by_key(|o| o.option_name() != "instance_partition");
        Pb::CreatePlacement(d)
    }));
    let mut groups: Vec<&LocalityGroup> = schema.locality_groups.iter().collect();
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    stmts.extend(groups.into_iter().map(|g| dump_locality_group(g, true)));
    for key in schema.production_order(ObjectKind::Schema) {
        if let Some(name) = schema.schemas.get(key) {
            stmts.push(Pb::CreateSchema(pb::CreateSchema {
                schema_name: Some(name.clone()),
                ..Default::default()
            }));
        }
    }
    for key in schema.production_order(ObjectKind::Sequence) {
        if let Some(s) = schema.sequences.get(key) {
            let kind = default_sequence_kind(schema);
            stmts.push(Pb::CreateSequence(dump_sequence(
                s,
                Form::Emulator,
                kind.as_deref(),
                true,
            )));
        }
    }
    let mut printed = std::collections::HashSet::new();
    // Foreign keys waiting for the table they reference, by its lowercase name.
    type Waiting = (String, String, pb::ForeignKey);
    let mut deferred: std::collections::HashMap<String, Vec<Waiting>> =
        std::collections::HashMap::new();
    for t in schema.production_table_order() {
        if t.is_queue() {
            stmts.push(Pb::CreateQueue(production_queue(t)));
            continue;
        }
        let mut table = dump_table(t, Form::Snapshot);
        // The hidden columns of expression index keys don't print.
        table.column.retain(|c| {
            t.column_exact(c.column_name())
                .is_none_or(|c| !c.is_expression_index_key())
        });
        let lower = t.name.to_ascii_lowercase();
        printed.insert(lower.clone());
        let mut inline = Vec::new();
        for (fk, d) in t
            .foreign_keys
            .iter()
            .zip(std::mem::take(&mut table.foreign_key))
        {
            let r = fk.ref_table.to_ascii_lowercase();
            if printed.contains(&r) {
                inline.push((fk.name.clone(), d));
            } else {
                deferred
                    .entry(r)
                    .or_default()
                    .push((t.name.clone(), fk.name.clone(), d));
            }
        }
        inline.sort_by(|a, b| a.0.cmp(&b.0));
        table.foreign_key = inline.into_iter().map(|(_, d)| d).collect();
        for k in &mut table.primary_key {
            k.order = None;
        }
        // Production lists CHECKs by name, generated names included.
        let mut checks: Vec<&CheckConstraint> = t.checks.iter().collect();
        checks.sort_by_cached_key(|c| c.name.to_ascii_lowercase());
        table.check_constraint = checks.into_iter().map(dump_check).collect();
        stmts.push(Pb::CreateTable(table));
        if let Some(mut waiting) = deferred.remove(&lower) {
            waiting.sort_by(|a, b| a.1.cmp(&b.1));
            stmts.extend(waiting.into_iter().map(|(owner, _, fk)| {
                Pb::AlterTable(pb::AlterTable {
                    table_name: Some(owner),
                    existence_modifier: None,
                    alter_type: Some(pb::alter_table::AlterType::AddForeignKey(
                        pb::alter_table::AddForeignKey {
                            foreign_key: Some(fk),
                        },
                    )),
                })
            }));
        }
        // Indexes and search indexes, by name.
        let mut idx: Vec<(&str, Pb)> = schema
            .indexes
            .values()
            .filter(|i| i.table.eq_ignore_ascii_case(&t.name))
            .map(|i| {
                (
                    i.name.as_str(),
                    Pb::CreateIndex(dump_index(i, Form::Snapshot, Some(t))),
                )
            })
            .chain(
                schema
                    .search_indexes
                    .values()
                    .filter(|i| i.table.eq_ignore_ascii_case(&t.name))
                    .map(|i| (i.name.as_str(), Pb::CreateSearchIndex(dump_search_index(i)))),
            )
            .collect();
        idx.sort_by(|a, b| a.0.cmp(b.0));
        stmts.extend(idx.into_iter().map(|(_, s)| s));
    }
    let mut streams: Vec<_> = schema
        .opaque
        .iter()
        .filter(|o| o.kind == "CHANGE STREAM")
        .collect();
    streams.sort_by(|a, b| a.name.cmp(&b.name));
    stmts.extend(
        streams
            .into_iter()
            .filter_map(|o| dump_change_stream(&o.ddl))
            .map(Pb::CreateChangeStream),
    );
    // spanner_pg's printer only prints invoker's views; Cloud Spanner prints one without
    // `security_invoker` as the same text with the option left out.
    let mut definer = Vec::new();
    for key in schema.production_order(ObjectKind::View) {
        if let Some(v) = schema.views.get(key) {
            if !v.sql_security_invoker {
                definer.push(stmts.len());
            }
            let mut f = dump_view(v);
            f.set_sql_security(pb::function::SqlSecurity::Invoker);
            stmts.push(Pb::CreateFunction(f));
        }
    }
    let count = stmts.len();
    let mut printed = print(stmts)?;
    if printed.len() == count {
        for i in definer {
            printed[i] = printed[i].replacen("WITH (security_invoker)", "", 1);
        }
    }
    out.extend(printed);
    Ok(out)
}

/// A PostgreSQL schema as a snapshot stores it: a serialized `DDLStatementList`.
pub fn encode_schema(schema: &Schema) -> Vec<u8> {
    pb::DdlStatementList {
        statement: dump(schema, Form::Snapshot)
            .into_iter()
            .map(|s| pb::DdlStatement { statement: Some(s) })
            .collect(),
    }
    .encode_to_vec()
}

/// The inverse of [`encode_schema`]: replays the statements with the emulator's rules (as
/// GoogleSQL snapshots load), keeping the translated expressions they carry.
pub fn decode_schema(bytes: &[u8]) -> Result<Schema> {
    let list = pb::DdlStatementList::decode(bytes)
        .map_err(|e| Error::failed_precondition(format!("Snapshot schema does not decode: {e}")))?;
    let mut schema = Schema {
        dialect: Dialect::PostgreSql,
        ..Schema::default()
    };
    for s in list.statement.into_iter().filter_map(|s| s.statement) {
        // Production's rules: they accept whatever either mode stored.
        let mut stmt = map_statement(&schema, s, true)?;
        translate_expressions(&schema, &mut stmt, false)?;
        let applied = match &stmt {
            // As it was: the emulator's rules check neither the partition nor other names.
            Statement::CreatePlacement { placement, .. } => {
                schema.placements.push(placement.clone());
                Ok(())
            }
            // Cloud Spanner takes queues the emulator refuses (a jsonb payload, INTERLEAVE IN).
            Statement::CreateQueue { .. } => schema
                .apply_emulator_compat(&stmt)
                .or_else(|_| schema.apply(&stmt)),
            _ => schema.apply_emulator_compat(&stmt),
        };
        applied.map_err(|e| Error::failed_precondition(format!("Snapshot schema: {e}")))?;
        crate::pg_oids::assign(&mut schema, &stmt);
        crate::pg_oids::finish_batch(&mut schema);
    }
    Ok(schema)
}

/// The engine's [`spanbolt_storage::pg::PgDdl`], registered with the SQL engine.
pub struct PgDdl;

impl spanbolt_storage::pg::PgDdl for PgDdl {
    fn database_id(&self, create_statement: &str) -> Result<String> {
        database_id(create_statement)
    }
    fn check_syntax(&self, sql: &str) -> Result<()> {
        match pg::translate_ddl(sql) {
            Ok(_) => Ok(()),
            Err(_) if production_only(sql).is_some() => Ok(()),
            Err(e) => Err(production_code(map_error(e), true)),
        }
    }
    fn statement(&self, schema: &Schema, sql: &str, emulator_compat: bool) -> Result<Statement> {
        statement(schema, sql, emulator_compat)
    }
    fn get_ddl(
        &self,
        schema: &Schema,
        emulator_compat: bool,
        database_id: &str,
    ) -> Result<Vec<String>> {
        get_ddl(schema, emulator_compat, database_id)
    }
    fn after_apply(&self, schema: &mut Schema, stmt: &Statement) {
        crate::pg_oids::assign(schema, stmt);
    }
    fn after_batch(&self, schema: &mut Schema) {
        crate::pg_oids::finish_batch(schema);
    }
    fn encode(&self, schema: &Schema) -> Vec<u8> {
        encode_schema(schema)
    }
    fn decode(&self, bytes: &[u8]) -> Result<Schema> {
        decode_schema(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PostgreSQL schema built from `stmts`, with production's rules unless `emulator_compat`.
    fn pg_schema(stmts: &[&str], emulator_compat: bool) -> Schema {
        let mut s = Schema {
            dialect: Dialect::PostgreSql,
            ..Schema::default()
        };
        for sql in stmts {
            apply(&mut s, sql, emulator_compat).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        s
    }

    fn apply(s: &mut Schema, sql: &str, emulator_compat: bool) -> Result<()> {
        let stmt = statement(s, sql, emulator_compat)?;
        if emulator_compat {
            s.apply_emulator_compat(&stmt)
        } else {
            s.apply(&stmt)
        }
        .map_err(|e| Error::failed_precondition(e.to_string()))
    }

    #[test]
    fn views_read_views_and_synonyms_only_under_emulator_compat() {
        let base = [
            "CREATE TABLE t (id bigint PRIMARY KEY, name varchar)",
            "ALTER TABLE t ADD SYNONYM t_syn",
            "CREATE VIEW v1 SQL SECURITY INVOKER AS SELECT id, name FROM t",
        ];
        for compat in [false, true] {
            let mut s = pg_schema(&base, compat);
            apply(
                &mut s,
                "CREATE VIEW v2 SQL SECURITY INVOKER AS SELECT v1.name FROM v1",
                compat,
            )
            .unwrap();
            let e = apply(
                &mut s,
                "CREATE VIEW v3 SQL SECURITY INVOKER AS SELECT v2.id FROM v2",
                compat,
            )
            .unwrap_err();
            assert!(e.message.contains("column v2.id does not exist"), "{e:?}");
            let syn = apply(
                &mut s,
                "CREATE VIEW sv SQL SECURITY INVOKER AS SELECT t_syn.id FROM t_syn",
                compat,
            );
            match compat {
                true => syn.unwrap(),
                false => assert!(
                    syn.unwrap_err()
                        .message
                        .contains("relation \"t_syn\" does not exist")
                ),
            }
        }
    }

    #[test]
    fn a_view_with_a_top_level_with_clause_is_refused() {
        let mut s = pg_schema(&["CREATE TABLE t (id bigint PRIMARY KEY)"], false);
        let e = apply(
            &mut s,
            "CREATE VIEW v SQL SECURITY INVOKER AS WITH x AS (SELECT id FROM t) SELECT x.id FROM x",
            false,
        )
        .unwrap_err();
        assert_eq!(
            e.message,
            "Error analyzing the definition of view `v`: WITH clauses are unsupported in view definitions."
        );
        assert!(!starts_with_with("SELECT withdrawn FROM t"));
        assert!(starts_with_with("(WITH x AS (SELECT 1) SELECT 1)"));
    }

    #[test]
    fn production_defers_a_foreign_key_to_a_later_table() {
        let s = pg_schema(
            &[
                "CREATE TABLE aaa (id bigint PRIMARY KEY)",
                "CREATE TABLE parent (id bigint PRIMARY KEY)",
                "CREATE TABLE child (id bigint PRIMARY KEY, aid bigint, pid bigint, \
                 CONSTRAINT fk_parent FOREIGN KEY (pid) REFERENCES parent (id) ON DELETE CASCADE, \
                 CONSTRAINT fk_aaa FOREIGN KEY (aid) REFERENCES aaa (id))",
            ],
            false,
        );
        let ddl = get_ddl(&s, false, "db").unwrap();
        assert_eq!(ddl.len(), 4, "{ddl:#?}");
        assert!(ddl[1].starts_with("CREATE TABLE child"), "{ddl:#?}");
        assert!(ddl[1].contains("CONSTRAINT fk_aaa FOREIGN KEY"), "{ddl:#?}");
        assert!(!ddl[1].contains("fk_parent"), "{ddl:#?}");
        assert!(ddl[2].starts_with("CREATE TABLE parent"), "{ddl:#?}");
        assert_eq!(
            ddl[3],
            "ALTER TABLE child ADD CONSTRAINT fk_parent FOREIGN KEY (pid) REFERENCES parent(id) ON DELETE CASCADE"
        );
        // The emulator keeps every foreign key in its table.
        let ddl = get_ddl(&s, true, "db").unwrap();
        assert_eq!(ddl.len(), 3, "{ddl:#?}");
        assert!(
            ddl[2].contains("CONSTRAINT fk_parent FOREIGN KEY"),
            "{ddl:#?}"
        );
    }

    #[test]
    fn snapshot_keeps_on_update_and_virtual() {
        let s = pg_schema(
            &[
                "CREATE TABLE t (id bigint PRIMARY KEY, a bigint, \
                 v bigint GENERATED ALWAYS AS (a + 1) VIRTUAL, \
                 ts spanner.commit_timestamp DEFAULT spanner.pending_commit_timestamp() \
                 ON UPDATE spanner.pending_commit_timestamp())",
                "ALTER TABLE t ALTER COLUMN ts DROP ON UPDATE",
                "ALTER TABLE t ALTER COLUMN ts SET ON UPDATE spanner.pending_commit_timestamp()",
            ],
            false,
        );
        let loaded = decode_schema(&encode_schema(&s)).unwrap();
        for schema in [&s, &loaded] {
            let t = schema.table_exact("t").unwrap();
            let ts = t.column_exact("ts").unwrap();
            assert_eq!(ts.on_update.as_deref(), Some("PENDING_COMMIT_TIMESTAMP()"));
            let ddl = get_ddl(schema, false, "db").unwrap();
            assert!(
                ddl[0].contains("GENERATED ALWAYS AS ((a + '1'::bigint)) VIRTUAL"),
                "{ddl:#?}"
            );
            assert!(
                ddl[0].contains(
                    "DEFAULT spanner.pending_commit_timestamp() ON UPDATE spanner.pending_commit_timestamp()"
                ),
                "{ddl:#?}"
            );
            // The emulator's dump leaves the ON UPDATE out.
            let ddl = get_ddl(schema, true, "db").unwrap();
            assert!(!ddl[0].contains("ON UPDATE"), "{ddl:#?}");
        }
    }

    #[test]
    fn emulator_stores_virtual_and_refuses_set_on_update() {
        let mut s = pg_schema(
            &["CREATE TABLE t (id bigint PRIMARY KEY, a bigint, \
                 v bigint GENERATED ALWAYS AS (a + 1) VIRTUAL, \
                 ts spanner.commit_timestamp DEFAULT spanner.pending_commit_timestamp())"],
            true,
        );
        let v = s.table_exact("t").unwrap().column_exact("v").unwrap();
        assert!(matches!(
            v.generated,
            Some(Generated::Expr { stored: true, .. })
        ));
        let e = apply(
            &mut s,
            "ALTER TABLE t ALTER COLUMN ts SET ON UPDATE spanner.pending_commit_timestamp()",
            true,
        )
        .unwrap_err();
        assert!(e.message.contains("does not match the DEFAULT"), "{e:?}");
    }

    #[test]
    fn snapshot_keeps_a_spelt_out_on_delete_no_action() {
        let s = pg_schema(
            &[
                "CREATE TABLE p (id bigint PRIMARY KEY)",
                "CREATE TABLE a (id bigint, c bigint, PRIMARY KEY (id, c)) INTERLEAVE IN PARENT p",
                "CREATE TABLE b (id bigint, c bigint, PRIMARY KEY (id, c)) INTERLEAVE IN PARENT p \
                 ON DELETE CASCADE",
                "ALTER TABLE b SET ON DELETE NO ACTION",
            ],
            false,
        );
        let loaded = decode_schema(&encode_schema(&s)).unwrap();
        for schema in [&s, &loaded] {
            let ddl = get_ddl(schema, false, "db").unwrap();
            assert!(ddl[1].ends_with("INTERLEAVE IN PARENT p"), "{ddl:#?}");
            assert!(
                ddl[2].ends_with("INTERLEAVE IN PARENT p ON DELETE NO ACTION"),
                "{ddl:#?}"
            );
        }
    }

    #[test]
    fn emulator_prints_a_reset_option_as_empty() {
        let s = pg_schema(
            &[
                "ALTER DATABASE db SET spanner.version_retention_period = '3d'",
                "ALTER DATABASE db RESET spanner.version_retention_period",
            ],
            true,
        );
        assert_eq!(
            get_ddl(&s, true, "db").unwrap(),
            ["ALTER DATABASE db SET \"spanner.version_retention_period\" = ''"]
        );
    }

    #[test]
    fn production_database_options() {
        let mut s = pg_schema(
            &[
                "ALTER DATABASE db SET spanner.version_retention_period = '2d'",
                "ALTER DATABASE db SET spanner.optimizer_version = 5",
            ],
            false,
        );
        let e = apply(
            &mut s,
            "ALTER DATABASE db SET spanner.version_retention_period = '30m'",
            false,
        )
        .unwrap_err();
        assert_eq!(e.code, Code::InvalidArgument);
        assert_eq!(
            e.message,
            "Option must be a value in the range [`1h`, `7d`]."
        );
        let e = apply(
            &mut s,
            "ALTER DATABASE db SET spanner.optimizer_statistics_package = 'nonexistent_pkg'",
            false,
        )
        .unwrap_err();
        assert_eq!(e.code, Code::FailedPrecondition);
        assert_eq!(
            e.message,
            "Optimizer statistics package not found: nonexistent_pkg."
        );
        assert_eq!(
            get_ddl(&s, false, "db").unwrap(),
            [
                "ALTER DATABASE \"db\" SET \"spanner.version_retention_period\" = '2d'",
                "ALTER DATABASE \"db\" SET \"spanner.optimizer_version\" = 5",
            ]
        );
        // The emulator doesn't take the optimizer options.
        let e = statement(
            &s,
            "ALTER DATABASE db SET spanner.optimizer_version = 5",
            true,
        )
        .unwrap_err();
        assert_eq!(e.code, Code::FailedPrecondition);
    }

    const QUEUES: [&str; 6] = [
        "CREATE TABLE a (k bigint PRIMARY KEY, v text)",
        "CREATE QUEUE q (id bigint PRIMARY KEY, payload bytea NOT NULL)",
        "CREATE QUEUE q2 (ts timestamptz NOT NULL, payload text NOT NULL, PRIMARY KEY (ts)) TTL INTERVAL '3 days' ON ts WITH (receive_mode = 'PULL', disable_send = false, disable_delivery = true)",
        "ALTER QUEUE q2 SET OPTIONS (disable_delivery = false, disable_send = true)",
        "CREATE QUEUE q3 (k bigint, id bigint, payload bytea NOT NULL, PRIMARY KEY (k, id)) INTERLEAVE IN PARENT a",
        "CREATE QUEUE q4 (k bigint, id bigint, payload bytea NOT NULL, PRIMARY KEY (k, id)) INTERLEAVE IN PARENT a ON DELETE CASCADE",
    ];

    #[test]
    fn queues_print_as_each_mode_does() {
        let q2 = |options: &str| {
            format!(
                "CREATE QUEUE q2 (\n  ts timestamp with time zone NOT NULL,\n  payload character varying NOT NULL,\n  PRIMARY KEY(ts)\n) TTL INTERVAL '3 DAYS' ON ts WITH (\n{options}\n)"
            )
        };
        let a =
            "CREATE TABLE a (\n  k bigint NOT NULL,\n  v character varying,\n  PRIMARY KEY(k)\n)";
        let q = "CREATE QUEUE q (\n  id bigint NOT NULL,\n  payload bytea NOT NULL,\n  PRIMARY KEY(id)\n)";
        let q3 = "CREATE QUEUE q3 (\n  k bigint NOT NULL,\n  id bigint NOT NULL,\n  payload bytea NOT NULL,\n  PRIMARY KEY(k, id)\n) INTERLEAVE IN PARENT a";
        let q4 = "CREATE QUEUE q4 (\n  k bigint NOT NULL,\n  id bigint NOT NULL,\n  payload bytea NOT NULL,\n  PRIMARY KEY(k, id)\n) INTERLEAVE IN PARENT a ON DELETE CASCADE";
        // Production: tables by name, each followed by its interleaved queues, then the other
        // queues; options in a fixed order; a defaulted ON DELETE left out.
        let s = pg_schema(&QUEUES, false);
        assert_eq!(
            get_ddl(&s, false, "db").unwrap(),
            [
                a.to_string(),
                q3.to_string(),
                q4.to_string(),
                q.to_string(),
                q2("  disable_send = true,\n  disable_delivery = false,\n  receive_mode = 'PULL'"),
            ]
        );
        // The emulator: tables, then queues in creation order, options in the order set.
        let s = pg_schema(&QUEUES, true);
        assert_eq!(
            get_ddl(&s, true, "db").unwrap(),
            [
                a.to_string(),
                q.to_string(),
                q2("  receive_mode = 'PULL',\n  disable_send = true,\n  disable_delivery = false"),
                format!("{q3} ON DELETE NO ACTION"),
                q4.to_string(),
            ]
        );
        // DDL doesn't see the deliver_time column applying adds.
        let t = s.queue("q").unwrap();
        assert_eq!(t.columns.last().unwrap().name, "deliver_time");
        assert_eq!(t.ddl_columns().len(), 2);
    }

    #[test]
    fn a_jsonb_payload_is_json_only_to_production() {
        let sql = "CREATE QUEUE q (id bigint PRIMARY KEY, payload jsonb NOT NULL)";
        pg_schema(&[sql], false);
        let mut s = pg_schema(&[], true);
        let e = apply(&mut s, sql, true).unwrap_err();
        assert_eq!(
            e.message,
            "Queue q Payload column must be type BYTES, PROTO, STRING, or JSON."
        );
    }

    #[test]
    fn placements_print_only_in_production() {
        let stmts = [
            "CREATE TABLE a (k bigint PRIMARY KEY)",
            "CREATE PLACEMENT pz WITH (instance_partition = 'default')",
            "CREATE PLACEMENT pa WITH (instance_partition = 'default')",
        ];
        let a = "CREATE TABLE a (\n  k bigint NOT NULL,\n  PRIMARY KEY(k)\n)";
        assert_eq!(
            get_ddl(&pg_schema(&stmts, false), false, "db").unwrap(),
            [
                "CREATE PLACEMENT pa\nWITH (instance_partition = 'default')",
                "CREATE PLACEMENT pz\nWITH (instance_partition = 'default')",
                a,
            ]
        );
        assert_eq!(get_ddl(&pg_schema(&stmts, true), true, "db").unwrap(), [a]);
    }

    #[test]
    fn placement_statements_per_mode() {
        let base = ["CREATE PLACEMENT p WITH (instance_partition = 'default')"];
        let alter = "ALTER PLACEMENT p SET (default_leader = 'europe-west4')";
        let mut s = pg_schema(&base, false);
        let e = apply(&mut s, alter, false).unwrap_err();
        assert!(
            e.message
                .contains("The ALTER PLACEMENT statement is currently not supported.")
        );
        let e = apply(&mut s, "DROP PLACEMENT IF EXISTS nope", false).unwrap_err();
        assert!(e.message.contains("Placement 'nope' not found."), "{e:?}");
        let e = apply(
            &mut s,
            "CREATE PLACEMENT \"default\" WITH (instance_partition = 'default')",
            false,
        )
        .unwrap_err();
        assert!(e.message.contains("'default' is reserved"), "{e:?}");

        // The emulator replaces the option list and ignores IF EXISTS.
        let mut s = pg_schema(&base, true);
        apply(&mut s, alter, true).unwrap();
        assert_eq!(
            s.placement("p").unwrap().options,
            [("default_leader".to_string(), "'europe-west4'".to_string())]
        );
        let e = apply(&mut s, "DROP PLACEMENT IF EXISTS nope", true).unwrap_err();
        assert!(e.message.contains("Placement not found: nope"), "{e:?}");
        apply(&mut s, "DROP PLACEMENT p", true).unwrap();
        assert!(s.placements.is_empty());
    }

    #[test]
    fn snapshot_keeps_queues_and_placements() {
        // What only production takes: a jsonb payload.
        let mut stmts = QUEUES.to_vec();
        stmts.push("CREATE QUEUE qj (id bigint PRIMARY KEY, payload jsonb NOT NULL)");
        stmts.push("CREATE PLACEMENT p WITH (instance_partition = 'default')");
        let s = pg_schema(&stmts, false);
        let back = decode_schema(&encode_schema(&s)).unwrap();
        assert_eq!(back.tables, s.tables);
        assert_eq!(back.placements, s.placements);
        assert_eq!(back.creation_order, s.creation_order);
        assert_eq!(
            get_ddl(&back, false, "db").unwrap(),
            get_ddl(&s, false, "db").unwrap()
        );

        // What only the emulator takes: an altered option list without instance_partition and
        // with a NULL, and a placement named after a table.
        let mut stmts = QUEUES.to_vec();
        stmts.push("CREATE PLACEMENT p WITH (instance_partition = 'p1')");
        stmts.push("ALTER PLACEMENT p SET (default_leader = 'r', read_lease_regions = 'null')");
        stmts.push("CREATE PLACEMENT a WITH (instance_partition = 'default')");
        let s = pg_schema(&stmts, true);
        let back = decode_schema(&encode_schema(&s)).unwrap();
        assert_eq!(back.tables, s.tables);
        assert_eq!(back.placements, s.placements);
        assert_eq!(back.creation_order, s.creation_order);
        assert_eq!(
            get_ddl(&back, true, "db").unwrap(),
            get_ddl(&s, true, "db").unwrap()
        );
    }
}
