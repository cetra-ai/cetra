//! Arrow interop for `cetra-format` (optional `arrow` feature).
//!
//! Only `arrow-array`, `arrow-buffer`, `arrow-data`, `arrow-ipc` and `arrow-schema` are used, never
//! the umbrella `arrow` crate, so default-feature builds stay free of Arrow.

mod async_reader;
mod reader;
mod schema;
#[cfg(test)]
mod test_fixtures;
mod to_arrow;
mod to_format;
#[cfg(feature = "write")]
mod writer;

pub use async_reader::{AsyncArrowCetraReader, AsyncArrowCetraScanStream};
pub use reader::{ArrowCetraReader, ArrowCetraScanIter};
pub use schema::{
    arrow_schema_to_format, decode_arrow_schema_ipc, encode_arrow_schema_ipc,
    format_schema_to_arrow, project_arrow_schema, validate_arrow_schema_compat,
};
pub use to_arrow::decoded_batch_to_record_batch;
pub use to_format::record_batch_to_decoded_batch;
#[cfg(feature = "write")]
pub use writer::{
    ArrowCetraWriter, ArrowWriteOptions, PayloadColumnPolicy, PayloadHeuristicConfig,
};
