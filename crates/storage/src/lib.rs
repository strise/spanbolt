//! Values, key encoding, tables and indexes as persistent maps, immutable database states and
//! snapshot files.

pub mod catalog;
pub mod error;
pub mod expr;
pub mod fk_restrict;
pub mod json_number;
pub mod key;
pub mod pending;
pub mod pg;
pub mod pg_jsonb;
pub mod pg_numeric;
pub mod sequence;
pub mod snapshot;
pub mod state;
pub mod testing;
pub mod value;
pub mod wire;

pub use catalog::{Catalog, ChangeTracking, IndexId, IndexMeta, TableId, TableMeta};
pub use error::{Code, Error, Result};
pub use key::{Key, KeyRange, KeySet, Span};
pub use state::{
    DbState, Mutation, Row, RowChange, RowMap, RowNote, RowNotes, Target, WriteKind, Writer,
    decode_key, decode_point_key, index_prefix, lookup_queue, lookup_writable, scan,
};
pub use value::{Date, Interval, Numeric, Timestamp, Value};
