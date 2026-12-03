#!/usr/bin/env bash
# psql through PGAdapter: the seven scenarios checked by hand for #231 (connect, \dt, \d, \di/\d/\dn,
# insert and query, describe after DDL, drop), with the answers emulator 1.5.59 gave behind
# PGAdapter 0.57.0. Run it against a PGAdapter in front of spanbolt with --emulator-compat (or the
# emulator) whose database `music` doesn't exist yet: production mode lists Cloud Spanner's
# information_schema and spanner_sys views and schema owners, so \dt and \dn differ there.
#
#   scripts/pgadapter-psql.sh 127.0.0.1:5433
#
# Rows compare as a set unless the query orders them. The 16-digit hex in generated FK_/IDX_ names
# matches any value: spanbolt's generated names are the emulator's, Cloud Spanner's differ (#253).
# scripts/docker-smoke.sh runs this against the image.
set -euo pipefail
target="${1:?usage: scripts/pgadapter-psql.sh HOST:PORT}"
host="${target%:*}"
port="${target##*:}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failed=0

# One psql call: unaligned output, then its exit status, with generated-name hashes masked.
run_psql() {
  local st=0
  psql -X -A -F '|' -P pager=off -h "$host" -p "$port" -d music "$@" > "$tmp/out" 2>&1 || st=$?
  echo "[exit $st]" >> "$tmp/out"
  sed -E 's/_[0-9A-F]{16}(_|\||$)/_<hash>\1/g' "$tmp/out"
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
  echo 'music|spanner_sys|SUPPORTED_OPTIMIZER_VERSIONS|VIEW|||||||||||||'
  for v in change_stream_columns change_stream_options change_stream_tables change_streams \
           check_constraints column_column_usage column_options columns constraint_column_usage \
           constraint_table_usage database_options index_columns indexes key_column_usage \
           locality_group_options placement_options placements referential_constraints schemata \
           sequences spanner_statistics table_constraints tables views; do
    echo "music|information_schema|$v|VIEW|||||||||||||"
  done
  echo '(27 rows)'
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
check "4 \\dn" set -c '\dn' <<'EOF'
List of schemas
catalog_name|schema_name|schema_owner|default_character_set_catalog|default_character_set_schema|default_character_set_name|sql_path|effective_timestamp
music|information_schema||||||0
music|pg_catalog||||||0
music|public||||||0
music|spanner_sys||||||0
(4 rows)
[exit 0]
EOF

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
