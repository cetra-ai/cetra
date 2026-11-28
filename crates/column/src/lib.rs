//! Pure-Rust columnar in-memory batches, encodings, memory pool, and binary framing.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod batch;
pub mod bitmap;
pub mod cancel;
pub mod column;
pub mod error;
pub mod frame;
pub mod memory;
pub mod selection;
pub mod types;

/// Fuzz entry points (D-QE-7). Not part of the API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzz_entry;

pub use batch::Batch;
pub use bitmap::Bitmap;
pub use cancel::{CancelGuard, CancelToken};
pub use column::{
    BinaryData, Column, DictColumn, EventsData, FlatColumn, FlatData, LinksData, MapData,
    RleColumn, Utf8Data,
};
pub use error::{ColumnError, MemoryLimitKind};
pub use memory::{GlobalPool, Reservation, ScopedPool};
pub use selection::Selection;
pub use types::{
    COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE, DataType, EventItem, Field, Interval, LinkItem,
    MAX_DECIMAL_PRECISION, MAX_METADATA_ENTRIES, MAX_METADATA_KEY_BYTES, MAX_METADATA_VALUE_BYTES,
    MAX_NESTING_DEPTH, MAX_TOTAL_METADATA_BYTES, ScalarValue, Schema,
};
