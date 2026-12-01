//! `ALTER DATABASE SET OPTIONS` names and values, in production mode (Cloud Spanner's errors) and
//! the emulator's (`conformance/cases/ddl/database_options.case`).

use spanbolt_ddl::{DdlError, Schema, parse_statement, parse_statement_emulator_compat};

type Outcome<'a> = (&'a str, &'a str);

/// The outcome of `sql` on an empty schema: `("ok", "")`, or the error's kind and message.
fn outcome(compat: bool, sql: &str) -> (&'static str, String) {
    let mut s = Schema::default();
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
