#!/usr/bin/env bash
# googleapis/go-sql-spanner's emulator-backed tests against spanbolt, run as that repository's own
# emulator workflow runs them (`go test -race .`, its mock-server tests included). They include
# TestPostgreSQL and the PostgreSQL subtests of TestIntegration_AutoDefaultSequenceKind and
# TestIntegration_AutoDefaultSequenceKindBatch (#213, #215); the script fails if any of those
# didn't run.
#
#   scripts/go-sql-spanner.sh                          # target/release/spanbolt on [::]:9010
#   GSS_TARGET=localhost:9010 scripts/go-sql-spanner.sh   # a server that is already running
#   GSS_RUN='TestPostgreSQL$' scripts/go-sql-spanner.sh   # only these tests (go test -run)
#
# TestAutoConfigEmulator* dial localhost:9010 whatever SPANNER_EMULATOR_HOST says, and localhost
# may resolve to ::1, so the server listens on [::]:9010 (IPv4 too where the OS maps it). Needs
# `go` on PATH and a release build (`cargo build --release -p spanbolt`). The checkout goes to
# target/go-sql-spanner; the log to .mcp-output/gate/go-sql-spanner.log.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$(pwd)

# Bump together with the counts in docs/docker.md ("Go tools").
# Skipped: a mock-server test that races in the client itself (#375). After opCtx.cancel(),
# rows.Next can return the row it already buffered instead of context.Canceled; it fails about
# 1 in 200 runs (-race -count=200) with SPANNER_EMULATOR_HOST unset, so spanbolt is not involved.
GSS_SKIP='^TestSavepoint_EnsureReplayed_RowNextAndRunBatchContextFailure$/^row_next_after_rollback_with_cancelled_query_ctx$'
GSS_REF=c58702a6847d8e49bc93fc65f43d5f84f24a915c
dir="$root/target/go-sql-spanner"
out="$root/.mcp-output/gate"; mkdir -p "$out"
log="$out/go-sql-spanner.log"

if [ "$(git -C "$dir" rev-parse HEAD 2>/dev/null || true)" != "$GSS_REF" ]; then
  rm -rf "$dir"
  git init -q "$dir"
  git -C "$dir" fetch -q --depth 1 https://github.com/googleapis/go-sql-spanner.git "$GSS_REF"
  git -C "$dir" -c advice.detachedHead=false checkout -q FETCH_HEAD
fi

srv=""
if [ -z "${GSS_TARGET:-}" ]; then
  if nc -z 127.0.0.1 9010 2>/dev/null; then
    echo "port 9010 is in use; stop that server or point GSS_TARGET at it" >&2
    exit 1
  fi
  ./target/release/spanbolt --host-port '[::]:9010' > "$out/go-sql-spanner-server.log" 2>&1 &
  srv=$!
  trap 'kill "$srv" 2>/dev/null; wait "$srv" 2>/dev/null || true' EXIT
  for _ in $(seq 1 200); do
    nc -z 127.0.0.1 9010 2>/dev/null && break
    kill -0 "$srv" 2>/dev/null || { cat "$out/go-sql-spanner-server.log"; exit 1; }
    sleep 0.05
  done
  GSS_TARGET=localhost:9010
fi

echo "go-sql-spanner $GSS_REF against $GSS_TARGET (log: $log)"
start=$(date +%s)
status=0
(cd "$dir" && SPANNER_EMULATOR_HOST="$GSS_TARGET" SPANNER_TEST_PROJECT=emulator-test-project \
  SPANNER_TEST_INSTANCE=test-instance go test -race -count=1 -v ${GSS_RUN:+-run "$GSS_RUN"} -skip "$GSS_SKIP" .) \
  > "$log" 2>&1 || status=$?
echo "go test: $(( $(date +%s) - start )) s, exit $status"

pass=$(grep -c '^--- PASS' "$log" || true)
fail=$(grep -c '^--- FAIL' "$log" || true)
skip=$(grep -c '^--- SKIP' "$log" || true)
echo "top-level tests: $pass passed, $fail failed, $skip skipped"
grep -E '^--- FAIL' "$log" || true

# The tests this script exists for must have run and passed, not been skipped.
if [ -z "${GSS_RUN:-}" ]; then
  for t in 'TestPostgreSQL' \
           'TestIntegration_AutoDefaultSequenceKind/PostgreSQL' \
           'TestIntegration_AutoDefaultSequenceKindBatch/PostgreSQL'; do
    if ! grep -Eq "^ *--- PASS: $t " "$log"; then
      echo "FAILED: $t did not pass" >&2
      status=1
    fi
  done
fi
if [ "$status" != 0 ]; then
  tail -40 "$log"
fi
exit "$status"
