// The PostgreSQL dialect: the Cloud Spanner emulator's translator (spanner_pg,
// "Spangres") behind the shim's C ABI. Kept in its own translation unit
// because PostgreSQL's headers define macros that clash with GoogleSQL's.
#ifndef SPANBOLT_GOOGLESQL_SHIM_PG_H_
#define SPANBOLT_GOOGLESQL_SHIM_PG_H_

#include <memory>
#include <string>

#include "absl/status/statusor.h"
#include "googlesql/public/analyzer_options.h"
#include "googlesql/public/catalog.h"
#include "googlesql/public/simple_catalog.h"
#include "googlesql/public/type.h"

namespace spanbolt::pg {

// The PostgreSQL dialect's extended types by the names spanbolt's catalog and
// parameters use: PG.NUMERIC, PG.JSONB, PG.OID and ARRAY<> of each, as
// spanner_pg's own type instances. nullptr for any other name.
const googlesql::Type* ExtendedType(const std::string& name);

// The emulator's functions (`pg.*`, and GoogleSQL's with the extended types'
// signatures) and the extended types (`PG.NUMERIC`), for the GoogleSQL
// analysis of a PostgreSQL database's schema expressions, as the emulator's
// backend catalog provides them. Process-wide.
googlesql::Catalog* Functions();

// Puts spanner_pg's signatures of a GoogleSQL builtin ahead of its own
// (`(PG.NUMERIC) + (PG.NUMERIC)` on `$add`, `ABS(PG.NUMERIC)`, ...), as the
// emulator's FunctionCatalog::AddSpannerPGFunctions does for every database.
// Their "No matching signature" errors list them; Cloud Spanner's don't.
void AddEmulatorSignatures(googlesql::SimpleCatalog* builtins);

// Translates one PostgreSQL query or DML statement over `tables` to a GoogleSQL
// resolved AST, as the emulator's AnalyzePostgreSQL does
// (backend/query/query_engine_util.cc), with its error mapping. `options`
// carries the query parameters (`$1` is `p1`). Returns a serialized
// googlesql.AnyResolvedStatementProto.
absl::StatusOr<std::string> Analyze(const std::string& sql,
                                    googlesql::EnumerableCatalog* tables,
                                    googlesql::AnalyzerOptions options);

// Translates one PostgreSQL DDL statement to the emulator's DDL proto with the
// emulator's options and errors (ParseDDLByDialect in
// backend/schema/updater/schema_updater.cc). Returns a serialized
// google.spanner.emulator.backend.ddl.DDLStatement.
absl::StatusOr<std::string> TranslateDdl(const std::string& sql);

// Prints a serialized google.spanner.emulator.backend.ddl.DDLStatementList as
// PostgreSQL DDL with the emulator's schema printer (PrintDDLStatements in
// backend/schema/printer/print_ddl.cc). Returns a JSON array of statements.
absl::StatusOr<std::string> PrintDdl(const std::string& statements);

// Translates a DEFAULT, generated column or CHECK expression of `table` (a
// table of `tables`, by its full name) as the emulator's
// TranslatePostgreSqlExpression does (backend/schema/updater/
// schema_updater.cc), with its error mapping. Returns a JSON object:
// {"pg": the expression as PostgreSQL deparses it, which GetDatabaseDdl
// prints, "googlesql": its GoogleSQL translation}.
absl::StatusOr<std::string> TranslateExpression(
    const std::string& expression, const std::string& table,
    googlesql::Catalog* tables, googlesql::AnalyzerOptions options);

// Translates the query of a view over `tables` as the emulator's
// TranslatePostgreSqlQueryInView does, with its error mapping. Returns the
// same JSON object as TranslateExpression.
absl::StatusOr<std::string> TranslateView(const std::string& query,
                                          googlesql::EnumerableCatalog* tables,
                                          googlesql::AnalyzerOptions options);

// One PostgreSQL function (or GoogleSQL function over PostgreSQL types) at one
// signature, with the emulator's evaluator.
struct Function;

// Looks up the evaluator for {"name": "pg.to_char", "args": ["INT64",
// "STRING"], "ret": "STRING", "time_zone": "America/Los_Angeles"}. Types use
// spanbolt's names (PG.NUMERIC, ARRAY<PG.JSONB>, FLOAT64, ...). `time_zone` is
// the database's default time zone, which the emulator's time-zone dependent
// functions read from its schema; it stays with this one function.
// The caller owns the result and frees it with DeleteFunction.
absl::StatusOr<Function*> NewFunction(const std::string& json);
void DeleteFunction(Function* function);

// Evaluates `function` over a serialized googlesql.ValueProto whose
// array_value holds one value per argument. PG.NUMERIC and PG.JSONB values are
// their normalized text in string_value, PG.OID an int64_value. Returns the
// result as a serialized ValueProto in the same form. PostgreSQL's memory for
// the call lives in an arena freed before it returns, and its errors come back
// as the status the emulator returns.
absl::StatusOr<std::string> CallFunction(const Function& function,
                                         const std::string& args);

}  // namespace spanbolt::pg

#endif  // SPANBOLT_GOOGLESQL_SHIM_PG_H_
