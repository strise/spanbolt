// Signatures follow cloud-spanner-emulator backend/query/function_catalog.cc
// and backend/query/search/search_function_catalog.cc (Apache-2.0).
#include "shim/spanner_functions.h"

#include <memory>
#include <string>
#include <utility>
#include <vector>

#include "absl/status/status.h"
#include "absl/strings/ascii.h"
#include "absl/strings/cord.h"
#include "absl/strings/str_cat.h"
#include "absl/strings/str_replace.h"
#include "googlesql/public/function.h"
#include "googlesql/public/function_signature.h"
#include "googlesql/public/input_argument_type.h"
#include "googlesql/public/language_options.h"
#include "googlesql/public/types/type_factory.h"
#include "googlesql/public/value.h"
#include "google/protobuf/descriptor.h"
#include "google/protobuf/descriptor.pb.h"
#include "re2/re2.h"

namespace spanbolt {
namespace {

using googlesql::Function;
using googlesql::FunctionArgumentType;
using googlesql::FunctionArgumentTypeList;
using googlesql::FunctionArgumentTypeOptions;
using googlesql::FunctionSignature;
using googlesql::Type;

constexpr char kGroup[] = "spanner";

FunctionArgumentTypeOptions Arg(const char* name,
                                googlesql::FunctionEnums::NamedArgumentKind kind,
                                bool required, bool must_be_constant) {
  FunctionArgumentTypeOptions o;
  o.set_argument_name(name, kind);
  o.set_cardinality(required ? FunctionArgumentType::REQUIRED
                             : FunctionArgumentType::OPTIONAL);
  o.set_must_be_constant(must_be_constant);
  return o;
}
FunctionArgumentTypeOptions Req(const char* name, bool constant = true) {
  return Arg(name, googlesql::kPositionalOrNamed, true, constant);
}
FunctionArgumentTypeOptions Opt(const char* name, bool constant = true) {
  return Arg(name, googlesql::kNamedOnly, false, constant);
}
FunctionArgumentTypeOptions Pos(const char* name) {
  return Arg(name, googlesql::kPositionalOnly, true, false);
}

std::unique_ptr<Function> Scalar(const std::string& name,
                                 std::vector<FunctionSignature> sigs,
                                 bool coercible = false) {
  googlesql::FunctionOptions options;
  options.set_arguments_are_coercible(coercible);
  options.set_supports_safe_error_mode(false);
  return std::make_unique<Function>(name, kGroup, Function::SCALAR, sigs,
                                    options);
}

// Runs GoogleSQL's FORMAT check on the literal pattern with every `%` escape
// written as `%%` (conformance/cases/sql/format_percent_escapes.case), and
// names the pattern as written in its errors.
absl::Status CheckSpannerFormat(
    const googlesql::PostResolutionArgumentConstraintsCallback& check,
    const FunctionSignature& signature,
    const std::vector<googlesql::InputArgumentType>& args,
    const googlesql::LanguageOptions& language) {
  if (args.empty() || !args[0].is_literal() || args[0].is_literal_null() ||
      !args[0].type()->IsString()) {
    return check(signature, args, language);
  }
  const std::string& pattern = args[0].literal_value()->string_value();
  // GoogleSQL's "%[flags][width][.precision]specifier" with specifier `%`.
  static const LazyRE2 kEscape = {
      R"(%[-+ #'0]*(?:\*|[0-9]*)(?:\.(?:\*|[0-9]*))?%)"};
  std::string escapes = pattern;
  RE2::GlobalReplace(&escapes, *kEscape, "%%");
  if (escapes == pattern) return check(signature, args, language);
  const googlesql::Value value = googlesql::Value::String(escapes);
  std::vector<googlesql::InputArgumentType> rewritten = args;
  rewritten[0] = googlesql::InputArgumentType(value, /*annotation_map=*/nullptr);
  absl::Status status = check(signature, rewritten, language);
  if (status.ok()) return status;
  std::string message = absl::StrReplaceAll(
      status.message(), {{absl::StrCat("\"", escapes, "\""),
                          absl::StrCat("\"", pattern, "\"")}});
  absl::Status out(status.code(), message);
  status.ForEachPayload([&out](absl::string_view url, const absl::Cord& payload) {
    out.SetPayload(url, payload);
  });
  return out;
}

// Cloud Spanner's options proto for APPROX_ distance functions. Only the names
// and types are observable (text format casts, signatures, errors); the field
// numbers are spanbolt's.
const google::protobuf::Descriptor* ApproxDistanceOptions() {
  static const google::protobuf::Descriptor* descriptor = [] {
    using google::protobuf::FieldDescriptorProto;
    auto* pool = new google::protobuf::DescriptorPool();
    google::protobuf::FileDescriptorProto file;
    file.set_name("spanbolt/approx_distance_options.proto");
    file.set_package("spanner");
    file.set_syntax("proto2");
    google::protobuf::DescriptorProto* message = file.add_message_type();
    message->set_name("ApproxDistanceOptions");
    auto field = [message](const char* name, int number,
                           FieldDescriptorProto::Type type) {
      FieldDescriptorProto* f = message->add_field();
      f->set_name(name);
      f->set_number(number);
      f->set_label(FieldDescriptorProto::LABEL_OPTIONAL);
      f->set_type(type);
    };
    field("num_leaves_to_search", 1, FieldDescriptorProto::TYPE_UINT64);
    field("pct_leaves_to_search", 2, FieldDescriptorProto::TYPE_DOUBLE);
    const google::protobuf::FileDescriptor* built = pool->BuildFile(file);
    return built == nullptr ? nullptr : built->message_type(0);
  }();
  return descriptor;
}

// Cloud Spanner's APPROX_COSINE_DISTANCE, APPROX_EUCLIDEAN_DISTANCE and
// APPROX_DOT_PRODUCT also take `options => spanner.ApproxDistanceOptions`
// over ARRAY<FLOAT64> and ARRAY<FLOAT32>, after the builtin signatures (a
// STRING literal is cast to it as text format).
void AddApproxProtoSignatures(googlesql::SimpleCatalog* catalog,
                              googlesql::TypeFactory* types) {
  const google::protobuf::Descriptor* descriptor = ApproxDistanceOptions();
  const Type* proto = nullptr;
  if (descriptor == nullptr || !types->MakeProtoType(descriptor, &proto).ok()) {
    return;
  }
  for (const char* name : {"approx_cosine_distance", "approx_euclidean_distance",
                           "approx_dot_product"}) {
    const Function* fn = nullptr;
    if (!catalog->GetFunction(name, &fn).ok() || fn == nullptr) continue;
    std::vector<FunctionSignature> sigs = fn->signatures();
    for (const Type* element : {types->get_double(), types->get_float()}) {
      for (const FunctionSignature& sig : fn->signatures()) {
        const FunctionArgumentTypeList& args = sig.arguments();
        if (args.size() != 3 || args[0].type() == nullptr ||
            !args[0].type()->IsArray() ||
            !args[0].type()->AsArray()->element_type()->Equals(element) ||
            args[2].type() == nullptr || !args[2].type()->IsJson()) {
          continue;
        }
        FunctionArgumentTypeList with_proto = args;
        with_proto[2] = FunctionArgumentType(proto, args[2].options());
        // A query parameter coerces to the proto like a literal does; Cloud
        // Spanner then rejects it while matching, so the reason joins the list.
        googlesql::FunctionSignatureOptions options = sig.options();
        options.set_constraints(
            [upper = absl::AsciiStrToUpper(name)](
                const FunctionSignature&,
                const std::vector<googlesql::InputArgumentType>& inputs) {
              if (inputs.size() == 3 && !inputs[2].is_literal()) {
                return absl::StrCat("Argument `options` of function ", upper,
                                    " must be a literal");
              }
              return std::string();
            });
        sigs.emplace_back(sig.result_type(), with_proto, sig.context_id(),
                          options);
      }
    }
    auto replacement = std::make_unique<Function>(
        fn->Name(), fn->GetGroup(), fn->mode(), sigs, fn->function_options());
    catalog->RemoveFunctions([fn](const Function* f) { return f == fn; });
    catalog->AddOwnedFunction(std::move(replacement));
  }
}

}  // namespace

void UseSpannerFormatCheck(googlesql::SimpleCatalog* catalog) {
  const Function* format = nullptr;
  if (!catalog->GetFunction("format", &format).ok() || format == nullptr) return;
  googlesql::PostResolutionArgumentConstraintsCallback check =
      format->PostResolutionConstraints();
  if (!check) return;
  googlesql::FunctionOptions options = format->function_options();
  options.set_post_resolution_argument_constraint(
      [check](const FunctionSignature& signature,
              const std::vector<googlesql::InputArgumentType>& args,
              const googlesql::LanguageOptions& language) {
        return CheckSpannerFormat(check, signature, args, language);
      });
  auto replacement = std::make_unique<Function>(
      format->Name(), format->GetGroup(), format->mode(), format->signatures(),
      std::move(options));
  catalog->RemoveFunctions([format](const Function* f) { return f == format; });
  catalog->AddOwnedFunction(std::move(replacement));
}

void AddSpannerFunctions(googlesql::SimpleCatalog* catalog,
                         googlesql::TypeFactory* types, bool production) {
  const Type* str = types->get_string();
  const Type* bytes = types->get_bytes();
  const Type* b = types->get_bool();
  const Type* i64 = types->get_int64();
  const Type* f64 = types->get_double();
  const Type* js = types->get_json();
  const Type* tok = types->get_tokenlist();
  const Type* ts = types->get_timestamp();
  const googlesql::ArrayType* str_arr = nullptr;
  const googlesql::ArrayType* tok_arr = nullptr;
  (void)types->MakeArrayType(str, &str_arr);
  (void)types->MakeArrayType(tok, &tok_arr);

  catalog->AddOwnedFunction(
      Scalar("pending_commit_timestamp", {FunctionSignature{ts, {}, nullptr}}));
  catalog->AddOwnedFunction(Scalar("get_table_column_identity_state",
                                   {FunctionSignature{i64, {str}, nullptr}}));
  catalog->AddOwnedFunction(Scalar(
      "bit_reverse",
      {FunctionSignature{i64, {{i64, Req("value", false)}, {b, Req("preserve_sign", false)}}, nullptr}}));

  // Search functions: backend/query/search/search_function_catalog.cc.
  const Type* u64 = types->get_uint64();
  const googlesql::ArrayType* bytes_arr = nullptr;
  (void)types->MakeArrayType(bytes, &bytes_arr);
  auto with = [](FunctionArgumentTypeList head,
                 const FunctionArgumentTypeList& tail) {
    head.insert(head.end(), tail.begin(), tail.end());
    return head;
  };

  // Errors list the signatures in this order: Cloud Spanner's starts with BYTES.
  std::vector<FunctionSignature> token_sigs;
  const std::vector<const Type*> token_types =
      production ? std::vector<const Type*>{bytes, bytes_arr, str, str_arr}
                 : std::vector<const Type*>{str, bytes, str_arr, bytes_arr};
  for (const Type* t : token_types) {
    token_sigs.push_back(FunctionSignature{tok, {{t, Pos("value")}}, nullptr});
  }
  catalog->AddOwnedFunction(Scalar("token", token_sigs));

  std::vector<FunctionSignature> number_sigs;
  for (const char* precision : {"ieee_precision", "precision"}) {
    for (const Type* t : {i64, u64, f64}) {
      FunctionArgumentTypeList opts = {
          {str, Opt("comparison_type")}, {str, Opt("algorithm")},
          {t, Opt("min")},               {t, Opt("max")},
          {t, Opt("granularity")},       {i64, Opt("tree_base")},
          {i64, Opt(precision)}};
      number_sigs.push_back(FunctionSignature{
          tok, with({{t, Req("value", false)}}, opts), nullptr});
      const googlesql::ArrayType* arr = nullptr;
      if (types->MakeArrayType(t, &arr).ok()) {
        number_sigs.push_back(FunctionSignature{
            tok, with({{arr, Req("value", false)}}, opts), nullptr});
      }
    }
  }
  catalog->AddOwnedFunction(Scalar("tokenize_number", number_sigs));
  catalog->AddOwnedFunction(Scalar(
      "tokenize_bool",
      {FunctionSignature{tok, {{b, Req("value", false)}}, nullptr}},
      /*coercible=*/true));

  FunctionArgumentTypeList fulltext_opts = {
      {str, Opt("language_tag", false)},
      {str, Opt("content_type")},
      {str, Opt("token_category")},
  };
  // Cloud Spanner's TOKENIZE_FULLTEXT also takes remove_diacritics; the emulator's doesn't.
  if (production) fulltext_opts.push_back({b, Opt("remove_diacritics")});
  catalog->AddOwnedFunction(Scalar(
      "tokenize_fulltext",
      {FunctionSignature{tok, with({{str, Req("value", false)}}, fulltext_opts),
                         nullptr},
       FunctionSignature{tok,
                         with({{str_arr, Req("value", false)}}, fulltext_opts),
                         nullptr}}));

  FunctionArgumentTypeList substring_opts = {
      {i64, Opt("ngram_size_max")},
      {i64, Opt("ngram_size_min")},
      {b, Opt("support_relative_search")},
      {str, Opt("content_type")},
      {str_arr, Opt("relative_search_types")},
      {b, Opt("remove_diacritics")},
      {b, Opt("short_tokens_only_for_anchors")},
      {str, Opt("language_tag", false)}};
  catalog->AddOwnedFunction(Scalar(
      "tokenize_substring",
      {FunctionSignature{tok, with({{str, Req("value", false)}}, substring_opts),
                         nullptr},
       FunctionSignature{tok,
                         with({{str_arr, Req("value", false)}}, substring_opts),
                         nullptr}}));

  catalog->AddOwnedFunction(Scalar(
      "tokenlist_concat",
      {FunctionSignature{tok, {{tok_arr, Req("tokens", false)}}, nullptr}}));

  // Cloud Spanner's SEARCH and SCORE take `enhance_query_options => JSON`
  // before `dictionary`, and SCORE only a STRING query
  // (conformance/cases/sql/search_signatures.case). The emulator's SCORE also
  // takes BYTES and fails while running.
  FunctionArgumentTypeList search_args = {
      {tok, Req("tokens", false)}, {str, Req("query")},
      {b, Opt("enhance_query")},   {str, Opt("language_tag")},
      {str, Opt("dialect")}};
  if (production) search_args.push_back({js, Opt("enhance_query_options")});
  search_args.push_back({str, Opt("dictionary")});
  catalog->AddOwnedFunction(
      Scalar("search", {FunctionSignature{b, search_args, nullptr}}));
  catalog->AddOwnedFunction(Scalar(
      "search_substring", {FunctionSignature{b,
                                             {{tok, Req("tokens", false)},
                                              {str, Req("query")},
                                              {str, Opt("relative_search_type")},
                                              {str, Opt("language_tag")}},
                                             nullptr}}));
  FunctionArgumentTypeList score_tail = {{b, Opt("enhance_query")},
                                         {str, Opt("language_tag")},
                                         {str, Opt("dialect")}};
  if (production) score_tail.push_back({js, Opt("enhance_query_options")});
  score_tail.push_back({js, Opt("options", false)});
  score_tail.push_back({str, Opt("dictionary")});
  std::vector<FunctionSignature> score_sigs = {FunctionSignature{
      f64, with({{tok, Req("tokens", false)}, {str, Req("query")}}, score_tail),
      nullptr}};
  if (!production) {
    score_sigs.push_back(FunctionSignature{
        f64,
        with({{tok, Req("tokens", false)}, {bytes, Req("query")}}, score_tail),
        nullptr});
  }
  catalog->AddOwnedFunction(Scalar("score", score_sigs));
  catalog->AddOwnedFunction(Scalar(
      "snippet", {FunctionSignature{js,
                                    {{str, Req("value", false)},
                                     {str, Req("query")},
                                     {b, Opt("enhance_query")},
                                     {str, Opt("language_tag")},
                                     {i64, Opt("max_snippet_width", false)},
                                     {i64, Opt("max_snippets", false)},
                                     {str, Opt("content_type")},
                                     {str, Opt("dictionary")}},
                                    nullptr}}));

  FunctionArgumentTypeList ngram_opts = {{i64, Opt("ngram_size_max")},
                                         {i64, Opt("ngram_size_min")},
                                         {b, Opt("remove_diacritics")}};
  catalog->AddOwnedFunction(Scalar(
      "tokenize_ngrams",
      {FunctionSignature{tok, with({{str, Req("value", false)}}, ngram_opts),
                         nullptr},
       FunctionSignature{tok, with({{str_arr, Req("value", false)}}, ngram_opts),
                         nullptr}}));
  catalog->AddOwnedFunction(Scalar(
      "search_ngrams",
      {FunctionSignature{b,
                         {{tok, Req("tokens", false)},
                          {str, Req("ngrams_query")},
                          {i64, Opt("min_ngrams")},
                          {f64, Opt("min_ngrams_percent")},
                          {str, Opt("language_tag")}},
                         nullptr}},
      /*coercible=*/true));
  // Cloud Spanner's SCORE_NGRAMS also takes array_aggregator; the emulator's doesn't.
  FunctionArgumentTypeList score_ngrams_args = {{tok, Req("tokens", false)},
                                                {str, Req("ngrams_query")},
                                                {str, Opt("algorithm")},
                                                {str, Opt("language_tag")}};
  if (production) score_ngrams_args.push_back({str, Opt("array_aggregator")});
  catalog->AddOwnedFunction(Scalar(
      "score_ngrams", {FunctionSignature{f64, score_ngrams_args, nullptr}},
      /*coercible=*/true));
  catalog->AddOwnedFunction(Scalar(
      "tokenize_json", {FunctionSignature{tok, {{js, Req("value", false)}}, nullptr}}));

  if (production) AddApproxProtoSignatures(catalog, types);

  // Only Cloud Spanner has DEBUG_TOKENLIST: the emulator answers "Function not found".
  if (production) {
    catalog->AddOwnedFunction(Scalar(
        "debug_tokenlist",
        {FunctionSignature{str, {{tok, Req("tokenlist", false)}}, nullptr}}));
  }
}

}  // namespace spanbolt
