//! `ALTER DATABASE SET OPTIONS` names and values, in production mode (Cloud Spanner's errors) and
//! the emulator's (`conformance/cases/ddl/database_options.case`).

use spanbolt_ddl::{DdlError, Schema, parse_statement, parse_statement_emulator_compat};

type Outcome<'a> = (&'a str, &'a str);

/// The outcome of `sql` on an empty schema: `("ok", "")`, or the error's kind and message.
fn outcome(compat: bool, sql: &str) -> (&'static str, String) {
    outcome_after(compat, &[], sql)
}

/// [`outcome`] on the schema `setup` builds.
fn outcome_after(compat: bool, setup: &[&str], sql: &str) -> (&'static str, String) {
    let mut s = Schema::default();
    for stmt in setup {
        let parsed = parse_statement(stmt).expect("setup parses");
        if compat {
            s.apply_emulator_compat(&parsed)
        } else {
            s.apply(&parsed)
        }
        .expect("setup applies");
    }
    let applied = if compat {
        parse_statement_emulator_compat(sql).and_then(|st| s.apply_emulator_compat(&st))
    } else {
        parse_statement(sql).and_then(|st| s.apply(&st))
    };
    match applied {
        Ok(()) => ("ok", String::new()),
        Err(DdlError::Syntax(m)) => ("Inv", m),
        Err(DdlError::Precondition(m)) => ("Pre", m),
        Err(e) => ("other", e.to_string()),
    }
}

/// Checks each `(statement, production, emulator)`.
fn check_modes(cases: &[(&str, Outcome, Outcome)]) {
    for (sql, prod, compat) in cases {
        let got = outcome(false, sql);
        assert_eq!((got.0, got.1.as_str()), *prod, "production: {sql}");
        let got = outcome(true, sql);
        assert_eq!((got.0, got.1.as_str()), *compat, "emulator: {sql}");
    }
}

#[test]
fn database_options_follow_the_mode() {
    let unknown = |stmt: &str, option: &str| {
        format!("Error parsing Spanner DDL statement: {stmt} : Option: {option} is unknown.")
    };
    let a = "ALTER DATABASE d SET OPTIONS (no_such_option = 1)";
    let b = "ALTER DATABASE d SET OPTIONS (optimizer_version = '6')";
    let c = "ALTER DATABASE d SET OPTIONS (optimizer_version = 6)";
    let d = "ALTER DATABASE d SET OPTIONS (enable_key_visualizer = 'yes')";
    let (ua, ub, uc, ud) = (
        unknown(a, "no_such_option"),
        unknown(b, "optimizer_version"),
        unknown(c, "optimizer_version"),
        unknown(d, "enable_key_visualizer"),
    );
    let vb = format!(
        "Error parsing Spanner DDL statement: {b} : Unexpected value for option: optimizer_version. Supported option values are integers and NULL."
    );
    let vd = format!(
        "Error parsing Spanner DDL statement: {d} : Unexpected value for option: enable_key_visualizer. Supported option values are bool and NULL."
    );
    #[rustfmt::skip]
    check_modes(&[
        (
            "ALTER DATABASE d SET OPTIONS (default_sequence_kind = 'nope')",
            ("Pre", "Database has invalid default_sequence_kind option: \"nope\". The value of default_sequence_kind option is incorrect."),
            ("Pre", "Invalid Sequence Kind: nope."),
        ),
        ("ALTER DATABASE d SET OPTIONS (default_sequence_kind = 'bit_reversed_positive')", ("ok", ""), ("ok", "")),
        (a, ("Inv", &ua), ("Inv", &ua)),
        (b, ("Inv", &vb), ("Inv", &ub)),
        (c, ("ok", ""), ("Inv", &uc)),
        (d, ("Inv", &vd), ("Inv", &ud)),
        ("ALTER DATABASE d SET OPTIONS (enable_key_visualizer = true)", ("ok", ""), ("Inv", &unknown("ALTER DATABASE d SET OPTIONS (enable_key_visualizer = true)", "enable_key_visualizer"))),
    ]);
}

#[test]
fn optimizer_values_out_of_range_have_no_message_in_production() {
    for (value, ok) in [
        ("1", true),
        ("9", true),
        ("NULL", true),
        ("10", false),
        ("0", false),
        ("-1", false),
    ] {
        let sql = format!("ALTER DATABASE d SET OPTIONS (optimizer_version = {value})");
        let want = if ok { "ok" } else { "Inv" };
        assert_eq!(outcome(false, &sql), (want, String::new()), "{sql}");
    }
    let empty = "ALTER DATABASE d SET OPTIONS (optimizer_statistics_package = '')";
    assert_eq!(outcome(false, empty), ("Inv", String::new()));
    let null = "ALTER DATABASE d SET OPTIONS (optimizer_statistics_package = NULL)";
    assert_eq!(outcome(false, null), ("ok", String::new()));
    let named = "ALTER DATABASE d SET OPTIONS (optimizer_statistics_package = 'p1')";
    assert_eq!(
        outcome(false, named),
        ("Pre", "Optimizer statistics package not found: p1.".into())
    );
}

#[test]
fn time_zone_must_name_a_zone_and_stay_once_there_are_tables() {
    let set = |z: &str| format!("ALTER DATABASE d SET OPTIONS (default_time_zone = {z})");
    let table = "CREATE TABLE A (K INT64 NOT NULL) PRIMARY KEY (K)";
    let fixed = "The 'default_time_zone' database option cannot be changed on a database with user defined tables.";
    let oslo = set("'Europe/Oslo'");
    // An empty database.
    assert_eq!(outcome(false, &oslo), ("ok", String::new()));
    assert_eq!(
        outcome(false, &set("'europe/oslo'")),
        (
            "Pre",
            "Database has invalid default_time_zone option: europe/oslo. Invalid time zone name."
                .into()
        )
    );
    assert_eq!(
        outcome(true, &set("'No/Such_Zone'")),
        (
            "Pre",
            "Database has invalid default_time_zone option. Invalid time zone name: No/Such_Zone"
                .into()
        )
    );
    assert_eq!(
        outcome(false, &set("''")),
        (
            "Pre",
            "Database has invalid default_time_zone option. Invalid time zone name.".into()
        )
    );
    let parse_error = format!(
        "Error parsing Spanner DDL statement: {} : Invalid string literal: ''",
        set("''")
    );
    assert_eq!(outcome(true, &set("''")), ("Inv", parse_error));
    // With a table: production refuses only a change, the emulator any value.
    let with_oslo = [oslo.as_str(), table];
    for (setup, sql, prod) in [
        (&[table][..], oslo.as_str(), false),
        (&[table][..], set("NULL").as_str(), true),
        (&with_oslo[..], oslo.as_str(), true),
        (&with_oslo[..], set("NULL").as_str(), false),
    ] {
        let want = |ok: bool| {
            if ok {
                ("ok", String::new())
            } else {
                ("Pre", fixed.into())
            }
        };
        assert_eq!(
            outcome_after(false, setup, sql),
            want(prod),
            "{setup:?} {sql}"
        );
        assert_eq!(
            outcome_after(true, setup, sql),
            want(false),
            "{setup:?} {sql}"
        );
    }
}

#[test]
fn sequence_options_are_checked_in_both_modes() {
    let err = |sql: &str, what: &str| {
        (
            "Inv",
            format!("Error parsing Spanner DDL statement: {sql} : {what}"),
        )
    };
    let kind = "CREATE SEQUENCE S OPTIONS (sequence_kind = 'BIT_REVERSED_POSITIVE')";
    let option = "ALTER SEQUENCE S SET OPTIONS (no_such_option = 1)";
    let ok = "CREATE SEQUENCE S OPTIONS (sequence_kind = 'bit_reversed_positive', skip_range_min = 1, skip_range_max = 10, start_with_counter = 5)";
    for compat in [false, true] {
        let got = outcome(compat, kind);
        assert_eq!(
            (got.0, got.1),
            err(kind, "Unsupported sequence kind: BIT_REVERSED_POSITIVE")
        );
        let got = outcome(compat, option);
        assert_eq!(
            (got.0, got.1),
            err(option, "Option: no_such_option is unknown.")
        );
        assert_eq!(outcome(compat, ok), ("ok", String::new()));
    }
    let both = "CREATE SEQUENCE S OPTIONS (no_such_option = 1, sequence_kind = 'no_such_kind')";
    assert_eq!(
        outcome(true, both).1,
        format!(
            "Errors parsing Spanner DDL statement: {both} has errors: -Option: no_such_option is unknown. -Unsupported sequence kind: no_such_kind"
        )
    );
    assert_eq!(
        outcome(false, both).1,
        "Errors parsing Spanner DDL statement: CREATE SEQUENCE S OPTIONS (no_such_option = 1, sequence_kind = \\'no_such_kind\\') : Option: no_such_option is unknown.\\nUnsupported sequence kind: no_such_kind"
    );
}
