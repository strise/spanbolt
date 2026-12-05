//! GoogleSQL key order is frozen: a snapshot written by an earlier spanbolt, with NULL key parts
//! in ASC and DESC primary keys and indexes, loads with the same key bytes in the same order.
//!
//! `tests/data/googlesql_null_keys.snapshot` and `.order` were written by a spanbolt built from
//! main before PostgreSQL key orders existed (`SPANBOLT_WRITE_FIXTURE=1 cargo test -p
//! spanbolt-storage --test key_order_fixture -- --ignored`, run on that tree). Never regenerate
//! them to make this test pass.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use prost_types::{ListValue, value::Kind};
use spanbolt_storage::testing::ddl;
use spanbolt_storage::{DbState, Mutation, Timestamp, WriteKind, Writer, snapshot};

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn v(x: Option<&str>) -> prost_types::Value {
    prost_types::Value {
        kind: Some(match x {
            Some(s) => Kind::StringValue(s.into()),
            None => Kind::NullValue(0),
        }),
    }
}

fn state() -> DbState {
    let schema = ddl(&[
        "CREATE TABLE A (K1 INT64, K2 STRING(MAX), V INT64) PRIMARY KEY (K1, K2)",
        "CREATE TABLE D (K1 INT64, K2 STRING(MAX), V INT64) PRIMARY KEY (K1 DESC, K2)",
        "CREATE INDEX AByV ON A(V)",
        "CREATE INDEX AByVDesc ON A(V DESC, K2)",
        "CREATE INDEX DByK2Desc ON D(K2 DESC)",
    ]);
    let st = DbState::new(schema).unwrap_or_else(|e| panic!("{e}"));
    let rows: Vec<ListValue> = [
        (None, None, None),
        (None, Some("b"), Some("2")),
        (Some("1"), None, Some("1")),
        (Some("1"), Some("a"), None),
        (Some("-5"), Some(""), Some("-1")),
        (Some("7"), Some("z"), Some("2")),
    ]
    .into_iter()
    .map(|(a, b, c)| ListValue {
        values: vec![v(a), v(b), v(c)],
    })
    .collect();
    let cols: Vec<String> = ["K1", "K2", "V"].iter().map(|c| c.to_string()).collect();
    let mut w = Writer::new(
        &st,
        Timestamp {
            secs: 1_700_000_000,
            nanos: 0,
        },
    );
    for t in ["A", "D"] {
        let m = Mutation::write(&st.catalog, WriteKind::Insert, t, &cols, &rows)
            .unwrap_or_else(|e| panic!("{e}"));
        w.apply(&m).unwrap_or_else(|e| panic!("{e}"));
    }
    w.finish().unwrap_or_else(|e| panic!("{e}")).0
}

/// Every table's and index's entries in key order, with their key bytes.
fn dump(st: &DbState) -> String {
    let mut out = String::new();
    let mut maps = Vec::new();
    for (t, tm) in st.catalog.tables.iter().enumerate() {
        maps.push((format!("table {}", tm.name), st.rows(t)));
    }
    for (i, im) in st.catalog.indexes.iter().enumerate() {
        maps.push((format!("index {}", im.name), st.index_entries(i)));
    }
    for (name, map) in maps {
        let _ = writeln!(out, "{name}");
        for (k, row) in map.iter() {
            let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
            let _ = writeln!(out, "  {hex} {row:?}");
        }
    }
    out
}

#[test]
fn googlesql_snapshot_from_main_reads_back_in_the_same_order() {
    let bytes =
        std::fs::read(data("googlesql_null_keys.snapshot")).unwrap_or_else(|e| panic!("{e}"));
    let want = std::fs::read_to_string(data("googlesql_null_keys.order"))
        .unwrap_or_else(|e| panic!("{e}"));
    let loaded = snapshot::read_from(&bytes[..]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(dump(&loaded[0].databases[0].state), want);
    // Freshly written rows encode the same keys as the old build did.
    assert_eq!(dump(&state()), want);
}

#[test]
#[ignore = "writes the fixture; run only on the tree that defines the frozen order"]
fn write_fixture() {
    if std::env::var_os("SPANBOLT_WRITE_FIXTURE").is_none() {
        return;
    }
    let st = state();
    let img = snapshot::InstanceImage {
        name: "projects/p/instances/i".into(),
        databases: vec![snapshot::DatabaseImage {
            name: "db".into(),
            commit_ts: Timestamp { secs: 1, nanos: 0 },
            state: Arc::new(st.clone()),
            sequences: Vec::new(),
            changes: None,
        }],
        ..Default::default()
    };
    let mut buf = Vec::new();
    snapshot::write_to(&mut buf, std::slice::from_ref(&img)).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(data("googlesql_null_keys.snapshot"), buf).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(data("googlesql_null_keys.order"), dump(&st)).unwrap_or_else(|e| panic!("{e}"));
}
