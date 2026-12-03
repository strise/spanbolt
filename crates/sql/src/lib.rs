//! spanbolt's SQL engine: GoogleSQL analysis (via `googlesql-sys`), Spanner validation, planning
//! into Rust operators and execution against transaction views.

mod access;
mod agg;
mod agg_variance;
mod analyze;
mod cast;
pub mod catalog;
mod dml;
mod engine;
mod exec;
mod expr_uses;
mod func;
mod func_array;
mod func_hash;
mod func_json;
mod func_math;
mod func_net;
mod func_pg;
mod func_string;
mod func_time;
mod graph;
mod graph_ddl;
mod graph_exec;
mod info_schema;
mod limits;
mod literal;
mod ops;
pub mod pg_ddl;
mod pg_query;
pub mod plan;
mod prepared;
pub mod protos;
mod schema_expr;
mod search;
mod struct_result;
mod struct_shape;
mod time;
pub mod types;
mod validate;
mod value_ops;
mod view_check;

pub use engine::{Engine, RowSink, Txn};
pub use func_json::parse_error as json_parse_error;
pub use plan::Options;
pub use schema_expr::SchemaExprs;
