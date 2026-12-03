// spanbolt: the function group names spanner_pg uses to tell user-defined functions apart.
#ifndef SPANBOLT_PG_EMULATOR_BACKEND_QUERYABLE_UDF_H_
#define SPANBOLT_PG_EMULATOR_BACKEND_QUERYABLE_UDF_H_

#include "absl/strings/string_view.h"

namespace google::spanner::emulator::backend {

constexpr absl::string_view kSqlUdfGroup = "SQL_UDF";
constexpr absl::string_view kRemoteUdfGroupName = "REMOTE_UDF";

}  // namespace google::spanner::emulator::backend

#endif  // SPANBOLT_PG_EMULATOR_BACKEND_QUERYABLE_UDF_H_
