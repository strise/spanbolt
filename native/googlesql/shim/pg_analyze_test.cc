// Spike #225: the emulator's PostgreSQL translator (spanner_pg) linked into the
// shim, through the C ABI the Rust side uses.
#include <atomic>
#include <cstdlib>
#include <cstring>
#include <string>
#include <thread>
#include <vector>

#include "gtest/gtest.h"
#include "googlesql/resolved_ast/resolved_ast.pb.h"
#include "shim/googlesql_shim.h"

namespace {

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
                              {"name":"amount","type":"PG.NUMERIC"}],
   "primary_key":[0]}]})json";

struct Result {
  int code;
  std::string proto;
  std::string error;
};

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

Result PgAnalyze(const gsql_catalog* catalog, const std::string& sql) {
  gsql_result r = gsql_pg_analyze(catalog, sql.data(), sql.size());
  Result out{r.code,
             std::string(reinterpret_cast<char*>(r.proto.data), r.proto.len),
             std::string(reinterpret_cast<char*>(r.error.data), r.error.len)};
  gsql_buf_free(r.proto);
  gsql_buf_free(r.error);
  return out;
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
  std::printf("%s\n", text.substr(0, 1500).c_str());
  gsql_catalog_free(catalog);
}

TEST(PgAnalyze, ErrorsComeBackAsStatus) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result syntax = PgAnalyze(catalog, "SELEC 1");
  EXPECT_NE(syntax.code, 0);
  EXPECT_NE(syntax.error.find("syntax error"), std::string::npos)
      << syntax.error;
  Result missing = PgAnalyze(catalog, "SELECT * FROM nope");
  EXPECT_NE(missing.code, 0);
  EXPECT_NE(missing.error.find("nope"), std::string::npos) << missing.error;
  gsql_catalog_free(catalog);
}

// PostgreSQL's NUMERIC is a Spanner extended type (PG.NUMERIC). Columns of it
// translate and serialize, but a PG.NUMERIC literal (`1.5` is NUMERIC in
// PostgreSQL) can't be written into the resolved AST proto the shim returns:
// GoogleSQL has no wire form for extended type values. The next slice needs one.
TEST(PgAnalyze, ExtendedTypeLiteralsDoNotSerializeYet) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  Result column = PgAnalyze(catalog, "SELECT amount FROM prices WHERE id = 1");
  EXPECT_EQ(column.code, 0) << column.error;
  Result literal = PgAnalyze(catalog, "SELECT amount FROM prices WHERE amount > 1.5");
  EXPECT_NE(literal.code, 0);
  EXPECT_NE(literal.error.find("PG.NUMERIC does not support serializing value"),
            std::string::npos)
      << literal.error;
  gsql_catalog_free(catalog);
}

// The question for #225: PostgreSQL's globals and ereport on the analyser
// threads. Several threads translate a mix of good and failing statements at
// once; each result must match the one-thread result.
TEST(PgAnalyze, ConcurrentTranslationsMatchSerial) {
  gsql_catalog* catalog = NewCatalog();
  ASSERT_NE(catalog, nullptr);
  const std::vector<std::string> statements = {
      "SELECT id, name FROM users WHERE id = 1",
      "SELECT u.name, sum(o.total) FROM users u JOIN orders o "
      "ON o.user_id = u.id GROUP BY u.name",
      "SELECT upper(name) || '!' AS shout FROM users ORDER BY score NULLS FIRST",
      "SELECT CASE WHEN score > 2 THEN 'hi' ELSE 'lo' END FROM users",
      "SELECT 1 + 'abc'::text",            // type error
      "SELECT * FROM nope",                // unknown table
      "SELEC 1",                           // syntax error
      "SELECT substr(name, 1, 2), length(name) FROM users WHERE name LIKE 'a%'",
      "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders)",
      "SELECT 'x'::int8",                  // cast error at analysis or fine
  };
  std::vector<Result> expected;
  for (const auto& sql : statements) expected.push_back(PgAnalyze(catalog, sql));
  int ok = 0;
  for (const auto& r : expected) ok += r.code == 0;
  ASSERT_GE(ok, 5);
  ASSERT_LT(ok, static_cast<int>(statements.size()));

  const int threads = std::getenv("PG_THREADS") ? std::atoi(std::getenv("PG_THREADS")) : 16;
  const int rounds = std::getenv("PG_ROUNDS") ? std::atoi(std::getenv("PG_ROUNDS")) : 200;
  std::atomic<int> mismatches{0};
  std::atomic<int> done{0};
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
        done.fetch_add(1);
      }
    });
  }
  for (auto& th : pool) th.join();
  EXPECT_EQ(mismatches.load(), 0);
  EXPECT_EQ(done.load(), threads * rounds);
  gsql_catalog_free(catalog);
}

}  // namespace
