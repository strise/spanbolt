// spanbolt: stands in for the emulator's QueryableTable. spanner_pg only asks a table for its
// primary key (SpangresUserCatalog::GetPrimaryKeyColumns), so this is a SimpleTable that knows
// its key columns. The shim builds its tables as this type.
#ifndef SPANBOLT_PG_EMULATOR_BACKEND_QUERYABLE_TABLE_H_
#define SPANBOLT_PG_EMULATOR_BACKEND_QUERYABLE_TABLE_H_

#include <memory>
#include <string>
#include <vector>

#include "googlesql/public/simple_catalog.h"
#include "backend/schema/catalog/column.h"

namespace google::spanner::emulator::backend {

class QueryableTable : public googlesql::SimpleTable {
 public:
  explicit QueryableTable(absl::string_view name)
      : googlesql::SimpleTable(name),
        wrapped_(std::make_unique<backend::Table>(std::vector<std::string>())) {}

  // Key columns by name, in key order. Call before the table is shared.
  void SetKeyNames(const std::vector<std::string>& key_names) {
    wrapped_ = std::make_unique<backend::Table>(key_names);
  }

  const backend::Table* wrapped_table() const { return wrapped_.get(); }

 private:
  std::unique_ptr<backend::Table> wrapped_;
};

}  // namespace google::spanner::emulator::backend

#endif  // SPANBOLT_PG_EMULATOR_BACKEND_QUERYABLE_TABLE_H_
