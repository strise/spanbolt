#!/usr/bin/env bash
# Merge gate. Run in a worktree before handing over, and by the coordinator before merging.
#   scripts/gate.sh            fmt, clippy, tests, conformance twice: default server vs conformance/baselines/prod (check --oracle spanner), --emulator-compat vs conformance/baselines/emulator
#   GATE_UPDATE_BASELINES=1    also write each run's statuses into conformance/baselines/<mode> (regressions still fail the gate)
#                              Without it, a case under conformance/cases with no entry in a mode's baseline fails the gate.
#   GATE_EXTRA='<command>'     also run this command last (through the shell); it fails the gate if it fails
#   GATE_BASE=origin/main      the ref recorded expectations are compared against (default main)
#   GATE_PORT=24720            port for the conformance servers (one run after the other); default: a free port the OS picks
set -uo pipefail
cd "$(dirname "$0")/.."
root=$(pwd)
if [ $# -gt 0 ]; then
  echo "gate.sh takes no arguments; run extra checks with GATE_EXTRA='<command>'" >&2
  exit 2
fi
out="$root/.mcp-output/gate"; mkdir -p "$out"
fail=0
step() { printf '\n== %s\n' "$1"; }
check() { if "$@"; then echo "ok"; else echo "FAILED: $*"; fail=1; fi; }

# shellcheck source=/dev/null
source scripts/googlesql-env.sh

step "fmt";    check cargo fmt --all --check
step "clippy"; check cargo clippy -q --all-targets -- -D warnings
step "clippy (googlesql)"
check cargo clippy -q --all-targets -p spanbolt-sql -p spanbolt-server -p spanbolt --features spanbolt-server/googlesql -- -D warnings
step "tests";  check cargo test -q
step "sql tests (release)"; check cargo test -q --release -p spanbolt-sql
# The shim's PostgreSQL entry points (googlesql-sys is outside default-members).
step "googlesql-sys PostgreSQL tests (release)"; check cargo test -q --release -p googlesql-sys --test pg

step "crate licenses (about.toml)"; check python3 scripts/check-licenses.py

step "prebuilt shim pin"
# A warning, not a failure: after a shim change the archives need a Bazel build per platform.
scripts/package-shim.sh --check || echo "WARNING: clean clones get a stale or no prebuilt shim until it is repackaged"

step "recorded expectations untouched"
base=$(git merge-base HEAD "${GATE_BASE:-main}" 2>/dev/null || echo "${GATE_BASE:-main}")
# Only additions are allowed in case files; deleted or changed lines need an explicit sign-off.
removed=$(git diff "$base" -- conformance/cases | grep -E '^-[^-]' | grep -v -E '^-\s*$' || true)
# Not `grep -q`: it exits at the first match, git log dies of SIGPIPE, and pipefail fails the check.
if [ -n "$removed" ] && ! git log "$base"..HEAD --format=%B | grep '\[expectation-edit\]' >/dev/null; then
  echo "FAILED: existing conformance lines changed (needs a commit tagged [expectation-edit] and a reason):"
  echo "$removed" | sed -n 1,20p
  fail=1
else
  echo "ok"
fi

step "conformance"
# A failed build would leave an old ./target/release/spanbolt behind: conformance against it reports
# results for code that isn't under test, and GATE_UPDATE_BASELINES would write them as baselines.
built=1
for pkg in spanbolt spanbolt-conformance; do
  if ! cargo build -q --release -p "$pkg"; then
    echo "FAILED: cargo build --release -p $pkg (error above); conformance skipped, baselines untouched"
    fail=1; built=0; break
  fi
done
# Two runs: the default server against prod expectations (`expect@spanner:` where recorded),
# and the server in --emulator-compat mode against the emulator's expectations.
# A port nothing listens on: GATE_PORT if set (it must be free), else one the OS hands out.
free_port() { python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
port_in_use() { nc -z 127.0.0.1 "$1" 2>/dev/null; }
# After the server crashed: macOS's crash reporter writes a report with every thread's stack to
# ~/Library/Logs/DiagnosticReports a few seconds later. Copy it next to the server log (the CI
# artifact) and print the crashed thread. <label> <marker file touched at server start>
collect_crash_report() {
  local label="$1" started="$2" dir="$HOME/Library/Logs/DiagnosticReports" report="" _
  [ "$(uname)" = Darwin ] || { echo "[$label] no crash report on $(uname)"; return; }
  for _ in $(seq 1 60); do
    report=$(find "$dir" -maxdepth 1 -name 'spanbolt*' -newer "$started" 2>/dev/null | head -1)
    [ -n "$report" ] && break
    sleep 0.5
  done
  if [ -z "$report" ]; then
    echo "[$label] no crash report in $dir"
    return
  fi
  cp "$report" "$out/crash-$label.${report##*.}"
  echo "[$label] crash report: $out/crash-$label.${report##*.}"
  python3 - "$report" <<'PY' | sed "s/^/[$label]   /"
import json, sys
text = open(sys.argv[1]).read()
# .ips: one JSON header line, then the report as JSON.
body = json.loads(text[text.index("\n") + 1:])
print("exception:", body.get("exception", {}).get("type"), body.get("exception", {}).get("signal"),
      body.get("exception", {}).get("subtype", ""))
images = body.get("usedImages", [])
for t in body.get("threads", []):
    if not t.get("triggered"):
        continue
    for f in t.get("frames", [])[:40]:
        image = images[f["imageIndex"]].get("name", "?") if f.get("imageIndex", -1) < len(images) else "?"
        print(f"{image}  {f.get('symbol', hex(f.get('imageOffset', 0)))}")
PY
}
run_conformance() { # <label> <baseline> <server flags> -- <check flags>
  local label="$1" baseline="$2" sflags="$3" cflags="$4"
  local port srv="" attempt started
  # Another process can take an OS-picked port before spanbolt binds it, so try a few.
  for attempt in 1 2 3; do
    port="${GATE_PORT:-$(free_port)}"
    if port_in_use "$port"; then
      echo "[$label] port $port is already in use"
      [ -n "${GATE_PORT:-}" ] && break
      continue
    fi
    echo "[$label] server on 127.0.0.1:$port (log: $out/server-$label.log)"
    started="$out/.server-$label.started"; touch "$started"
    ./target/release/spanbolt --host-port "127.0.0.1:$port" $sflags > "$out/server-$label.log" 2>&1 &
    srv=$!
    for _ in $(seq 1 200); do
      port_in_use "$port" && break
      kill -0 "$srv" 2>/dev/null || break
      sleep 0.05
    done
    if kill -0 "$srv" 2>/dev/null && port_in_use "$port"; then break; fi
    echo "[$label] server did not start on port $port (attempt $attempt):"
    tail -5 "$out/server-$label.log"
    kill "$srv" 2>/dev/null; wait "$srv" 2>/dev/null
    srv=""
    [ -n "${GATE_PORT:-}" ] && break
  done
  if [ -z "$srv" ]; then
    echo "FAILED: [$label] no conformance server"
    fail=1
    return
  fi
  local update=""
  [ -n "${GATE_UPDATE_BASELINES:-}" ] && update="--update-baseline"
  # Exits non-zero on regressions against the baseline, or a baseline not in canonical form.
  local rc=0
  ./target/release/spanbolt-conformance check --target "127.0.0.1:$port" $cflags --json "$out/conformance-$label.json" \
    --baseline "$baseline" $update > "$out/conformance-$label.txt" 2>&1 || rc=$?
  if kill -0 "$srv" 2>/dev/null; then
    kill "$srv" 2>/dev/null; wait "$srv" 2>/dev/null
  else
    # The server died during the run (#401): say how, and keep what the OS recorded about it.
    local status=0
    wait "$srv" 2>/dev/null || status=$?
    local how="status $status"
    [ "$status" -gt 128 ] && how="$how, signal $((status - 128))"
    echo "FAILED: [$label] the server exited during conformance ($how)"
    fail=1
    collect_crash_report "$label" "$started"
  fi
  # The TOTAL row, then the comparison with the baseline.
  sed -n '/^TOTAL /,$p' "$out/conformance-$label.txt" | sed "s/^/[$label] /"
  if [ $rc -ne 0 ]; then
    echo "FAILED: [$label] conformance (log: $out/conformance-$label.txt)"
    fail=1
  fi
}
# Baselines live in conformance/baselines/<mode>/, one file per case file (crates/conformance/README.md).
# The old single-file baselines (conformance/baseline*.json) must not come back through a merge.
for old in conformance/baseline*.json; do
  if [ -e "$old" ]; then
    echo "FAILED: $old is the old baseline layout; regenerate conformance/baselines with GATE_UPDATE_BASELINES=1 and delete it"
    fail=1
  fi
done
if [ $built -eq 1 ]; then
  run_conformance prod conformance/baselines/prod "" "--oracle spanner"
  run_conformance emulator conformance/baselines/emulator "--emulator-compat" ""
fi

if [ -n "${GATE_EXTRA:-}" ]; then
  step "extra: $GATE_EXTRA"
  check bash -c "$GATE_EXTRA"
fi

echo
if [ $fail -eq 0 ]; then echo "GATE PASSED"; else echo "GATE FAILED"; fi
exit $fail
