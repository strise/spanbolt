// spanbolt: spanner_pg only passes the emulator's Schema around by pointer (the builtin function
// catalog's "latest schema", read by sequence and time-zone functions). Opaque here.
#ifndef SPANBOLT_PG_EMULATOR_BACKEND_SCHEMA_H_
#define SPANBOLT_PG_EMULATOR_BACKEND_SCHEMA_H_

namespace google::spanner::emulator::backend {
class Schema;
}  // namespace google::spanner::emulator::backend

#endif  // SPANBOLT_PG_EMULATOR_BACKEND_SCHEMA_H_
