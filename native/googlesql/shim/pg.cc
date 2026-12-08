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
#include "googlesql/public/simple_catalog.h"
#include "googlesql/public/types/type_factory.h"
#include "googlesql/resolved_ast/resolved_ast.h"
#include "googlesql/resolved_ast/resolved_ast.pb.h"
#include "nlohmann/json.hpp"
#include "third_party/spanner_pg/datatypes/extended/conversion_finder.h"
#include "third_party/spanner_pg/datatypes/extended/pg_jsonb_type.h"
#include "third_party/spanner_pg/datatypes/extended/pg_numeric_type.h"
#include "third_party/spanner_pg/datatypes/extended/pg_oid_type.h"
#include "third_party/spanner_pg/ddl/ddl_translator.h"
#include "third_party/spanner_pg/ddl/pg_to_spanner_ddl_translator.h"
#include "third_party/spanner_pg/ddl/spangres_direct_schema_printer_impl.h"
#include "third_party/spanner_pg/ddl/spangres_schema_printer.h"
#include "absl/container/flat_hash_map.h"
#include "absl/container/flat_hash_set.h"
#include "googlesql/public/catalog.h"
#include "absl/strings/ascii.h"
#include "absl/strings/cord.h"
#include "absl/strings/str_cat.h"
#include "absl/strings/str_join.h"
#include "absl/strings/strip.h"
#include "googlesql/public/function.h"
#include "googlesql/public/function_signature.h"
#include "googlesql/public/value.h"
#include "googlesql/public/value.pb.h"
#include "third_party/spanner_pg/catalog/emulator_functions.h"
#include "third_party/spanner_pg/interface/datetime_evaluators.h"
#include "third_party/spanner_pg/interface/emulator_parser.h"
#include "third_party/spanner_pg/interface/ereport.h"
#include "third_party/spanner_pg/interface/formatting_evaluators.h"
#include "third_party/spanner_pg/interface/parser_output.h"
#include "third_party/spanner_pg/interface/pg_arena.h"
#include "third_party/spanner_pg/interface/pg_timezone.h"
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

// The emulator's MapSpangresDDLErrorToSpannerError
// (backend/schema/updater/schema_updater.cc).
absl::Status MapDdlError(const absl::Status& status) {
  switch (status.code()) {
    case absl::StatusCode::kOk:
      return status;
    case absl::StatusCode::kFailedPrecondition:
    case absl::StatusCode::kUnimplemented:
    case absl::StatusCode::kInvalidArgument:
    case absl::StatusCode::kNotFound:
    case absl::StatusCode::kOutOfRange:
      return absl::InvalidArgumentError(status.message());
    default:
      return absl::UnavailableError(
          "Error processing PostgreSQL DDL statements, retry may succeed.");
  }
}

std::string TranslationJson(
    const postgres_translator::interfaces::ExpressionTranslateResult& r) {
  nlohmann::json out = {{"pg", r.original_postgresql_expression},
                        {"googlesql", r.translated_googlesql_expression}};
  return out.dump();
}

absl::StatusOr<std::string> TranslateExpressionImpl(
    const std::string& expression, const std::string& table_name,
    googlesql::Catalog* tables, googlesql::AnalyzerOptions options) {
  // The emulator translates over a catalog of just the table, in a nested
  // catalog for a named schema.
  std::vector<std::string> path;
  std::string schema_part;
  if (auto dot = table_name.rfind('.'); dot != std::string::npos) {
    schema_part = table_name.substr(0, dot);
    path = {schema_part, table_name.substr(dot + 1)};
  } else {
    path = {table_name};
  }
  const googlesql::Table* table = nullptr;
  GOOGLESQL_RETURN_IF_ERROR(tables->FindTable(path, &table));
  googlesql::SimpleCatalog catalog("pg simple catalog");
  if (schema_part.empty()) {
    catalog.AddTable(table);
  } else {
    catalog.MakeOwnedSimpleCatalog(schema_part)->AddTable(table);
  }
  googlesql::TypeFactory call_factory;
  options.CreateDefaultArenasIfNotSet();
  GOOGLESQL_ASSIGN_OR_RETURN(
      std::unique_ptr<postgres_translator::interfaces::PGArena> arena,
      MemoryContextPGArena::Init(nullptr));
  absl::StatusOr<postgres_translator::interfaces::ExpressionTranslateResult>
      result = postgres_translator::spangres::TranslateTableLevelExpression(
          expression, table_name, catalog, options, &call_factory,
          std::make_unique<FunctionCatalog>(SharedTypes()),
          /*table_in_named_catalog=*/true);
  if (!result.ok()) return MapDdlError(result.status());
  return TranslationJson(*result);
}

absl::StatusOr<std::string> TranslateViewImpl(
    const std::string& query, googlesql::EnumerableCatalog* tables,
    googlesql::AnalyzerOptions options) {
  // The emulator's MakeGoogleSqlAnalyzerOptionsForViewsAndFunctions
  // (backend/query/analyzer_options.cc).
  googlesql::LanguageOptions language = options.language();
  language.EnableLanguageFeature(googlesql::FEATURE_NULLS_FIRST_LAST_IN_ORDER_BY);
  language.SetSupportedStatementKinds({
      googlesql::RESOLVED_CREATE_VIEW_STMT,
      googlesql::RESOLVED_CREATE_FUNCTION_STMT,
  });
  language.set_name_resolution_mode(googlesql::NAME_RESOLUTION_STRICT);
  options.set_language(language);
  options.set_prune_unused_columns(true);
  options.CreateDefaultArenasIfNotSet();
  googlesql::TypeFactory call_factory;
  GOOGLESQL_ASSIGN_OR_RETURN(
      std::unique_ptr<postgres_translator::interfaces::PGArena> arena,
      MemoryContextPGArena::Init(nullptr));
  absl::StatusOr<postgres_translator::interfaces::ExpressionTranslateResult>
      result = postgres_translator::spangres::TranslateQueryInView(
          query, *tables, options, &call_factory,
          std::make_unique<FunctionCatalog>(SharedTypes()));
  if (!result.ok()) return MapDdlError(result.status());
  return TranslationJson(*result);
}

// spanner_pg turns PostgreSQL's ereport into a C++ exception and catches it
// around every PostgreSQL call. Anything else escaping must not unwind into
// Rust.
template <typename F>
auto GuardedAny(F f) -> decltype(f()) {
  try {
    return f();
  } catch (const std::exception& e) {
    return absl::InternalError(e.what());
  } catch (...) {
    return absl::InternalError("unknown C++ exception in spanner_pg");
  }
}

template <typename F>
absl::StatusOr<std::string> Guarded(F f) {
  return GuardedAny(std::move(f));
}

// --- Function evaluation -----------------------------------------------------

namespace dt = ::postgres_translator::spangres::datatypes;

absl::StatusOr<const googlesql::Type*> TypeByName(absl::string_view name) {
  if (const googlesql::Type* pg = ExtendedType(std::string(name))) return pg;
  namespace t = googlesql::types;
  if (absl::ConsumePrefix(&name, "ARRAY<") && absl::ConsumeSuffix(&name, ">")) {
    GOOGLESQL_ASSIGN_OR_RETURN(const googlesql::Type* element, TypeByName(name));
    const googlesql::ArrayType* array = nullptr;
    GOOGLESQL_RETURN_IF_ERROR(SharedTypes()->MakeArrayType(element, &array));
    return array;
  }
  static const auto* simple =
      new absl::flat_hash_map<std::string, const googlesql::Type*>{
          {"BOOL", t::BoolType()},       {"INT64", t::Int64Type()},
          {"FLOAT32", t::FloatType()},   {"FLOAT64", t::DoubleType()},
          {"NUMERIC", t::NumericType()}, {"STRING", t::StringType()},
          {"BYTES", t::BytesType()},     {"DATE", t::DateType()},
          {"TIMESTAMP", t::TimestampType()}, {"JSON", t::JsonType()},
          {"INTERVAL", t::IntervalType()},   {"UUID", t::UuidType()},
      };
  auto it = simple->find(name);
  if (it == simple->end()) {
    return absl::UnimplementedError(
        absl::StrCat("PostgreSQL functions over type ", name));
  }
  return it->second;
}

absl::StatusOr<googlesql::Value> FromProto(const googlesql::ValueProto& proto,
                                           const googlesql::Type* type) {
  if (proto.value_case() == googlesql::ValueProto::VALUE_NOT_SET) {
    return googlesql::Value::Null(type);
  }
  if (type == dt::GetPgNumericType()) {
    GOOGLESQL_RET_CHECK(proto.has_string_value());
    // Normalized through PostgreSQL's numeric_in, which needs an arena.
    return dt::CreatePgNumericValueWithMemoryContext(proto.string_value());
  }
  if (type == dt::GetPgJsonbType()) {
    GOOGLESQL_RET_CHECK(proto.has_string_value());
    return dt::CreatePgJsonbValueFromNormalized(absl::Cord(proto.string_value()));
  }
  if (type == dt::GetPgOidType()) {
    GOOGLESQL_RET_CHECK(proto.has_int64_value());
    GOOGLESQL_RET_CHECK(proto.int64_value() >= 0 &&
                        proto.int64_value() <= UINT32_MAX);
    return dt::CreatePgOidValue(static_cast<uint32_t>(proto.int64_value()));
  }
  if (type->IsArray()) {
    GOOGLESQL_RET_CHECK(proto.has_array_value());
    std::vector<googlesql::Value> elements;
    elements.reserve(proto.array_value().element_size());
    for (const googlesql::ValueProto& e : proto.array_value().element()) {
      GOOGLESQL_ASSIGN_OR_RETURN(googlesql::Value v,
                                 FromProto(e, type->AsArray()->element_type()));
      elements.push_back(std::move(v));
    }
    return googlesql::Value::MakeArray(type->AsArray(), std::move(elements));
  }
  return googlesql::Value::Deserialize(proto, type);
}

absl::Status ToProto(const googlesql::Value& value, googlesql::ValueProto* out) {
  out->Clear();
  if (value.is_null()) return absl::OkStatus();
  const googlesql::Type* type = value.type();
  if (type == dt::GetPgNumericType()) {
    GOOGLESQL_ASSIGN_OR_RETURN(absl::Cord text,
                               dt::GetPgNumericNormalizedValue(value));
    out->set_string_value(std::string(text));
    return absl::OkStatus();
  }
  if (type == dt::GetPgJsonbType()) {
    GOOGLESQL_ASSIGN_OR_RETURN(absl::Cord text,
                               dt::GetPgJsonbNormalizedValue(value));
    out->set_string_value(std::string(text));
    return absl::OkStatus();
  }
  if (type == dt::GetPgOidType()) {
    GOOGLESQL_ASSIGN_OR_RETURN(int64_t oid, dt::GetPgOidValue(value));
    out->set_int64_value(oid);
    return absl::OkStatus();
  }
  if (type->IsArray()) {
    auto* array = out->mutable_array_value();
    for (const googlesql::Value& e : value.elements()) {
      GOOGLESQL_RETURN_IF_ERROR(ToProto(e, array->add_element()));
    }
    return absl::OkStatus();
  }
  return value.Serialize(out);
}

// The emulator defines five functions itself (AddPGLambdaFunctions in
// backend/query/function_catalog.cc) so that they read the default time zone
// of its latest schema. Here the time zone comes with the function instead, so
// two databases never share it. Otherwise the same as the emulator's
// PGFunctionEvaluator: a PostgreSQL memory arena and time zone for the call,
// and PostgreSQL's caches dropped after it.
absl::StatusOr<googlesql::FunctionEvaluator> TimeZoneEvaluator(
    absl::string_view name, const std::string& time_zone) {
  using Eval = absl::StatusOr<googlesql::Value> (*)(
      absl::Span<const googlesql::Value>);
  namespace pt = ::postgres_translator;
  namespace fe = ::postgres_translator::function_evaluators;
  Eval eval = nullptr;
  bool number_cache = false;
  bool datetime_cache = false;
  if (name == pt::kPGToCharFunctionName) {
    eval = pt::EvalToChar;
    number_cache = datetime_cache = true;
  } else if (name == pt::kPGExtractFunctionName) {
    eval = pt::EvalExtract;
    datetime_cache = true;
  } else if (name == pt::kPGCastToTimestampFunctionName) {
    eval = pt::EvalCastToTimestamp;
    datetime_cache = true;
  } else if (name == pt::kPGCastToStringFunctionName) {
    eval = pt::EvalCastToString;
  } else if (name == pt::kPGTimestamptzTruncFunctionName) {
    eval = pt::EvalTimestamptzTrunc;
    datetime_cache = true;
  } else if (name == pt::kPGToTimestampFunctionName) {
    // The emulator's evaluator always reads America/Los_Angeles; Cloud Spanner
    // reads the database's time zone. The caller picks which.
    eval = [](absl::Span<const googlesql::Value> args)
        -> absl::StatusOr<googlesql::Value> {
      GOOGLESQL_RET_CHECK(args.size() == 2);
      if (args[0].is_null() || args[1].is_null()) {
        return googlesql::Value::NullTimestamp();
      }
      GOOGLESQL_ASSIGN_OR_RETURN(
          absl::Time result, fe::ToTimestamp(args[0].string_value(),
                                             args[1].string_value()));
      return googlesql::Value::Timestamp(result);
    };
    datetime_cache = true;
  } else {
    return absl::NotFoundError("not a time zone function");
  }
  return googlesql::FunctionEvaluator(
      [eval, number_cache, datetime_cache, time_zone](
          absl::Span<const googlesql::Value> args)
          -> absl::StatusOr<googlesql::Value> {
        GOOGLESQL_ASSIGN_OR_RETURN(
            std::unique_ptr<postgres_translator::interfaces::PGArena> arena,
            MemoryContextPGArena::Init(nullptr));
        GOOGLESQL_RETURN_IF_ERROR(
            pt::interfaces::InitPGTimezone(time_zone.c_str()));
        absl::StatusOr<googlesql::Value> result = eval(args);
        if (number_cache) fe::CleanupPostgresNumberCache();
        if (datetime_cache) fe::CleanupPostgresDateTimeCache();
        pt::interfaces::CleanupPGTimezone();
        return result;
      });
}

}  // namespace

struct Function {
  googlesql::FunctionEvaluator eval;
  std::vector<const googlesql::Type*> args;
};

absl::StatusOr<Function*> NewFunction(const std::string& json) {
  return GuardedAny([&]() -> absl::StatusOr<Function*> {
    nlohmann::json doc = nlohmann::json::parse(json, nullptr,
                                               /*allow_exceptions=*/false);
    if (doc.is_discarded() || !doc.is_object() || !doc["name"].is_string() ||
        !doc["args"].is_array() || !doc["ret"].is_string()) {
      return absl::InvalidArgumentError("function JSON is malformed");
    }
    auto function = std::make_unique<Function>();
    const std::string name = doc["name"].get<std::string>();
    std::vector<googlesql::FunctionArgumentType> args;
    for (const nlohmann::json& a : doc["args"]) {
      if (!a.is_string()) return absl::InvalidArgumentError("argument type");
      GOOGLESQL_ASSIGN_OR_RETURN(const googlesql::Type* type,
                                 TypeByName(a.get<std::string>()));
      function->args.push_back(type);
      args.emplace_back(type);
    }
    GOOGLESQL_ASSIGN_OR_RETURN(const googlesql::Type* ret,
                               TypeByName(doc["ret"].get<std::string>()));
    std::string time_zone = doc.value("time_zone", "America/Los_Angeles");

    FunctionCatalog catalog(SharedTypes());
    const googlesql::Function* found = nullptr;
    catalog.GetFunction(name, &found);
    if (found == nullptr) {
      return absl::UnimplementedError(
          absl::StrCat("The PostgreSQL function ", name, " has no evaluator"));
    }
    // Some evaluators ABSL_CHECK their argument count, which would abort the
    // process: the count has to fit one of the function's signatures. The
    // analyzer fills in PostgreSQL's defaults, so jsonb_set always has its
    // fourth argument (EvalJsonbSet checks for 4, or 5 from jsonb_set_lax).
    bool arity = false;
    for (const googlesql::FunctionSignature& s : found->signatures()) {
      int required = 0, optional = 0;
      bool repeated = false;
      for (const googlesql::FunctionArgumentType& a : s.arguments()) {
        if (a.repeated()) repeated = true;
        else if (a.optional()) ++optional;
        else ++required;
      }
      int n = static_cast<int>(args.size());
      if (n >= required && (repeated || n <= required + optional)) arity = true;
    }
    if (name == "pg.jsonb_set" && args.size() != 4) arity = false;
    if (!arity) {
      return absl::InvalidArgumentError(absl::StrCat(
          "No signature of ", name, " takes ", args.size(), " arguments"));
    }

    absl::StatusOr<googlesql::FunctionEvaluator> tz =
        TimeZoneEvaluator(name, time_zone);
    if (tz.ok()) {
      function->eval = *std::move(tz);
      return function.release();
    }
    if (found->GetFunctionEvaluatorFactory() == nullptr) {
      return absl::UnimplementedError(
          absl::StrCat("The PostgreSQL function ", name, " has no evaluator"));
    }
    googlesql::FunctionSignature signature(googlesql::FunctionArgumentType(ret),
                                           googlesql::FunctionArgumentTypeList(args),
                                           /*context_id=*/int64_t{0});
    GOOGLESQL_ASSIGN_OR_RETURN(function->eval,
                               found->GetFunctionEvaluatorFactory()(signature));
    return function.release();
  });
}

void DeleteFunction(Function* function) { delete function; }

absl::StatusOr<std::string> CallFunction(const Function& function,
                                         const std::string& bytes) {
  return Guarded([&]() -> absl::StatusOr<std::string> {
    googlesql::ValueProto proto;
    if (!proto.ParseFromString(bytes) || !proto.has_array_value()) {
      return absl::InvalidArgumentError("arguments do not parse");
    }
    const auto& elements = proto.array_value().element();
    GOOGLESQL_RET_CHECK_EQ(elements.size(), function.args.size());
    std::vector<googlesql::Value> args;
    args.reserve(elements.size());
    for (int i = 0; i < elements.size(); ++i) {
      GOOGLESQL_ASSIGN_OR_RETURN(googlesql::Value v,
                                 FromProto(elements[i], function.args[i]));
      args.push_back(std::move(v));
    }
    absl::StatusOr<googlesql::Value> result;
    try {
      result = function.eval(args);
    } catch (const postgres_translator::PostgresEreportException& e) {
      // Every PostgreSQL call in spanner_pg's evaluators is checked; this is
      // the backstop. The arena is gone already (it unwound), and the time
      // zone must not stay set for the next call on this thread.
      postgres_translator::interfaces::CleanupPGTimezone();
      return absl::InvalidArgumentError(e.what());
    }
    if (!result.ok()) return result.status();
    googlesql::ValueProto out;
    GOOGLESQL_RETURN_IF_ERROR(ToProto(*result, &out));
    return out.SerializeAsString();
  });
}

const googlesql::Type* ExtendedType(const std::string& name) {
  namespace dt = postgres_translator::spangres::datatypes;
  if (name == "PG.NUMERIC") return dt::GetPgNumericType();
  if (name == "PG.JSONB") return dt::GetPgJsonbType();
  if (name == "PG.OID") return dt::GetPgOidType();
  if (name == "ARRAY<PG.NUMERIC>") return dt::GetPgNumericArrayType();
  if (name == "ARRAY<PG.JSONB>") return dt::GetPgJsonbArrayType();
  if (name == "ARRAY<PG.OID>") return dt::GetPgOidArrayType();
  return nullptr;
}

namespace {

// The emulator's function catalog as a GoogleSQL catalog: functions by the
// names the emulator's backend catalog looks them up, `pg.*` and the GoogleSQL
// functions with the extended types' signatures (`abs`, `$add`, ...), and the
// extended types.
class EmulatorFunctions : public googlesql::Catalog {
 public:
  EmulatorFunctions() : functions_(SharedTypes()) {}

  std::string FullName() const override { return "pg_functions"; }

  absl::Status FindFunction(const absl::Span<const std::string>& path,
                            const googlesql::Function** function,
                            const FindOptions& options) override {
    functions_.GetFunction(absl::AsciiStrToLower(absl::StrJoin(path, ".")),
                           function);
    if (*function != nullptr) return absl::OkStatus();
    return FunctionNotFoundError(path);
  }

  // The extended types by name (`PG.NUMERIC`), in casts and in the row type
  // the expression is analysed over.
  absl::Status FindType(const absl::Span<const std::string>& path,
                        const googlesql::Type** type,
                        const FindOptions& options) override {
    *type = ExtendedType(absl::AsciiStrToUpper(absl::StrJoin(path, ".")));
    if (*type != nullptr) return absl::OkStatus();
    return TypeNotFoundError(path);
  }

  // Casts to and from the extended types (`'{"a":1}'::jsonb` in a DEFAULT), as
  // the emulator's backend/query/catalog.cc finds them.
  absl::Status FindConversion(const googlesql::Type* from_type,
                              const googlesql::Type* to_type,
                              const FindConversionOptions& options,
                              googlesql::Conversion* conversion) override {
    GOOGLESQL_ASSIGN_OR_RETURN(
        *conversion,
        postgres_translator::spangres::datatypes::FindExtendedTypeConversion(
            from_type, to_type, options));
    return absl::OkStatus();
  }

 private:
  FunctionCatalog functions_;
};

}  // namespace

googlesql::Catalog* Functions() {
  static EmulatorFunctions* functions = new EmulatorFunctions();
  return functions;
}

void AddEmulatorSignatures(googlesql::SimpleCatalog* builtins) {
  for (auto& pg : postgres_translator::GetSpannerPGFunctions("spanner")) {
    const googlesql::Function* builtin = nullptr;
    if (!builtins->GetFunction(absl::AsciiStrToLower(pg->Name()), &builtin).ok() ||
        builtin == nullptr) {
      continue;
    }
    // The emulator makes its alias copies (CEILING for CEIL) before it adds
    // these signatures, so an alias keeps GoogleSQL's own.
    googlesql::FunctionOptions options = builtin->function_options().Copy();
    std::string alias = options.alias_name;
    options.set_alias_name("");
    std::unique_ptr<googlesql::Function> aliased;
    if (!alias.empty()) {
      aliased = std::make_unique<googlesql::Function>(
          builtin->Name(), builtin->GetGroup(), builtin->mode(),
          builtin->signatures(), options.Copy());
    }
    auto merged = std::make_unique<googlesql::Function>(
        builtin->Name(), builtin->GetGroup(), builtin->mode(), pg->signatures(),
        std::move(options));
    for (const auto& sig : builtin->signatures()) merged->AddSignature(sig);
    builtins->RemoveFunctions(
        [builtin](const googlesql::Function* f) { return f == builtin; });
    builtins->AddOwnedFunction(std::move(merged));
    if (aliased != nullptr) builtins->AddOwnedFunction(alias, std::move(aliased));
  }
}

namespace {

// The engine catalog a query is translated over: the database's tables, and
// the functions of the emulator's function catalog, as the emulator's
// backend/query/catalog.cc provides both. spanner_pg resolves only UDFs
// through it (SpangresUserCatalog), but the functions it implements as a SQL
// rewrite (pg.array_overlap, array slices, ...) are resolved over it with
// GoogleSQL's builtins (`$or`, `$case_no_value`, ...).
class TablesAndFunctions : public googlesql::EnumerableCatalog {
 public:
  explicit TablesAndFunctions(googlesql::EnumerableCatalog* tables)
      : tables_(tables), functions_(SharedTypes()) {}

  std::string FullName() const override { return tables_->FullName(); }

  absl::Status FindTable(const absl::Span<const std::string>& path,
                         const googlesql::Table** table,
                         const FindOptions& options) override {
    return tables_->FindTable(path, table, options);
  }
  absl::Status FindSequence(const absl::Span<const std::string>& path,
                            const googlesql::Sequence** sequence,
                            const FindOptions& options) override {
    return tables_->FindSequence(path, sequence, options);
  }
  absl::Status FindType(const absl::Span<const std::string>& path,
                        const googlesql::Type** type,
                        const FindOptions& options) override {
    return tables_->FindType(path, type, options);
  }
  absl::Status FindTableValuedFunction(
      const absl::Span<const std::string>& path,
      const googlesql::TableValuedFunction** function,
      const FindOptions& options) override {
    return tables_->FindTableValuedFunction(path, function, options);
  }
  absl::Status FindFunction(const absl::Span<const std::string>& path,
                            const googlesql::Function** function,
                            const FindOptions& options) override {
    absl::Status status = tables_->FindFunction(path, function, options);
    if (!absl::IsNotFound(status)) return status;
    // By the full name, as the emulator's catalog keeps them (`pg.array_length`).
    functions_.GetFunction(absl::StrJoin(path, "."), function);
    if (*function != nullptr) return absl::OkStatus();
    return status;
  }

  absl::Status GetCatalogs(
      absl::flat_hash_set<const googlesql::Catalog*>* output) const override {
    return tables_->GetCatalogs(output);
  }
  absl::Status GetTables(
      absl::flat_hash_set<const googlesql::Table*>* output) const override {
    return tables_->GetTables(output);
  }
  absl::Status GetTypes(
      absl::flat_hash_set<const googlesql::Type*>* output) const override {
    return tables_->GetTypes(output);
  }
  absl::Status GetFunctions(
      absl::flat_hash_set<const googlesql::Function*>* output) const override {
    GOOGLESQL_RETURN_IF_ERROR(tables_->GetFunctions(output));
    functions_.GetFunctions(output);
    return absl::OkStatus();
  }

 private:
  googlesql::EnumerableCatalog* tables_;
  FunctionCatalog functions_;
};

}  // namespace

absl::StatusOr<std::string> Analyze(const std::string& sql,
                                    googlesql::EnumerableCatalog* tables,
                                    googlesql::AnalyzerOptions options) {
  return Guarded([&]() -> absl::StatusOr<std::string> {
    TablesAndFunctions catalog(tables);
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
            sql, &catalog, options, &call_factory,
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

absl::StatusOr<std::string> TranslateExpression(
    const std::string& expression, const std::string& table,
    googlesql::Catalog* tables, googlesql::AnalyzerOptions options) {
  return Guarded([&] {
    return TranslateExpressionImpl(expression, table, tables,
                                   std::move(options));
  });
}

absl::StatusOr<std::string> TranslateView(const std::string& query,
                                          googlesql::EnumerableCatalog* tables,
                                          googlesql::AnalyzerOptions options) {
  return Guarded(
      [&] { return TranslateViewImpl(query, tables, std::move(options)); });
}

}  // namespace spanbolt::pg
