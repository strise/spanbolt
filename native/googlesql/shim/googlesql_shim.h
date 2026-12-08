#ifndef SPANBOLT_GOOGLESQL_SHIM_H_
#define SPANBOLT_GOOGLESQL_SHIM_H_

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct gsql_catalog gsql_catalog;
typedef struct gsql_table gsql_table;
typedef struct gsql_protos gsql_protos;

// Bytes owned by the shim. Free with gsql_buf_free.
typedef struct {
  uint8_t* data;
  size_t len;
} gsql_buf;

// Result of an analyse call. `code` is an absl::StatusCode (0 = OK).
// On OK, `proto` holds a serialized googlesql.AnyResolvedStatementProto (or
// what the call says). Otherwise `error` holds a UTF-8 message.
typedef struct {
  int32_t code;
  gsql_buf proto;
  gsql_buf error;
} gsql_result;

// Builds a catalog from a JSON document:
// {"tables":[{"name":"T","columns":[{"name":"c","type":"ARRAY<STRING(MAX)>"}]}],
//  "extra_features":["FEATURE_QUALIFY"]}
// Returns NULL on failure and sets *error (free with gsql_buf_free).
gsql_catalog* gsql_catalog_new(const char* json, size_t json_len,
                               gsql_buf* error);
void gsql_catalog_free(gsql_catalog* catalog);

// Builds one table from {"name":"schema.T","columns":[...],"primary_key":[0]}
// (column format as above; primary_key, column positions, is optional). Tables are immutable and may be shared by any number of catalogs.
// Returns NULL on failure and sets *error.
gsql_table* gsql_table_new(const char* json, size_t json_len, gsql_buf* error);
// Frees a table. Every catalog that refers to it must be freed first.
void gsql_table_free(gsql_table* table);

// The types of a proto bundle. `descriptors` is a serialized
// google.protobuf.FileDescriptorSet (imports it leaves out come from the
// protos compiled into the shim), `types_json` a JSON array of the bundle's
// full type names: ["examples.music.SingerInfo","examples.music.Genre"].
// Immutable. Returns NULL on failure and sets *error.
gsql_protos* gsql_protos_new(const uint8_t* descriptors, size_t descriptors_len,
                             const char* types_json, size_t types_len,
                             gsql_buf* error);
// Frees bundle types. Every table and catalog that uses them must be freed
// first.
void gsql_protos_free(gsql_protos* protos);

// gsql_table_new where column types may also be PROTO<x>, ENUM<x> and arrays
// of them, for types of `protos` (not owned: they must outlive the table).
gsql_table* gsql_table_new_with_protos(const char* json, size_t json_len,
                                       const gsql_protos* protos,
                                       gsql_buf* error);

// Builds a catalog over `tables` (not owned: they must outlive the catalog)
// and the process-wide builtin functions for `features_json`, a JSON array of
// extra language features (empty or NULL for none). Cheap: no table or
// function is built. Returns NULL on failure and sets *error.
gsql_catalog* gsql_catalog_from_tables(const gsql_table* const* tables,
                                       size_t n, const char* features_json,
                                       size_t features_len, gsql_buf* error);

// gsql_catalog_from_tables where SQL can also name the types of `protos` (not
// owned: they must outlive the catalog), in CAST, NEW and parameter types
// (PROTO<x>, ENUM<x>). Tables built with other bundle types must not be mixed
// in.
gsql_catalog* gsql_catalog_from_tables_with_protos(
    const gsql_table* const* tables, size_t n, const char* features_json,
    size_t features_len, const gsql_protos* protos, gsql_buf* error);

// Analyses one statement. params_json maps parameter names to type names:
// {"ids":"ARRAY<STRING>","q":"STRING"}. Undeclared parameters are an error.
gsql_result gsql_analyze(const gsql_catalog* catalog, const char* sql,
                         size_t sql_len, const char* params_json,
                         size_t params_len);

// Adds a property graph to `catalog` (call before the catalog is shared). The
// graph JSON names element tables of the catalog:
// {"name":"G","properties":[{"name":"id","type":"STRING"}],
//  "labels":[{"name":"Person","properties":["id"]}],
//  "nodes":[{"name":"Person","table":"Person","key":["id"],
//            "labels":["Person"],"properties":[{"name":"id","sql":"id"}]}],
//  "edges":[{<node fields>,
//            "source":{"node":"Person","edge_columns":["src"],
//                      "node_columns":["id"]},"destination":{...}}]}
// Returns an absl::StatusCode (0 = OK) and sets *error otherwise.
int32_t gsql_catalog_add_property_graph(gsql_catalog* catalog,
                                        const char* json, size_t json_len,
                                        gsql_buf* error);

// Sets the time zone `catalog`'s analyses read (call before the catalog is
// shared): the database's default_time_zone, an IANA name. Timestamp literals
// without an offset (`TIMESTAMP '2024-01-01 10:00'`, PostgreSQL's
// `'...'::timestamptz`) are folded in it. America/Los_Angeles until set.
// Returns an absl::StatusCode (0 = OK) and sets *error otherwise.
int32_t gsql_catalog_set_time_zone(gsql_catalog* catalog, const char* name,
                                   size_t name_len, gsql_buf* error);

// Adds a change stream's read function to `catalog` (call before the catalog
// is shared), as the Cloud Spanner emulator declares it: `name` is the
// function's name, READ_<stream> for GoogleSQL or read_json_<stream> for the
// PostgreSQL dialect (`is_pg`), which spanner_pg looks up by that bare name
// for `spanner.read_json_<stream>`. It returns one column, ChangeRecord: an
// ARRAY<STRUCT<data_change_record ..., heartbeat_record ...,
// child_partitions_record ...>> (with JSON in it) for GoogleSQL, a jsonb for
// PostgreSQL. Its arguments, positional or named and each optional with a
// NULL default: start_timestamp TIMESTAMP, end_timestamp TIMESTAMP,
// partition_token STRING, heartbeat_milliseconds INT64,
// read_options ARRAY<STRING>. Returns an absl::StatusCode (0 = OK) and sets
// *error otherwise.
int32_t gsql_catalog_add_change_stream(gsql_catalog* catalog,
                                       const char* name, size_t name_len,
                                       int32_t is_pg, gsql_buf* error);

// Adds a queue's functions to `catalog` (call before the catalog is shared),
// as the Cloud Spanner emulator declares them. `json` is an object:
//   receive: the receive function's name, RECEIVE_<queue> for GoogleSQL or
//     receive_<queue> for PostgreSQL (spanner_pg finds it by that bare name
//     for spanner.receive_<queue>); empty or absent for none.
//   renew: the lease renewal function's name, RENEWLEASE_<queue> or
//     renewlease_<queue>; empty or absent for none.
//   pg: true for the PostgreSQL dialect's column names.
//   named_defaults_only: true (production's PostgreSQL dialect) applies the
//     receive arguments' NULL defaults only to a call that names its
//     arguments; false (the default) to any call, as the emulator does.
//   columns: [{name, type}], the queue's columns (key, payload, DeliverTime)
//     in order, with column type strings as in table JSON.
// RECEIVE returns those columns then SpannerLeaseExpirationTimestamp
// TIMESTAMP, SpannerLeaseToken STRING, SpannerLastBatchMessage BOOL (snake
// case for PostgreSQL); its arguments, positional or named, are
// max_batch_size INT64, priority INT64, max_duration STRING. RENEWLEASE takes
// lease_tokens ARRAY<STRING> and returns SpannerOldLeaseToken STRING,
// SpannerNewLeaseToken STRING, SpannerLeaseExpirationTimestamp TIMESTAMP.
// Returns an absl::StatusCode (0 = OK) and sets *error otherwise.
int32_t gsql_catalog_add_queue(gsql_catalog* catalog, const char* json,
                               size_t json_len, gsql_buf* error);

// Analyses a CREATE [OR REPLACE] PROPERTY GRAPH statement against the
// catalog's tables. On OK, `proto` holds an AnyResolvedStatementProto with a
// ResolvedCreatePropertyGraphStmt.
gsql_result gsql_analyze_ddl(const gsql_catalog* catalog, const char* sql,
                             size_t sql_len);

// Analyses the query of a view as Spanner does: in strict name resolution
// mode (column names need a qualifier, no `SELECT *`), without parameters.
// exact_json is a JSON array of table full names ("T", "schema.T") that are
// found only by that spelling; empty or NULL for none.
gsql_result gsql_analyze_view(const gsql_catalog* catalog, const char* sql,
                              size_t sql_len, const char* exact_json,
                              size_t exact_len);

// The PostgreSQL dialect, through the Cloud Spanner emulator's translator
// (spanner_pg). Errors carry the emulator's status code and message. The first
// call in a process builds PostgreSQL's system catalog (~0.4 s).
//
// Translates one PostgreSQL query or DML statement over the catalog's tables
// to the GoogleSQL resolved AST that gsql_analyze returns. params_json as for
// gsql_analyze; PostgreSQL's `$1` is the parameter `p1`, and the type of an
// undeclared one is inferred. Literals of extended types (PG.NUMERIC: `1.5`)
// have no wire form in the resolved AST proto yet and fail with
// INVALID_ARGUMENT "PG.NUMERIC does not support serializing value content.".
gsql_result gsql_pg_analyze(const gsql_catalog* catalog, const char* sql,
                            size_t sql_len, const char* params_json,
                            size_t params_len);

// Translates one PostgreSQL DDL statement. On OK, `proto` holds a serialized
// google.spanner.emulator.backend.ddl.DDLStatement (the emulator's
// backend/schema/ddl/operations.proto).
gsql_result gsql_pg_translate_ddl(const char* sql, size_t sql_len);

// Prints a schema as PostgreSQL DDL, as the emulator's GetDatabaseDdl does.
// `statements` is a serialized google.spanner.emulator.backend.ddl.
// DDLStatementList. On OK, `proto` holds a UTF-8 JSON array of strings, one
// per printed statement.
gsql_result gsql_pg_print_ddl(const uint8_t* statements, size_t len);

// Translates a DEFAULT, generated column or CHECK expression of the catalog's
// table `table` (its full name), as the emulator does when it applies
// PostgreSQL DDL. On OK, `proto` holds a UTF-8 JSON object {"pg": the
// expression as PostgreSQL deparses it (what GetDatabaseDdl prints),
// "googlesql": its GoogleSQL translation}.
gsql_result gsql_pg_translate_expression(const gsql_catalog* catalog,
                                         const char* table, size_t table_len,
                                         const char* expression,
                                         size_t expression_len);

// Translates the query of a PostgreSQL view over the catalog's tables. On OK,
// `proto` holds the same JSON object as gsql_pg_translate_expression.
gsql_result gsql_pg_translate_view(const gsql_catalog* catalog,
                                   const char* query, size_t query_len);

// One PostgreSQL function at one signature, with the Cloud Spanner emulator's
// evaluator (spanner_pg's, over PostgreSQL's own C code where it has one).
// Immutable; any thread may call it. `json`:
// {"name":"pg.to_char","args":["INT64","STRING"],"ret":"STRING",
//  "time_zone":"America/Los_Angeles"} with spanbolt's type names; time_zone
// is the database's default time zone. Returns NULL and sets *code (an
// absl::StatusCode; UNIMPLEMENTED when the function has no evaluator) and
// *error on failure.
typedef struct gsql_pg_function gsql_pg_function;
gsql_pg_function* gsql_pg_function_new(const char* json, size_t json_len,
                                       int32_t* code, gsql_buf* error);
// Evaluates the function. `args` is a serialized googlesql.ValueProto whose
// array_value holds one value per argument (PG.NUMERIC and PG.JSONB as their
// normalized text in string_value, PG.OID as int64_value). On OK, `proto`
// holds the result as a serialized ValueProto in the same form. Errors carry
// the emulator's status code and message. PostgreSQL's memory for the call is
// freed before it returns.
gsql_result gsql_pg_function_call(const gsql_pg_function* function,
                                  const uint8_t* args, size_t args_len);
void gsql_pg_function_free(gsql_pg_function* function);

void gsql_buf_free(gsql_buf buf);

#ifdef __cplusplus
}
#endif

#endif  // SPANBOLT_GOOGLESQL_SHIM_H_
