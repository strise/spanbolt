//! The indexes Spanner creates to back a foreign key (`SPANNER_IS_MANAGED`): which a key needs
//! and what they are named. INFORMATION_SCHEMA lists them, and Cloud Spanner names one when a
//! DDL statement would break it.

use crate::names::{fingerprint, make_name};
use crate::{ForeignKey, Schema, Table};

/// `schema.table` → (`schema`, `table`).
fn split(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("", name))
}

/// An index the emulator creates to back a foreign key (`SPANNER_IS_MANAGED`). Names follow the
/// emulator's `GlobalSchemaNames::GenerateManagedIndexName`.
pub struct ManagedIndex {
    /// Fully qualified, as the emulator names it: `mon.IDX_alerts_code_U_…` in a named schema.
    pub name: String,
    /// The indexed table, fully qualified.
    pub table: String,
    pub cols: Vec<String>,
    pub unique: bool,
    pub null_filtered: bool,
    /// The index is interleaved in its own table (the table's key is a prefix of its columns).
    pub interleaved: bool,
}

fn managed_index_name(
    table: &str,
    cols: &[String],
    null_filtered: bool,
    unique: bool,
    emulator: bool,
) -> String {
    let (sch, tname) = split(table);
    let prefix = if sch.is_empty() {
        "IDX".to_string()
    } else {
        format!("{sch}.IDX")
    };
    let base = format!("{prefix}_{tname}_{}", cols.join("_"));
    // One code: U for unique indexes (null-filtered or not), else N for null-filtered ones.
    let codes = if unique {
        "U"
    } else if null_filtered {
        "N"
    } else {
        ""
    };
    if codes.is_empty() {
        make_name(&base, &fingerprint(&base, emulator))
    } else {
        let fp = fingerprint(&format!("{base}_{codes}"), emulator);
        make_name(&base, &format!("{codes}_{fp}"))
    }
}

fn managed_index(t: &Table, cols: Vec<String>, unique: bool, emulator: bool) -> ManagedIndex {
    let null_filtered = cols
        .iter()
        .any(|c| t.column(c).is_some_and(|c| !c.not_null));
    let interleaved = t.primary_key.len() <= cols.len()
        && t.primary_key
            .iter()
            .zip(&cols)
            .all(|(k, c)| k.column.eq_ignore_ascii_case(c));
    ManagedIndex {
        name: managed_index_name(&t.name, &cols, null_filtered, unique, emulator),
        table: t.name.clone(),
        cols,
        unique,
        null_filtered,
        interleaved,
    }
}

/// The indexes the emulator creates for a foreign key of table `t`: a unique index on the
/// referenced columns unless they are exactly the referenced table's primary key, and (enforced
/// keys only) an index on the referencing columns unless they are a non-null prefix of `t`'s
/// primary key in the same order. Ports `CreateForeignKeyConstraint` and the
/// `EvaluateForeignKeyRefere*PrimaryKey` helpers of the emulator's schema updater.
pub fn fk_indexes(
    schema: &Schema,
    t: &Table,
    fk: &ForeignKey,
    emulator: bool,
) -> (Option<ManagedIndex>, Option<ManagedIndex>) {
    let Some(rt) = schema.table(&fk.ref_table) else {
        return (None, None);
    };
    let n = fk.ref_columns.len();
    let pos = |name: &str| {
        fk.ref_columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
    };
    // Referenced columns in index order: the matching primary key prefix, then table order.
    let mut order: Vec<usize> = Vec::with_capacity(n);
    let mut referenced_required = None;
    for k in &rt.primary_key {
        let Some(p) = pos(&k.column) else { break };
        order.push(p);
        if order.len() == n {
            referenced_required = Some(rt.primary_key.len() != n);
            break;
        }
    }
    let referenced_required = referenced_required.unwrap_or_else(|| {
        for c in &rt.columns {
            if let Some(p) = pos(&c.name)
                && !order.contains(&p)
            {
                order.push(p);
                if order.len() == n {
                    break;
                }
            }
        }
        order.len() == n
    });
    if order.len() != n || fk.columns.len() != n {
        return (None, None);
    }
    let referenced = referenced_required.then(|| {
        let cols = order.iter().map(|&p| fk.ref_columns[p].clone()).collect();
        managed_index(rt, cols, true, emulator)
    });
    if !fk.enforced {
        return (referenced, None);
    }
    let nullable = fk
        .columns
        .iter()
        .any(|c| t.column(c).is_some_and(|c| !c.not_null));
    let referencing_required = n > t.primary_key.len() || nullable || {
        let at = |name: &str| {
            fk.columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .map(|i| order[i])
        };
        let matching = t
            .primary_key
            .iter()
            .enumerate()
            .take_while(|(i, k)| at(&k.column) == Some(*i))
            .count();
        matching != n
    };
    let referencing = referencing_required.then(|| {
        let cols = order.iter().map(|&p| fk.columns[p].clone()).collect();
        managed_index(t, cols, false, emulator)
    });
    (referenced, referencing)
}

/// Every foreign key's managed indexes, once each (keys with the same columns share one), in
/// schema order.
pub fn managed_indexes(schema: &Schema, emulator: bool) -> Vec<ManagedIndex> {
    let mut out: Vec<ManagedIndex> = Vec::new();
    for t in schema.tables.values() {
        for fk in &t.foreign_keys {
            let (a, b) = fk_indexes(schema, t, fk, emulator);
            for ix in [a, b].into_iter().flatten() {
                if !out.iter().any(|o| o.name == ix.name) {
                    out.push(ix);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_index_names_match_the_emulator() {
        // Recorded from emulator 1.5.59 (conformance/cases/sql/information_schema_fk.case).
        let cols = |c: &[&str]| c.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        assert_eq!(
            managed_index_name("Parents", &cols(&["Code"]), false, true, true),
            "IDX_Parents_Code_U_1138935A6D4FCC53"
        );
        assert_eq!(
            managed_index_name("mon.alerts", &cols(&["code"]), true, true, true),
            "mon.IDX_alerts_code_U_54EEBC5310A8EBE2"
        );
        assert_eq!(
            managed_index_name("mon.comments", &cols(&["alert_id"]), false, false, true),
            "mon.IDX_comments_alert_id_D5970CE6F9EF9329"
        );
        assert_eq!(
            managed_index_name("Children", &cols(&["PA", "PB"]), true, false, true),
            "IDX_Children_PA_PB_N_34E3181FE3AAD541"
        );
    }

    #[test]
    fn managed_index_names_match_cloud_spanner() {
        // Recorded on Cloud Spanner (conformance/cases/pg/generated_names.case): the fingerprint
        // covers the table's schema.
        let cols = |c: &[&str]| c.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        assert_eq!(
            managed_index_name("bands", &cols(&["band_name"]), false, true, false),
            "IDX_bands_band_name_U_866E1F4567AA71A0"
        );
        assert_eq!(
            managed_index_name("crew.roadies", &cols(&["band_id"]), false, false, false),
            "crew.IDX_roadies_band_id_8148C81699398C20"
        );
        assert_eq!(
            managed_index_name("crew.tours", &cols(&["band_id"]), true, false, false),
            "crew.IDX_tours_band_id_N_FC451B64116BF856"
        );
    }

    #[test]
    fn long_managed_index_names_are_cut_to_128_bytes() {
        let col = "C".repeat(120);
        let name = managed_index_name("T", &[col], true, true, true);
        assert_eq!(name.len(), crate::names::MAX_IDENTIFIER);
        assert!(name.starts_with("IDX_T_CCC"));
        assert!(name.ends_with(&format!("_U_{}", &name[name.len() - 16..])));
    }
}
