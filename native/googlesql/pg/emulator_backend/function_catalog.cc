// spanbolt: the function lookup behind spanner_pg's builtin function catalog. Ported from the
// emulator's backend/query/function_catalog.cc (Apache-2.0): GoogleSQL builtins with Spanner's
// options, Spanner's own functions, function aliases, AI functions, spanner_pg's PostgreSQL
// functions and TVFs, the time-zone dependent PostgreSQL functions, and Cloud Spanner's jsonb
// path functions (production translations only). Signatures only: spanbolt evaluates the resolved
// AST itself, so the emulator's evaluators (and the model, sequence and schema plumbing they need)
// stay out. Not yet: ML.PREDICT TVFs.
#include "backend/query/function_catalog.h"

#include <memory>
#include <string>
#include <utility>
#include <vector>

#include "googlesql/public/builtin_function_options.h"
#include "googlesql/public/function.h"
#include "googlesql/public/language_options.h"
#include "googlesql/public/simple_catalog.h"
#include "absl/container/flat_hash_map.h"
#include "absl/log/check.h"
#include "absl/status/status.h"
#include "absl/strings/ascii.h"
#include "googlesql/public/function_signature.h"
#include "third_party/spanner_pg/catalog/emulator_functions.h"
#include "third_party/spanner_pg/datatypes/extended/pg_jsonb_type.h"
#include "third_party/spanner_pg/datatypes/extended/pg_numeric_type.h"

namespace google::spanner::emulator::backend {
namespace {

// The emulator's MakeGoogleSqlLanguageOptions (backend/query/analyzer_options.cc).
googlesql::LanguageOptions SpannerLanguageOptions() {
  googlesql::LanguageOptions options;
  options.set_name_resolution_mode(googlesql::NAME_RESOLUTION_DEFAULT);
  options.set_product_mode(googlesql::PRODUCT_EXTERNAL);
  options.SetEnabledLanguageFeatures({
      googlesql::FEATURE_EXTENDED_TYPES,
      googlesql::FEATURE_FUNCTION_ARGUMENTS_WITH_DEFAULTS,
      googlesql::FEATURE_NAMED_ARGUMENTS,
      googlesql::FEATURE_NUMERIC_TYPE,
      googlesql::FEATURE_TABLESAMPLE,
      googlesql::FEATURE_TIMESTAMP_NANOS,
      googlesql::FEATURE_HAVING_IN_AGGREGATE,
      googlesql::FEATURE_NULL_HANDLING_MODIFIER_IN_AGGREGATE,
      googlesql::FEATURE_ORDER_BY_IN_AGGREGATE,
      googlesql::FEATURE_LIMIT_IN_AGGREGATE,
      googlesql::FEATURE_ORDER_BY_COLLATE,
      googlesql::FEATURE_SELECT_STAR_EXCEPT_REPLACE,
      googlesql::FEATURE_SAFE_FUNCTION_CALL,
      googlesql::FEATURE_JSON_KEYS_FUNCTION,
      googlesql::FEATURE_JSON_TYPE,
      googlesql::FEATURE_JSON_ARRAY_FUNCTIONS,
      googlesql::FEATURE_JSON_CONSTRUCTOR_FUNCTIONS,
      googlesql::FEATURE_JSON_CONTAINS_FUNCTION,
      googlesql::FEATURE_JSON_MUTATOR_FUNCTIONS,
      googlesql::FEATURE_JSON_STRICT_NUMBER_PARSING,
      googlesql::FEATURE_JSON_VALUE_EXTRACTION_FUNCTIONS,
      googlesql::FEATURE_JSON_LAX_VALUE_EXTRACTION_FUNCTIONS,
      googlesql::FEATURE_DML_RETURNING,
      googlesql::FEATURE_WITH_EXPRESSION,
      googlesql::FEATURE_TABLE_VALUED_FUNCTIONS,
      googlesql::FEATURE_TOKENIZED_SEARCH,
      googlesql::FEATURE_ADDITIONAL_STRING_FUNCTIONS,
      googlesql::FEATURE_SEQUENCE_ARG,
      googlesql::FEATURE_JSON_ARRAY_VALUE_EXTRACTION_FUNCTIONS,
      googlesql::FEATURE_JSON_MORE_VALUE_EXTRACTION_FUNCTIONS,
      googlesql::FEATURE_JSON_TYPE_COMPARISON,
      googlesql::FEATURE_JSON_TYPE_COMPARISON_COERCION,
      googlesql::FEATURE_CAST_TO_JSON_TYPE,
      googlesql::FEATURE_ENABLE_FLOAT_DISTANCE_FUNCTIONS,
      googlesql::FEATURE_DOT_PRODUCT,
      googlesql::FEATURE_INTERVAL_TYPE,
      googlesql::FEATURE_UUID_TYPE,
      googlesql::FEATURE_FOR_UPDATE,
      googlesql::FEATURE_INLINE_LAMBDA_ARGUMENT,
      googlesql::FEATURE_IS_DISTINCT,
  });
  return options;
}

struct Functions {
  absl::flat_hash_map<std::string, std::unique_ptr<googlesql::Function>> by_name;
  absl::flat_hash_map<std::string, std::unique_ptr<googlesql::TableValuedFunction>>
      tvfs;
};

void Put(Functions& f, std::unique_ptr<googlesql::Function> function) {
  f.by_name[absl::AsciiStrToLower(function->Name())] = std::move(function);
}

using googlesql::FunctionArgumentType;
using googlesql::FunctionArgumentTypeOptions;
using googlesql::FunctionSignature;

std::unique_ptr<googlesql::Function> Scalar(
    const std::string& name, const std::string& catalog_name,
    std::vector<FunctionSignature> signatures,
    googlesql::FunctionOptions options = googlesql::FunctionOptions()) {
  return std::make_unique<googlesql::Function>(
      name, catalog_name, googlesql::Function::SCALAR, std::move(signatures),
      std::move(options));
}

FunctionArgumentType Named(const googlesql::Type* type, const char* name) {
  return FunctionArgumentType(
      type, FunctionArgumentTypeOptions().set_argument_name(
                name, googlesql::kPositionalOrNamed));
}

// The emulator's AddSpannerFunctions and AddMlFunctions (common/constants.h
// names, backend/query/function_catalog.cc signatures).
void AddSpannerFunctions(Functions& f, googlesql::TypeFactory* types,
                         const std::string& c) {
  namespace t = googlesql::types;
  googlesql::FunctionOptions strict;
  strict.set_arguments_are_coercible(false);
  strict.set_supports_safe_error_mode(false);
  Put(f, Scalar("pending_commit_timestamp", c,
                {FunctionSignature(t::TimestampType(), {}, nullptr)}));
  Put(f, Scalar("bit_reverse", c,
                {FunctionSignature(t::Int64Type(),
                                   {t::Int64Type(), t::BoolType()}, nullptr)},
                strict));
  Put(f, Scalar("get_internal_sequence_state", c,
                {FunctionSignature(t::Int64Type(),
                                   {FunctionArgumentType::AnySequence()}, nullptr),
                 FunctionSignature(t::Int64Type(), {t::StringType()}, nullptr)},
                strict));
  Put(f, Scalar("get_table_column_identity_state", c,
                {FunctionSignature(t::Int64Type(), {t::StringType()}, nullptr)},
                strict));
  googlesql::FunctionOptions volatile_strict = strict;
  volatile_strict.set_volatility(googlesql::FunctionEnums::VOLATILE);
  Put(f, Scalar("get_next_sequence_value", c,
                {FunctionSignature(t::Int64Type(),
                                   {FunctionArgumentType::AnySequence()}, nullptr),
                 FunctionSignature(t::Int64Type(), {t::StringType()}, nullptr)},
                volatile_strict));

  googlesql::FunctionOptions safe;
  safe.set_supports_safe_error_mode(true);
  Put(f, Scalar("ai.if", c,
                {FunctionSignature(t::BoolType(),
                                   {Named(t::StringType(), "prompt")}, nullptr)},
                safe));
  Put(f, Scalar("ai.score", c,
                {FunctionSignature(t::DoubleType(),
                                   {Named(t::StringType(), "prompt")}, nullptr)},
                safe));
  const googlesql::StructType* category = nullptr;
  CHECK_OK(types->MakeStructType(
      {{"label", t::StringType()}, {"description", t::StringType()}}, &category));
  const googlesql::ArrayType* categories = nullptr;
  CHECK_OK(types->MakeArrayType(category, &categories));
  const googlesql::Type* jsonb =
      postgres_translator::spangres::datatypes::GetPgJsonbType();
  std::vector<FunctionSignature> classify;
  for (const googlesql::Type* arg :
       {static_cast<const googlesql::Type*>(t::StringArrayType()),
        static_cast<const googlesql::Type*>(categories), jsonb}) {
    classify.emplace_back(
        t::StringType(),
        std::vector<FunctionArgumentType>{Named(t::StringType(), "prompt"),
                                          Named(arg, "categories")},
        nullptr);
  }
  Put(f, Scalar("ai.classify", c, std::move(classify), safe));
  Put(f, Scalar("ml_predict_row", c,
                {FunctionSignature(jsonb,
                                   {Named(t::StringType(), "model_endpoint"),
                                    Named(jsonb, "args")},
                                   nullptr),
                 FunctionSignature(jsonb,
                                   {Named(jsonb, "model_endpoint"),
                                    Named(jsonb, "args")},
                                   nullptr)}));
}

// The emulator's AddPGLambdaFunctions: PostgreSQL functions whose evaluators
// read the schema's default time zone, so the emulator defines them itself.
void AddPGTimeZoneFunctions(Functions& f, const std::string& c) {
  namespace t = googlesql::types;
  const googlesql::Type* numeric =
      postgres_translator::spangres::datatypes::GetPgNumericType();
  googlesql::FunctionOptions strict;
  strict.set_arguments_are_coercible(false);
  strict.set_supports_safe_error_mode(false);
  std::vector<FunctionSignature> to_char;
  for (const googlesql::Type* arg :
       {t::Int64Type(), t::TimestampType(), t::DoubleType(), t::FloatType(),
        numeric, t::IntervalType()}) {
    to_char.emplace_back(t::StringType(),
                         std::vector<FunctionArgumentType>{arg, t::StringType()},
                         nullptr);
  }
  Put(f, Scalar(postgres_translator::kPGToCharFunctionName, c,
                std::move(to_char), strict));
  Put(f, Scalar(postgres_translator::kPGExtractFunctionName, c,
                {FunctionSignature(numeric, {t::StringType(), t::TimestampType()},
                                   nullptr),
                 FunctionSignature(numeric, {t::StringType(), t::DateType()},
                                   nullptr)},
                strict));
  Put(f, Scalar(postgres_translator::kPGCastToTimestampFunctionName, c,
                {FunctionSignature(t::TimestampType(), {t::StringType()},
                                   nullptr)},
                strict));
  Put(f, Scalar(postgres_translator::kPGCastToStringFunctionName, c,
                {FunctionSignature(t::StringType(), {numeric}, nullptr),
                 FunctionSignature(t::StringType(), {t::IntervalType()}, nullptr),
                 FunctionSignature(t::StringType(), {t::UuidType()}, nullptr)},
                strict));
  Put(f, Scalar(postgres_translator::kPGTimestamptzTruncFunctionName, c,
                {FunctionSignature(t::TimestampType(),
                                   {t::StringType(), t::TimestampType()}, nullptr),
                 FunctionSignature(t::TimestampType(),
                                   {t::StringType(), t::TimestampType(),
                                    t::StringType()},
                                   nullptr)},
                strict));
}

// Cloud Spanner's jsonb path functions, behind `#>` and `#>>` and called by
// name too. spanner_pg maps them (oids 3217 and 3940) but the emulator defines
// no function for the mapping, so it answers "Postgres function ... is not
// supported". spanbolt evaluates them in Rust. They resolve only in a
// translation that follows Cloud Spanner (the per-catalog language options
// carry SPANBOLT_PRODUCTION): EngineSystemCatalog::GetFunctionAndSignature
// skips a mapped signature whose constraint fails (patches/spanner_pg.patch),
// so the emulator's answer stands under --emulator-compat.
void AddPGJsonbPathFunctions(Functions& f, const std::string& c) {
  namespace t = googlesql::types;
  const googlesql::Type* jsonb =
      postgres_translator::spangres::datatypes::GetPgJsonbType();
  googlesql::FunctionOptions production;
  production.set_arguments_are_coercible(false);
  production.set_supports_safe_error_mode(false);
  production.set_post_resolution_argument_constraint(
      [](const FunctionSignature&,
         const std::vector<googlesql::InputArgumentType>&,
         const googlesql::LanguageOptions& language) -> absl::Status {
        if (language.GenericEntityTypeSupported("SPANBOLT_PRODUCTION")) {
          return absl::OkStatus();
        }
        return absl::UnimplementedError(
            "jsonb path functions follow Cloud Spanner only");
      });
  Put(f, Scalar("pg.jsonb_extract_path", c,
                {FunctionSignature(jsonb, {jsonb, t::StringArrayType()},
                                   nullptr)},
                production));
  Put(f, Scalar("pg.jsonb_extract_path_text", c,
                {FunctionSignature(t::StringType(),
                                   {jsonb, t::StringArrayType()}, nullptr)},
                production));
}

// The emulator's GetSearchFunctions (backend/query/search/search_function_catalog.cc) for a
// PostgreSQL database: TOKENIZE_NUMBER without `precision`, SNIPPET returning jsonb, and
// TOKENIZE_JSONB in place of TOKENIZE_JSON. This catalog only ever serves PostgreSQL databases,
// so the dialect is fixed. Existing names are kept, as the emulator's `emplace` does.
void AddSearchFunctions(Functions& f, googlesql::TypeFactory* types,
                        const std::string& c) {
  namespace t = googlesql::types;
  using googlesql::FunctionArgumentTypeList;
  auto arg = [](const char* name, googlesql::FunctionEnums::NamedArgumentKind kind,
                bool required, bool constant) {
    FunctionArgumentTypeOptions o;
    o.set_argument_name(name, kind);
    o.set_cardinality(required ? FunctionArgumentType::REQUIRED
                               : FunctionArgumentType::OPTIONAL);
    o.set_must_be_constant(constant);
    return o;
  };
  auto pos = [&](const char* name) {
    return arg(name, googlesql::kPositionalOnly, true, false);
  };
  auto req = [&](const char* name, bool constant = true) {
    return arg(name, googlesql::kPositionalOrNamed, true, constant);
  };
  auto opt = [&](const char* name, bool constant = true) {
    return arg(name, googlesql::kNamedOnly, false, constant);
  };
  auto with = [](FunctionArgumentTypeList head, const FunctionArgumentTypeList& tail) {
    head.insert(head.end(), tail.begin(), tail.end());
    return head;
  };
  auto add = [&](const char* name, std::vector<FunctionSignature> sigs,
                 bool coercible) {
    googlesql::FunctionOptions o;
    o.set_arguments_are_coercible(coercible);
    o.set_supports_safe_error_mode(false);
    f.by_name.emplace(name, Scalar(name, c, std::move(sigs), o));
  };
  const googlesql::Type* str = t::StringType();
  const googlesql::Type* bytes = t::BytesType();
  const googlesql::Type* b = t::BoolType();
  const googlesql::Type* i64 = t::Int64Type();
  const googlesql::Type* f64 = t::DoubleType();
  const googlesql::Type* js = t::JsonType();
  const googlesql::Type* tok = types->get_tokenlist();
  const googlesql::Type* jsonb =
      postgres_translator::spangres::datatypes::GetPgJsonbType();
  const googlesql::ArrayType* str_arr = nullptr;
  const googlesql::ArrayType* bytes_arr = nullptr;
  const googlesql::ArrayType* tok_arr = nullptr;
  CHECK_OK(types->MakeArrayType(str, &str_arr));
  CHECK_OK(types->MakeArrayType(bytes, &bytes_arr));
  CHECK_OK(types->MakeArrayType(tok, &tok_arr));

  std::vector<FunctionSignature> token;
  for (const googlesql::Type* v :
       {str, bytes, static_cast<const googlesql::Type*>(str_arr),
        static_cast<const googlesql::Type*>(bytes_arr)}) {
    token.emplace_back(tok, FunctionArgumentTypeList{{v, pos("value")}}, nullptr);
  }
  add("token", std::move(token), false);

  std::vector<FunctionSignature> number;
  for (const googlesql::Type* ty : {i64, t::Uint64Type(), f64}) {
    FunctionArgumentTypeList opts = {
        {str, opt("comparison_type")}, {str, opt("algorithm")},
        {ty, opt("min")},              {ty, opt("max")},
        {ty, opt("granularity")},      {i64, opt("tree_base")},
        {i64, opt("ieee_precision")}};
    number.emplace_back(tok, with({{ty, req("value", false)}}, opts), nullptr);
    const googlesql::ArrayType* arr = nullptr;
    if (types->MakeArrayType(ty, &arr).ok()) {
      number.emplace_back(tok, with({{arr, req("value", false)}}, opts), nullptr);
    }
  }
  add("tokenize_number", std::move(number), false);
  add("tokenize_bool", {FunctionSignature(tok, {{b, req("value", false)}}, nullptr)},
      true);

  auto string_or_array = [&](const FunctionArgumentTypeList& opts) {
    return std::vector<FunctionSignature>{
        FunctionSignature(tok, with({{str, req("value", false)}}, opts), nullptr),
        FunctionSignature(tok, with({{str_arr, req("value", false)}}, opts),
                          nullptr)};
  };
  add("tokenize_fulltext",
      string_or_array({{str, opt("language_tag", false)},
                       {str, opt("content_type")},
                       {str, opt("token_category")}}),
      false);
  add("tokenize_substring",
      string_or_array({{i64, opt("ngram_size_max")},
                       {i64, opt("ngram_size_min")},
                       {b, opt("support_relative_search")},
                       {str, opt("content_type")},
                       {str_arr, opt("relative_search_types")},
                       {b, opt("remove_diacritics")},
                       {b, opt("short_tokens_only_for_anchors")},
                       {str, opt("language_tag", false)}}),
      false);
  add("tokenlist_concat",
      {FunctionSignature(tok, {{tok_arr, req("tokens", false)}}, nullptr)}, false);
  add("search",
      {FunctionSignature(b,
                         {{tok, req("tokens", false)},
                          {str, req("query")},
                          {b, opt("enhance_query")},
                          {str, opt("language_tag")},
                          {str, opt("dialect")},
                          {str, opt("dictionary")}},
                         nullptr)},
      false);
  add("search_substring",
      {FunctionSignature(b,
                         {{tok, req("tokens", false)},
                          {str, req("query")},
                          {str, opt("relative_search_type")},
                          {str, opt("language_tag")}},
                         nullptr)},
      false);
  FunctionArgumentTypeList score_tail = {{b, opt("enhance_query")},
                                         {str, opt("language_tag")},
                                         {str, opt("dialect")},
                                         {js, opt("options", false)},
                                         {str, opt("dictionary")}};
  add("score",
      {FunctionSignature(f64, with({{tok, req("tokens", false)}, {str, req("query")}},
                                   score_tail),
                         nullptr),
       FunctionSignature(f64, with({{tok, req("tokens", false)}, {bytes, req("query")}},
                                   score_tail),
                         nullptr)},
      false);
  add("snippet",
      {FunctionSignature(jsonb,
                         {{str, req("value", false)},
                          {str, req("query")},
                          {b, opt("enhance_query")},
                          {str, opt("language_tag")},
                          {i64, opt("max_snippet_width", false)},
                          {i64, opt("max_snippets", false)},
                          {str, opt("content_type")},
                          {str, opt("dictionary")}},
                         nullptr)},
      false);
  add("tokenize_ngrams",
      string_or_array({{i64, opt("ngram_size_max")},
                       {i64, opt("ngram_size_min")},
                       {b, opt("remove_diacritics")}}),
      false);
  add("search_ngrams",
      {FunctionSignature(b,
                         {{tok, req("tokens", false)},
                          {str, req("ngrams_query")},
                          {i64, opt("min_ngrams")},
                          {f64, opt("min_ngrams_percent")},
                          {str, opt("language_tag")}},
                         nullptr)},
      true);
  add("score_ngrams",
      {FunctionSignature(f64,
                         {{tok, req("tokens", false)},
                          {str, req("ngrams_query")},
                          {str, opt("algorithm")},
                          {str, opt("language_tag")}},
                         nullptr)},
      true);
  add("tokenize_jsonb",
      {FunctionSignature(tok, {{jsonb, req("value", false)}}, nullptr)}, false);
}

Functions* Build(googlesql::TypeFactory* type_factory,
                 const std::string& catalog_name) {
  auto* f = new Functions();
  googlesql::BuiltinFunctionOptions options(SpannerLanguageOptions());
  for (auto id : {googlesql::FN_COSINE_DISTANCE_SPARSE_INT64,
                  googlesql::FN_COSINE_DISTANCE_SPARSE_STRING,
                  googlesql::FN_EUCLIDEAN_DISTANCE_SPARSE_INT64,
                  googlesql::FN_EUCLIDEAN_DISTANCE_SPARSE_STRING,
                  googlesql::FN_INSTR_STRING, googlesql::FN_INSTR_BYTES,
                  googlesql::FN_TRANSLATE_STRING, googlesql::FN_TRANSLATE_BYTES,
                  googlesql::FN_INITCAP_STRING}) {
    options.exclude_function_ids.insert(id);
  }
  absl::flat_hash_map<std::string, std::unique_ptr<googlesql::Function>> builtins;
  absl::flat_hash_map<std::string, const googlesql::Type*> types_unused;
  CHECK_OK(googlesql::GetBuiltinFunctionsAndTypes(options, *type_factory,
                                                  builtins, types_unused));
  for (auto& [name, function] : builtins) Put(*f, std::move(function));
  AddSpannerFunctions(*f, type_factory, catalog_name);

  // Aliases (AddFunctionAliases).
  std::vector<std::pair<std::string, std::unique_ptr<googlesql::Function>>> aliases;
  for (const auto& [name, original] : f->by_name) {
    if (original->alias_name().empty()) continue;
    googlesql::FunctionOptions fo = original->function_options();
    std::string alias = fo.alias_name;
    fo.set_alias_name("");
    aliases.emplace_back(alias, std::make_unique<googlesql::Function>(
                                    original->Name(), original->GetGroup(),
                                    original->mode(), original->signatures(), fo));
  }
  for (auto& [alias, function] : aliases) {
    f->by_name.emplace(absl::AsciiStrToLower(alias), std::move(function));
  }

  // PostgreSQL functions (AddSpannerPGFunctions): an existing name gets the
  // extra signatures instead of being replaced (JSONB).
  for (auto& function : postgres_translator::GetSpannerPGFunctions(catalog_name)) {
    auto it = f->by_name.find(absl::AsciiStrToLower(function->Name()));
    if (it == f->by_name.end()) {
      Put(*f, std::move(function));
      continue;
    }
    googlesql::FunctionOptions fo = it->second->function_options().Copy();
    if (function->GetFunctionEvaluatorFactory() != nullptr) {
      fo.set_evaluator_factory(function->GetFunctionEvaluatorFactory());
    } else if (function->GetAggregateFunctionEvaluatorFactory() != nullptr) {
      fo.set_aggregate_function_evaluator_factory(
          function->GetAggregateFunctionEvaluatorFactory());
    }
    auto merged = std::make_unique<googlesql::Function>(
        it->second->Name(), it->second->GetGroup(), it->second->mode(),
        function->signatures(), fo);
    for (const auto& sig : it->second->signatures()) merged->AddSignature(sig);
    it->second = std::move(merged);
  }
  AddPGTimeZoneFunctions(*f, catalog_name);
  AddPGJsonbPathFunctions(*f, catalog_name);
  for (auto& tvf : postgres_translator::GetSpannerPGTVFs(catalog_name)) {
    std::string name = absl::AsciiStrToLower(tvf->FullName());
    f->tvfs[name] = std::move(tvf);
  }
  AddSearchFunctions(*f, type_factory, catalog_name);
  return f;
}

const Functions& Shared(googlesql::TypeFactory* type_factory,
                        const std::string& catalog_name) {
  // Built on first use and never freed. The type factory must outlive the
  // process (the shim passes its global one).
  static const Functions* functions = Build(type_factory, catalog_name);
  return *functions;
}

}  // namespace

FunctionCatalog::FunctionCatalog(googlesql::TypeFactory* type_factory,
                                 const std::string& catalog_name,
                                 const backend::Schema* schema)
    : latest_schema_(schema) {
  Shared(type_factory, catalog_name);
}

void FunctionCatalog::GetFunction(const std::string& name,
                                  const googlesql::Function** output) const {
  const auto& f = Shared(nullptr, "").by_name;
  auto it = f.find(absl::AsciiStrToLower(name));
  *output = it == f.end() ? nullptr : it->second.get();
}

void FunctionCatalog::GetFunctions(
    absl::flat_hash_set<const googlesql::Function*>* output) const {
  for (const auto& [name, function] : Shared(nullptr, "").by_name) {
    output->insert(function.get());
  }
}

void FunctionCatalog::GetTableValuedFunction(
    const std::string& name,
    const googlesql::TableValuedFunction** output) const {
  const auto& t = Shared(nullptr, "").tvfs;
  auto it = t.find(absl::AsciiStrToLower(name));
  *output = it == t.end() ? nullptr : it->second.get();
}

}  // namespace google::spanner::emulator::backend
