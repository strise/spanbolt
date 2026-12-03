# spanner_pg in the shim (spike, #225)

The Cloud Spanner emulator's PostgreSQL translator (`third_party/spanner_pg`, "Spangres") built into
`libgooglesql_shim` against our googlesql. Throwaway: it measures the cost, it is not the design.

- `MODULE.bazel` fetches emulator 1.5.59 as the repository `spanner_emulator` and applies
  `patches/spanner_pg.patch`. googlesql gets `patches/googlesql_pg.patch` (visibility of its
  internal libraries, `googlesql_base::NoDestructor`).
- `emulator_backend/` stands in for the four `//backend` targets spanner_pg depends on: the function
  catalog (a port of the emulator's signatures, without evaluators), `QueryableTable` (primary key
  names), the UDF group names and an opaque `Schema`. Everything else in `//backend` stays out.
- `gsql_pg_analyze` (shim/googlesql_shim.h) translates one PostgreSQL statement to the same
  `AnyResolvedStatementProto` that `gsql_analyze` returns. `//:pg_analyze_test` runs one SELECT,
  errors, and concurrent translations.

Changing the patch: unpack the emulator release next to a copy, edit the copy, then
`diff -ruN a/ b/ > patches/spanner_pg.patch` from a directory where `a` is the release and `b` the
copy. During development `--override_repository=spanner_emulator=<copy>` skips the patch step.
