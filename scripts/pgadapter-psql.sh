#!/usr/bin/env bash
# psql through PGAdapter: the seven scenarios checked by hand for #231 (connect, \dt, \d, \di/\d/\dn,
# insert and query, describe after DDL, drop), with the answers emulator 1.5.59 gave behind
# PGAdapter 0.57.0. Run it against a PGAdapter in front of spanbolt whose database `music` doesn't
# exist yet, naming the server's mode: `compat` for --emulator-compat (or the emulator), `production`
# (the default) otherwise. The modes differ only in \dt and \dn: production lists Cloud Spanner's
# information_schema and spanner_sys views, schema owners and effective_timestamp, as recorded from
# Cloud Spanner in conformance/cases/pg/{information_schema,spanner_sys,schemata_effective_timestamp}.case.
#
#   scripts/pgadapter-psql.sh 127.0.0.1:5433 compat
#
# Rows compare as a set unless the query orders them. The 16-digit hex in generated FK_/IDX_ names
# matches any value: spanbolt's generated names are the emulator's, Cloud Spanner's differ (#253).
# So does effective_timestamp's commit time. scripts/docker-smoke.sh runs this against the image.
set -euo pipefail
target="${1:?usage: scripts/pgadapter-psql.sh HOST:PORT [production|compat]}"
mode="${2:-production}"
case "$mode" in production | compat) ;; *) echo "mode must be production or compat, not $mode" >&2; exit 2 ;; esac
host="${target%:*}"
port="${target##*:}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failed=0

# One psql call: unaligned output, then its exit status, with generated-name hashes and \dn's
# commit timestamps (microseconds) masked.
run_psql() {
  local st=0
  psql -X -A -F '|' -P pager=off -h "$host" -p "$port" -d music "$@" > "$tmp/out" 2>&1 || st=$?
  echo "[exit $st]" >> "$tmp/out"
  sed -E -e 's/_[0-9A-F]{16}(_|\||$)/_<hash>\1/g' -e 's/\|[1-9][0-9]{15}$/|<commit ts>/' "$tmp/out"
}

# check <scenario> <ordered|set> <psql args...>; the expected output on stdin.
check() {
  local name=$1 mode=$2
  shift 2
  cat > "$tmp/want"
  run_psql "$@" > "$tmp/got"
  if [ "$mode" = set ]; then
    sort -o "$tmp/want" "$tmp/want"
    sort -o "$tmp/got" "$tmp/got"
  fi
  if diff -u "$tmp/want" "$tmp/got" > "$tmp/diff"; then
    echo "$name: ok"
  else
    echo "$name: FAILED"
    sed 's/^/    /' "$tmp/diff"
    failed=1
  fi
}

sql() { cat > "$tmp/$1.sql"; }

# 1. Connect: PGAdapter creates the database and reads its dialect.
check "1 connect" ordered -c 'SELECT 1 AS ok' <<'EOF'
ok
1
(1 row)
[exit 0]
EOF

# 2. Create tables, then \dt (PGAdapter: SELECT * FROM information_schema.tables).
sql s2 <<'EOF'
CREATE TABLE singers (
  singer_id bigint NOT NULL PRIMARY KEY,
  first_name varchar(100),
  last_name varchar(200) NOT NULL,
  rating numeric
);
CREATE TABLE albums (
  singer_id bigint NOT NULL,
  album_id bigint NOT NULL,
  title text,
  PRIMARY KEY (singer_id, album_id)
) INTERLEAVE IN PARENT singers ON DELETE CASCADE;
CREATE INDEX singers_by_last_name ON singers (last_name);
EOF
check "2 create" ordered -v ON_ERROR_STOP=1 -f "$tmp/s2.sql" <<'EOF'
CREATE
CREATE
CREATE
[exit 0]
EOF
dt_rows() {
  echo 'List of relations'
  echo 'table_catalog|table_schema|table_name|table_type|self_referencing_column_name|reference_generation|user_defined_type_catalog|user_defined_type_schema|user_defined_type_name|is_insertable_into|is_typed|commit_action|parent_table_name|on_delete_action|spanner_state|interleave_type|row_deletion_policy_expression'
  echo 'music|public|albums|BASE TABLE|||||||||singers|CASCADE|COMMITTED|IN PARENT|'
  echo 'music|public|singers|BASE TABLE|||||||||||COMMITTED||'
  local v
  if [ "$mode" = compat ]; then
    echo 'music|spanner_sys|SUPPORTED_OPTIMIZER_VERSIONS|VIEW|||||||||||||'
    for v in change_stream_columns change_stream_options change_stream_tables change_streams \
             check_constraints column_column_usage column_options columns constraint_column_usage \
             constraint_table_usage database_options index_columns indexes key_column_usage \
             locality_group_options placement_options placements referential_constraints schemata \
             sequences spanner_statistics table_constraints tables views; do
      echo "music|information_schema|$v|VIEW|||||||||||||"
    done
    echo '(27 rows)'
  else
    # Cloud Spanner's: pg/information_schema.case system_views_listed, pg/spanner_sys.case tables.
    for v in applicable_roles change_stream_columns change_stream_options change_stream_privileges \
             change_stream_tables change_streams check_constraints column_column_usage \
             column_options column_privileges columns constraint_column_usage \
             constraint_table_usage database_options enabled_roles index_columns index_options \
             indexes information_schema_catalog_name key_column_usage locality_group_options \
             parameters placement_options placements referential_constraints \
             role_change_stream_grants role_column_grants role_routine_grants role_table_grants \
             routine_options routine_privileges routines schemata sequences spanner_statistics \
             table_constraints table_options table_privileges table_synonyms tables views; do
      echo "music|information_schema|$v|VIEW|||||||||||||"
    done
    for v in active_batch_operations active_partitioned_dmls active_queries_summary \
             batch_operations column_operations_stats_10minute column_operations_stats_hour \
             column_operations_stats_minute graph_operation_execution_status \
             lock_stats_top_10minute lock_stats_top_hour lock_stats_top_minute \
             lock_stats_total_10minute lock_stats_total_hour lock_stats_total_minute \
             oldest_active_queries query_profiles_top_10minute query_profiles_top_hour \
             query_profiles_top_minute query_recommendations query_stats_top_10minute \
             query_stats_top_hour query_stats_top_minute query_stats_total_10minute \
             query_stats_total_hour query_stats_total_minute read_stats_top_10minute \
             read_stats_top_hour read_stats_top_minute read_stats_total_10minute \
             read_stats_total_hour read_stats_total_minute row_deletion_policies \
             schema_recommendations split_hotness_stats_top_minute split_stats_top_10minute \
             split_stats_top_hour split_stats_top_minute supported_optimizer_versions \
             table_operations_stats_10minute table_operations_stats_hour \
             table_operations_stats_minute table_sizes_stats_1hour \
             table_sizes_stats_per_locality_group_1hour tasks txn_stats_top_10minute \
             txn_stats_top_hour txn_stats_top_minute txn_stats_total_10minute \
             txn_stats_total_hour txn_stats_total_minute user_split_points \
             vector_index_metrics_history; do
      echo "music|spanner_sys|$v|VIEW|||||||||||||"
    done
    echo '(95 rows)'
  fi
  echo '[exit 0]'
}
check "2 \\dt" set -c '\dt' < <(dt_rows)

# 3. \d <table>: column rows only, type names without length.
check "3 \\d singers" set -c '\d singers' <<'EOF'
Table "public.singers"
Column|Type|Collation|Nullable|Default
singer_id|bigint||not null|
first_name|character varying|||
last_name|character varying||not null|
rating|numeric|||
[exit 0]
EOF
check "3 \\d albums" set -c '\d albums' <<'EOF'
Table "public.albums"
Column|Type|Collation|Nullable|Default
singer_id|bigint||not null|
album_id|bigint||not null|
title|character varying|||
[exit 0]
EOF

# 4. \di, \d and \dn.
check "4 \\di" set -c '\di' <<'EOF'
List of relations
table_catalog|table_schema|table_name|index_name|index_type|parent_table_name|is_unique|is_null_filtered|index_state|spanner_is_managed
music|public|singers|PRIMARY_KEY|PRIMARY_KEY||YES|NO||NO
music|public|singers|singers_by_last_name|INDEX||NO|NO|READ_WRITE|NO
music|public|albums|PRIMARY_KEY|PRIMARY_KEY||YES|NO||NO
(3 rows)
[exit 0]
EOF
check "4 \\d" set -c '\d' <<'EOF'
List of relations
Schema|Name|Type|Owner
public|albums|table|me
public|singers|table|me
(2 rows)
[exit 0]
EOF
dn_rows() {
  echo 'List of schemas'
  echo 'catalog_name|schema_name|schema_owner|default_character_set_catalog|default_character_set_schema|default_character_set_name|sql_path|effective_timestamp'
  if [ "$mode" = compat ]; then
    echo 'music|information_schema||||||0'
    echo 'music|pg_catalog||||||0'
    echo 'music|public||||||0'
    echo 'music|spanner_sys||||||0'
  else
    # Cloud Spanner's: pg/schemata_effective_timestamp.case schemata_after_ddl.
    echo 'music|information_schema|spanner_system|||||'
    echo 'music|pg_catalog|spanner_system|||||'
    echo 'music|public|spanner_admin|||||<commit ts>'
    echo 'music|spanner_sys|spanner_system|||||'
  fi
  echo '(4 rows)'
  echo '[exit 0]'
}
check "4 \\dn" set -c '\dn' < <(dn_rows)

# 5. An insert and two ordered queries.
sql s5 <<'EOF'
INSERT INTO singers (singer_id, first_name, last_name, rating) VALUES (1, 'Marc', 'Richards', 4.5), (2, 'Catalina', 'Smith', 3.25);
INSERT INTO albums (singer_id, album_id, title) VALUES (1, 10, 'Total Junk');
SELECT s.singer_id, s.last_name, s.rating, a.title FROM singers s LEFT JOIN albums a ON a.singer_id = s.singer_id ORDER BY s.singer_id;
SELECT column_name, data_type, is_nullable FROM information_schema.columns WHERE table_schema = 'public' AND table_name = 'singers' ORDER BY ordinal_position;
EOF
check "5 insert and query" ordered -v ON_ERROR_STOP=1 -f "$tmp/s5.sql" <<'EOF'
INSERT 0 2
INSERT 0 1
singer_id|last_name|rating|title
1|Richards|4.5|Total Junk
2|Smith|3.25|
(2 rows)
column_name|data_type|is_nullable
singer_id|bigint|NO
first_name|character varying|YES
last_name|character varying|NO
rating|numeric|YES
(4 rows)
[exit 0]
EOF

# 6. Describe after DDL.
sql s6 <<'EOF'
ALTER TABLE singers ADD COLUMN active boolean DEFAULT true;
CREATE TABLE concerts (concert_id bigint NOT NULL PRIMARY KEY, singer_id bigint REFERENCES singers (singer_id), venue varchar(50));
DROP INDEX singers_by_last_name;
CREATE INDEX concerts_by_venue ON concerts (venue);
EOF
check "6 DDL" ordered -v ON_ERROR_STOP=1 -f "$tmp/s6.sql" <<'EOF'
ALTER
CREATE
DROP
CREATE
[exit 0]
EOF
check "6 \\d singers" set -c '\d singers' <<'EOF'
Table "public.singers"
Column|Type|Collation|Nullable|Default
singer_id|bigint||not null|
first_name|character varying|||
last_name|character varying||not null|
rating|numeric|||
active|boolean|||
[exit 0]
EOF
check "6 \\di" set -c '\di' <<'EOF'
List of relations
table_catalog|table_schema|table_name|index_name|index_type|parent_table_name|is_unique|is_null_filtered|index_state|spanner_is_managed
music|public|albums|PRIMARY_KEY|PRIMARY_KEY||YES|NO||NO
music|public|singers|PRIMARY_KEY|PRIMARY_KEY||YES|NO||NO
music|public|concerts|PRIMARY_KEY|PRIMARY_KEY||YES|NO||NO
music|public|concerts|concerts_by_venue|INDEX||NO|NO|READ_WRITE|NO
music|public|concerts|IDX_concerts_singer_id_N_<hash>|INDEX||NO|YES|READ_WRITE|YES
(5 rows)
[exit 0]
EOF
check "6 constraints" ordered -c "SELECT table_name, constraint_name, constraint_type FROM information_schema.table_constraints WHERE table_schema = 'public' AND constraint_type <> 'CHECK' ORDER BY table_name, constraint_name" <<'EOF'
table_name|constraint_name|constraint_type
albums|PK_albums|PRIMARY KEY
concerts|FK_concerts_singers_<hash>_1|FOREIGN KEY
concerts|PK_concerts|PRIMARY KEY
singers|PK_singers|PRIMARY KEY
(4 rows)
[exit 0]
EOF

# 7. Drop a table: psql's own answer for a missing relation, exit status 1.
check "7 drop" ordered -c 'DROP TABLE albums' <<'EOF'
DROP
[exit 0]
EOF
check "7 \\d" set -c '\d' <<'EOF'
List of relations
Schema|Name|Type|Owner
public|concerts|table|me
public|singers|table|me
(2 rows)
[exit 0]
EOF
check "7 \\d albums" ordered -c '\d albums' <<'EOF'
Did not find any relation named "albums".
[exit 1]
EOF

[ "$failed" = 0 ] || { echo "psql scenarios FAILED" >&2; exit 1; }
echo "psql scenarios: ok"
