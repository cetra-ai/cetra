#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    clippy::collapsible_if,
    clippy::single_range_in_vec_init,
    clippy::needless_lifetimes,
    clippy::too_many_arguments,
    clippy::repeat_vec_with_capacity
)]

pub mod lance_bench;
pub mod queries;
pub mod real_s3;
pub mod report;
pub mod s3_parquet;
pub mod schema;
pub mod vortex_bench;
pub mod workloads;
