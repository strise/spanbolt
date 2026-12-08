#!/usr/bin/env bash
# Smoke test for the spanbolt image: start it, wait for the Testcontainers ready line, run the REST
# calls a typical e2e setup script makes (create instance and databases, update and get DDL, sessions, SQL), the Python
# and Go clients, psql through PGAdapter on a PostgreSQL-dialect database (in both server modes), and the conformance
# `select` cases against it.
#
#   scripts/docker-smoke.sh                     # image spanbolt:latest
#   IMAGE=spanbolt:arm64 scripts/docker-smoke.sh
#   SMOKE_GRPC=127.0.0.1:9010 SMOKE_REST=127.0.0.1:9020 scripts/docker-smoke.sh   # no Docker
#   SMOKE_GO=0 scripts/docker-smoke.sh          # skip the Go client (needs `go` on PATH otherwise)
#   SMOKE_PGADAPTER=0 scripts/docker-smoke.sh   # skip PGAdapter (needs Docker and `psql` on PATH otherwise)
#
# psql's scenarios (scripts/pgadapter-psql.sh) run against the image and against a second container
# of it with --emulator-compat; with SMOKE_GRPC, set SMOKE_GRPC_COMPAT to such a server (or the
# emulator), or the compat run is skipped, and SMOKE_GRPC_MODE=compat when SMOKE_GRPC is one too.
set -euo pipefail
cd "$(dirname "$0")/.."

IMAGE="${IMAGE:-spanbolt:latest}"
PROJECT="${SPANNER_PROJECT_ID:-test-project}"
INSTANCE="test-instance"
CONTAINER="spanbolt-smoke-$$"
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { printf '\n== %s\n' "$*"; }
# Containers and networks this run started, removed on exit.
CONTAINERS=()
NETWORKS=()
cleanup() {
  if [ ${#CONTAINERS[@]} -gt 0 ]; then docker rm -f "${CONTAINERS[@]}" >/dev/null 2>&1 || true; fi
  if [ ${#NETWORKS[@]} -gt 0 ]; then docker network rm "${NETWORKS[@]}" >/dev/null 2>&1 || true; fi
}
trap cleanup EXIT
# Pipes here end in readers that consume all input (grep >/dev/null, sed -n 1p), not grep -q or
# head: under pipefail an early exit kills the producer with SIGPIPE and fails the pipeline.
# Waits for a container's log line: <container> <regex> <what>.
wait_log() {
  for _ in $(seq 1 300); do
    if docker logs "$1" 2>&1 | grep -E "$2" >/dev/null; then return; fi
    sleep 0.1
  done
  docker logs "$1"
  fail "$3"
}

if [ -z "${SMOKE_GRPC:-}" ]; then
  step "start $IMAGE"
  CONTAINERS+=("$CONTAINER")
  t0=$(python3 -c 'import time; print(time.time())')
  docker run -d --name "$CONTAINER" -p 127.0.0.1::9010 -p 127.0.0.1::9020 "$IMAGE" >/dev/null
  CONTAINER_STARTED=1
  # The same wait Testcontainers' SpannerEmulatorContainer uses.
  for _ in $(seq 1 300); do
    if docker logs "$CONTAINER" 2>&1 | grep -E 'Cloud Spanner emulator running\.' >/dev/null; then break; fi
    sleep 0.02
  done
  docker logs "$CONTAINER" 2>&1 | grep -E 'Cloud Spanner emulator running\.' >/dev/null \
    || { docker logs "$CONTAINER"; fail "no ready line"; }
  t1=$(python3 -c 'import time; print(time.time())')
  python3 -c "print(f'container start to ready line: {($t1 - $t0) * 1000:.0f} ms')"
  docker logs "$CONTAINER" 2>&1 | sed 's/^/  log: /'
  step "license texts in /opt/spanbolt/licenses"
  lic=$(mktemp -d)
  docker cp -q "$CONTAINER:/opt/spanbolt/licenses" "$lic/"
  for f in LICENSE NOTICE THIRD_PARTY_NOTICES.md THIRD_PARTY_LICENSES.txt native/README \
           native/{googlesql,abseil-cpp,protobuf,utf8_range,re2,icu,nlohmann_json}/LICENSE; do
    [ -s "$lic/licenses/$f" ] || fail "missing /opt/spanbolt/licenses/$f"
  done
  rm -rf "$lic"
  echo "ok"
  SMOKE_GRPC="127.0.0.1:$(docker port "$CONTAINER" 9010/tcp | sed -n 1p | cut -d: -f2)"
  SMOKE_REST="127.0.0.1:$(docker port "$CONTAINER" 9020/tcp | sed -n 1p | cut -d: -f2)"
fi
REST="http://${SMOKE_REST:?set SMOKE_REST with SMOKE_GRPC}/v1"
echo "gRPC $SMOKE_GRPC, REST $REST"

# Fails unless the HTTP status is 2xx; prints the body.
call() {
  local method="$1" path="$2" body="${3:-}"
  local out code
  out=$(mktemp)
  if [ -n "$body" ]; then
    code=$(curl -s -o "$out" -w '%{http_code}' -X "$method" "$REST/$path" -H 'Content-Type: application/json' --data-raw "$body")
  else
    code=$(curl -s -o "$out" -w '%{http_code}' -X "$method" "$REST/$path")
  fi
  if [ "${code:0:1}" != 2 ]; then
    cat "$out" >&2; rm -f "$out"; fail "$method $path -> HTTP $code"
  fi
  cat "$out"; rm -f "$out"
}
field() { python3 -c "import sys,json; print(json.load(sys.stdin)$1)"; }
# Polls a long-running operation until done, failing on an operation error (spanner-admin.ts).
await_op() {
  local op="$1"
  for _ in $(seq 1 200); do
    local o; o=$(call GET "$op")
    if [ "$(echo "$o" | field ".get('done', False)")" = True ]; then
      echo "$o" | python3 -c "import sys,json; o=json.load(sys.stdin); sys.exit('operation error: %s' % o['error'] if 'error' in o else 0)"
      return
    fi
    sleep 0.025
  done
  fail "operation $op never finished"
}

step "REST: init-spanner.sh"
curl -sf "$REST/projects/$PROJECT/instances" >/dev/null || fail "list instances"
call POST "projects/$PROJECT/instances" "{\"instanceId\": \"$INSTANCE\", \"instance\": {\"config\": \"projects/$PROJECT/instanceConfigs/$PROJECT-emulator-config\", \"displayName\": \"E2E test instance\", \"nodeCount\": 1}}" | field "['name']"
for db in app media; do
  op=$(call POST "projects/$PROJECT/instances/$INSTANCE/databases" "{\"createStatement\": \"CREATE DATABASE \`$db\`\"}" | field "['name']")
  await_op "$op"
  echo "created $db"
done
call GET "projects/$PROJECT/instances" | field "['instances'][0]['name']"
call GET "projects/$PROJECT/instances/$INSTANCE/databases" | python3 -c "import sys,json; print(sorted(d['name'].rsplit('/',1)[1] for d in json.load(sys.stdin)['databases']))"

DB="projects/$PROJECT/instances/$INSTANCE/databases/app"
step "REST: spanner-admin.ts (update DDL, get DDL, drop)"
op=$(call PATCH "$DB/ddl" '{"statements": ["CREATE TABLE Smoke (Id INT64 NOT NULL, Name STRING(MAX), Created TIMESTAMP) PRIMARY KEY (Id)", "CREATE INDEX SmokeByName ON Smoke(Name)"]}' | field "['name']")
await_op "$op"
call GET "$DB/ddl" | python3 -c "import sys,json; s=json.load(sys.stdin)['statements']; assert len(s)==2, s; print(s[1])"
op=$(call POST "projects/$PROJECT/instances/$INSTANCE/databases" '{"createStatement": "CREATE DATABASE `scratch-1`"}' | field "['name']")
await_op "$op"
call DELETE "projects/$PROJECT/instances/$INSTANCE/databases/scratch-1" >/dev/null
echo "dropped scratch-1"

step "REST: sessions, executeSql, transactions, executeBatchDml (seed-data.ts, grant-role.sh)"
SESSION=$(call POST "$DB/sessions" '{}' | field "['name']")
TX=$(call POST "$SESSION:beginTransaction" '{"options": {"readWrite": {}}}' | field "['id']")
call POST "$SESSION:executeSql" "{\"sql\": \"INSERT INTO Smoke (Id, Name, Created) VALUES (1, 'one', CURRENT_TIMESTAMP())\", \"transaction\": {\"id\": \"$TX\"}, \"seqno\": \"1\"}" | field "['stats']"
call POST "$SESSION:commit" "{\"transactionId\": \"$TX\"}" | field "['commitTimestamp']"
TX=$(call POST "$SESSION:beginTransaction" '{"options": {"readWrite": {}}}' | field "['id']")
call POST "$SESSION:executeBatchDml" "{\"transaction\": {\"id\": \"$TX\"}, \"seqno\": \"1\", \"statements\": [{\"sql\": \"INSERT INTO Smoke (Id, Name) VALUES (2, 'two')\"}, {\"sql\": \"UPDATE Smoke SET Name = @n WHERE Id = 1\", \"params\": {\"n\": \"uno\"}, \"paramTypes\": {\"n\": {\"code\": \"STRING\"}}}]}" \
  | python3 -c "import sys,json; r=json.load(sys.stdin); assert r.get('status',{}).get('code',0)==0, r; print([x['stats'] for x in r['resultSets']])"
call POST "$SESSION:commit" "{\"transactionId\": \"$TX\"}" >/dev/null
TX=$(call POST "$SESSION:beginTransaction" '{"options": {"readWrite": {}}}' | field "['id']")
call POST "$SESSION:rollback" "{\"transactionId\": \"$TX\"}" >/dev/null
call POST "$SESSION:executeSql" '{"sql": "SELECT Id, Name FROM Smoke ORDER BY Id"}' \
  | python3 -c "import sys,json; r=json.load(sys.stdin); assert r['rows']==[['1','uno'],['2','two']], r; print(r['metadata']['rowType']['fields'], r['rows'])"
# An error is a non-2xx status with a {code, message, details} body. spanbolt answers a bad query
# with 400 / INVALID_ARGUMENT; the official gateway fails to marshal it and answers 500.
resp=$(curl -s -w '\n%{http_code}' -X POST "$REST/$SESSION:executeSql" -H 'Content-Type: application/json' -d '{"sql": "SELECT * FROM Nope"}')
code=$(echo "$resp" | tail -1)
[ "${code:0:1}" != 2 ] || fail "bad query gave HTTP $code"
echo "$resp" | sed -n 1p | python3 -c "import sys,json; e=json.load(sys.stdin); assert isinstance(e['code'], int), e; print('bad query -> HTTP $code', e)"
resp=$(curl -s -w '\n%{http_code}' "$REST/projects/$PROJECT/instances/missing")
echo "$resp" | tail -1 | grep 404 >/dev/null || fail "missing instance: $resp"
echo "$resp" | sed -n 1p | python3 -c "import sys,json; e=json.load(sys.stdin); assert e['code']==5 and e['details'][0]['@type'].endswith('ResourceInfo'), e; print('missing instance -> HTTP 404 with ResourceInfo')"

step "Python client (google-cloud-spanner)"
SPANNER_EMULATOR_HOST="$SMOKE_GRPC" python3 - "$PROJECT" "$INSTANCE" <<'EOF'
import sys
from google.cloud import spanner
project, instance_id = sys.argv[1], sys.argv[2]
client = spanner.Client(project=project)
instance = client.instance(instance_id)
db = instance.database("py-smoke", ddl_statements=[
    "CREATE TABLE Singers (SingerId INT64 NOT NULL, Name STRING(MAX)) PRIMARY KEY (SingerId)"])
db.create().result(30)
with db.batch() as b:
    b.insert("Singers", ("SingerId", "Name"), [(i, f"s{i}") for i in range(100)])
def txn(t):
    return t.execute_update("UPDATE Singers SET Name = 'x' WHERE SingerId < 10")
assert db.run_in_transaction(txn) == 10
with db.snapshot() as s:
    rows = list(s.execute_sql("SELECT COUNT(*), COUNTIF(Name = 'x') FROM Singers"))
assert rows == [[100, 10]], rows
with db.snapshot() as s:
    got = list(s.read("Singers", ("SingerId", "Name"), spanner.KeySet(keys=[[5]])))
assert got == [[5, "x"]], got
print("python client ok:", rows)
db.drop()
EOF

if [ "${SMOKE_GO:-1}" != 0 ]; then
  step "Go client (cloud.google.com/go/spanner, scripts/go-smoke)"
  (cd scripts/go-smoke && SPANNER_EMULATOR_HOST="$SMOKE_GRPC" go run . -project "$PROJECT" -instance "$INSTANCE")
fi

if [ "${SMOKE_PGADAPTER:-1}" != 0 ]; then
  step "PGAdapter and psql (PostgreSQL-dialect database)"
  PGADAPTER_IMAGE="${PGADAPTER_IMAGE:-gcr.io/cloud-spanner-pg-adapter/pgadapter:v0.57.0}"
  PGA="pgadapter-smoke-$$"
  NET="spanbolt-smoke-$$"
  # autoConfigEmulator: plain text, no credentials, and the instance and the PostgreSQL database
  # are created on first connect.
  pga_args=(-p "$PROJECT" -i pg-smoke -r autoConfigEmulator=true -x)
  if [ -n "${CONTAINER_STARTED:-}" ]; then
    # PGAdapter reaches the spanbolt container over a network of their own.
    docker network create "$NET" >/dev/null
    docker network connect "$NET" "$CONTAINER"
    NETWORKS+=("$NET")
    CONTAINERS=("$PGA" "${CONTAINERS[@]}")
    docker run -d --name "$PGA" --network "$NET" -p 127.0.0.1::5432 "$PGADAPTER_IMAGE" \
      "${pga_args[@]}" -e "$CONTAINER:9010" >/dev/null
  else
    # A server on this host: it must listen where Docker's host gateway reaches it.
    CONTAINERS+=("$PGA")
    docker run -d --name "$PGA" --add-host=host.docker.internal:host-gateway -p 127.0.0.1::5432 \
      "$PGADAPTER_IMAGE" "${pga_args[@]}" -e "host.docker.internal:${SMOKE_GRPC##*:}" >/dev/null
  fi
  for _ in $(seq 1 300); do
    if docker logs "$PGA" 2>&1 | grep 'Server started on port' >/dev/null; then break; fi
    sleep 0.1
  done
  docker logs "$PGA" 2>&1 | grep 'Server started on port' >/dev/null || { docker logs "$PGA"; fail "PGAdapter did not start"; }
  PGPORT=$(docker port "$PGA" 5432/tcp | sed -n 1p | cut -d: -f2)
  pg() { PGPASSWORD=smoke psql -X -q -v ON_ERROR_STOP=1 -At -h 127.0.0.1 -p "$PGPORT" -U smoke -d pgsmoke "$@"; }
  expect() { # <expected output> <what>; stdin: the psql output
    local got; got=$(cat)
    [ "$got" = "$1" ] || fail "$2: expected [$1], got [$got]"
    echo "$2: ok"
  }
  pg -c "CREATE TABLE singers (id bigint PRIMARY KEY, name varchar(100), score numeric, info jsonb, born date, tags text[])" \
     -c "CREATE INDEX singers_by_name ON singers (name)"
  # Simple query protocol, then extended (psql's \bind: PGAdapter describes the statement in
  # QueryMode PLAN before it binds $1).
  pg <<'EOF'
INSERT INTO singers VALUES (1, 'Ann', 1.5, '{"b": 2, "a": 1}', '1990-01-02', ARRAY['x', 'y']), (2, 'Bob', NULL, NULL, NULL, NULL);
INSERT INTO singers (id, name, score) VALUES ($1, $2, $3) \bind 3 'Cy' 2.25 \g
BEGIN;
UPDATE singers SET name = upper(name) WHERE id = 1;
COMMIT;
BEGIN;
DELETE FROM singers;
ROLLBACK;
EOF
  pg -c "SELECT id, name, score, info, born, tags FROM singers ORDER BY id" | expect \
'1|ANN|1.5|{"a": 1, "b": 2}|1990-01-02|{"x","y"}
2|Bob||||
3|Cy|2.25|||' "rows"
  printf '%s\n' 'SELECT name FROM singers WHERE id = $1 \bind 3 \g' | pg | expect "Cy" "parameter"
  pg -c "UPDATE singers SET score = score * 2 WHERE id = 1 RETURNING id, score" | expect "1|3.0" "returning"
  pg -c "SELECT count(*), sum(score) FROM singers" | expect "3|5.25" "aggregate"
  pg -c "SELECT column_name, spanner_type FROM information_schema.columns WHERE table_name = 'singers' ORDER BY ordinal_position" | expect \
'id|bigint
name|character varying(100)
score|numeric
info|jsonb
born|date
tags|character varying[]' "information_schema"
  pg -c '\d singers' | grep '^score|numeric|' >/dev/null || fail "psql \\d singers: $(pg -c '\d singers')"
  echo "psql \\d: ok"
  pg -c "SHOW DATABASE DDL" | grep 'CREATE INDEX singers_by_name ON singers' >/dev/null || fail "SHOW DATABASE DDL"
  echo "SHOW DATABASE DDL: ok"

  # The seven psql scenarios of #231 (scripts/pgadapter-psql.sh), in both server modes: the image
  # as it runs by default, then a second container with --emulator-compat. Each gets a PGAdapter of
  # its own on instance test-instance, so the scenarios' database starts out missing.
  psql_scenarios() { # <production|compat> <spanbolt HOST:PORT as PGAdapter reaches it> <docker run args>
    local mode=$1 target=$2 pga="$PGA-$1"
    shift 2
    CONTAINERS=("$pga" "${CONTAINERS[@]}")
    docker run -d --name "$pga" "$@" -p "127.0.0.1::5432" "$PGADAPTER_IMAGE" \
      -p "$PROJECT" -i test-instance -r autoConfigEmulator=true -x -e "$target" >/dev/null
    wait_log "$pga" 'Server started on port' "PGAdapter ($mode) did not start"
    scripts/pgadapter-psql.sh "127.0.0.1:$(docker port "$pga" 5432/tcp | sed -n 1p | cut -d: -f2)" "$mode"
  }
  if [ -n "${CONTAINER_STARTED:-}" ]; then
    step "psql scenarios through PGAdapter (production mode)"
    psql_scenarios production "$CONTAINER:9010" --network "$NET"
  else
    step "psql scenarios through PGAdapter (SMOKE_GRPC, ${SMOKE_GRPC_MODE:-production} mode)"
    psql_scenarios "${SMOKE_GRPC_MODE:-production}" "host.docker.internal:${SMOKE_GRPC##*:}" --add-host=host.docker.internal:host-gateway
  fi
  step "psql scenarios through PGAdapter (--emulator-compat)"
  if [ -n "${CONTAINER_STARTED:-}" ]; then
    COMPAT="$CONTAINER-compat"
    CONTAINERS=("$COMPAT" "${CONTAINERS[@]}")
    docker run -d --name "$COMPAT" --network "$NET" "$IMAGE" --host-port 0.0.0.0:9010 --emulator-compat >/dev/null
    wait_log "$COMPAT" 'Cloud Spanner emulator running\.' "no ready line with --emulator-compat"
    psql_scenarios compat "$COMPAT:9010" --network "$NET"
  elif [ -n "${SMOKE_GRPC_COMPAT:-}" ]; then
    psql_scenarios compat "host.docker.internal:${SMOKE_GRPC_COMPAT##*:}" --add-host=host.docker.internal:host-gateway
  else
    echo "skipped: set SMOKE_GRPC_COMPAT to a server with --emulator-compat (or the emulator)"
  fi
fi

step "conformance: --tag select (default mode, so Cloud Spanner expectations)"
# Against the recorded baselines, as the gate checks: a known gap (an issue) isn't a smoke failure.
cargo run -q --release -p spanbolt-conformance -- check --target "$SMOKE_GRPC" --tag select --oracle spanner \
  --baseline conformance/baselines/prod

printf '\nSMOKE OK\n'
