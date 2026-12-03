#include "shim/pg.h"

#include <memory>
#include <string>
#include <utility>
#include <vector>

#include "absl/base/no_destructor.h"
#include "absl/status/status.h"
#include "absl/status/statusor.h"
#include "backend/query/function_catalog.h"
#include "backend/schema/ddl/operations.pb.h"
#include "googlesql/base/ret_check.h"
#include "googlesql/base/status_macros.h"
#include "googlesql/public/analyzer_output.h"
#include "googlesql/public/types/type_factory.h"
#include "googlesql/resolved_ast/resolved_ast.h"
#include "googlesql/resolved_ast/resolved_ast.pb.h"
#include "nlohmann/json.hpp"
#include "third_party/spanner_pg/datatypes/extended/pg_jsonb_type.h"
#include "third_party/spanner_pg/datatypes/extended/pg_numeric_type.h"
#include "third_party/spanner_pg/ddl/ddl_translator.h"
#include "third_party/spanner_pg/ddl/pg_to_spanner_ddl_translator.h"
#include "third_party/spanner_pg/ddl/spangres_direct_schema_printer_impl.h"
#include "third_party/spanner_pg/ddl/spangres_schema_printer.h"
#include "third_party/spanner_pg/interface/emulator_parser.h"
#include "third_party/spanner_pg/interface/parser_output.h"
#include "third_party/spanner_pg/interface/pg_arena.h"
#include "third_party/spanner_pg/shims/error_shim.h"
#include "third_party/spanner_pg/shims/memory_context_pg_arena.h"

namespace spanbolt::pg {
namespace {

namespace ddl = ::google::spanner::emulator::backend::ddl;
using ::google::spanner::emulator::backend::FunctionCatalog;
using ::postgres_translator::spangres::MemoryContextPGArena;

// For the process-wide function catalog (pg/emulator_backend), which keeps the
// types it builds for as long as the process runs.
googlesql::TypeFactory* SharedTypes() {
  static absl::NoDestructor<googlesql::TypeFactory> types;
  return types.get();
}

// The emulator's MapSpangresQueryErrorToSpannerError
// (backend/query/query_engine_util.cc).
absl::Status MapQueryError(const absl::Status& status) {
  switch (status.code()) {
    case absl::StatusCode::kOk:
    case absl::StatusCode::kUnimplemented:
    case absl::StatusCode::kInvalidArgument:
    case absl::StatusCode::kInternal:
    case absl::StatusCode::kUnavailable:
      return status;
    default:
      return absl::InvalidArgumentError(status.message());
  }
}

// The emulator's TranslationOptions for PostgreSQL DDL (ParseDDLByDialect),
// with its feature flags at their defaults (common/feature_flags.h, all on).
postgres_translator::spangres::TranslationOptions DdlOptions() {
  return postgres_translator::spangres::TranslationOptions{
      .enable_nulls_ordering = true,
      .enable_interleave_in = true,
      .enable_generated_column = true,
      .enable_column_default = true,
      .enable_identity_column = true,
      .enable_default_sequence_kind = true,
      .enable_default_time_zone = true,
      .enable_jsonb_type = true,
      .enable_array_jsonb_type = true,
      .enable_create_function = true,
      .enable_create_view = true,
      .enable_expression_string = true,
      .enable_if_not_exists = true,
      .enable_change_streams = true,
      .enable_change_streams_mod_type_filter_options = true,
      .enable_change_streams_ttl_deletes_filter_option = true,
      .enable_change_streams_allow_txn_exclusion_option = true,
      .enable_change_streams_if_not_exists = true,
      .enable_change_streams_partition_mode_option = true,
      .enable_data_placement = true,
      .enable_per_placement_routing_metadata = true,
      .enable_search_index = true,
      .enable_queue = true,
      .enable_queues_per_placement_tvf_option = true,
      .enable_queue_traffic_control_options = true,
      .enable_columnar_policy = true,
      .enable_sequence = true,
      .enable_virtual_generated_column = true,
      .enable_hidden_column = true,
      .enable_serial_types = true,
      .enable_uuid_type = true,
      .enable_tables_without_primary_keys = true,
      .enable_alter_table_if_exists = true,
  };
}

absl::StatusOr<std::string> TranslateDdlImpl(const std::string& sql) {
  GOOGLESQL_ASSIGN_OR_RETURN(
      std::unique_ptr<postgres_translator::interfaces::PGArena> arena,
      MemoryContextPGArena::Init(nullptr));
  GOOGLESQL_ASSIGN_OR_RETURN(
      postgres_translator::interfaces::ParserOutput parser_output,
      postgres_translator::CheckedPgRawParserFullOutput(sql.c_str()),
      _ << "failed to parse the DDL statements.");
  GOOGLESQL_ASSIGN_OR_RETURN(
      std::unique_ptr<
          postgres_translator::spangres::PostgreSQLToSpannerDDLTranslator>
          translator,
      postgres_translator::spangres::CreatePostgreSQLToSpannerDDLTranslator());
  GOOGLESQL_ASSIGN_OR_RETURN(
      ddl::DDLStatementList list,
      translator->TranslateForEmulator(parser_output, DdlOptions()));
  GOOGLESQL_RET_CHECK_EQ(list.statement_size(), 1);
  return list.statement(0).SerializeAsString();
}

absl::StatusOr<std::string> PrintDdlImpl(const std::string& statements) {
  ddl::DDLStatementList list;
  if (!list.ParseFromString(statements)) {
    return absl::InvalidArgumentError("DDLStatementList does not parse");
  }
  GOOGLESQL_ASSIGN_OR_RETURN(
      std::unique_ptr<postgres_translator::spangres::SpangresSchemaPrinter>
          printer,
      postgres_translator::spangres::CreateSpangresDirectSchemaPrinter());
  nlohmann::json out = nlohmann::json::array();
  for (const ddl::DDLStatement& statement : list.statement()) {
    GOOGLESQL_ASSIGN_OR_RETURN(std::vector<std::string> printed,
                               printer->PrintDDLStatementForEmulator(statement));
    for (std::string& s : printed) out.push_back(std::move(s));
  }
  return out.dump();
}

// spanner_pg turns PostgreSQL's ereport into a C++ exception and catches it
// around every PostgreSQL call. Anything else escaping must not unwind into
// Rust.
template <typename F>
absl::StatusOr<std::string> Guarded(F f) {
  try {
    return f();
  } catch (const std::exception& e) {
    return absl::InternalError(e.what());
  } catch (...) {
    return absl::InternalError("unknown C++ exception in spanner_pg");
  }
}

}  // namespace

const googlesql::Type* NumericType() {
  return postgres_translator::spangres::datatypes::GetPgNumericType();
}

const googlesql::Type* JsonbType() {
  return postgres_translator::spangres::datatypes::GetPgJsonbType();
}

absl::StatusOr<std::string> Analyze(const std::string& sql,
                                    googlesql::EnumerableCatalog* tables,
                                    googlesql::AnalyzerOptions options) {
  return Guarded([&]() -> absl::StatusOr<std::string> {
    // Per-call factory: the catalog's factory stays read-only so translations
    // run concurrently.
    googlesql::TypeFactory call_factory;
    options.CreateDefaultArenasIfNotSet();
    GOOGLESQL_ASSIGN_OR_RETURN(
        std::unique_ptr<postgres_translator::interfaces::PGArena> arena,
        MemoryContextPGArena::Init(nullptr));
    // PG needs ASC NULLS LAST and DESC NULLS FIRST for functions implemented
    // as a SQL rewrite.
    options.mutable_language()->EnableLanguageFeature(
        googlesql::FEATURE_NULLS_FIRST_LAST_IN_ORDER_BY);
    absl::StatusOr<std::unique_ptr<const googlesql::AnalyzerOutput>> output =
        postgres_translator::spangres::ParseAndAnalyzePostgreSQL(
            sql, tables, options, &call_factory,
            std::make_unique<FunctionCatalog>(SharedTypes()));
    if (!output.ok()) return MapQueryError(output.status());

    googlesql::AnyResolvedStatementProto proto;
    googlesql::Type::FileDescriptorSetMap fdsets;
    GOOGLESQL_RETURN_IF_ERROR(
        (*output)->resolved_statement()->SaveTo(&fdsets, &proto));
    return proto.SerializeAsString();
  });
}

absl::StatusOr<std::string> TranslateDdl(const std::string& sql) {
  return Guarded([&] { return TranslateDdlImpl(sql); });
}

absl::StatusOr<std::string> PrintDdl(const std::string& statements) {
  return Guarded([&] { return PrintDdlImpl(statements); });
}

}  // namespace spanbolt::pg
