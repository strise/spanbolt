# spanbolt-conformance

Differential conformance harness. Cases live as plain text under `conformance/cases/**/*.case`.
Expectations are **recorded from Google's official emulator** (`record`), then any endpoint speaking
the Spanner gRPC API is checked against them (`check`).

## Commands

```bash
# 1. Start the oracle (official emulator) and record expectations into the case files.
docker rm -f sb-conf-oracle; docker run -d --name sb-conf-oracle -p 19210:9010 gcr.io/cloud-spanner-emulator/emulator:1.5.59
cargo run --release -p spanbolt-conformance -- record --target 127.0.0.1:19210
docker rm -f sb-conf-oracle

# 2. Start spanbolt and check it against the recorded expectations.
cargo run --release -p spanbolt -- --host-port 127.0.0.1:19220 &
cargo run --release -p spanbolt-conformance -- check --target 127.0.0.1:19220 \
  --junit target/conformance/junit.xml --json target/conformance/summary.json

# Useful flags (both modes)
#   --cases <dir>           case root (default: conformance/cases)
#   --filter <substr>       only cases whose name contains <substr> (repeatable)
#   --tag <tag>             only cases with this tag (repeatable)
#   --jobs <n>              parallel cases (default 8)
# check only
#   --unimplemented fail    count UNIMPLEMENTED as a failure (default: skip; always reported separately)
#   -v                      print every diff and every UNIMPLEMENTED case, not just the first 40 failures
#   --baseline <dir>        compare with a baseline (below); the exit status then reports regressions and cases the baseline lacks
#   --update-baseline       write the run's statuses into --baseline after comparing
```

### Real Cloud Spanner (`--oracle spanner`)

```bash
cargo run --release -p spanbolt-conformance -- record --oracle spanner \
  --spanner-project <project> --spanner-instance <instance> \
  --tag search --jobs 6 --report target/conformance/spanner-vs-emulator.md
cargo run --release -p spanbolt-conformance -- check --oracle spanner --target 127.0.0.1:19220
cargo run --release -p spanbolt-conformance -- diff-oracles     # offline: where Spanner and the emulator disagree
```

`record --oracle spanner` connects to `spanner.googleapis.com` with the application-default
credentials (`gcloud auth application-default print-access-token`).
`SPANBOLT_ORACLE_CREDENTIALS=gcloud` uses the gcloud CLI login instead (`gcloud config
config-helper --force-auth-refresh`, which also prints the token's expiry), so with `CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT` set a run acts as a service
account on the engineer's everyday login rather than needing an application-default login of its own.
The token is replaced 15 minutes before it expires, judged by the wall clock so that a machine
that slept mid-run still refreshes on waking (an application-default token is taken to last an
hour), and a case whose setup or steps come back UNAUTHENTICATED runs again, once, with a new
token. A case with a step that came back `CANCELLED: operation was canceled` (the client's
connection went away, no answer from Spanner) or `ABORTED: Transaction was aborted.` (Spanner
asking the client to retry the transaction) also runs again, once. It
never creates instances: each case gets a database `spanbolt-oracle-<mmdd><run>-<n>` in the given
instance, dropped when the case ends (also when its schema or prelude fails). `<run>` is four
base-36 characters from the clock and the process id, so recorders running at the same time in other
worktrees don't collide on a name, and the id stays within Spanner's 30 characters. Every create and
drop is appended to `target/conformance/spanner-oracle-dbs.log` (`--db-log`); check it for
`drop-failed` lines after a run. The databases need
`spanner.databases.create`, `drop`, `updateDdl`, `read`, `write` and `sessions.create` on the
instance.

Results go into `expect@spanner:` blocks right after the step's `expect:` block. The body is `same`
when Spanner matched the emulator expectation, otherwise Spanner's own expectation in the usual
format. `record` (emulator) and `record --oracle spanner` each rewrite only their own blocks.
A block the new answer still satisfies is kept as written, so its `<any>` values,
`message~:` rules and the instance named in a message (`check` ignores the instance) don't churn
from run to run: write those where Spanner's answer varies.
`check --oracle spanner` uses `expect@spanner:` where present and `expect:` elsewhere; the default
`check` ignores the Spanner blocks.

Run the commands from the workspace root. `record` rewrites only the `expect:` blocks of the cases it
ran, so `record --filter <name>` re-records one case. Review the diff before committing: an expectation
is the oracle's answer, not necessarily Spanner's.

Both write each case's blocks as soon as the case finishes, so a run cut short (a time limit, an
expired access grant, Ctrl-C) keeps the cases it got through: re-run it with `--filter` for the rest.
A save re-reads the file under a lock and applies to what is on disk then, so recorders running at
the same time don't overwrite each other's blocks. A case whose steps were edited during the run is
not saved (`SAVE ...` in the output).

`check` exits non-zero when any case fails (and, with `--unimplemented fail`, when any step returned
`UNIMPLEMENTED`). The summary prints pass / fail / unimplemented / error per tag.

## Baselines

spanbolt doesn't pass every case, so `scripts/gate.sh` checks each server mode against a baseline of
per-case statuses: `conformance/baselines/prod` (the default server, `check --oracle spanner`) and
`conformance/baselines/emulator` (`--emulator-compat`, `check`). A baseline mirrors the case tree,
one file per case file: the cases of `conformance/cases/sql/json.case` are in
`conformance/baselines/<mode>/sql/json.jsonl`, one JSON object per line, sorted by name:

```text
{"name":"sql/json/extract","status":"pass"}
{"name":"sql/json/lax","status":"fail","detail":"line 12:\n  rows (unordered): ..."}
```

`check --baseline <dir>` fails when a case that passes in the baseline no longer passes, or one
that is UNIMPLEMENTED there now fails, errors, is skipped or is gone: spanbolt may only implement it
(pass) or keep refusing it. Newly passing cases are reported, not judged. A case the baseline
doesn't list fails the run (`MISSING FROM BASELINE`), unless `--update-baseline` is writing it:
add cases together with a baseline refresh, so that one failing from the start can't land
unnoticed. With `--filter` or `--tag` only the selected cases are compared. Totals per tag are computed from the run and printed
(and written by `--json`); nothing derived is committed.

`--update-baseline` writes the run back: it rewrites the files of the case files it ran, keeps the
entries of cases a filtered run skipped, and deletes the entries and files of cases that no longer
exist. Dates and timestamps within a day of the run (commit timestamps, `CURRENT_TIMESTAMP()`) become
`<now>` in `detail`, the target address `<target>` and other local addresses `<addr>`, so a refresh
doesn't rewrite failures that didn't change. `record` doesn't touch baselines.

Refresh them with the gate after adding cases or changing behaviour, and commit the diff:

```bash
GATE_UPDATE_BASELINES=1 scripts/gate.sh
```

Don't edit or hand-merge baseline files: `check` reports a file that isn't sorted, one entry per line
in the canonical form, as a failure. After a merge conflict in a baseline, take either side and
regenerate. The layout is what keeps concurrent PRs from conflicting: PRs that add cases in different
case files, or new directories, never touch the same baseline file, and nothing in a file depends
on other files' cases.

Each case runs in a fresh database (`CreateDatabase` with the case schema, then the file prelude).
On spanbolt the harness builds one template database per distinct (schema, prelude) and gives each
case an O(1) copy via `Control.CloneDatabase`; on targets without `Control` it falls back to creating
a database per case.

## Case file format

Line based. A **directive** starts at column 0; its **body** is the following lines indented by two
spaces (blank lines inside a body are kept). `#` at column 0 is a comment.

```text
# File-level defaults apply to every case in the file.
tags: sql join
schema:
  CREATE TABLE Singers (
    SingerId INT64 NOT NULL,
    Name STRING(MAX),
  ) PRIMARY KEY (SingerId);
  CREATE INDEX SingersByName ON Singers(Name)
# Steps before the first `case` are the prelude: run in every case, must succeed.
insert Singers cols=SingerId,Name:
  [1, "Marc"]
  [2, "Catalina"]

case select_by_name
query:
  SELECT SingerId FROM Singers WHERE Name = @name
params:
  @name STRING = "Marc"
expect:
  columns: SingerId INT64
  ["1"]
```

### Case directives

| Directive | Meaning |
|---|---|
| `case NAME` | Starts a case. Full name is `<file path without .case>/NAME`. |
| `tags: a b` | Extra tags (file-level tags are inherited; the top directory under `cases/` is always a tag). |
| `schema:` | DDL statements (separated by `;` at line end) passed to `CreateDatabase`. A case's own `schema:` replaces the file's. |
| `dialect: googlesql\|postgresql` | The case database's dialect; `googlesql` when absent. Allowed at file level or case level. `postgresql` creates the database with `database_dialect: POSTGRESQL` and `CREATE DATABASE "<id>"`, then sends `schema:` (and the `proto:` descriptors) in an `UpdateDatabaseDdl` and waits for it, because a PostgreSQL `CreateDatabase` rejects `extra_statements`. Any other value is a parse error. Template databases are keyed on the dialect too. |
| `proto [NAME]:` | `.proto` source, compiled with the vendored `protoc` (`--include_imports`) into a `FileDescriptorSet`; or `bytes: <base64>` for raw bytes (`bytes:` alone is empty). The unnamed block is the `proto_descriptors` of the `CreateDatabase` for `schema:`; `ddl protos` / `ddl protos=NAME` sends one with an `UpdateDatabaseDdl`. A case's blocks add to (or replace, by name) the file's. |
| `skip: reason` | Do not run (reported as skipped). |
| `skip@emulator: reason` | Run only against Cloud Spanner (`record`/`check --oracle spanner`), for statements the emulator can't answer (it aborts on them); its steps have `expect@spanner:` blocks only. |
| `skip@spanner: reason` | Run only against the emulator (skipped by `record`/`check --oracle spanner`), for schemas or statements Cloud Spanner rejects at setup time that only the emulator accepts. Allowed at file level or case level. |

### Steps

Steps take `key=value` options in the header. `txn=NAME` runs the step in a transaction opened by
`begin txn=NAME`; without it, `query`/`read` use a single-use strong read-only transaction, and
`dml`/`batch`/mutations run in their own read-write transaction that is committed immediately.

| Step | Body | Notes |
|---|---|---|
| `query [ordered\|unordered] [plan\|undeclared] [stream] [txn=] [bound=] [session=S]:` | SQL | Rows compared in order only if the SQL has a top-level `ORDER BY` (override with `ordered`/`unordered`). `stream` sends `ExecuteStreamingSql` instead of `ExecuteSql`. `session=S` runs it in a session saved by `create_session`. `plan` sends `QueryMode.PLAN`; `plan` and `undeclared` record the result's `undeclared_parameters` as `undeclared:`. |
| `dml [plan\|undeclared] [txn=]:` | SQL | Expects `count:` and, with `THEN RETURN`, rows. `plan`/`undeclared` as for `query`. |
| `query`/`dml` with `explain` or `profile` | SQL | `explain` sends `QueryMode.PLAN`, `profile` `QueryMode.PROFILE`. Both record `plan:`, a summary of the query plan, and `profile` also `stats:`, a summary of the query stats (below). |
| `pdml:` | SQL | Partitioned DML; expects `count:` (lower bound). |
| `batch [txn=]:` | statements, `;` at line end | `ExecuteBatchDml`; expects `counts:` and optionally `error:`. |
| `insert\|update\|insert_or_update\|replace TABLE cols=A,B [txn=] [save=TS]:` | one JSON array per row | Mutations. |
| `delete TABLE [txn=] [save=TS]:` | key set lines | Delete mutation. |
| `batch_write [exclude_txn] [save=TS]:` | mutation groups | One `BatchWrite`. A `group` line starts each group (the first may be left out); in a group, mutations are written as the mutation steps are, a header (`insert T cols=k,v`, `delete T`) then its rows or key set lines. Expects one row per group, `[index, "CODE"]`, sorted by index: which groups share a response is the server's choice, so only each group's status is recorded. `save=TS` stores the latest commit timestamp of a successful response. |
| `send QUEUE [deliver_time=RFC3339\|now±D] [txn=] [save=TS]:` | one `[[key parts], payload]` per line | Queue `Send` mutations (payload as JSON, BYTES in base64). `now+2s` is the harness clock when the step runs, plus 2 s. |
| `ack QUEUE [ignore_not_found] [txn=] [save=TS]:` | one key per line | Queue `Ack` mutations. |
| `read TABLE cols=A,B [index=I] [limit=N] [stream] [txn=] [bound=]:` | key set lines | Read API. Rows always compared in order. `stream` sends `StreamingRead` instead of `Read`. |
| `change_stream [token=P] [any_record_order] [resume\|ends]:` | SQL reading a change stream | Runs the SQL (`ExecuteStreamingSql`, single-use strong) with the parameter `P` (default `t`; `p3` for PostgreSQL's `$3`) NULL, then once per child partition token it returns, following children up to 64 partitions. Expects `columns: change_records` and one row per record, by shape: the initial query's child partitions records (`["child_partitions", record_sequence, children, [parents per child]]`), then every data change record by commit (`["data", "tN", "xN", record_sequence, is_last, table, mod_type, value_capture_type, records, partitions, tag, is_system, column_types, mods]`, commits and transactions numbered in order). Heartbeats and the child partitions records partitions end with are left out: the emulator splits partitions on a timer. `any_record_order` compares a transaction's data change records without regard to order against the emulator's expectations (by table, mod type and keys, with `record_sequence` and `is_last` masked): the emulator orders tables by hash. With `resume`, the child partitions are read at the same time, each cut at its first heartbeat and resumed with the resume token of its last partial result set; the step's `between:` mutations commit (once) while the partition that carried a data change record is cut. With `ends`, only the initial query's partitions are read, and after the other rows come the child partitions records each ended with (a move, split or merge): `["partition_end", children, [parents per child]]`, sorted: the emulator's partition tokens are random, so which partition moves and which splits varies (#331). |
| `partition_query [txn=] [bound=]:` | SQL | `PartitionQuery` in the read-only transaction `txn=` or one begun inline (`bound=`, strong by default); expects `counts: [1]` when it returns partitions (`[0]` for none), or the error. |
| `begin [txn=NAME] [ro] [bound=] [session=S]` | optional: one mutation, as in `batch_write` | `BeginTransaction` (read-write unless `ro`), in a session of its own or in `S`, saved by `create_session`. A body is sent as the `mutation_key`; a multiplexed session's precommit token goes back with the `commit`. |
| `commit [txn=NAME] [save=TS] [keep]` | – | Commits buffered mutations. `keep` leaves the transaction open, so a later `commit` sends the same Commit again. |
| `rollback [txn=NAME]` | – | |
| `ddl [op=NAME] [protos\|protos=NAME]:` | DDL statements | `UpdateDatabaseDdl`, waits for the operation (`op=` saves its name; `protos` sends a `proto:` block as its `proto_descriptors`). `<dbid>` stands for the case database's id, in the statements and in the error message (`ALTER DATABASE \`<dbid>\` SET OPTIONS (...)`). |
| `get_ddl [name=TEXT]` | – | `GetDatabaseDdl`; expects `statements:`. |
| `get_operation op=NAME [meta]` | – | `GetOperation` on the operation saved by `ddl op=NAME`; expects `counts: [1]` (done). With `meta`: `counts: [done, failed, statements, commit_timestamps]` from its `UpdateDatabaseDdlMetadata`, or `[-1]` when the `UpdateDatabaseDdl` request itself failed. |
| `get_database [name=TEXT]` | – | `GetDatabase`; expects the database's `version_retention_period` as a one-row result. |
| `update_database drop_protection=true\|false` | – | `UpdateDatabase` setting `enable_drop_protection` (the update mask names only it), then waits for the operation. The harness turns protection off again to drop the case database. |
| `list_database_roles` | – | Pages through `ListDatabaseRoles`; expects one row per role, its name without the `<database>/databaseRoles/` prefix. |
| `list_sessions [create=K] [page_size=N]` | – | Creates K sessions, then pages through `ListSessions`; expects `counts:` (sessions per page). |
| `create_session session=S [multiplexed]` | – | `CreateSession`, saving the name under `S`. |
| `get_session session=S [wait=D]` | – | Sleeps `D`, then `GetSession`; expects `counts: [1]` when `approximate_last_use_time` is at least 0.5 s after `create_time`, else `[0]`. |
| `session_last_use session=S [wait=D]` | – | Same, read from `ListSessions` (not a use); `[-1]` when `S` is not listed. |
| `compare_ts A B` | – | Compares two saved timestamps; expects `counts: [1]` when `A` is at least 0.5 s after `B`, `[-1]` when at least 0.5 s before, else `[0]`. |
| `delete_session session=S` / `name=TEXT` | – | `DeleteSession` on a saved session or a literal name (`<db>` is the case database). |
| `params:` | `@name TYPE = <json>` per line | Attaches to the preceding `query`/`dml`/`pdml`/`partition_query`/`change_stream`. |
| `between:` | one mutation group, as in `batch_write` | Attaches to the preceding `change_stream resume`: committed in its own read-write transaction while a read is cut. |
| `expect:` | see below | Attaches to the preceding step. Written by `record`. |

The flag `exclude_txn` on a read-write step that runs in its own transaction (`insert`, `update`,
`insert_or_update`, `replace`, `delete`, `dml`, `batch`), on `pdml`, on `batch_write` and on a
read-write `begin` sends the transaction with `exclude_txn_from_change_streams` (`insert T cols=k exclude_txn:`,
`begin txn=w exclude_txn`).

The flag `data_boost` on `query` and `read` sets `data_boost_enabled`.

`name=TEXT` on `get_database`, `get_ddl` and `drop_database` names another database than the
case's: in TEXT `<db>` is the case database, `<instance>` its instance (`projects/P/instances/I`)
and `<project>` its project (`projects/P`), e.g. `get_database name=<instance>/databases/nodb`.

The flag `resource_info` on any step observes, when the step fails, the `ResourceInfo` in the
error's `google.rpc.resourceinfo-bin` trailer as a `resource:` line (`resource: none` without one).
The Java client raises `DatabaseNotFoundException` and the like from that trailer. The line is
JSON, with `"details"` telling whether `grpc-status-details-bin` carries the same `ResourceInfo`
(`same`), a different one (`differs`) or none (`none`). A saved session's name reads `<session>`
there and in the message, the case database `<db>`.

`save=TS` stores the commit timestamp under `TS`; on a read-only `begin` or a single-use `read`/`query` it
asks for `return_read_timestamp` and stores the read timestamp. `wait=D` on `begin`, `read` and `query`
sleeps before the request; `bound=` accepts `strong`,
`read_timestamp:TS`, `min_read_timestamp:TS`, `exact_staleness:10s`, `max_staleness:10s`
(durations: `ms`, `s`, `m`, `h`).
A mutation value `"$repeat(TEXT,N)"` is TEXT repeated N times, for large rows (`"$repeat(YWFh,1000000)"`
is 3 MB of `a` in BYTES).
A `TIMESTAMP` parameter may name a saved timestamp, `"$TS"`, optionally offset, `"$TS+1s"`, or
the time the step runs, `"$now-1h"`.

**Key set lines:** `all`; a key as a JSON array `[1, "a"]`; or a range
`range [1] .. [5]` (closed..closed), `[1] ..< [5]` (closed..open), `[1] <.. [5]` (open..closed),
`[1] <..< [5]` (open..open).

**Values** (rows, keys, params) are JSON: integers become INT64 (sent as strings), numbers with a
`.`/exponent become FLOAT64, `"NaN"`/`"Infinity"`/`"-Infinity"` are strings (as on the wire); NUMERIC,
DATE, TIMESTAMP, BYTES (base64) and JSON are strings; a JSON object becomes its JSON text; arrays are
arrays; STRUCT params are arrays of field values. Param types: `INT64`, `FLOAT32`, `FLOAT64`, `BOOL`,
`STRING`, `BYTES`, `NUMERIC`, `DATE`, `TIMESTAMP`, `JSON`, `ARRAY<T>`, `STRUCT<a INT64, b STRING>`,
and the PostgreSQL types that are a type code plus a `type_annotation`: `PG_NUMERIC`, `PG_JSONB`,
`PG_OID` (they print the same way in `columns:`, so a `PG_NUMERIC` column never matches `NUMERIC`).
The type `?` sends the value with no type, as an untyped parameter (`@p ? = 5`): integers and
strings go as JSON strings, other numbers as numbers, arrays as lists.
A typed param without ` = value` (`@v PG_OID`) sends only its `param_types` entry, no value.

In a `dialect: postgresql` case, the placeholders `$1`, `$2`, ... are the parameters named `p1`,
`p2`, ...: write them as `@p1 INT64 = 1`.

### Expectations

```text
expect:
  ok                                  # step succeeded, no output
  error: INVALID_ARGUMENT             # gRPC code name
  message: Table not found: Foo       # normalised message; or `message: ignore`, or `message~: <regex>`
  columns: K INT64, V ARRAY<STRING>   # result type (column name + type; anonymous columns are type only)
  ["1", ["a", null]]                  # one row per line, values in Spanner's JSON wire form
  count: 3                            # DML row count (PDML: lower bound)
  counts: [1, 1]                      # batch DML per-statement counts
  undeclared: p1 INT64, p2 STRING     # `plan`/`undeclared` steps: ResultSetMetadata.undeclared_parameters
  plan: relational; scans: T TableScan; root rows: 2   # `explain`/`profile` steps: the plan's summary
  stats: cpu_time=msecs ... rows_returned=2           # `profile` steps: the query stats' summary
  resource: {"description":...}       # steps flagged resource_info: the NOT_FOUND's ResourceInfo trailer
  statements:                         # get_ddl; one JSON string per following line
  "CREATE TABLE ..."
```

Comparison rules:

- Rows are a multiset unless the statement has a top-level `ORDER BY` (or the step says `ordered`).
  Read API results are ordered.
- Floats compare by exact bits; NaN equals NaN.
- `"<now>"` matches any TIMESTAMP/DATE (recorded automatically for values within 10 minutes of the
  recording clock, e.g. `CURRENT_TIMESTAMP()` and commit timestamps); `"<any>"` matches any value.
- The harness names each case database afresh on every run, so `<dbid>` replaces that id wherever a
  step observes it (row values, messages, `get_ddl` statements), when recording, checking and in
  baseline details. Cloud Spanner's ids contain `-`, so its GetDatabaseDdl quotes them
  (``ALTER DATABASE `<dbid>` ``); `check --oracle spanner` names its databases with a `-` too.
  `record` keeps hand-written placeholders and `message: ignore` / `message~:` rules.
- Messages are compared after normalisation: the emulator's `goo.gle/debugonly` markers and the
  statement echo after `[at L:C]` are removed, and whitespace is collapsed. An instance path
  (`projects/p/instances/i`) matches any other, since a recording names the oracle's instance. A step can set
  `message: ignore`, or `message~: <regex>` for messages that carry volatile values.
- A step without `expect:` must succeed (setup).
- Plans aren't compared node for node: Cloud Spanner's optimiser distributes work and picks
  indexes by cost, the emulator returns one `No query plan` node, and spanbolt describes its own
  operators. `plan:` holds what a faithful plan shares (`src/plan.rs`). That is whether the tree is
  well formed (`malformed: ...` otherwise) and the root: its kind, the emulator's node name, or
  `Apply Mutations <operation> <table>` for DML. It also lists the scanned tables and indexes with
  their scan type, and the root's row count when execution stats are present. `(none)` means no plan.
  `stats:` lists the query stats keys with the class of each value (`msecs`, `duration`, `int`,
  `bool`, `ratio`, `decimal`, `empty`, `sql` for the statement's text, `text`) and
  `rows_returned` exactly; keys Spanner reports only for some statements (`auto_parameters`,
  `data_bytes_read`, `time_to_first_row`) are left out.

## Corpus

`conformance/cases/<area>/*.case`; the top directory is always a tag.

| Area | What it covers |
|---|---|
| `values` | Mutation + Read round trips for every type: INT64/FLOAT32/FLOAT64 edges, NaN/±Inf, -0.0, NUMERIC precision and scale, timestamps with nanoseconds, BYTES base64, JSON normalisation, arrays with NULLs, and the parse errors. |
| `ddl` | `UpdateDatabaseDdl` validation errors, `GetDatabaseDdl` canonical printing, schema changes against existing data. |
| `mutations` | NOT NULL, duplicate keys, missing interleave parents, cascade / NO ACTION deletes, unique indexes, foreign keys, CHECK, generated columns, defaults, mutation order within a commit, key ordering. |
| `read` | Read API key sets, ranges with every open/closed combination, index reads (NULL_FILTERED, DESC, STORING), limits. |
| `txn` | Visibility of buffered mutations, read-your-writes DML, rollback, read-only transactions, stale reads with every timestamp bound. |
| `pg` | PostgreSQL-dialect databases (`dialect: postgresql`): queries (joins, aggregates, NULLS FIRST/LAST, LIMIT/OFFSET, subqueries, CTEs, `$n` parameters, double precision with NaN), DML with RETURNING, batch and partitioned DML, mutations and the Read API, and numeric, jsonb and oid (normalisation, NaN order, casts, parameters, keys and indexes). QueryMode PLAN and undeclared parameters (`plan_mode`), `information_schema` and `pg_catalog`. Cases on what spanbolt doesn't support yet report `UNIMPLEMENTED`, each with an open issue under #215. |
| `sql` | Query shapes taken from real application code, against small synthetic schemas: joins, aggregates, UNNEST/arrays, subqueries, CTEs, set operations, expressions, strings, dates, JSON, hashing, hints and NULL_FILTERED errors, DML, batch and partitioned DML, INFORMATION_SCHEMA, SEARCH. |

Cases marked `skip:` say why. The concurrent read-write transaction cases are skipped because the
emulator only runs one read-write transaction at a time and aborts the other.
