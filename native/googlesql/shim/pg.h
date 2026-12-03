// The PostgreSQL dialect: the Cloud Spanner emulator's translator (spanner_pg,
// "Spangres") behind the shim's C ABI. Kept in its own translation unit
// because PostgreSQL's headers define macros that clash with GoogleSQL's.
#ifndef SPANBOLT_GOOGLESQL_SHIM_PG_H_
#define SPANBOLT_GOOGLESQL_SHIM_PG_H_

#include <string>

#include "absl/status/statusor.h"
#include "googlesql/public/analyzer_options.h"
#include "googlesql/public/catalog.h"
#include "googlesql/public/type.h"

namespace spanbolt::pg {

// PG.NUMERIC and PG.JSONB, the extended types of PostgreSQL-dialect columns.
const googlesql::Type* NumericType();
const googlesql::Type* JsonbType();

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

}  // namespace spanbolt::pg

#endif  // SPANBOLT_GOOGLESQL_SHIM_PG_H_
