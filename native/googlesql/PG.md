# The PostgreSQL dialect in the shim

`libgooglesql_shim` links the Cloud Spanner emulator's PostgreSQL translator
(`third_party/spanner_pg`, "Spangres", Apache-2.0, with PostgreSQL's parser and catalog under the
PostgreSQL License). It is always compiled in. The shim exposes it through these C entry points
(`shim/googlesql_shim.h`, implemented in `shim/pg.cc`):

| Entry point | What it does | The emulator's counterpart |
|---|---|---|
| `gsql_pg_analyze` | One PostgreSQL query or DML statement over a catalog, to the same `AnyResolvedStatementProto` that `gsql_analyze` returns. `$1` is the parameter `p1` | `AnalyzePostgreSQL`, `MapSpangresQueryErrorToSpannerError` (`backend/query/query_engine_util.cc`) |
| `gsql_pg_translate_ddl` | One PostgreSQL DDL statement to a serialized `google.spanner.emulator.backend.ddl.DDLStatement` | `ParseDDLByDialect` (`backend/schema/updater/schema_updater.cc`) |
| `gsql_pg_print_ddl` | A serialized `DDLStatementList` to PostgreSQL DDL, a JSON array of statements | `PrintDDLStatements` (`backend/schema/printer/print_ddl.cc`) |
| `gsql_pg_translate_expression` | A DEFAULT, CHECK or generated-column expression over one catalog table, to JSON `{"pg", "googlesql"}`: the deparsed PostgreSQL text the emulator stores and prints, and its GoogleSQL translation | `TranslateTableLevelExpression` (`backend/schema/updater/schema_updater.cc` via `AnalyzePostgreSQLExpression`) |
| `gsql_pg_translate_view` | A view's query over a catalog, to the same JSON | `TranslateQueryInView` (`backend/schema/updater/schema_updater.cc`) |
| `gsql_pg_function_new`, `_call`, `_free` | The emulator's evaluator for one function at one concrete signature (`pg.to_char(INT64, STRING) -> STRING`, `$add(PG.NUMERIC, PG.NUMERIC)`), then calls of it over a `ValueProto` array of arguments | The evaluators in `third_party/spanner_pg/catalog/emulator_functions.cc`, and `AddPGLambdaFunctions` (`backend/query/function_catalog.cc`) for the five that read the default time zone |

Errors carry the emulator's status codes and messages. The DDL proto is the emulator's
`backend/schema/ddl/operations.proto`; the build writes its descriptor set to
`bazel-bin/ddl_operations.fds`, the archives carry it as `bin/ddl_operations.fds`, and
`googlesql-sys` generates Rust types from it. `//:pg_test` covers the entry points through
the C ABI. `crates/googlesql-sys/tests/pg.rs` covers them through the Rust bindings, the
evaluators included.

## Where things live

- `MODULE.bazel` fetches the emulator release as the repository `spanner_emulator`, pinned next to
  googlesql, and applies `patches/spanner_pg.patch`. googlesql gets `patches/googlesql_pg.patch`.
- `patches/spanner_pg.patch`:
  - Facade targets in `third_party/spanner_pg/BUILD` between `# SPANBOLT BEGIN`/`END`:
    - `:spanbolt`: what the shim links.
    - `:spanbolt_backend_deps`: what `emulator_backend` needs from the translator.
    - `:spanbolt_ddl_descriptors`: the DDL proto.

    They are public, so the targets inside keep the emulator's visibility.
  - Points spanner_pg's `//backend` dependencies at `emulator_backend`.
  - Path fixes for running the codegen from another repository.
  - macOS support for PostgreSQL's port headers (`pg_config.h`, `strlcpy`, no `-lrt`).
  - `PG.NUMERIC` and `PG.JSONB` serialize a value as its normalized text in `string_value`, so a
    resolved AST holding a literal of either type (`1.5` is NUMERIC in PostgreSQL) serializes. The
    emulator never serializes one. Deserializing stays unsupported.
  - `PG.JSONB` orders, compares and groups (Cloud Spanner's `jsonb_cmp`) when the language
    options carry the generic entity type `SPANBOLT_PRODUCTION`, which the shim sets on a
    production catalog (`BaseFor` in `shim/googlesql_shim.cc`); otherwise it refuses all three, as
    the emulator does. The marker rides in the per-catalog language options, never in the
    process-wide function catalog. The language-free `SupportsEquality()` is true: only
    googlesql's RET_CHECKs ask it, and the IN-subquery check in `forward_expr.cc` asks the
    language-aware overload instead.
  - The emulator's function catalog maps `=`, `<>`, `<`, `<=`, `>`, `>=` over `(jsonb, jsonb)` to
    `pg.jsonb_eq` and friends. `GetFunctionAndSignature` skips a mapped signature over an
    extended type whose post-resolution constraints fail (equality or ordering in emulator mode),
    so the emulator keeps its "Postgres function ... is not supported" answer.
  - A table function in FROM may read columns of earlier FROM items (PostgreSQL's implicit
    LATERAL: `FROM t, jsonb_array_elements(t.doc -> 'a')`, `CROSS JOIN LATERAL`, `LEFT JOIN
    LATERAL ... ON true`), under the same `SPANBOLT_PRODUCTION` marker. `forward_query.cc`
    resolves the function's arguments in a scope that sees the earlier items, then
    `SpanboltLateralFunctionJoin` makes the join lateral: the TVF scan's references to the left
    side become its `parameter_list` and are correlated inside the arguments. Without the marker
    the arguments see only the outer query, and the emulator's "Column reference is unsupported
    in this context" stands.
  - `WITH ORDINALITY` on a function in FROM, under the same marker. On a table function
    (`jsonb_array_elements`) `BuildGsqlResolvedTVFScan` adds an INT64 column, named by the alias,
    to a copy of the TVF signature's result schema and to the scan's column list, so the
    validator accepts it; spanbolt's planner numbers it from 1. On a set-returning function
    planned as an ArrayScan (`jsonb_object_keys`) the scan gets an `array_offset_column` and
    `ConvertZeroBasedOffsetToOneBasedOrdinal` adds one, as for `unnest`. Without the marker the
    emulator's answers stand.
  - Cloud Spanner declares `spanner.token(text[])` and `spanner.tokenize_number(double precision,
    ...)`; the emulator has neither proc ("function ... does not exist"). The catalog textproto adds
    both signatures (oids 50021 and 50027), so `gen_pg_proc.py` gives them pg_proc entries.
    `SpanboltCloudSpannerOnlyProc` (`bootstrap_catalog.h`) names them:
    `GetProcsBySchemaAndFuncNames` finds them only under the `SPANBOLT_PRODUCTION` marker, read
    from the call's catalog adapter. `token(text[])` maps to TOKEN over ARRAY<STRING>, as in Cloud
    Spanner since 2026-W49. `tokenize_number(double precision, ...)` is `SpanboltUnmappedProc`:
    `FilterEnabledFunctionsAndSignatures` never maps it, so a call says "Postgres function ... is
    not supported", as Cloud Spanner does.
  - Cloud Spanner's `spanner.receive_<queue>` lets a call that names its arguments leave any of
    them out (`max_duration => '1s'` alone), but a positional call must give all three:
    `receive_q('1s')` does not exist. pg_proc can't say that (`pronargdefaults` counts trailing
    defaults for both kinds of call). The shim gives a production queue's receive signature the
    `context_id` `kSpanboltNamedDefaultsOnly` (`bootstrap_catalog.h`), and `FuncnameGetCandidates`
    (`namespace.c`) asks `SpanboltPositionalCallTakesDefaults` (`catalog_wrappers.cc`) before it
    fills a positional call's missing arguments from defaults.
  - Two generator changes keep PostgreSQL's server code and unused catalog data out of the shim
    (the stripped shim is about 4.4 MB smaller; "What the shim links" below):
    - `Gen_fmgrtab.pl --keep` puts only the builtins in `pg/fmgr_builtins.txt` in fmgr's table.
    - `gen_catalog_info.pl` writes only `pg_proc`'s textproto, the one `bootstrap_catalog.cc`
      reads. The others were `std::vector<std::string>`s built at startup and never read.
- `patches/googlesql_pg.patch`:
  - Opens googlesql's `googlesql_implementation` package group, which spanner_pg's internal
    dependencies need.
  - Adds `googlesql_base::NoDestructor`, which spanner_pg still uses and googlesql dropped. It is a
    subclass rather than an alias template, because clang 18 can't deduce through an alias
    template.
- `emulator_backend/` stands in for the four `//backend` targets spanner_pg depends on:
  - The function catalog: the emulator's signatures and evaluators. One instance is shared by the
    whole process. The five functions the emulator defines in `AddPGLambdaFunctions` (`pg.to_char`,
    `pg.extract`, `pg.cast_to_timestamp`, `pg.cast_to_string`, `pg.date_trunc`) have signatures
    only: their evaluators read the database's default time zone, which `gsql_pg_function_new`
    takes per function instead (`TimeZoneEvaluator` in `shim/pg.cc`). `pg.to_timestamp` takes it
    the same way: the emulator's evaluator always reads America/Los_Angeles, Cloud Spanner the
    database's zone, and the caller picks.
  - `QueryableTable`: primary key names.
  - `gsql_pg_analyze` translates over the catalog's tables plus this function catalog, as the
    emulator's engine catalog carries both. spanner_pg resolves only UDFs through it, but the
    functions it implements as a SQL rewrite (`&&`, `@>`, `<@`, array slices) are resolved over it
    with GoogleSQL's builtins.
  - A catalog whose `extra_features` carry `SPANBOLT_POSTGRESQL` puts this function catalog (and
    the types `PG.NUMERIC`, `PG.JSONB`, `PG.OID`) ahead of the builtins for `gsql_analyze`. A
    PostgreSQL database's DEFAULT, CHECK and generated expressions are stored as their GoogleSQL
    translation, which calls `pg.*` and GoogleSQL's functions over the extended types; the
    emulator analyses and evaluates it over the same catalog.
  - The UDF group names.
  - An opaque `Schema`.

  Nothing else from the emulator's `//backend` is linked.
- `net_zstd.BUILD` and `requirements.txt` repeat what the emulator's `MODULE.bazel` declares
  (zstd, and Jinja for the bootstrap catalog codegen). Its `MODULE.bazel` is not evaluated.

## What the shim links

spanner_pg links all of PostgreSQL's backend, most of its libraries `alwayslink`. That flag costs
little here, because `-dead_strip` and `--gc-sections` still drop unreferenced functions. What keeps
the server code (`access`, `commands`, `executor`, `storage`, `replication`, ...) is fmgr's table
in `fmgrtab.c`: it points at every one of PostgreSQL's ~3,000 internal functions, so that
`fmgr_info` can call any of them by OID. `pg/fmgr_builtins.py` lists the ones Spanner's PostgreSQL
dialect supports or spanner_pg reaches, in `pg/fmgr_builtins.txt` (1,474 of 2,993), and the table
keeps only those:

- `pg.*`: every function the emulator's catalog maps a GoogleSQL function to
  (`codegen/emulator_postgresql_catalog.textproto`), which is what Spanner supports;
- `type`: the input, output, send, receive, typmod and subscript functions of every type in
  `pg_type.dat` (parse analysis coerces literals through them, `array_in` calls the element type's);
- `operator`: the function behind every operator in `pg_operator.dat`;
- `support`: the btree and hash support functions in `pg_amproc.dat` (comparison, hashing, sort
  support);
- `tablesample`: the TABLESAMPLE handlers, which parse analysis calls;
- `F_`: every builtin spanner_pg's own C++ names by its `F_` constant (the evaluators'
  `CheckedOidFunctionCall*`, the translator's constants), and the ones PostgreSQL's sources call
  through `FunctionCall*`/`fmgr_info*` by constant.

The rest stay declared in `fmgroids.h` and `fmgrprotos.h`, so everything compiles unchanged, but
nothing references them and the linker drops them with whatever only they reach: the stripped
darwin shim is 4.4 MB smaller (44.6 to 40.2 MB, 15.1 to 13.5 MB gzipped), PostgreSQL's server code
2.9 to 1.0 MB and the bootstrap catalog's data 3.8 to 2.3 MB. None of the cut builtins is reachable
from SQL: the translator rejects a function or type the catalog doesn't map ("Postgres function
txid_current() is not supported", UNIMPLEMENTED) before fmgr sees it, as it did before. A call by
OID to one fails cleanly with NOT_FOUND "Unknown function or function is not a built-in"
(`builtins_linked_out_are_a_clean_error` in `crates/googlesql-sys/tests/pg.rs`, `PgFmgr` in
`shim/pg_test.cc`).

What is left of the server code (about 1 MB) is called directly from the parser and `utils`, not
through fmgr; removing it would take stubs in PostgreSQL's sources. Of the bootstrap catalog's
textproto data only `pg_proc` is used (`bootstrap_catalog_textproto.h`), so `gen_catalog_info.pl`
writes the other catalogs' textproto to `/dev/null`.

After an emulator bump, build once and regenerate the list (`python3 pg/fmgr_builtins.py`;
`--check` only compares). It reads the patched emulator sources and the generated `fmgroids.h`
and `codegen/pg_proc.dat` from the Bazel output, so build first.

## Known gaps

- GoogleSQL has no wire form for values of extended types, so the patch gives `PG.NUMERIC` and
  `PG.JSONB` one: the normalized text in `ValueProto.string_value`, with the type as
  `TYPE_EXTENDED` and `extended_type_name` `PG.NUMERIC` / `PG.JSONB`. Columns and parameters of
  `PG.NUMERIC`, `PG.JSONB` and `PG.OID` (and arrays of them) resolve to spanner_pg's own types
  (`spanbolt::pg::ExtendedType`). The Rust side keeps numeric as PostgreSQL's text
  (`crates/storage/src/pg_numeric.rs`), jsonb as normalised text (`pg_jsonb.rs`) and oid as an
  INT64 typed `PG.OID`; casts between them and the plain types are in `crates/sql/src/func_pg.rs`.
  Arithmetic, jsonb operators and the other `pg.*` functions run the emulator's evaluators through
  `gsql_pg_function_new`/`_call`, values crossing in the same text forms.
- The emulator hashes numerics by their text in GROUP BY, DISTINCT, equality joins and
  UNION/INTERSECT/EXCEPT, so `1.5` and `1.50` stay apart there; `=` and `IN` compare by value.
  `--emulator-compat` does the same (`Key::grouping` in `crates/sql/src/value_ops.rs`); Cloud
  Spanner and spanbolt's default compare by value everywhere (`pg/numeric/*_by_value`). Not copied:
  with `ORDER BY` on the grouping column the emulator merged `1.5` with `1.50` but not `0` with
  `0.0` in one probe, which no rule explains. Production refuses `count` over a numeric
  (`Postgres function count(numeric) is not supported`), and so does the default mode.
- jsonb follows the same split. Cloud Spanner orders and compares it by value with PostgreSQL's
  `jsonb_cmp` (`pg_jsonb::cmp` in `crates/storage/src/pg_jsonb.rs`: kind, then length, then
  elements; `1` = `1.0`) and refuses `count(jsonb)`. The emulator refuses ORDER BY, comparisons,
  GROUP BY and DISTINCT, groups `count(DISTINCT j)` by text, fails IN lists with OUT_OF_RANGE and
  UNION DISTINCT with an INTERNAL RET_CHECK; `--emulator-compat` returns the same
  (`pg/jsonb_compare`).
- Every translation calls `SetLatestSchema` on spanner_pg's process-wide system catalog, with the
  schema its function catalog carries. Ours carries none (`nullptr`), so concurrent translations
  against different databases don't interfere. If database state is ever needed (default time
  zone, sequences), pass it through the per-call catalog, never the function catalog. The emulator
  reads it there, outside the singleton's lock. ThreadSanitizer is clean on concurrent
  translations (#225).
- Function evaluation follows the emulator. Each evaluator opens its own PostgreSQL memory arena
  (`PGFunctionEvaluator`), freed before the call returns, and checks every PostgreSQL call, so an
  `ereport` comes back as a status. `gsql_pg_function_call` catches a `PostgresEreportException`
  as a backstop. Decoding a NUMERIC argument runs `numeric_in` in an arena of its own, as the
  emulator's `frontend/converters/values.cc` does. Some evaluators `ABSL_CHECK` their argument
  count, so `gsql_pg_function_new` refuses a count that fits none of the function's signatures.
  Values cross as `ValueProto`: PG.NUMERIC and PG.JSONB as their normalized text in
  `string_value`, PG.OID as `int64_value`.
- The first translation in a process builds PostgreSQL's bootstrap catalog, which takes ~0.4 s.
  Translations run concurrently. In the spike's measurements, 8 threads were slower than 4
  (shared state inside spanner_pg).

## Changing the patch

1. Unpack the emulator release twice, as `a/` (pristine) and `b/` (with the current patch applied:
   `patch -p1 -d b < patches/spanner_pg.patch`).
2. Edit `b/`. While iterating, `--override_repository=spanner_emulator=$PWD/b` skips the
   fetch-and-patch step.
3. From the directory holding `a` and `b`, regenerate the patch without timestamps:
   `diff -ruN a b | perl -pe 's/^(---|\+\+\+) (\S+)\t.*$/$1 $2/' > patches/spanner_pg.patch`.

Bumping the emulator release: `docs/building.md`.
