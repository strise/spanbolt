//! `GRANT USAGE ON SCHEMA` and its `REVOKE` in production mode (`Schema::apply`).

use spanbolt_ddl::{DdlError, Schema, parse_statement, parse_statement_emulator_compat};

const BASE: &[&str] = &[
    "CREATE SCHEMA private_persons_x",
    "CREATE TABLE private_persons_x.persons (id STRING(36) NOT NULL, col1 STRING(MAX), col2 INT64, col3 BOOL) PRIMARY KEY (id)",
    "CREATE ROLE screening_pp_reader_role",
    "CREATE ROLE r",
];

fn base() -> Schema {
    let mut s = Schema::default();
    for stmt in BASE {
        apply(&mut s, stmt).unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    s
}

fn apply(s: &mut Schema, stmt: &str) -> Result<(), DdlError> {
    s.apply(&parse_statement(stmt)?)
}

fn grants(s: &Schema) -> Vec<String> {
    s.to_ddl()
        .into_iter()
        .filter(|l| l.starts_with("GRANT "))
        .collect()
}

#[test]
fn parses_usage_on_named_and_default_schemas() {
    for stmt in [
        "GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role",
        "grant usage on schema a, b to role r1, r2",
        "GRANT USAGE ON SCHEMA DEFAULT TO ROLE r",
        "REVOKE USAGE ON SCHEMA private_persons_x FROM ROLE r",
    ] {
        parse_statement(stmt).unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
}

#[test]
fn liquibase_batch_applies_and_prints() {
    let mut s = base();
    for stmt in [
        "GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role",
        "GRANT SELECT(col1, col2) ON TABLE private_persons_x.persons TO ROLE r",
        "GRANT USAGE ON SCHEMA default TO ROLE r",
    ] {
        apply(&mut s, stmt).unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    let printed = s.to_ddl();
    let schema_at = printed
        .iter()
        .position(|l| l == "CREATE SCHEMA private_persons_x")
        .unwrap();
    let usage_at = printed
        .iter()
        .position(|l| {
            l == "GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role"
        })
        .unwrap_or_else(|| panic!("{printed:#?}"));
    assert_eq!(usage_at, schema_at + 1, "{printed:#?}");
    assert!(
        printed.contains(&"GRANT USAGE ON SCHEMA DEFAULT TO ROLE r".to_string()),
        "{printed:#?}"
    );
    assert!(
        printed.contains(
            &"GRANT SELECT(col1, col2) ON TABLE private_persons_x.persons TO ROLE r".to_string()
        ),
        "{printed:#?}"
    );
    // A snapshot reloads through the emulator-compat rules and prints the same.
    let mut reloaded = Schema::default();
    for stmt in &printed {
        reloaded
            .apply_emulator_compat(&parse_statement(stmt).unwrap())
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    assert_eq!(reloaded.to_ddl(), printed);
}

#[test]
fn granting_twice_holds_one_grant() {
    let mut s = base();
    for _ in 0..2 {
        apply(
            &mut s,
            "GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role",
        )
        .unwrap();
    }
    assert_eq!(
        grants(&s),
        ["GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role"]
    );
}

#[test]
fn several_schemas_and_roles_print_one_grant_per_grantee() {
    let mut s = base();
    apply(&mut s, "CREATE SCHEMA other").unwrap();
    apply(
        &mut s,
        "GRANT USAGE ON SCHEMA PRIVATE_PERSONS_X, other TO ROLE screening_pp_reader_role, r",
    )
    .unwrap();
    assert_eq!(
        grants(&s),
        // Production lists schemas by name.
        [
            "GRANT USAGE ON SCHEMA other TO ROLE r",
            "GRANT USAGE ON SCHEMA other TO ROLE screening_pp_reader_role",
            "GRANT USAGE ON SCHEMA private_persons_x TO ROLE r",
            "GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role",
        ]
    );
}

#[test]
fn revoke_removes_the_grant_and_lets_the_role_drop() {
    let mut s = base();
    apply(&mut s, "GRANT USAGE ON SCHEMA private_persons_x TO ROLE r").unwrap();
    apply(&mut s, "GRANT USAGE ON SCHEMA DEFAULT TO ROLE r").unwrap();
    let err = apply(&mut s, "DROP ROLE r").unwrap_err();
    assert!(err.to_string().contains("has active privileges"), "{err}");
    apply(
        &mut s,
        "REVOKE USAGE ON SCHEMA private_persons_x FROM ROLE r",
    )
    .unwrap();
    apply(&mut s, "REVOKE USAGE ON SCHEMA default FROM ROLE r").unwrap();
    // Revoking a privilege the role doesn't hold is a no-op, as for tables.
    apply(
        &mut s,
        "REVOKE USAGE ON SCHEMA private_persons_x FROM ROLE r",
    )
    .unwrap();
    assert!(grants(&s).is_empty());
    apply(&mut s, "DROP ROLE r").unwrap();
}

#[test]
fn unknown_schema_or_role_is_refused() {
    let mut s = base();
    let err = apply(&mut s, "GRANT USAGE ON SCHEMA nope TO ROLE r").unwrap_err();
    assert!(matches!(err, DdlError::NotFound(_)), "{err:?}");
    assert_eq!(err.to_string(), "Schema `nope` not found.");
    let err = apply(
        &mut s,
        "GRANT USAGE ON SCHEMA private_persons_x TO ROLE nope",
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "Role not found: nope.");
    assert!(grants(&s).is_empty());
}

#[test]
fn a_privilege_the_object_does_not_take_is_named_as_cloud_spanner_names_it() {
    // Recorded from Cloud Spanner: `ddl/roles` case `schema_usage_edges`.
    let schema = "private_persons_x";
    let table = "private_persons_x.persons";
    for (stmt, message) in [
        (
            format!("GRANT USAGE ON TABLE {table} TO ROLE r"),
            "Cannot grant USAGE on tables.",
        ),
        (
            format!("REVOKE USAGE ON TABLE {table} FROM ROLE r"),
            "Cannot revoke USAGE on tables.",
        ),
        (
            format!("GRANT DELETE, USAGE ON TABLE {table} TO ROLE r"),
            "Cannot grant USAGE on tables.",
        ),
        (
            format!("GRANT SELECT(id), USAGE ON TABLE {table} TO ROLE r"),
            "Cannot grant USAGE on tables.",
        ),
        (
            format!("GRANT USAGE(id) ON TABLE {table} TO ROLE r"),
            "Cannot grant USAGE at column level on tables.",
        ),
        (
            format!("GRANT DELETE(id) ON TABLE {table} TO ROLE r"),
            "Cannot grant DELETE at column level on tables.",
        ),
        (
            format!("GRANT USAGE, SELECT ON SCHEMA {schema} TO ROLE r"),
            "Cannot grant SELECT on schemas.",
        ),
        (
            format!("GRANT SELECT, USAGE ON SCHEMA {schema} TO ROLE r"),
            "Cannot grant SELECT on schemas.",
        ),
        (
            format!("GRANT INSERT, SELECT ON SCHEMA {schema} TO ROLE r"),
            "Cannot grant INSERT on schemas.",
        ),
        (
            format!("REVOKE SELECT ON SCHEMA {schema} FROM ROLE r"),
            "Cannot revoke SELECT on schemas.",
        ),
        (
            format!("GRANT SELECT(id) ON SCHEMA {schema} TO ROLE r"),
            "Cannot grant SELECT on schemas.",
        ),
        (
            format!("GRANT USAGE(id) ON SCHEMA {schema} TO ROLE r"),
            "Cannot grant USAGE at column level on schemas.",
        ),
        (
            "GRANT USAGE ON VIEW v TO ROLE r".into(),
            "Cannot grant USAGE on views.",
        ),
        (
            "GRANT INSERT ON VIEW v TO ROLE r".into(),
            "Cannot grant INSERT on views.",
        ),
        (
            "GRANT INSERT, USAGE ON VIEW v TO ROLE r".into(),
            "Cannot grant INSERT on views.",
        ),
        (
            "REVOKE INSERT ON VIEW v FROM ROLE r".into(),
            "Cannot revoke INSERT on views.",
        ),
        (
            "GRANT SELECT(id) ON VIEW v TO ROLE r".into(),
            "Cannot grant SELECT at column level on views.",
        ),
        (
            "GRANT USAGE ON CHANGE STREAM c TO ROLE r".into(),
            "Cannot grant USAGE on change streams.",
        ),
        (
            "GRANT DELETE ON CHANGE STREAM c TO ROLE r".into(),
            "Cannot grant DELETE on change streams.",
        ),
        (
            "GRANT USAGE ON TABLE FUNCTION READ_c TO ROLE r".into(),
            "Cannot grant USAGE on table functions.",
        ),
        (
            "GRANT SELECT ON TABLE FUNCTION READ_c TO ROLE r".into(),
            "Cannot grant SELECT on table functions.",
        ),
    ] {
        let err = parse_statement(&stmt).expect_err(&stmt);
        assert_eq!(err.to_string(), message, "{stmt}");
    }
}

#[test]
fn default_mixes_with_named_schemas_in_one_list() {
    let mut s = base();
    apply(&mut s, "CREATE SCHEMA s2").unwrap();
    for stmt in [
        "GRANT USAGE ON SCHEMA DEFAULT, private_persons_x TO ROLE r",
        "GRANT USAGE ON SCHEMA s2, DEFAULT TO ROLE r",
        "GRANT USAGE ON SCHEMA DEFAULT, DEFAULT TO ROLE r",
        "GRANT USAGE ON SCHEMA s2, s2 TO ROLE r",
    ] {
        apply(&mut s, stmt).unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    assert_eq!(
        grants(&s),
        [
            "GRANT USAGE ON SCHEMA DEFAULT TO ROLE r",
            "GRANT USAGE ON SCHEMA private_persons_x TO ROLE r",
            "GRANT USAGE ON SCHEMA s2 TO ROLE r",
        ]
    );
}

#[test]
fn emulator_compat_accepts_privileges_the_object_does_not_take() {
    for stmt in [
        "GRANT USAGE ON TABLE t TO ROLE r",
        "GRANT USAGE, INSERT ON TABLE t TO ROLE r",
        "GRANT INSERT ON VIEW v TO ROLE r",
        "GRANT USAGE ON CHANGE STREAM c TO ROLE r",
        "GRANT SELECT ON TABLE FUNCTION READ_c TO ROLE r",
    ] {
        parse_statement_emulator_compat(stmt).unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    let err =
        parse_statement_emulator_compat("GRANT INSERT, SELECT ON SCHEMA s TO ROLE r").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Error parsing Spanner DDL statement: GRANT INSERT, SELECT ON SCHEMA s TO ROLE r : Syntax error on line 1, column 25: Encountered 'SCHEMA' while parsing: target_type"
    );
}

#[test]
fn dropping_the_schema_drops_its_usage_grants() {
    let mut s = base();
    apply(&mut s, "GRANT USAGE ON SCHEMA private_persons_x TO ROLE r").unwrap();
    apply(&mut s, "DROP TABLE private_persons_x.persons").unwrap();
    apply(&mut s, "DROP SCHEMA private_persons_x").unwrap();
    assert!(grants(&s).is_empty());
    apply(&mut s, "DROP ROLE r").unwrap();
}

#[test]
fn emulator_compat_rejects_usage_as_the_emulator_does() {
    let err = parse_statement_emulator_compat(
        "GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role",
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Error parsing Spanner DDL statement: GRANT USAGE ON SCHEMA private_persons_x TO ROLE screening_pp_reader_role : Syntax error on line 1, column 16: Encountered 'SCHEMA' while parsing: target_type"
    );
}
