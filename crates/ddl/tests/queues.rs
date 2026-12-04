//! CREATE/ALTER/DROP QUEUE and PLACEMENT (#285). Expected texts come from
//! `conformance/cases/ddl/{queues,placements}.case`: emulator 1.5.59 for `--emulator-compat`
//! (`compat`), Cloud Spanner for the default mode.

use spanbolt_ddl::{
    DELIVER_TIME_COLUMN, DdlError, Schema, Statement, parse_statement,
    parse_statement_emulator_compat, print_statement,
};

const BASE: &[&str] = &[
    "CREATE TABLE A (K INT64 NOT NULL, V STRING(MAX)) PRIMARY KEY (K)",
    "CREATE QUEUE Q (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id)",
];

fn parse(sql: &str, compat: bool) -> Result<Statement, DdlError> {
    if compat {
        parse_statement_emulator_compat(sql)
    } else {
        parse_statement(sql)
    }
}

fn apply(s: &mut Schema, sql: &str, compat: bool) -> Result<(), DdlError> {
    let stmt = parse(sql, compat)?;
    if compat {
        s.apply_emulator_compat(&stmt)
    } else {
        s.apply(&stmt)
    }
}

fn schema(extra: &[&str], compat: bool) -> Schema {
    let mut s = Schema {
        instance: Some("projects/p/instances/i".into()),
        ..Schema::default()
    };
    for sql in BASE.iter().chain(extra) {
        apply(&mut s, sql, compat).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    s
}

fn kind(e: &DdlError) -> (&'static str, String) {
    match e {
        DdlError::Syntax(m) => ("INVALID_ARGUMENT", m.clone()),
        DdlError::Precondition(m) => ("FAILED_PRECONDITION", m.clone()),
        DdlError::NotFound(m) => ("NOT_FOUND", m.clone()),
        DdlError::AlreadyExists(m) | DdlError::Exists(m) => ("FAILED_PRECONDITION", m.clone()),
        DdlError::Internal(m) => ("INTERNAL", m.clone()),
        DdlError::Unimplemented(m) => ("UNIMPLEMENTED", m.clone()),
    }
}

/// An expected `(status, message)`; `None` means the statement applies.
type Want<'a> = Option<(&'a str, &'a str)>;

/// Each `(sql, emulator, production)` against the base schema.
fn check(cases: &[(&str, Want, Want)]) {
    for (sql, emulator, production) in cases {
        for (compat, want) in [(true, emulator), (false, production)] {
            let mut s = schema(&[], compat);
            let got = apply(&mut s, sql, compat).err().map(|e| kind(&e));
            let want = want.map(|(c, m)| (c, m.to_string()));
            assert_eq!(got, want, "{sql} (compat {compat})");
        }
    }
}

const DUP_Q: (&str, &str) = ("FAILED_PRECONDITION", "Duplicate name in schema: Q.");

#[test]
fn queue_validation() {
    let extra = (
        "INVALID_ARGUMENT",
        "Queue Q2 must have no additional columns other than its Primary Key and Payload.",
    );
    check(&[
        (
            "CREATE QUEUE Q2 (Id INT64, P BYTES(MAX) NOT NULL) PRIMARY KEY (Id)",
            Some(("INVALID_ARGUMENT", "Queue Q2 must have a Payload column.")),
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 must have a \"Payload\" or \"payload\" column.",
            )),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, PAYLOAD BYTES(MAX) NOT NULL) PRIMARY KEY (Id)",
            None,
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 must have a \"Payload\" or \"payload\" column.",
            )),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, Payload BYTES(MAX)) PRIMARY KEY (Id)",
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 Payload column must be NOT NULL.",
            )),
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 Payload column must be NOT NULL.",
            )),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, Payload INT64 NOT NULL) PRIMARY KEY (Id)",
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 Payload column must be type BYTES, PROTO, STRING, or JSON.",
            )),
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 Payload column must be type BYTES, PROTO, STRING, or JSON.",
            )),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, Payload BYTES(MAX) NOT NULL, Extra INT64) PRIMARY KEY (Id)",
            Some(extra),
            Some(extra),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64 NOT NULL, Payload BYTES(MAX) NOT NULL, DeliverTime TIMESTAMP) PRIMARY KEY (Id)",
            Some(extra),
            Some(extra),
        ),
        (
            "CREATE QUEUE Q2 (Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Payload)",
            Some(extra),
            Some(extra),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY ()",
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 must have Primary Key with at least one key part.",
            )),
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 must have Primary Key with at least one key part.",
            )),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64 DEFAULT (1), Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id)",
            Some((
                "INVALID_ARGUMENT",
                "Queue columns do not support DEFAULT, IDENTITY, or GENERATED attributes.",
            )),
            Some((
                "INVALID_ARGUMENT",
                "Column default values cannot be defined for queue.",
            )),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Nope)",
            Some((
                "FAILED_PRECONDITION",
                "Queue Q2 references nonexistent key column Nope.",
            )),
            Some((
                "FAILED_PRECONDITION",
                "Queue Q2 references nonexistent key column Nope.",
            )),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, Payload BYTES(MAX) NOT NULL, Id STRING(MAX)) PRIMARY KEY (Id)",
            Some(("FAILED_PRECONDITION", "Duplicate column name Q2.Id.")),
            Some(("FAILED_PRECONDITION", "Duplicate column name Q2.Id.")),
        ),
        (
            "CREATE QUEUE Q2 (Id INT64, Payload JSON NOT NULL) PRIMARY KEY (Id), OPTIONS (receive_mode = 'PUSH')",
            Some((
                "INVALID_ARGUMENT",
                "Queue Q2 has invalid receive_mode option: PUSH. Must be one of [PULL].",
            )),
            Some((
                "FAILED_PRECONDITION",
                "Queue Q2 has invalid receive_mode option: PUSH. Must be one of [PULL].",
            )),
        ),
        (
            "ALTER QUEUE Q SET OPTIONS (per_placement_tvf = true)",
            None,
            Some((
                "FAILED_PRECONDITION",
                "Queue Q has invalid per_placement_tvf option. per_placement_tvf is not supported yet.",
            )),
        ),
        (
            "ALTER QUEUE Q SET OPTIONS (pubsub_topic = 'projects/x/topics/y')",
            None,
            Some(("INVALID_ARGUMENT", "")),
        ),
    ]);
}

#[test]
fn queue_names_and_lookups() {
    let table_q = Some(("NOT_FOUND", "Table not found: Q"));
    let queue_a = Some(("NOT_FOUND", "Queue not found: A"));
    check(&[
        (
            "CREATE QUEUE A (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id)",
            Some(("FAILED_PRECONDITION", "Duplicate name in schema: A.")),
            Some(("FAILED_PRECONDITION", "Duplicate name in schema: A.")),
        ),
        (
            "CREATE QUEUE Q (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id)",
            Some(DUP_Q),
            Some(DUP_Q),
        ),
        (
            "CREATE QUEUE IF NOT EXISTS Q (Id INT64, Payload STRING(MAX) NOT NULL) PRIMARY KEY (Id)",
            None,
            None,
        ),
        (
            "CREATE TABLE Q (K INT64) PRIMARY KEY (K)",
            Some(DUP_Q),
            Some(DUP_Q),
        ),
        ("CREATE INDEX Q ON A (V)", Some(DUP_Q), Some(DUP_Q)),
        (
            "CREATE QUEUE s.Q2 (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id)",
            Some((
                "UNIMPLEMENTED",
                "Queue not yet supported in named schema: s.Q2.",
            )),
            Some(("INVALID_ARGUMENT", "queue name not valid: s.Q2.")),
        ),
        ("ALTER TABLE Q ADD COLUMN X INT64", table_q, table_q),
        ("DROP TABLE Q", table_q, table_q),
        ("CREATE INDEX QI ON Q (Payload)", table_q, table_q),
        (
            "ALTER TABLE A ADD CONSTRAINT FK FOREIGN KEY (K) REFERENCES Q (Id)",
            table_q,
            table_q,
        ),
        (
            "CREATE TABLE C (Id INT64 NOT NULL) PRIMARY KEY (Id), INTERLEAVE IN PARENT Q",
            table_q,
            table_q,
        ),
        ("DROP QUEUE A", queue_a, queue_a),
        (
            "ALTER QUEUE A SET OPTIONS (disable_send = true)",
            queue_a,
            queue_a,
        ),
        ("DROP QUEUE IF EXISTS Nope", None, None),
        ("DROP QUEUE Q", None, None),
    ]);
    // Production says "not valid" for a schema that doesn't exist, UNIMPLEMENTED otherwise.
    for (compat, want) in [
        (true, "Queue not yet supported in named schema: s.Q2."),
        (false, "queue not yet supported in named schema: s.Q2."),
    ] {
        let mut s = schema(&["CREATE SCHEMA s"], compat);
        let sql = "CREATE QUEUE s.Q2 (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id)";
        let got = kind(&apply(&mut s, sql, compat).unwrap_err());
        assert_eq!(got, ("UNIMPLEMENTED", want.to_string()), "compat {compat}");
    }
}

#[test]
fn queue_parse_errors() {
    let unknown = |compat| {
        let what = if compat { " in Queue Options" } else { "" };
        format!(
            "Error parsing Spanner DDL statement: ALTER QUEUE Q SET OPTIONS (foo = 1) : Option: foo is unknown{what}."
        )
    };
    for compat in [true, false] {
        let e = parse("ALTER QUEUE Q SET OPTIONS (foo = 1)", compat).unwrap_err();
        assert_eq!(kind(&e), ("INVALID_ARGUMENT", unknown(compat)));
        let e = parse("ALTER QUEUE Q SET OPTIONS (disable_send = 'yes')", compat).unwrap_err();
        let supported = if compat {
            "booleans and NULL"
        } else {
            "true, false, and null"
        };
        assert_eq!(
            kind(&e).1,
            format!(
                "Error parsing Spanner DDL statement: ALTER QUEUE Q SET OPTIONS (disable_send = 'yes') : Unexpected value for option: disable_send. Supported option values are {supported}."
            )
        );
        let sql = "CREATE QUEUE Q2 (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id) OPTIONS (receive_mode = 'PULL')";
        assert_eq!(
            kind(&parse(sql, compat).unwrap_err()).1,
            format!(
                "Error parsing Spanner DDL statement: {sql} : Syntax error on line 1, column 74: Expecting 'EOF' but found 'OPTIONS'"
            )
        );
    }
}

#[test]
fn queue_options_ttl_and_interleave() {
    for compat in [true, false] {
        let mut s = schema(
            &[
                "CREATE QUEUE Q2 (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id), OPTIONS (receive_mode = 'PULL', disable_send = false, disable_delivery = true)",
            ],
            compat,
        );
        apply(
            &mut s,
            "ALTER QUEUE Q2 SET OPTIONS (disable_send = true, disable_delivery = NULL)",
            compat,
        )
        .unwrap();
        let q2 = s.queue("Q2").unwrap();
        assert_eq!(
            q2.queue.as_deref().unwrap(),
            [
                ("receive_mode".into(), "'PULL'".into()),
                ("disable_send".into(), "true".into())
            ]
        );
        assert_eq!(q2.deliver_time().unwrap().name, DELIVER_TIME_COLUMN);
        assert_eq!(q2.ddl_columns().len(), 2);

        let mut s = schema(
            &[
                "CREATE QUEUE Q2 (Ts TIMESTAMP NOT NULL, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Ts), ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 3 DAY))",
            ],
            compat,
        );
        let err = |s: &mut Schema, sql| kind(&apply(s, sql, compat).unwrap_err());
        assert_eq!(
            err(
                &mut s,
                "ALTER QUEUE Q2 ADD ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 5 DAY))"
            )
            .1,
            "Cannot create ROW DELETION POLICY because there is already one on column named Ts in table Q2."
        );
        apply(
            &mut s,
            "ALTER QUEUE Q2 REPLACE ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 5 DAY))",
            compat,
        )
        .unwrap();
        apply(&mut s, "ALTER QUEUE Q2 DROP ROW DELETION POLICY", compat).unwrap();
        assert_eq!(
            err(&mut s, "ALTER QUEUE Q2 DROP ROW DELETION POLICY"),
            (
                "INVALID_ARGUMENT",
                "ROW DELETION POLICY does not exist on table Q2.".into()
            )
        );
        assert_eq!(
            err(&mut s, "ALTER QUEUE Q ADD ROW DELETION POLICY (OLDER_THAN(DeliverTime, INTERVAL 1 DAY))"),
            (
                "INVALID_ARGUMENT",
                "Cannot create ROW DELETION POLICY because there is no column named DeliverTime in table Q.".into()
            )
        );

        let mut s = schema(
            &[
                "CREATE QUEUE Q2 (K INT64 NOT NULL, Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (K, Id), INTERLEAVE IN PARENT A",
                "CREATE QUEUE Q3 (K INT64 NOT NULL, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (K), INTERLEAVE IN PARENT A ON DELETE CASCADE",
            ],
            compat,
        );
        apply(&mut s, "ALTER QUEUE Q2 SET ON DELETE CASCADE", compat).unwrap();
        assert_eq!(
            err(&mut s, "ALTER QUEUE Q SET ON DELETE CASCADE"),
            if compat {
                (
                    "INVALID_ARGUMENT",
                    "Cannot SET ON DELETE on table Q that does not have an INTERLEAVE clause."
                        .into(),
                )
            } else {
                (
                    "FAILED_PRECONDITION",
                    "Cannot SET ON DELETE on queue Q that does not have an INTERLEAVE clause."
                        .into(),
                )
            }
        );
        apply(
            &mut s,
            "ALTER QUEUE Q2 SET INTERLEAVE IN PARENT A ON DELETE NO ACTION",
            compat,
        )
        .unwrap();
        let sep = if compat { "," } else { ", " };
        assert_eq!(
            err(&mut s, "DROP TABLE A"),
            (
                "FAILED_PRECONDITION",
                format!("Cannot drop table A with interleaved queues: Q2{sep}Q3.")
            )
        );
        assert_eq!(
            err(
                &mut s,
                "CREATE QUEUE Q4 (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id), INTERLEAVE IN PARENT A"
            ),
            (
                "FAILED_PRECONDITION",
                "Queue Q4 does not reference parent key column K.".into()
            )
        );
        assert_eq!(
            err(
                &mut s,
                "CREATE QUEUE Q4 (K INT64 NOT NULL, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (K), INTERLEAVE IN PARENT Nope"
            ),
            ("NOT_FOUND", "Table not found: Nope".into())
        );
        let in_table = "CREATE QUEUE Q4 (K INT64 NOT NULL, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (K), INTERLEAVE IN A";
        if compat {
            assert_eq!(
                err(&mut s, in_table),
                ("INTERNAL", "Queues do not support INTERLEAVE IN.".into())
            );
        } else {
            apply(&mut s, in_table, compat).unwrap();
        }
    }
}

#[test]
fn queues_print_in_each_form() {
    let extra = [
        "CREATE QUEUE AQ (Id INT64, Payload BYTES(MAX) NOT NULL) PRIMARY KEY (Id), OPTIONS (receive_mode = 'PULL', disable_send = false, disable_delivery = true)",
        "CREATE TABLE B (K INT64) PRIMARY KEY (K)",
        "CREATE QUEUE Z (K INT64 NOT NULL, Payload BYTES(MAX) NOT NULL HIDDEN) PRIMARY KEY (K), INTERLEAVE IN PARENT A",
        "CREATE QUEUE Q2 (Ts TIMESTAMP NOT NULL OPTIONS (allow_commit_timestamp = true), Payload JSON NOT NULL) PRIMARY KEY (Ts DESC), ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 3 DAY))",
    ];
    let emulator = schema(&extra, true);
    assert_eq!(
        emulator.to_ddl_emulator_compat(),
        [
            "CREATE TABLE A (\n  K INT64 NOT NULL,\n  V STRING(MAX),\n) PRIMARY KEY(K)",
            "CREATE TABLE B (\n  K INT64,\n) PRIMARY KEY(K)",
            "CREATE QUEUE Q (\n  Id INT64,\n  Payload BYTES(MAX) NOT NULL,\n) PRIMARY KEY(Id)",
            "CREATE QUEUE AQ (\n  Id INT64,\n  Payload BYTES(MAX) NOT NULL,\n) PRIMARY KEY(Id), OPTIONS ( receive_mode = 'PULL', disable_send = false, disable_delivery = true )",
            "CREATE QUEUE Z (\n  K INT64 NOT NULL,\n  Payload BYTES(MAX) NOT NULL,\n) PRIMARY KEY(K),\n  INTERLEAVE IN PARENT A ON DELETE NO ACTION",
            "CREATE QUEUE Q2 (\n  Ts TIMESTAMP NOT NULL OPTIONS (\n    allow_commit_timestamp = true\n  ),\n  Payload JSON NOT NULL,\n) PRIMARY KEY(Ts DESC), ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 3 DAY))",
        ]
    );
    let production = schema(&extra, false);
    assert_eq!(
        production.to_ddl(),
        [
            "CREATE TABLE A (\n  K INT64 NOT NULL,\n  V STRING(MAX),\n) PRIMARY KEY(K)",
            "CREATE QUEUE Z (\n  K INT64 NOT NULL,\n  Payload BYTES(MAX) NOT NULL HIDDEN,\n) PRIMARY KEY(K),\n  INTERLEAVE IN PARENT A ON DELETE NO ACTION",
            "CREATE TABLE B (\n  K INT64,\n) PRIMARY KEY(K)",
            "CREATE QUEUE AQ (\n  Id INT64,\n  Payload BYTES(MAX) NOT NULL,\n) PRIMARY KEY(Id), OPTIONS (\n  disable_send = false,\n  disable_delivery = true,\n  receive_mode = 'PULL'\n)",
            "CREATE QUEUE Q (\n  Id INT64,\n  Payload BYTES(MAX) NOT NULL,\n) PRIMARY KEY(Id)",
            "CREATE QUEUE Q2 (\n  Ts TIMESTAMP NOT NULL OPTIONS (\n    allow_commit_timestamp = true\n  ),\n  Payload JSON NOT NULL,\n) PRIMARY KEY(Ts DESC), ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 3 DAY))",
        ]
    );
    // Snapshots replay through production's grammar under --emulator-compat.
    for s in [&emulator, &production] {
        let mut restored = Schema::default();
        for sql in s.to_ddl_snapshot() {
            restored
                .apply_emulator_compat(&parse_statement(&sql).unwrap())
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        assert_eq!(restored.to_ddl_snapshot(), emulator.to_ddl_snapshot());
        assert_eq!(
            restored.to_ddl_emulator_compat(),
            emulator.to_ddl_emulator_compat()
        );
        let q = |s: &Schema| s.queue("AQ").cloned();
        assert_eq!(q(&restored), q(&emulator));
    }
    // Statements print back to themselves.
    for sql in [
        "CREATE QUEUE IF NOT EXISTS Q2 (\n  Id INT64,\n  Payload BYTES(MAX) NOT NULL,\n) PRIMARY KEY(Id), OPTIONS ( disable_send = true )",
        "ALTER QUEUE Q SET OPTIONS (disable_send = true)",
        "ALTER QUEUE Q SET ON DELETE CASCADE",
        "ALTER QUEUE Q SET INTERLEAVE IN PARENT A ON DELETE NO ACTION",
        "ALTER QUEUE Q ADD ROW DELETION POLICY (OLDER_THAN(Ts, INTERVAL 3 DAY))",
        "ALTER QUEUE Q DROP ROW DELETION POLICY",
        "DROP QUEUE IF EXISTS Q",
        "CREATE PLACEMENT p OPTIONS ( instance_partition = 'p1' )",
        "ALTER PLACEMENT p SET OPTIONS (default_leader = NULL)",
        "DROP PLACEMENT p",
    ] {
        assert_eq!(print_statement(&parse_statement(sql).unwrap()), sql);
    }
}

#[test]
fn placements() {
    let p = |sql: &str| format!("Error parsing Spanner DDL statement: {sql} : ");
    for compat in [true, false] {
        let err = |sql: &str| kind(&parse(sql, compat).unwrap_err()).1;
        let sql = "CREATE PLACEMENT p";
        assert_eq!(
            err(sql),
            p(sql) + "CREATE PLACEMENT statements require option `instance_partition` to be set"
        );
        let sql = "CREATE PLACEMENT p OPTIONS (foo = 'x')";
        assert_eq!(
            err(sql),
            if compat {
                format!(
                    "Errors parsing Spanner DDL statement: {sql} has errors: -Option: foo is unknown. -CREATE PLACEMENT statements require option `instance_partition` to be set"
                )
            } else {
                "Errors parsing Spanner DDL statement: CREATE PLACEMENT p OPTIONS (foo = \\'x\\') : Option: foo is unknown.\\nCREATE PLACEMENT statements require option `instance_partition` to be set".into()
            }
        );
        let sql = "CREATE PLACEMENT p OPTIONS (instance_partition = 'default', foo = 'x')";
        assert_eq!(err(sql), p(sql) + "Option: foo is unknown.");
        let sql = "CREATE PLACEMENT p OPTIONS (instance_partition = '')";
        assert_eq!(
            err(sql),
            p(sql)
                + if compat {
                    "Error on line 1, column 50: Cannot parse string literal: ''"
                } else {
                    "Empty string is an invalid value for instance_partition. If you'd like to clear a previously set value, use NULL."
                }
        );
        let sql =
            "CREATE PLACEMENT p OPTIONS (instance_partition = 'default', default_leader = '')";
        assert_eq!(
            err(sql),
            p(sql)
                + if compat {
                    "Invalid string literal: ''"
                } else {
                    "Empty string is an invalid value for default_leader. If you'd like to clear a previously set value, use NULL."
                }
        );
        let sql = "CREATE PLACEMENT p OPTIONS (instance_partition = NULL)";
        assert_eq!(
            err(sql),
            p(sql) + "Placements must have a non-NULL instance_partition."
        );
        let sql = "CREATE PLACEMENT p OPTIONS (instance_partition = 5)";
        assert_eq!(
            err(sql),
            p(sql)
                + "Unexpected value for option: instance_partition. Supported option values are strings and NULL."
        );
        let sql = "CREATE PLACEMENT p OPTIONS (instance_partition = 'default', instance_partition = 'default')";
        assert_eq!(err(sql), p(sql) + "Duplicate option: instance_partition");
        let sql = "CREATE PLACEMENT default OPTIONS (instance_partition = 'default')";
        assert_eq!(
            err(sql),
            p(sql)
                + "Syntax error on line 1, column 18: Encountered 'default' while parsing: identifier"
        );
        let sql = "ALTER PLACEMENT p OPTIONS (instance_partition = 'default')";
        assert_eq!(
            err(sql),
            p(sql) + "Syntax error on line 1, column 19: Expecting 'EOF' but found 'OPTIONS'"
        );
    }

    let ok = None;
    let dup_pa = Some(("FAILED_PRECONDITION", "Duplicate name in schema: pa."));
    for (sql, emulator, production) in [
        (
            "CREATE PLACEMENT pa OPTIONS (instance_partition = 'default')",
            dup_pa,
            dup_pa,
        ),
        (
            "CREATE PLACEMENT IF NOT EXISTS pa OPTIONS (instance_partition = 'default')",
            dup_pa,
            dup_pa,
        ),
        ("CREATE TABLE pa (K INT64) PRIMARY KEY (K)", dup_pa, dup_pa),
        (
            "CREATE PLACEMENT p OPTIONS (instance_partition = 'p1')",
            ok,
            Some((
                "NOT_FOUND",
                "Instance partition not found: projects/p/instances/i/instancePartitions/p1",
            )),
        ),
        (
            "CREATE PLACEMENT s.p OPTIONS (instance_partition = 'default')",
            Some((
                "UNIMPLEMENTED",
                "Placement not yet supported in named schema: s.p.",
            )),
            Some(("INVALID_ARGUMENT", "placement name not valid: s.p.")),
        ),
        (
            "CREATE PLACEMENT `default` OPTIONS (instance_partition = 'default')",
            ok,
            Some((
                "INVALID_ARGUMENT",
                "'default' is reserved and cannot be used as a placement name.",
            )),
        ),
        (
            "ALTER PLACEMENT pa SET OPTIONS (instance_partition = 'default')",
            ok,
            Some((
                "UNIMPLEMENTED",
                "The ALTER PLACEMENT statement is currently not supported.",
            )),
        ),
        (
            "ALTER PLACEMENT IF EXISTS q SET OPTIONS (instance_partition = 'default')",
            Some(("NOT_FOUND", "Placement not found: q")),
            Some((
                "UNIMPLEMENTED",
                "The ALTER PLACEMENT statement is currently not supported.",
            )),
        ),
        (
            "DROP PLACEMENT IF EXISTS p",
            Some(("NOT_FOUND", "Placement not found: p")),
            Some(("NOT_FOUND", "Placement 'p' not found.")),
        ),
        (
            "DROP PLACEMENT `default`",
            Some(("NOT_FOUND", "Placement not found: default")),
            Some((
                "UNIMPLEMENTED",
                "The DROP PLACEMENT statement is not supported for the \"default\" placement.",
            )),
        ),
        ("DROP PLACEMENT pa", ok, ok),
    ] {
        for (compat, want) in [(true, emulator), (false, production)] {
            let mut s = schema(
                &["CREATE PLACEMENT pa OPTIONS (instance_partition = 'default')"],
                compat,
            );
            let got = apply(&mut s, sql, compat).err().map(|e| kind(&e));
            assert_eq!(
                got,
                want.map(|(c, m)| (c, m.to_string())),
                "{sql} (compat {compat})"
            );
        }
    }

    // The emulator takes a placement named like a table, then refuses every later batch when
    // it starts.
    let mut s = schema(&[], true);
    s.check_placement_clashes().unwrap();
    apply(
        &mut s,
        "CREATE PLACEMENT A OPTIONS (instance_partition = 'default')",
        true,
    )
    .unwrap();
    apply(&mut s, "CREATE TABLE T2 (K INT64) PRIMARY KEY (K)", true).unwrap();
    let e = s.check_placement_clashes().unwrap_err();
    assert_eq!(
        kind(&e),
        ("FAILED_PRECONDITION", "Duplicate name in schema: A.".into())
    );
    let mut s = schema(&[], false);
    let e = apply(
        &mut s,
        "CREATE PLACEMENT A OPTIONS (instance_partition = 'default')",
        false,
    )
    .unwrap_err();
    assert_eq!(
        kind(&e),
        ("FAILED_PRECONDITION", "Duplicate name in schema: A.".into())
    );
}

#[test]
fn placements_print_in_each_form() {
    let extra = [
        "CREATE SCHEMA s",
        "CREATE SEQUENCE Seq OPTIONS (sequence_kind = 'bit_reversed_positive')",
        "CREATE PLACEMENT pz OPTIONS (instance_partition = 'default')",
        "CREATE PLACEMENT pa OPTIONS (instance_partition = 'default', default_leader = 'us-east1')",
    ];
    let mut emulator = schema(&extra, true);
    let table = "CREATE TABLE A (\n  K INT64 NOT NULL,\n  V STRING(MAX),\n) PRIMARY KEY(K)";
    let queue = "CREATE QUEUE Q (\n  Id INT64,\n  Payload BYTES(MAX) NOT NULL,\n) PRIMARY KEY(Id)";
    assert_eq!(
        emulator.to_ddl_emulator_compat(),
        [
            "CREATE SCHEMA s",
            "CREATE PLACEMENT pz OPTIONS ( instance_partition = 'default' )",
            "CREATE PLACEMENT pa OPTIONS ( instance_partition = 'default', default_leader = 'us-east1' )",
            "CREATE SEQUENCE Seq OPTIONS (\n  sequence_kind = 'bit_reversed_positive')",
            table,
            queue,
        ]
    );
    let production = schema(&extra, false);
    assert_eq!(
        production.to_ddl(),
        [
            "CREATE PLACEMENT pa OPTIONS (\n  instance_partition = 'default',\n  default_leader = 'us-east1'\n)",
            "CREATE PLACEMENT pz OPTIONS (\n  instance_partition = 'default'\n)",
            "CREATE SCHEMA s",
            "CREATE SEQUENCE Seq OPTIONS (\n  sequence_kind = 'bit_reversed_positive'\n)",
            table,
            queue,
        ]
    );
    // The emulator's ALTER replaces the option list, NULLs included.
    apply(
        &mut emulator,
        "ALTER PLACEMENT pz SET OPTIONS (default_leader = NULL)",
        true,
    )
    .unwrap();
    assert_eq!(
        emulator.to_ddl_emulator_compat()[1],
        "CREATE PLACEMENT pz OPTIONS ( default_leader = NULL )"
    );
    let mut restored = Schema::default();
    for sql in emulator.to_ddl_snapshot() {
        restored
            .apply_emulator_compat(&parse_statement(&sql).unwrap())
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert_eq!(restored.placements, emulator.placements);
    apply(&mut emulator, "DROP PLACEMENT pz", true).unwrap();
    assert_eq!(emulator.placements.len(), 1);
}
