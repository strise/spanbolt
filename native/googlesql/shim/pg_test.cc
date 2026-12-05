// The PostgreSQL entry points (gsql_pg_*): the emulator's translator
// (spanner_pg) through the C ABI the Rust side uses.
#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include "absl/strings/str_cat.h"
#include "backend/schema/ddl/operations.pb.h"
#include "googlesql/public/value.h"
#include "googlesql/resolved_ast/resolved_ast.pb.h"
#include "gtest/gtest.h"
#include "nlohmann/json.hpp"
#include "shim/googlesql_shim.h"
#include "third_party/spanner_pg/catalog/emulator_function_evaluators.h"
#include "third_party/spanner_pg/postgres_includes/all.h"
#include "third_party/spanner_pg/shims/error_shim.h"

namespace {

namespace ddl = ::google::spanner::emulator::backend::ddl;

constexpr char kCatalog[] = R"json({"tables":[
  {"name":"users","columns":[{"name":"id","type":"INT64"},
                             {"name":"name","type":"STRING"},
                             {"name":"score","type":"FLOAT64"}],
   "primary_key":[0]},
  {"name":"orders","columns":[{"name":"user_id","type":"INT64"},
                              {"name":"order_id","type":"INT64"},
                              {"name":"total","type":"FLOAT64"}],
   "primary_key":[0,1]},
  {"name":"prices","columns":[{"name":"id","type":"INT64"},
                              {"name":"amount","type":"PG.NUMERIC"},
                              {"name":"doc","type":"PG.JSONB"},
                              {"name":"amounts","type":"ARRAY<PG.NUMERIC>"},
                              {"name":"docs","type":"ARRAY<PG.JSONB>"}],
   "primary_key":[0]}]})json";

struct Result {
  int code;
  std::string proto;
  std::string error;
};

Result Take(gsql_result r) {
  Result out{r.code,
             std::string(reinterpret_cast<char*>(r.proto.data), r.proto.len),
             std::string(reinterpret_cast<char*>(r.error.data), r.error.len)};
  gsql_buf_free(r.proto);
  gsql_buf_free(r.error);
  return out;
}

gsql_catalog* NewCatalog() {
  gsql_buf error{nullptr, 0};
  gsql_catalog* catalog =
      gsql_catalog_new(kCatalog, std::strlen(kCatalog), &error);
  if (catalog == nullptr) {
    ADD_FAILURE() << std::string(reinterpret_cast<char*>(error.data),
                                 error.len);
    gsql_buf_free(error);
  }
  return catalog;
}

Result PgAnalyze(const gsql_catalog* catalog, const std::string& sql,
                 const std::string& params = "") {
  return Take(gsql_pg_analyze(catalog, sql.data(), sql.size(), params.data(),
                              params.size()));
}

Result TranslateDdl(const std::string& sql) {
  return Take(gsql_pg_translate_ddl(sql.data(), sql.size()));
}

Result PrintDdl(const ddl::DDLStatementList& list) {
  std::string bytes = list.SerializeAsString();
  return Take(gsql_pg_print_ddl(reinterpret_cast<const uint8_t*>(bytes.data()),
                                bytes.size()));
}

TEST(PgAnalyze, SelectTranslatesToResolvedQuery) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result r = PgAnalyze(
      catalog,
      "SELECT u.name, count(*) AS n FROM users u JOIN orders o "
      "ON o.user_id = u.id WHERE u.score > 1 GROUP BY u.name "
      "ORDER BY n DESC LIMIT 10");
  ASSERT_EQ(r.code, 0) << r.error;
  googlesql::AnyResolvedStatementProto proto;
  ASSERT_TRUE(proto.ParseFromString(r.proto));
  ASSERT_TRUE(proto.has_resolved_query_stmt_node());
  const auto& query = proto.resolved_query_stmt_node();
  ASSERT_EQ(query.output_column_list_size(), 2);
  EXPECT_EQ(query.output_column_list(0).name(), "name");
  EXPECT_EQ(query.output_column_list(1).name(), "n");
  std::string text = proto.DebugString();
  EXPECT_NE(text.find("users"), std::string::npos);
  EXPECT_NE(text.find("orders"), std::string::npos);
  gsql_catalog_free(catalog);
}

TEST(PgAnalyze, ParametersAreNamedByPosition) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result r = PgAnalyze(catalog, "SELECT name FROM users WHERE id = $1",
                       R"({"p1":"INT64"})");
  ASSERT_EQ(r.code, 0) << r.error;
  googlesql::AnyResolvedStatementProto proto;
  ASSERT_TRUE(proto.ParseFromString(r.proto));
  EXPECT_NE(proto.DebugString().find("name: \"p1\""), std::string::npos);

  // As in PostgreSQL, the translator infers the type of an undeclared
  // parameter from its use.
  Result undeclared = PgAnalyze(catalog, "SELECT name FROM users WHERE id = $1");
  EXPECT_EQ(undeclared.code, 0) << undeclared.error;
  Result bad_json = PgAnalyze(catalog, "SELECT 1", "[");
  EXPECT_EQ(bad_json.code, 3) << bad_json.error;  // INVALID_ARGUMENT
  gsql_catalog_free(catalog);
}

TEST(PgAnalyze, DmlTranslatesToResolvedDml) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result insert = PgAnalyze(
      catalog, "INSERT INTO users (id, name) VALUES ($1, 'a') RETURNING id",
      R"({"p1":"INT64"})");
  ASSERT_EQ(insert.code, 0) << insert.error;
  googlesql::AnyResolvedStatementProto proto;
  ASSERT_TRUE(proto.ParseFromString(insert.proto));
  EXPECT_TRUE(proto.has_resolved_insert_stmt_node());

  Result update = PgAnalyze(catalog, "UPDATE users SET score = 2 WHERE id = 1");
  ASSERT_EQ(update.code, 0) << update.error;
  ASSERT_TRUE(proto.ParseFromString(update.proto));
  EXPECT_TRUE(proto.has_resolved_update_stmt_node());

  Result del = PgAnalyze(catalog, "DELETE FROM orders WHERE user_id = 1");
  ASSERT_EQ(del.code, 0) << del.error;
  ASSERT_TRUE(proto.ParseFromString(del.proto));
  EXPECT_TRUE(proto.has_resolved_delete_stmt_node());
  gsql_catalog_free(catalog);
}

TEST(PgAnalyze, ErrorsComeBackAsStatus) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result syntax = PgAnalyze(catalog, "SELEC 1");
  EXPECT_EQ(syntax.code, 3) << syntax.error;  // INVALID_ARGUMENT
  EXPECT_NE(syntax.error.find("syntax error"), std::string::npos)
      << syntax.error;
  Result missing = PgAnalyze(catalog, "SELECT * FROM nope");
  EXPECT_NE(missing.code, 0);
  EXPECT_NE(missing.error.find("nope"), std::string::npos) << missing.error;
  gsql_catalog_free(catalog);
}

// PostgreSQL's NUMERIC and JSONB are Spanner extended types (PG.NUMERIC,
// PG.JSONB). GoogleSQL has no wire form for their values, so the patch writes
// a literal's normalized text into ValueProto.string_value (`1.5` is NUMERIC
// in PostgreSQL).
TEST(PgAnalyze, ExtendedTypeLiteralsSerializeAsText) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result column = PgAnalyze(
      catalog, "SELECT amount, doc, amounts, docs FROM prices WHERE id = 1");
  EXPECT_EQ(column.code, 0) << column.error;
  Result literal = PgAnalyze(
      catalog, "SELECT amount FROM prices WHERE amount > 1.50");
  ASSERT_EQ(literal.code, 0) << literal.error;
  googlesql::AnyResolvedStatementProto stmt;
  ASSERT_TRUE(stmt.ParseFromString(literal.proto));
  EXPECT_NE(stmt.DebugString().find("string_value: \"1.50\""),
            std::string::npos);
  gsql_catalog_free(catalog);
}

// Parameters of the extended types (PG.OID only exists as one) and arrays of
// them are declared by spanbolt's type names.
TEST(PgAnalyze, ExtendedTypeParameters) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result r = PgAnalyze(
      catalog, "SELECT $1::numeric, $2::jsonb, $3::oid, $4::numeric[]",
      R"({"p1":"PG.NUMERIC","p2":"PG.JSONB","p3":"PG.OID",)"
      R"("p4":"ARRAY<PG.NUMERIC>"})");
  EXPECT_EQ(r.code, 0) << r.error;
  Result oids = PgAnalyze(catalog, "SELECT $1::oid[]",
                          R"({"p1":"ARRAY<PG.OID>"})");
  EXPECT_EQ(oids.code, 0) << oids.error;
  gsql_catalog_free(catalog);
}

// A table function over a column of an earlier FROM item (PostgreSQL's
// implicit LATERAL): Cloud Spanner's translation (SPANBOLT_PRODUCTION) makes
// it a LATERAL join; the emulator's refuses the column reference.
TEST(PgAnalyze, LateralTableFunctionOnlyInProduction) {
  const std::vector<std::string> statements = {
      "SELECT p.id, e FROM prices p, jsonb_array_elements(p.doc -> 'a') e",
      "SELECT p.id, e FROM prices p CROSS JOIN LATERAL "
      "jsonb_array_elements(p.doc) AS e",
      "SELECT p.id, e FROM prices p LEFT JOIN LATERAL "
      "jsonb_array_elements(p.doc) AS e ON true",
      "SELECT (SELECT count(*) FROM prices q, "
      "jsonb_array_elements(q.doc -> p.id::text) e) FROM prices p",
  };
  for (bool production : {true, false}) {
    nlohmann::json doc = nlohmann::json::parse(kCatalog);
    if (production) doc["extra_features"] = {"SPANBOLT_PRODUCTION"};
    std::string json = doc.dump();
    gsql_buf error{nullptr, 0};
    gsql_catalog* catalog = gsql_catalog_new(json.data(), json.size(), &error);
    ASSERT_NE(catalog, nullptr);
    for (const auto& sql : statements) {
      Result r = PgAnalyze(catalog, sql);
      if (production) {
        ASSERT_EQ(r.code, 0) << sql << ": " << r.error;
        googlesql::AnyResolvedStatementProto proto;
        ASSERT_TRUE(proto.ParseFromString(r.proto));
        EXPECT_NE(proto.DebugString().find("is_lateral: true"),
                  std::string::npos)
            << sql;
      } else {
        EXPECT_EQ(r.error, "Column reference is unsupported in this context")
            << sql;
      }
    }
    gsql_catalog_free(catalog);
  }
}

// Cloud Spanner declares spanner.token(text[]) and
// spanner.tokenize_number(double precision, ...) but maps neither; the
// emulator has neither proc (SpanboltCloudSpannerOnlyProc in the patch).
TEST(PgAnalyze, UnmappedSearchProcsOnlyInProduction) {
  const std::vector<std::pair<std::string, std::string>> statements = {
      {"SELECT spanner.token(ARRAY['a']::text[]) IS NULL",
       "Postgres function token(text[]) is not supported"},
      {"SELECT spanner.tokenize_number(score, min=>0.0::float8) IS NULL "
       "FROM users",
       "Postgres function tokenize_number(double precision, text, text, "
       "double precision, double precision, double precision, bigint, "
       "bigint) is not supported"},
  };
  for (bool production : {true, false}) {
    nlohmann::json doc = nlohmann::json::parse(kCatalog);
    if (production) doc["extra_features"] = {"SPANBOLT_PRODUCTION"};
    std::string json = doc.dump();
    gsql_buf error{nullptr, 0};
    gsql_catalog* catalog = gsql_catalog_new(json.data(), json.size(), &error);
    ASSERT_NE(catalog, nullptr);
    for (const auto& [sql, message] : statements) {
      Result r = PgAnalyze(catalog, sql);
      EXPECT_NE(r.code, 0) << sql;
      if (production) {
        EXPECT_EQ(r.error, message) << sql;
      } else {
        EXPECT_NE(r.error.find("does not exist"), std::string::npos)
            << sql << ": " << r.error;
      }
    }
    gsql_catalog_free(catalog);
  }
}

// Cloud Spanner's #> / #>> (jsonb_extract_path[_text]) and WITH ORDINALITY on
// a function in FROM; the emulator refuses both.
TEST(PgAnalyze, JsonbPathAndOrdinalityOnlyInProduction) {
  const std::vector<std::pair<std::string, std::string>> statements = {
      {"SELECT doc #> '{a,b}', doc #>> '{a}' FROM prices",
       "Postgres function jsonb_extract_path(jsonb, text[]) is not supported"},
      {"SELECT e, n FROM jsonb_array_elements('[1, 2]') WITH ORDINALITY "
       "AS x(e, n)",
       "Column reference is unsupported in this context"},
      {"SELECT p.id, n FROM prices p, jsonb_array_elements(p.doc) "
       "WITH ORDINALITY AS x(e, n)",
       "Column reference is unsupported in this context"},
      {"SELECT k, n FROM jsonb_object_keys('{\"a\": 1}') WITH ORDINALITY "
       "AS x(k, n)",
       "Column reference is unsupported in this context"},
  };
  for (bool production : {true, false}) {
    nlohmann::json doc = nlohmann::json::parse(kCatalog);
    if (production) doc["extra_features"] = {"SPANBOLT_PRODUCTION"};
    std::string json = doc.dump();
    gsql_buf error{nullptr, 0};
    gsql_catalog* catalog = gsql_catalog_new(json.data(), json.size(), &error);
    ASSERT_NE(catalog, nullptr);
    for (const auto& [sql, emulator_error] : statements) {
      Result r = PgAnalyze(catalog, sql);
      if (production) {
        EXPECT_EQ(r.code, 0) << sql << ": " << r.error;
      } else {
        EXPECT_EQ(r.error, emulator_error) << sql;
      }
    }
    gsql_catalog_free(catalog);
  }
}

// Casts to the extended types in GoogleSQL analysis (a DEFAULT of
// '{"a":1}'::jsonb), found in the PostgreSQL function catalog through the
// catalog's MultiCatalog.
TEST(PgAnalyze, CastsToExtendedTypesInGoogleSqlAnalysis) {
  const std::string sql =
      "SELECT CAST('{\"a\": 1}' AS PG.JSONB), CAST('1.5' AS PG.NUMERIC)";
  std::string json = R"({"extra_features":["SPANBOLT_POSTGRESQL"]})";
  gsql_buf error{nullptr, 0};
  gsql_catalog* catalog = gsql_catalog_new(json.data(), json.size(), &error);
  ASSERT_NE(catalog, nullptr);
  Result r = Take(gsql_analyze(catalog, sql.data(), sql.size(), "{}", 2));
  EXPECT_EQ(r.code, 0) << r.error;
  gsql_catalog_free(catalog);
}

// A PostgreSQL database's schema expression is the GoogleSQL translation,
// analysed over its row (a parameter whose STRUCT nests the extended types)
// with `pg.*` functions, GoogleSQL's over the extended types and casts to
// them: a catalog with SPANBOLT_POSTGRESQL resolves them as the emulator
// does, and only that one.
TEST(PgAnalyze, SchemaExpressionsInGoogleSqlAnalysis) {
  const std::string sql =
      "SELECT CAST(abs(pg.cast_to_numeric('-1.5')) + n AS PG.NUMERIC) "
      "FROM UNNEST(@__row)";
  const std::string params =
      R"({"__row":"ARRAY<STRUCT<`n` PG.NUMERIC, `j` PG.JSONB, `o` PG.OID>>"})";
  for (bool postgresql : {true, false}) {
    std::string json =
        postgresql ? R"({"extra_features":["SPANBOLT_POSTGRESQL"]})" : "{}";
    gsql_buf error{nullptr, 0};
    gsql_catalog* catalog = gsql_catalog_new(json.data(), json.size(), &error);
    ASSERT_NE(catalog, nullptr);
    Result r = Take(gsql_analyze(catalog, sql.data(), sql.size(),
                                 params.data(), params.size()));
    if (postgresql) {
      EXPECT_EQ(r.code, 0) << r.error;
    } else {
      EXPECT_NE(r.error.find("Type not found: PG.NUMERIC"), std::string::npos)
          << r.error;
    }
    gsql_catalog_free(catalog);
  }
}

// PostgreSQL's globals and ereport on the analyser threads: several threads
// translate a mix of good and failing statements at once; each result must
// match the one-thread result.
TEST(PgAnalyze, ConcurrentTranslationsMatchSerial) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  const std::vector<std::string> statements = {
      "SELECT id, name FROM users WHERE id = 1",
      "SELECT u.name, sum(o.total) FROM users u JOIN orders o "
      "ON o.user_id = u.id GROUP BY u.name",
      "SELECT upper(name) || '!' AS shout FROM users ORDER BY score NULLS FIRST",
      "SELECT CASE WHEN score > 2 THEN 'hi' ELSE 'lo' END FROM users",
      "SELECT 1 + 'abc'::text",  // type error
      "SELECT * FROM nope",      // unknown table
      "SELEC 1",                 // syntax error
      "SELECT substr(name, 1, 2), length(name) FROM users WHERE name LIKE 'a%'",
      "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders)",
      "SELECT 'x'::int8",
  };
  std::vector<Result> expected;
  for (const auto& sql : statements) expected.push_back(PgAnalyze(catalog, sql));
  int ok = 0;
  for (const auto& r : expected) ok += r.code == 0;
  ASSERT_GE(ok, 5);
  ASSERT_LT(ok, static_cast<int>(statements.size()));

  const char* threads_env = std::getenv("PG_THREADS");
  const char* rounds_env = std::getenv("PG_ROUNDS");
  const int threads = threads_env ? std::atoi(threads_env) : 8;
  const int rounds = rounds_env ? std::atoi(rounds_env) : 50;
  std::atomic<int> mismatches{0};
  std::vector<std::thread> pool;
  for (int t = 0; t < threads; ++t) {
    pool.emplace_back([&, t] {
      for (int i = 0; i < rounds; ++i) {
        size_t k = (t * 7 + i) % statements.size();
        Result r = PgAnalyze(catalog, statements[k]);
        if (r.code != expected[k].code || r.proto != expected[k].proto ||
            r.error != expected[k].error) {
          if (mismatches.fetch_add(1) < 5) {
            std::fprintf(stderr, "mismatch on %s: %d %s\n",
                         statements[k].c_str(), r.code, r.error.c_str());
          }
        }
      }
    });
  }
  for (auto& th : pool) th.join();
  EXPECT_EQ(mismatches.load(), 0);
  gsql_catalog_free(catalog);
}

// #401: the PostgreSQL entry points the server calls at once from its request
// threads, mixed (queries and DML with their error paths, DDL with expression
// index keys, expressions, views, the DDL printer, function evaluation) next
// to GoogleSQL analysis. Run under ThreadSanitizer with PG_THREADS/PG_ROUNDS.
TEST(PgStress, MixedEntryPointsConcurrently) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  const std::vector<std::string> queries = {
      "SELECT id, name FROM users WHERE id = 1",
      "SELECT upper(name) || '!' FROM users ORDER BY score NULLS FIRST",
      "SELECT '\\x5Z'::bytea",
      "SELECT decode('5Z', 'hex')",
      "SELECT to_char(1234, '9,999')",
      "SELECT amount + 1.5 FROM prices",
      "SELECT doc->'a' FROM prices",
      "INSERT INTO users (id, name) VALUES (1, 'a') ON CONFLICT ON CONSTRAINT "
      "pk DO UPDATE SET name = 'b'",
      "SELECT x.n FROM users u, LATERAL (SELECT u.name AS n) x",
      "SELEC 1",
  };
  const std::vector<std::string> ddls = {
      "CREATE INDEX by_lower ON users ((lower(name)))",
      "CREATE INDEX by_score ON users ((score + 1), id)",
      "CREATE TABLE t (a bigint PRIMARY KEY, s varchar, v bigint, "
      "g bigint GENERATED ALWAYS AS (v * 2) STORED)",
      "CREATE TABLE (",
  };
  const std::vector<std::string> exprs = {"lower(name)", "score + 1",
                                          "id > 0 AND name <> ''", "nope"};
  const std::string table = "users";
  const char* threads_env = std::getenv("PG_THREADS");
  const char* rounds_env = std::getenv("PG_ROUNDS");
  const int threads = threads_env ? std::atoi(threads_env) : 8;
  const int rounds = rounds_env ? std::atoi(rounds_env) : 20;
  std::vector<std::thread> pool;
  for (int t = 0; t < threads; ++t) {
    pool.emplace_back([&, t] {
      for (int i = 0; i < rounds; ++i) {
        const std::string& q = queries[(t + i) % queries.size()];
        PgAnalyze(catalog, q);
        const std::string gsql = "SELECT id FROM users WHERE name = 'x'";
        Take(gsql_analyze(catalog, gsql.data(), gsql.size(), "", 0));
        Result d = TranslateDdl(ddls[(t * 3 + i) % ddls.size()]);
        if (d.code == 0) {
          ddl::DDLStatementList list;
          if (list.add_statement()->ParseFromString(d.proto)) PrintDdl(list);
        }
        const std::string& e = exprs[(t + 2 * i) % exprs.size()];
        Take(gsql_pg_translate_expression(catalog, table.data(), table.size(),
                                          e.data(), e.size()));
        const std::string view = "SELECT id, lower(name) AS n FROM users";
        Take(gsql_pg_translate_view(catalog, view.data(), view.size()));
      }
    });
  }
  for (auto& th : pool) th.join();
  gsql_catalog_free(catalog);
}

TEST(PgDdl, CreateTableTranslatesToDdlStatement) {
  Result r = TranslateDdl(
      "CREATE TABLE users (id bigint NOT NULL, name varchar(20), "
      "amount numeric, doc jsonb, PRIMARY KEY (id))");
  ASSERT_EQ(r.code, 0) << r.error;
  ddl::DDLStatement statement;
  ASSERT_TRUE(statement.ParseFromString(r.proto));
  ASSERT_TRUE(statement.has_create_table()) << statement.DebugString();
  const ddl::CreateTable& table = statement.create_table();
  EXPECT_EQ(table.table_name(), "users");
  ASSERT_EQ(table.column_size(), 4);
  EXPECT_EQ(table.column(0).column_name(), "id");
  EXPECT_EQ(table.column(0).type(), ddl::ColumnDefinition::INT64);
  EXPECT_TRUE(table.column(0).not_null());
  EXPECT_EQ(table.column(1).type(), ddl::ColumnDefinition::STRING);
  EXPECT_EQ(table.column(1).length(), 20);
  EXPECT_EQ(table.column(2).type(), ddl::ColumnDefinition::PG_NUMERIC);
  EXPECT_EQ(table.column(3).type(), ddl::ColumnDefinition::PG_JSONB);
  ASSERT_EQ(table.primary_key_size(), 1);
  EXPECT_EQ(table.primary_key(0).key_name(), "id");
}

TEST(PgDdl, OtherStatementsTranslate) {
  ddl::DDLStatement statement;
  Result index = TranslateDdl("CREATE INDEX users_by_name ON users (name)");
  ASSERT_EQ(index.code, 0) << index.error;
  ASSERT_TRUE(statement.ParseFromString(index.proto));
  EXPECT_TRUE(statement.has_create_index()) << statement.DebugString();

  Result alter = TranslateDdl("ALTER TABLE users ADD COLUMN score float8");
  ASSERT_EQ(alter.code, 0) << alter.error;
  ASSERT_TRUE(statement.ParseFromString(alter.proto));
  EXPECT_TRUE(statement.has_alter_table()) << statement.DebugString();

  Result drop = TranslateDdl("DROP TABLE users");
  ASSERT_EQ(drop.code, 0) << drop.error;
  ASSERT_TRUE(statement.ParseFromString(drop.proto));
  EXPECT_TRUE(statement.has_drop_table()) << statement.DebugString();
}

// Errors are the emulator's: PostgreSQL's parser message with the emulator's
// annotation, and the translator's own messages.
TEST(PgDdl, ErrorsComeBackAsTheEmulatorsStatus) {
  Result syntax = TranslateDdl("CREATE TABLE (");
  EXPECT_EQ(syntax.code, 3) << syntax.error;  // INVALID_ARGUMENT
  EXPECT_NE(syntax.error.find("syntax error"), std::string::npos)
      << syntax.error;
  EXPECT_NE(syntax.error.find("failed to parse the DDL statements."),
            std::string::npos)
      << syntax.error;

  Result unsupported =
      TranslateDdl("CREATE TABLE t (id bigint PRIMARY KEY, m money)");
  EXPECT_NE(unsupported.code, 0);
  EXPECT_EQ(unsupported.error,
            "Type <money> is not supported; use numeric or decimal instead.")
      << unsupported.error;
}

// The emulator's GetDatabaseDdl for PostgreSQL databases prints with
// spanner_pg's schema printer; a translated statement prints back.
TEST(PgDdl, TranslatedStatementsPrintBack) {
  ddl::DDLStatementList list;
  for (const char* sql :
       {"CREATE TABLE users (id bigint NOT NULL, name character varying(20), "
        "PRIMARY KEY(id))",
        "CREATE INDEX users_by_name ON users (name)"}) {
    Result r = TranslateDdl(sql);
    ASSERT_EQ(r.code, 0) << r.error;
    ASSERT_TRUE(list.add_statement()->ParseFromString(r.proto));
  }
  Result printed = PrintDdl(list);
  ASSERT_EQ(printed.code, 0) << printed.error;
  nlohmann::json out = nlohmann::json::parse(printed.proto);
  ASSERT_TRUE(out.is_array());
  ASSERT_EQ(out.size(), 2) << printed.proto;
  std::string table = out[0].get<std::string>();
  EXPECT_NE(table.find("CREATE TABLE users"), std::string::npos) << table;
  EXPECT_NE(table.find("character varying(20)"), std::string::npos) << table;
  EXPECT_NE(table.find("PRIMARY KEY(id)"), std::string::npos) << table;
  EXPECT_NE(out[1].get<std::string>().find("CREATE INDEX users_by_name"),
            std::string::npos)
      << out[1];
}

TEST(PgDdl, PrintRejectsBytesThatDoNotParse) {
  const uint8_t garbage[] = {0xff, 0xff, 0xff};
  Result r = Take(gsql_pg_print_ddl(garbage, sizeof(garbage)));
  EXPECT_EQ(r.code, 3) << r.error;  // INVALID_ARGUMENT
  Result empty = Take(gsql_pg_print_ddl(nullptr, 0));
  EXPECT_EQ(empty.code, 0) << empty.error;
  EXPECT_EQ(empty.proto, "[]");
}

// DEFAULT, CHECK and generated expressions keep the emulator's deparsed text
// next to their GoogleSQL translation.
TEST(PgExpression, TranslatesToDeparsedTextAndGoogleSql) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  const std::string table = "users";
  const std::string expr = "id > 0 AND name <> ''";
  Result r = Take(gsql_pg_translate_expression(
      catalog, table.data(), table.size(), expr.data(), expr.size()));
  ASSERT_EQ(r.code, 0) << r.error;
  nlohmann::json out = nlohmann::json::parse(r.proto);
  EXPECT_EQ(out["pg"], "((id > '0'::bigint) AND (name <> ''::text))") << r.proto;
  EXPECT_FALSE(out["googlesql"].get<std::string>().empty()) << r.proto;

  const std::string bad = "nope > 0";
  Result missing = Take(gsql_pg_translate_expression(
      catalog, table.data(), table.size(), bad.data(), bad.size()));
  EXPECT_EQ(missing.code, 3) << missing.error;  // INVALID_ARGUMENT
  gsql_catalog_free(catalog);
}

TEST(PgView, TranslatesToDeparsedTextAndGoogleSql) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  const std::string query = "SELECT id, upper(name) AS n FROM users WHERE score > 1";
  Result r = Take(gsql_pg_translate_view(catalog, query.data(), query.size()));
  ASSERT_EQ(r.code, 0) << r.error;
  nlohmann::json out = nlohmann::json::parse(r.proto);
  EXPECT_EQ(out["pg"],
            "SELECT id, upper(name) AS n FROM users WHERE (score > "
            "('1'::bigint)::double precision)")
      << r.proto;
  EXPECT_FALSE(out["googlesql"].get<std::string>().empty()) << r.proto;
  gsql_catalog_free(catalog);
}

// The shim's fmgr table keeps only the builtins spanner_pg reaches by OID
// (pg/fmgr_builtins.txt). A call by OID to one that was linked out, made where
// the evaluators make theirs, is a NOT_FOUND status (spanner_pg's error for an
// OID fmgr can't resolve): no crash, no RET_CHECK.
TEST(PgFmgr, LinkedOutBuiltinIsACleanError) {
  for (Oid linked_out : {Oid{F_PG_STAT_GET_NUMSCANS}, Oid{F_TO_TSVECTOR_TEXT},
                         Oid{F_PG_RELATION_SIZE_REGCLASS}}) {
    googlesql::FunctionEvaluator call = postgres_translator::PGFunctionEvaluator(
        [linked_out](absl::Span<const googlesql::Value>)
            -> absl::StatusOr<googlesql::Value> {
          absl::StatusOr<Datum> d = postgres_translator::CheckedOidFunctionCall1(
              linked_out, ObjectIdGetDatum(1));
          if (!d.ok()) return d.status();
          return googlesql::Value::Int64(1);
        });
    absl::StatusOr<googlesql::Value> r = call({});
    ASSERT_FALSE(r.ok()) << linked_out;
    EXPECT_EQ(r.status().code(), absl::StatusCode::kNotFound) << r.status();
    EXPECT_NE(r.status().message().find(absl::StrCat(
                  "Unknown function or function is not a built-in: ", linked_out)),
              std::string::npos)
        << r.status();
  }
  // A kept builtin through the same path.
  googlesql::FunctionEvaluator kept = postgres_translator::PGFunctionEvaluator(
      [](absl::Span<const googlesql::Value>) -> absl::StatusOr<googlesql::Value> {
        absl::StatusOr<Datum> d = postgres_translator::CheckedOidFunctionCall1(
            F_INT8IN, CStringGetDatum("42"));
        if (!d.ok()) return d.status();
        return googlesql::Value::Int64(DatumGetInt64(*d));
      });
  absl::StatusOr<googlesql::Value> r = kept({});
  ASSERT_TRUE(r.ok()) << r.status();
  EXPECT_EQ(r->int64_value(), 42);
}

// A change stream's read function, as the emulator declares it: READ_<stream>
// for GoogleSQL with its arguments positional or named, and
// spanner.read_json_<stream> for PostgreSQL, found by its bare name in the
// catalog. Each returns one column, ChangeRecord or the function's name.
TEST(ChangeStream, ReadFunctionsResolveInBothDialects) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  gsql_buf error{nullptr, 0};
  ASSERT_EQ(gsql_catalog_add_change_stream(catalog, "READ_cs", 7, 0, &error),
            0);
  ASSERT_EQ(
      gsql_catalog_add_change_stream(catalog, "read_json_cs", 12, 1, &error),
      0);
  for (const std::string sql :
       {"SELECT ChangeRecord FROM READ_cs(@s, NULL, NULL, 10000)",
        "SELECT ChangeRecord FROM READ_cs(start_timestamp => @s, "
        "end_timestamp => NULL, partition_token => NULL, "
        "heartbeat_milliseconds => 10000, read_options => NULL)"}) {
    const std::string params = R"({"s":"TIMESTAMP"})";
    Result r = Take(gsql_analyze(catalog, sql.data(), sql.size(),
                                 params.data(), params.size()));
    ASSERT_EQ(r.code, 0) << sql << ": " << r.error;
    googlesql::AnyResolvedStatementProto proto;
    ASSERT_TRUE(proto.ParseFromString(r.proto));
    const auto& query = proto.resolved_query_stmt_node();
    ASSERT_EQ(query.output_column_list_size(), 1);
    EXPECT_EQ(query.output_column_list(0).name(), "ChangeRecord");
    EXPECT_NE(proto.DebugString().find("READ_cs"), std::string::npos);
  }
  Result pg = PgAnalyze(
      catalog, "SELECT * FROM spanner.read_json_cs($1, NULL, NULL, 10000, NULL)",
      R"({"p1":"TIMESTAMP"})");
  ASSERT_EQ(pg.code, 0) << pg.error;
  googlesql::AnyResolvedStatementProto proto;
  ASSERT_TRUE(proto.ParseFromString(pg.proto));
  ASSERT_EQ(proto.resolved_query_stmt_node().output_column_list_size(), 1);
  EXPECT_EQ(proto.resolved_query_stmt_node().output_column_list(0).name(),
            "read_json_cs");
  const std::string other = "SELECT ChangeRecord FROM READ_other(NULL)";
  Result unknown =
      Take(gsql_analyze(catalog, other.data(), other.size(), "{}", 2));
  EXPECT_NE(unknown.code, 0);
  gsql_catalog_free(catalog);
}

// A queue's functions, as the emulator declares them: RECEIVE_<queue> and
// RENEWLEASE_<queue> for GoogleSQL, spanner.receive_<queue> and
// spanner.renewlease_<queue> for PostgreSQL. With optional_args false (Cloud
// Spanner's PostgreSQL dialect) every receive argument must be given.
TEST(Queue, FunctionsResolveInBothDialects) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  gsql_buf error{nullptr, 0};
  const std::string gsql =
      R"({"receive":"RECEIVE_Q","renew":"RENEWLEASE_Q","columns":[)"
      R"({"name":"Id","type":"INT64"},{"name":"Payload","type":"STRING"},)"
      R"({"name":"DeliverTime","type":"TIMESTAMP"}]})";
  ASSERT_EQ(gsql_catalog_add_queue(catalog, gsql.data(), gsql.size(), &error),
            0);
  const std::string pg_json =
      R"({"receive":"receive_q","renew":"renewlease_q","pg":true,)"
      R"("optional_args":false,"columns":[{"name":"id","type":"INT64"},)"
      R"({"name":"payload","type":"STRING"},)"
      R"({"name":"deliver_time","type":"TIMESTAMP"}]})";
  gsql_catalog* pg_catalog = NewCatalog();
  ASSERT_NE(pg_catalog, nullptr);
  ASSERT_EQ(gsql_catalog_add_queue(pg_catalog, pg_json.data(), pg_json.size(),
                                   &error),
            0);
  for (const std::string sql :
       {"SELECT * FROM RECEIVE_Q()", "SELECT * FROM RECEIVE_Q(2, NULL, '1s')",
        "SELECT * FROM RECEIVE_Q(max_duration => '1s')"}) {
    Result r = Take(gsql_analyze(catalog, sql.data(), sql.size(), "{}", 2));
    ASSERT_EQ(r.code, 0) << sql << ": " << r.error;
    googlesql::AnyResolvedStatementProto proto;
    ASSERT_TRUE(proto.ParseFromString(r.proto));
    const auto& query = proto.resolved_query_stmt_node();
    ASSERT_EQ(query.output_column_list_size(), 6);
    EXPECT_EQ(query.output_column_list(0).name(), "Id");
    EXPECT_EQ(query.output_column_list(3).name(),
              "SpannerLeaseExpirationTimestamp");
    EXPECT_EQ(query.output_column_list(5).name(), "SpannerLastBatchMessage");
  }
  const std::string renew =
      "SELECT * FROM RENEWLEASE_Q(lease_tokens => ['x'])";
  Result r = Take(gsql_analyze(catalog, renew.data(), renew.size(), "{}", 2));
  ASSERT_EQ(r.code, 0) << r.error;
  Result pg = PgAnalyze(
      pg_catalog,
      "SELECT * FROM spanner.receive_q(max_batch_size => NULL, "
      "priority => NULL, max_duration => '1s')",
      "{}");
  ASSERT_EQ(pg.code, 0) << pg.error;
  googlesql::AnyResolvedStatementProto proto;
  ASSERT_TRUE(proto.ParseFromString(pg.proto));
  ASSERT_EQ(proto.resolved_query_stmt_node().output_column_list_size(), 6);
  EXPECT_EQ(proto.resolved_query_stmt_node().output_column_list(5).name(),
            "spanner_last_batch_message");
  Result short_pg =
      PgAnalyze(pg_catalog, "SELECT * FROM spanner.receive_q(NULL, NULL)", "{}");
  EXPECT_NE(short_pg.code, 0);
  EXPECT_NE(short_pg.error.find("does not exist"), std::string::npos)
      << short_pg.error;
  Result renew_pg = PgAnalyze(
      pg_catalog, "SELECT * FROM spanner.renewlease_q(ARRAY['x'])", "{}");
  ASSERT_EQ(renew_pg.code, 0) << renew_pg.error;
  gsql_catalog_free(pg_catalog);
  gsql_catalog_free(catalog);
}

}  // namespace
