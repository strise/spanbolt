# spanbolt

A fast, drop-in replacement for the Cloud Spanner emulator, for tests and CI.

## Goals

1. **Drop-in.** Same gRPC API (`google.spanner.v1`, `google.spanner.admin.{database,instance}.v1`,
   `google.longrunning`) on port 9010, REST admin on 9020 later. Clients connect with
   `SPANNER_EMULATOR_HOST` unchanged: Java client, Spanner JDBC (Liquibase), Python, Beam SpannerIO.
2. **Fast startup.** Process ready in < 50 ms. Loading a snapshot file is near-instant.
3. **Fast runtime.** Point reads and single-row commits well under 1 ms in-process; index-backed
   lookups (never a full scan when a key or index prefix applies); no per-statement catalog rebuild.
4. **Real concurrency.** Many read-write transactions at once. Non-conflicting transactions never abort.
5. **Persistence and snapshots.** Save a whole instance to a file and load it back. A Docker image
   with a pre-seeded snapshot is just the binary plus that file.
6. **`CloneDatabase` in O(1).** Copy-on-write clone of a database, so every test class (or test) gets
   a fresh database from a seeded template in microseconds.
7. **Prod fidelity.** GoogleSQL semantics come from Google's own analyser (see SQL below). Anything we
   do not support fails with `UNIMPLEMENTED`, never a silently different answer. A strict mode
   rejects what real Spanner rejects (e.g. NULL_FILTERED index used without `IS NOT NULL`).
8. **Test controls.** Settable clock; deterministic `ABORTED` injection; per-query timing.

## Architecture

```
clients ──gRPC──▶ spanbolt-server (tonic)
                     │
                     ├── sessions, transactions (spanbolt-txn)
                     ├── DDL parser + schema model (spanbolt-ddl)
                     ├── SQL: GoogleSQL analyser (C++, FFI) ─▶ resolved AST ─▶ Rust executor (spanbolt-sql)
                     └── storage (spanbolt-storage): persistent maps, MVCC versions, snapshot files
```

### Storage (`crates/storage`)

- Values: `Value` enum covering Spanner types: BOOL, INT64, FLOAT32, FLOAT64, NUMERIC, STRING, BYTES,
  DATE, TIMESTAMP, JSON, INTERVAL, UUID, TOKENLIST, ARRAY<T>, STRUCT (query-only), plus NULL, and
  PostgreSQL's numeric (its text, compared by value with NaN above every number) and jsonb
  (normalised text, compared by PostgreSQL's `jsonb_cmp`). PostgreSQL's oid is an INT64 typed
  `PG.OID` in queries; no column holds one.
- Keys: order-preserving byte encoding of the primary key (with per-column ASC/DESC), so tables and
  indexes are `imbl::OrdMap<KeyBytes, Row>` (persistent, structurally shared B-tree).
- A database state is an immutable `Arc<DbState>` (schema + tables + indexes). A commit builds a new
  state from the old one by structural sharing. MVCC = a short list of `(commit_ts, Arc<DbState>)`
  versions kept for stale/snapshot reads, pruned by a version-GC horizon.
- `CloneDatabase` = copy the `Arc` of the latest state. O(1).
- Snapshot file: serialize all databases (schema DDL + rows, and the change log within the change
  streams' retention, so partition tokens stay valid across a restart) with a compact binary
  format, zstd compressed. Loading rebuilds maps; target < 1 s for our ~500-table schema with seed
  data. A
  PostgreSQL database's schema is stored as the emulator's DDL protos (`pg::PgDdl::encode`), since
  only the SQL engine can translate it.

### Transactions (`crates/txn`)

- Optimistic concurrency, first-committer-wins. A read-write transaction records its read set
  (point keys and key ranges per table/index) and buffers writes. At commit, under a short per-database
  commit lock: if any commit since the transaction's start wrote a key in its read or write set,
  return `ABORTED` (clients retry); otherwise apply and assign a strictly increasing commit timestamp.
- A retry keeps the priority of its first attempt, as in Spanner. Clients name the aborted attempt when
  they begin the retry on a multiplexed session (`multiplexed_session_previous_transaction_id`). While the
  retry is open, for at most 10 s, commits of younger transactions wait if they write a key the aborted
  attempt read or tried to write, so a client with a bounded number of retries gets through under
  contention. Only older transactions are waited for, so no two wait for each other.
- Read-only / snapshot transactions read a pinned version without locks. A read-only transaction
  kept between requests pins its version only while it is read: the session sweeper unpins idle
  ones, and their next read finds the version in the history by timestamp. Every read checks
  `version_retention_period`, as Spanner does.
- DML inside a read-write transaction sees its own buffered writes (read-your-writes).
- Partitioned DML: executed as independent batches.
- Schema changes: serialized per database; they wait for in-flight commits, not for open transactions.

### DDL (`crates/ddl`)

- Hand-written parser for Spanner GoogleSQL DDL: CREATE/ALTER/DROP TABLE, INTERLEAVE IN PARENT
  (ON DELETE CASCADE), FOREIGN KEY, CHECK, generated/stored columns, DEFAULT, allow_commit_timestamp,
  ROW DELETION POLICY, CREATE [UNIQUE] [NULL_FILTERED] INDEX ... STORING ... INTERLEAVE IN,
  SEARCH INDEX, TOKENLIST columns, CHANGE STREAM, SEQUENCE, SCHEMA, VIEW, ROLE/GRANT/REVOKE
  (validated and stored, not enforced; GetDatabaseDdl prints them in production's order, and
  `--emulator-compat` leaves them out like the emulator), PROPERTY GRAPH (accepted and stored),
  ALTER DATABASE options, synonyms.
- Schema model with validation (types, key columns, interleave parent key prefix, index columns).
- `GetDatabaseDdl` printer emitting the canonical form the official emulator emits.
- PostgreSQL-dialect databases (`Schema.dialect`): the emulator's translator (`spanner_pg`, in the
  shim) turns each statement into its DDL proto, which `crates/sql/src/pg_ddl.rs` maps onto the same
  schema model, so the same validation applies. DEFAULT, CHECK and generated expressions and view
  queries keep the PostgreSQL text the emulator deparses (`origin`) next to their GoogleSQL
  translation, which the engine evaluates. GetDatabaseDdl dumps the schema back to DDL protos as
  the emulator's `Schema::Dump` does and prints them with `spanner_pg`'s printer, in the emulator's
  order with `--emulator-compat` and production's otherwise. The server reaches all of it through
  the `spanbolt_storage::pg::PgDdl` seam, which the engine registers. Known gaps: storage orders
  keys ASC/DESC only (NULLS FIRST/LAST is kept in the schema), and `--emulator-compat` prints
  indexes by name where the emulator's order is a hash map's.
- Fixture: `fixtures/schema.json` — 524 statements in GetDatabaseDdl form, generated by
  `cargo run -p spanbolt-ddl --example gen_schema` with the shape of a large production schema
  (261 tables, 249 indexes, views, change streams, a property graph; roles and grants in
  `access_ddl`). Every statement must parse, print identically, and round-trip.

### SQL (`crates/sql`, `native/googlesql`)

- GoogleSQL (github.com/google/googlesql, formerly ZetaSQL) analyses each query against a catalog
  built from our schema, and returns the resolved AST as a protobuf. Rust plans and executes it.
- Analysed statements are cached by (schema version, SQL text), so the analyser cost is paid once per
  distinct statement.
- Row order without `ORDER BY`: scans return key order (table or index), as production does in
  practice. The emulator shuffles on purpose to catch tests that rely on an unspecified order; we
  decided not to, so spanbolt and production agree. Don't add a shuffle without revisiting this.
- Until the FFI exists, a minimal Rust SQL path may be used for bootstrapping tests only.

## Fidelity oracle

Differential tests: run the same DDL, mutations and queries against the official emulator
(`gcr.io/cloud-spanner-emulator/emulator:1.5.59`) and spanbolt, compare results and error codes.
Later, the same suite runs against real Spanner.

## Layout

```
crates/proto     generated googleapis types and tonic services
crates/storage   values, key encoding, tables, MVCC states, snapshot files
crates/txn       transaction manager
crates/ddl       DDL parser, schema model, DDL printer
crates/sql       SQL planning + execution
crates/server    tonic services, REST gateway (library)
crates/spanbolt  binary `spanbolt`: spanbolt-server with the SQL engine (published as `spanbolt`)
native/googlesql C++ shim around GoogleSQL exposing a C ABI
fixtures/        schema fixtures
```

## Rules

- Rust stable, edition 2024. `cargo fmt`, `cargo clippy -- -D warnings`, `cargo test` must pass.
- Commits use conventional commit format: `type(scope): description`.
- No `unwrap()` on request paths; map errors to proper gRPC status codes (INVALID_ARGUMENT,
  NOT_FOUND, ALREADY_EXISTS, FAILED_PRECONDITION, ABORTED, UNIMPLEMENTED) with Spanner's messages.
