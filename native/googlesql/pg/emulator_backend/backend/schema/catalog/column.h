// spanbolt: the slice of the emulator's backend/schema/catalog/column.h and table.h that
// spanner_pg reads (primary key column names). Not the emulator's schema model.
#ifndef SPANBOLT_PG_EMULATOR_BACKEND_COLUMN_H_
#define SPANBOLT_PG_EMULATOR_BACKEND_COLUMN_H_

#include <string>
#include <vector>

#include "absl/types/span.h"

namespace google::spanner::emulator::backend {

class Column {
 public:
  explicit Column(std::string name) : name_(std::move(name)) {}
  const std::string& Name() const { return name_; }

 private:
  std::string name_;
};

class KeyColumn {
 public:
  explicit KeyColumn(const Column* column) : column_(column) {}
  const Column* column() const { return column_; }

 private:
  const Column* column_;
};

class Table {
 public:
  explicit Table(const std::vector<std::string>& key_names) {
    columns_.reserve(key_names.size());
    for (const auto& name : key_names) columns_.emplace_back(name);
    for (const auto& column : columns_) keys_.emplace_back(&column);
    for (const auto& key : keys_) key_ptrs_.push_back(&key);
  }
  Table(const Table&) = delete;
  Table& operator=(const Table&) = delete;
  absl::Span<const KeyColumn* const> primary_key() const { return key_ptrs_; }

 private:
  std::vector<Column> columns_;
  std::vector<KeyColumn> keys_;
  std::vector<const KeyColumn*> key_ptrs_;
};

}  // namespace google::spanner::emulator::backend

#endif  // SPANBOLT_PG_EMULATOR_BACKEND_COLUMN_H_
