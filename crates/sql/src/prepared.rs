//! A statement analysed, validated and planned once per (schema, SQL, parameter types).

use crate::dml::DmlPlan;
use crate::exec::BoxOp;
use crate::plan::Param;
use crate::types::Type;

pub enum Body {
    Query {
        op: BoxOp,
        /// Positions of the output columns in the plan's rows.
        positions: Vec<usize>,
    },
    Dml(DmlPlan),
    /// A change stream read: `SELECT ChangeRecord FROM READ_<stream>(...)`.
    ChangeStream(crate::change_stream::ChangeStreamRead),
    /// A query that calls a queue function (`RECEIVE_<queue>`, `RENEWLEASE_<queue>`): `op` reads
    /// the function's rows from `crate::queue::ROWS`.
    Queue {
        op: BoxOp,
        positions: Vec<usize>,
        call: crate::queue::QueueCall,
    },
}

pub struct Prepared {
    pub body: Body,
    pub params: Vec<Param>,
    /// Result columns (query output or THEN RETURN).
    pub fields: Vec<(String, Type)>,
    pub search: SearchUse,
    /// Subquery plans, for `explain`.
    pub subplans: Vec<(String, std::sync::Arc<BoxOp>)>,
    /// The base-table columns the statement reads, for the pending commit timestamp check.
    pub reads: Vec<ScanRead>,
    /// The statement reads an INFORMATION_SCHEMA table.
    pub reads_info_schema: bool,
    /// Raised unless the request names an optimizer version (`Planner::optimizer_version_needed`).
    pub needs_optimizer_version: Option<spanbolt_storage::Error>,
    /// A search function no search index can serve, raised after `needs_optimizer_version`.
    pub search_error: Option<spanbolt_storage::Error>,
    /// `SELECT ... FOR UPDATE`.
    pub for_update: bool,
    /// Calls `GET_NEXT_SEQUENCE_VALUE`.
    pub draws_sequence: bool,
    /// A PostgreSQL statement (parameter names follow `engine::param_name`).
    pub pg: bool,
    /// Why PartitionQuery refuses the query (`crate::partition`); `None` when it partitions it.
    pub partition: Option<spanbolt_storage::Error>,
}

/// GET_NEXT_SEQUENCE_VALUE outside a read-write transaction.
pub fn read_only_sequence_message(emulator_compat: bool) -> &'static str {
    if emulator_compat {
        "The following functions can only be used in a read-write or partitioned-dml transaction. Current transaction type is ReadOnly: get_next_sequence_value"
    } else {
        "Function GET_NEXT_SEQUENCE_VALUE is only allowed in read-write transactions."
    }
}

/// A FOR UPDATE error: Cloud Spanner puts a `prefix` before the emulator's message.
pub fn lock_message(emulator_compat: bool, prefix: &str, message: &str) -> String {
    if emulator_compat {
        message.to_string()
    } else {
        format!("{prefix}{message}")
    }
}

/// The columns one table scan reads, and the index it is forced through.
#[derive(Debug, Clone)]
pub struct ScanRead {
    pub table: spanbolt_storage::TableId,
    pub index: Option<spanbolt_storage::IndexId>,
    pub columns: Vec<usize>,
}

impl Prepared {
    /// Cloud Spanner reads INFORMATION_SCHEMA only outside read-write transactions; the emulator
    /// reads it anywhere.
    pub fn check_read_write(&self, emulator_compat: bool) -> spanbolt_storage::Result<()> {
        if self.reads_info_schema && !emulator_compat {
            return Err(spanbolt_storage::Error::invalid_argument(
                "Unsupported concurrency mode in query using INFORMATION_SCHEMA.",
            ));
        }
        self.search.check_read_write()?;
        if self.for_update && self.search.is_search_query() {
            return Err(spanbolt_storage::Error::invalid_argument(lock_message(
                emulator_compat,
                "Unsupported lock mode: ",
                "FOR UPDATE is not supported in search queries",
            )));
        }
        Ok(())
    }

    /// FOR UPDATE and GET_NEXT_SEQUENCE_VALUE run only in read-write transactions.
    pub fn check_read_only(&self, emulator_compat: bool) -> spanbolt_storage::Result<()> {
        if self.draws_sequence {
            return Err(spanbolt_storage::Error::invalid_argument(
                read_only_sequence_message(emulator_compat),
            ));
        }
        if self.for_update {
            return Err(spanbolt_storage::Error::invalid_argument(lock_message(
                emulator_compat,
                "Unsupported lock mode: ",
                "FOR UPDATE is not supported in this transaction type.",
            )));
        }
        Ok(())
    }

    /// Rejects the statement in a read-write transaction whose DML wrote, with
    /// `PENDING_COMMIT_TIMESTAMP()`, a column it reads (or the key of an index it is forced
    /// through, outside `--emulator-compat`).
    pub fn check_pending_reads(
        &self,
        rw: &spanbolt_txn::ReadWriteTxn,
        cat: &spanbolt_storage::Catalog,
        emulator_compat: bool,
    ) -> spanbolt_storage::Result<()> {
        if self.reads.is_empty() {
            return Ok(());
        }
        let pending = rw.pending_commit_ts();
        if pending.is_empty() {
            return Ok(());
        }
        for r in &self.reads {
            // The emulator only checks the columns a query reads.
            let index = r.index.filter(|_| !emulator_compat);
            spanbolt_storage::pending::check_pending_read(
                cat,
                &pending,
                r.table,
                index,
                &r.columns,
                !emulator_compat,
            )?;
        }
        Ok(())
    }
}

/// What the emulator restricts in read-write transactions and partitioned queries.
#[derive(Default, Clone)]
pub struct SearchUse {
    /// The first of SEARCH, SEARCH_SUBSTRING, SCORE or SNIPPET the statement calls (lower case).
    pub function: Option<String>,
    /// `--emulator-compat`: the emulator's error messages.
    pub emulator: bool,
    /// A search index named in FORCE_INDEX.
    pub forced_index: Option<String>,
    /// The `allow_search_indexes_in_transaction` statement hint.
    pub allowed_in_txn: bool,
}

impl SearchUse {
    /// Cloud Spanner also counts a forced search index or the
    /// `allow_search_indexes_in_transaction` hint; the emulator only a search function.
    fn is_search_query(&self) -> bool {
        self.function.is_some()
            || (!self.emulator && (self.forced_index.is_some() || self.allowed_in_txn))
    }

    pub fn check_read_write(&self) -> spanbolt_storage::Result<()> {
        if self.allowed_in_txn {
            return Ok(());
        }
        // A search function is reported before a search index named in FORCE_INDEX.
        let message = match (&self.forced_index, &self.function) {
            (_, Some(_)) if self.emulator => "Invalid use of search related function: SQL Search functions are not supported for transactional queries by default".to_string(),
            (_, Some(f)) => format!(
                "{} cannot be used in transactional queries by default.",
                f.to_ascii_uppercase()
            ),
            (Some(i), None) if self.emulator => format!(
                "The index {i} cannot be used because it is a SEARCH index type which is not supported for transactional queries by default"
            ),
            (Some(i), None) => {
                format!("The search index {i} cannot be used in transactional queries by default.")
            }
            (None, None) => return Ok(()),
        };
        Err(spanbolt_storage::Error::invalid_argument(message))
    }

    pub fn check_partitioned(&self) -> spanbolt_storage::Result<()> {
        if let Some(i) = &self.forced_index {
            return Err(spanbolt_storage::Error::invalid_argument(format!(
                "The index {i} cannot be used because it is a SEARCH index type which is not supported for partitioned queries"
            )));
        }
        if self.function.is_some() {
            return Err(spanbolt_storage::Error::invalid_argument(
                "Invalid use of search related function: SQL Search functions are not supported for partitioned queries",
            ));
        }
        Ok(())
    }
}
