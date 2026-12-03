// spanbolt: stands in for the emulator's backend/query/function_catalog.h, the function lookup
// that spanner_pg's EmulatorBuiltinFunctionCatalog wraps. Same interface; the functions are
// GoogleSQL's builtins (Spanner's subset) plus spanner_pg's PostgreSQL functions and TVFs, built
// once per process and shared, instead of the emulator's per-query copy.
#ifndef SPANBOLT_PG_EMULATOR_BACKEND_FUNCTION_CATALOG_H_
#define SPANBOLT_PG_EMULATOR_BACKEND_FUNCTION_CATALOG_H_

#include <string>

#include "googlesql/public/function.h"
#include "googlesql/public/table_valued_function.h"
#include "googlesql/public/types/type_factory.h"
#include "absl/container/flat_hash_set.h"
#include "backend/schema/catalog/schema.h"

namespace google::spanner::emulator::backend {

constexpr char kCloudSpannerEmulatorFunctionCatalogName[] = "Spanner";

class FunctionCatalog {
 public:
  explicit FunctionCatalog(googlesql::TypeFactory* type_factory,
                           const std::string& catalog_name =
                               kCloudSpannerEmulatorFunctionCatalogName,
                           const backend::Schema* schema = nullptr);
  void GetFunction(const std::string& name,
                   const googlesql::Function** output) const;
  void GetFunctions(
      absl::flat_hash_set<const googlesql::Function*>* output) const;
  void GetTableValuedFunction(
      const std::string& name,
      const googlesql::TableValuedFunction** output) const;

  void SetLatestSchema(const backend::Schema* schema) {
    latest_schema_ = schema;
  }
  const backend::Schema* GetLatestSchema() const { return latest_schema_; }

 private:
  const backend::Schema* latest_schema_;
};

}  // namespace google::spanner::emulator::backend

#endif  // SPANBOLT_PG_EMULATOR_BACKEND_FUNCTION_CATALOG_H_
