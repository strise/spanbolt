//! Sequence counters: what `GET_NEXT_SEQUENCE_VALUE`, `GET_INTERNAL_SEQUENCE_STATE`, DEFAULTs that
//! call them and identity columns draw from (#245).
//!
//! The model is the emulator's (`backend/schema/catalog/sequence.cc`): each sequence, and each
//! identity column, has a counter that holds the *next* counter to use. It starts at
//! `start_with_counter` (default 1) on first use; a value is the counter with its 63 low bits
//! reversed (`BIT_REVERSED_POSITIVE`), and values inside the skip range are skipped, up to 2000
//! tries. Counters belong to the database, not to its versions: values a transaction draws stay
//! used when it rolls back or aborts, as in Spanner.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use spanbolt_ddl::{Generated, Schema};

use crate::catalog::TableMeta;
use crate::error::{Error, Result};

/// `limits::kMaxGetSequenceValueAttempt` in the emulator.
const MAX_ATTEMPTS: usize = 2000;
/// `kSequenceDefaultStartWith`.
const DEFAULT_START: i64 = 1;

/// The options that decide a sequence's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SequenceDef {
    pub start_with: Option<i64>,
    pub skip_range: Option<(i64, i64)>,
}

impl SequenceDef {
    /// From `CREATE SEQUENCE ... OPTIONS (...)` (option values as SQL text).
    pub fn from_options(options: &[(String, String)]) -> SequenceDef {
        let get = |name: &str| {
            options
                .iter()
                .rev()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .and_then(|(_, v)| int(v))
        };
        SequenceDef {
            start_with: get("start_with_counter"),
            skip_range: get("skip_range_min").zip(get("skip_range_max")),
        }
    }

    /// From an identity column's `(BIT_REVERSED_POSITIVE START COUNTER WITH n SKIP RANGE a, b)`
    /// text.
    pub fn from_identity(options: Option<&str>) -> SequenceDef {
        let words: Vec<String> = options
            .unwrap_or_default()
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|w| !w.is_empty())
            .map(str::to_ascii_uppercase)
            .collect();
        let after = |seq: &[&str]| -> Option<usize> {
            words
                .windows(seq.len())
                .position(|w| w.iter().zip(seq).all(|(a, b)| a == b))
                .map(|i| i + seq.len())
        };
        let at = |i: usize| words.get(i).and_then(|w| int(w));
        SequenceDef {
            start_with: after(&["START", "COUNTER", "WITH"]).and_then(at),
            skip_range: after(&["SKIP", "RANGE"]).and_then(|i| at(i).zip(at(i + 1))),
        }
    }

    fn start(&self) -> i64 {
        self.start_with.unwrap_or(DEFAULT_START)
    }

    fn skips(&self, v: i64) -> bool {
        self.skip_range.is_some_and(|(lo, hi)| lo <= v && v <= hi)
    }
}

fn int(text: &str) -> Option<i64> {
    let t = text.trim();
    let (neg, digits) = match t.strip_prefix('-') {
        Some(d) => (true, d.trim_start()),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let v = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        i128::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse::<i128>().ok()?
    };
    i64::try_from(if neg { -v } else { v }).ok()
}

/// `BitReverse(n, preserve_sign=true)` for the non-negative counters sequences use.
pub fn bit_reverse(n: i64) -> i64 {
    ((n as u64).reverse_bits() >> 1) as i64
}

/// The counter key of a named sequence (`schema.sequences` keys are lower case too).
pub fn sequence_key(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// The counter key of an identity column. Sequence names can't contain `#`.
pub fn identity_key(table: &str, column: &str) -> String {
    format!(
        "#identity:{}.{}",
        table.to_ascii_lowercase(),
        column.to_ascii_lowercase()
    )
}

/// A database's counters, by key ([`sequence_key`], [`identity_key`]): the next counter to use.
#[derive(Debug, Default)]
pub struct Sequences {
    counters: Mutex<HashMap<String, i64>>,
}

impl Sequences {
    pub fn new() -> Sequences {
        Sequences::default()
    }

    pub fn from_entries(entries: impl IntoIterator<Item = (String, i64)>) -> Sequences {
        Sequences {
            counters: Mutex::new(entries.into_iter().collect()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, i64>> {
        self.counters.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every counter, sorted by key (snapshots).
    pub fn entries(&self) -> Vec<(String, i64)> {
        let mut v: Vec<(String, i64)> = self.lock().iter().map(|(k, &c)| (k.clone(), c)).collect();
        v.sort();
        v
    }

    /// A copy that goes on independently (CloneDatabase).
    pub fn copy(&self) -> Sequences {
        Sequences::from_entries(self.lock().clone())
    }

    /// The next value of the sequence `name` (as the schema spells it, for errors) under `key`.
    pub fn next(&self, key: &str, name: &str, def: &SequenceDef) -> Result<i64> {
        let mut map = self.lock();
        let counter = map.entry(key.to_string()).or_insert_with(|| def.start());
        if *counter < 0 {
            return Err(Error::failed_precondition(
                "`start_with_counter` has to be a positive INT64 number",
            ));
        }
        for _ in 0..MAX_ATTEMPTS {
            if *counter == i64::MAX {
                break;
            }
            let v = bit_reverse(*counter);
            *counter += 1;
            if !def.skips(v) {
                return Ok(v);
            }
        }
        Err(Error::failed_precondition(format!(
            "Sequence {name} is exhausted"
        )))
    }

    /// `GET_INTERNAL_SEQUENCE_STATE`: the next counter, `None` before the first value.
    pub fn state(&self, key: &str) -> Option<i64> {
        self.lock().get(key).copied()
    }

    /// Follows a schema change from `before` to `after`: counters of dropped sequences and identity
    /// columns go, a changed `start_with_counter` restarts a counter in use (the emulator sets it
    /// to the new start; Cloud Spanner answers NULL for the state until the next value, so
    /// `restart_at_start` is false there), and the identity counters of a renamed table move with
    /// it.
    pub fn schema_changed(&self, before: &Schema, after: &Schema, restart_at_start: bool) {
        let old = defs(before);
        let new = defs(after);
        let mut map = self.lock();
        if map.is_empty() {
            return;
        }
        // A table that went away while one with the same columns appeared was renamed.
        let renamed = renames(before, after);
        for (from, to) in &renamed {
            let prefix = identity_key(from, "");
            let moved: Vec<(String, i64)> = map
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .map(|(k, &c)| (k.clone(), c))
                .collect();
            for (k, c) in moved {
                map.remove(&k);
                let column = &k[prefix.len()..];
                map.insert(identity_key(to, column), c);
            }
        }
        map.retain(|k, counter| match (old.get(k), new.get(k)) {
            (_, None) => false,
            (Some(o), Some(n)) if o.start_with != n.start_with => {
                if restart_at_start {
                    *counter = n.start();
                    true
                } else {
                    false
                }
            }
            _ => true,
        });
    }
}

/// Every sequence and identity column of `schema` with its definition, by counter key.
fn defs(schema: &Schema) -> HashMap<String, SequenceDef> {
    let mut out = HashMap::new();
    for (k, s) in &schema.sequences {
        out.insert(k.clone(), SequenceDef::from_options(&s.options));
    }
    for t in schema.tables.values() {
        for c in &t.columns {
            if let Some(Generated::Identity { options }) = &c.generated {
                out.insert(
                    identity_key(&t.name, &c.name),
                    SequenceDef::from_identity(options.as_deref()),
                );
            }
        }
    }
    out
}

/// Tables of `before` missing from `after` that match exactly one new table of `after` with the
/// same columns: `RENAME TABLE` (or `ALTER TABLE ... RENAME TO`).
fn renames(before: &Schema, after: &Schema) -> Vec<(String, String)> {
    let shape = |t: &spanbolt_ddl::Table| -> Vec<(String, String)> {
        t.columns
            .iter()
            .map(|c| (c.name.to_ascii_lowercase(), format!("{:?}", c.ty)))
            .collect()
    };
    let gone: Vec<&spanbolt_ddl::Table> = before
        .tables
        .iter()
        .filter(|(k, _)| !after.tables.contains_key(*k))
        .map(|(_, t)| t)
        .collect();
    let added: Vec<&spanbolt_ddl::Table> = after
        .tables
        .iter()
        .filter(|(k, _)| !before.tables.contains_key(*k))
        .map(|(_, t)| t)
        .collect();
    let mut out = Vec::new();
    for g in gone {
        let s = shape(g);
        let mut matches = added.iter().filter(|a| shape(a) == s);
        if let (Some(a), None) = (matches.next(), matches.next()) {
            out.push((g.name.clone(), a.name.clone()));
        }
    }
    out
}

/// Where a write draws sequence values from.
#[derive(Debug, Clone)]
pub enum Draws {
    /// Straight from the counters.
    Live(Arc<Sequences>),
    /// From the counters, noting each value drawn: a read-write transaction applies its DML to
    /// its own view first and again at commit, and the commit must store the same values.
    Record(Arc<Sequences>, Arc<Mutex<Vec<i64>>>),
    /// The values recorded, in order, then the counters once they run out.
    Replay(Arc<Sequences>, Arc<Mutex<VecDeque<i64>>>),
}

impl Draws {
    pub fn sequences(&self) -> &Arc<Sequences> {
        match self {
            Draws::Live(s) | Draws::Record(s, _) | Draws::Replay(s, _) => s,
        }
    }

    fn draw(&self, key: &str, name: &str, def: &SequenceDef) -> Result<i64> {
        match self {
            Draws::Live(s) => s.next(key, name, def),
            Draws::Record(s, log) => {
                let v = s.next(key, name, def)?;
                log.lock().unwrap_or_else(|e| e.into_inner()).push(v);
                Ok(v)
            }
            Draws::Replay(s, queue) => {
                let recorded = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                match recorded {
                    Some(v) => Ok(v),
                    None => s.next(key, name, def),
                }
            }
        }
    }
}

/// Counters for writes that don't belong to a database's (states built directly, as in tests): one
/// set for the process, so values stay unique as they did before counters were per database.
fn fallback() -> &'static Draws {
    static FALLBACK: std::sync::LazyLock<Draws> =
        std::sync::LazyLock::new(|| Draws::Live(Arc::new(Sequences::new())));
    &FALLBACK
}

/// What schema expressions and queries see of sequences: the schema that defines them and the
/// counters values are drawn from (`None`: the process-wide fallback).
#[derive(Debug, Clone, Copy)]
pub struct SeqCx<'a> {
    pub schema: &'a Schema,
    pub draws: Option<&'a Draws>,
}

impl<'a> SeqCx<'a> {
    pub fn new(schema: &'a Schema, draws: Option<&'a Draws>) -> SeqCx<'a> {
        SeqCx { schema, draws }
    }

    fn sequence(&self, name: &str) -> Result<(&'a spanbolt_ddl::Sequence, String)> {
        let key = sequence_key(name);
        let seq = self
            .schema
            .sequences
            .get(&key)
            .ok_or_else(|| Error::not_found(format!("Sequence not found: {name}")))?;
        Ok((seq, key))
    }

    /// `GET_NEXT_SEQUENCE_VALUE(SEQUENCE name)`.
    pub fn next(&self, name: &str) -> Result<i64> {
        let (seq, key) = self.sequence(name)?;
        let def = SequenceDef::from_options(&seq.options);
        self.draws().draw(&key, &seq.name, &def)
    }

    /// `GET_INTERNAL_SEQUENCE_STATE(SEQUENCE name)`.
    pub fn state(&self, name: &str) -> Result<Option<i64>> {
        let (_, key) = self.sequence(name)?;
        Ok(self.draws().sequences().state(&key))
    }

    /// `GET_TABLE_COLUMN_IDENTITY_STATE('[schema.]table.column')`: the state of an identity
    /// column's counter, as `state` gives a sequence's. Names match case-insensitively; the
    /// errors quote them as written, as the emulator's and Cloud Spanner's do.
    pub fn identity_state(&self, path: &str) -> Result<Option<i64>> {
        let parts: Vec<&str> = path.split('.').collect();
        let (table, column) = match parts.as_slice() {
            [t, c] => ((*t).to_string(), *c),
            [s, t, c] => (format!("{s}.{t}"), *c),
            _ => {
                return Err(Error::invalid_argument(format!(
                    "The column identifier's format is invalid: {path}. It should be either \
                     \"<schema>.<table>.<column>\" or \"<table>.<column>\"."
                )));
            }
        };
        let t = self.schema.table(&table).ok_or_else(|| {
            Error::invalid_argument(format!(
                "Table not found for the GET_TABLE_COLUMN_IDENTITY_STATE function: {table}"
            ))
        })?;
        let c = t
            .column(column)
            .filter(|c| matches!(c.generated, Some(Generated::Identity { .. })))
            .ok_or_else(|| {
                Error::invalid_argument(format!(
                    "Identity column not found in table {table}: {column}"
                ))
            })?;
        Ok(self
            .draws()
            .sequences()
            .state(&identity_key(&t.name, &c.name)))
    }

    /// The next value of identity column `c` of `tm`.
    pub fn next_identity(&self, tm: &TableMeta, c: usize) -> Result<i64> {
        let cm = &tm.columns[c];
        let key = identity_key(&tm.name, &cm.name);
        self.draws().draw(&key, &key, &cm.identity_def)
    }

    fn draws(&self) -> &'a Draws {
        match self.draws {
            Some(d) => d,
            None => fallback(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_bit_reversed_counters() {
        let s = Sequences::new();
        let def = SequenceDef::default();
        assert_eq!(s.state("s"), None);
        assert_eq!(s.next("s", "S", &def).unwrap(), 4611686018427387904);
        assert_eq!(s.next("s", "S", &def).unwrap(), 2305843009213693952);
        assert_eq!(s.state("s"), Some(3));
    }

    #[test]
    fn start_and_skip_range() {
        let s = Sequences::new();
        let def = SequenceDef::from_options(&[
            ("start_with_counter".into(), "7".into()),
            ("skip_range_min".into(), "1".into()),
            ("skip_range_max".into(), "4611686018427387904".into()),
        ]);
        assert_eq!(def.start_with, Some(7));
        assert_eq!(s.next("s", "S", &def).unwrap(), 8070450532247928832);
        let narrow = SequenceDef {
            start_with: None,
            skip_range: Some((1, i64::MAX - 1)),
        };
        let e = s.next("n", "Narrow", &narrow).unwrap_err();
        assert_eq!(e.message, "Sequence Narrow is exhausted");
    }

    #[test]
    fn identity_options() {
        let d = SequenceDef::from_identity(Some(
            "BIT_REVERSED_POSITIVE START COUNTER WITH 7 SKIP RANGE 1, 100",
        ));
        assert_eq!(d.start_with, Some(7));
        assert_eq!(d.skip_range, Some((1, 100)));
        assert_eq!(
            SequenceDef::from_identity(Some("BIT_REVERSED_POSITIVE")),
            SequenceDef::default()
        );
    }

    #[test]
    fn negative_start_fails_on_use() {
        let s = Sequences::new();
        let def = SequenceDef {
            start_with: Some(-1),
            skip_range: None,
        };
        let e = s.next("s", "S", &def).unwrap_err();
        assert_eq!(
            e.message,
            "`start_with_counter` has to be a positive INT64 number"
        );
    }

    #[test]
    fn replay_hands_back_recorded_values() {
        let s = Arc::new(Sequences::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        let rec = Draws::Record(s.clone(), log.clone());
        let def = SequenceDef::default();
        let a = rec.draw("s", "S", &def).unwrap();
        let replay = Draws::Replay(
            s.clone(),
            Arc::new(Mutex::new(log.lock().unwrap().iter().copied().collect())),
        );
        assert_eq!(replay.draw("s", "S", &def).unwrap(), a);
        assert_ne!(replay.draw("s", "S", &def).unwrap(), a);
    }
}
