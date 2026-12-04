//! Arrow [`Schema`] <-> [`FormatSchema`] mapping, panic-safe encapsulated Arrow IPC schema
//! framing, schema compatibility checks, and projection pruning.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow_ipc::writer::{DictionaryTracker, IpcDataGenerator, IpcWriteOptions};
use arrow_schema::{
    DataType, Field, FieldRef, Fields, IntervalUnit, Schema, SchemaRef, TimeUnit as ArrowTimeUnit,
};

use crate::error::FormatError;
use crate::format::{MAX_ARROW_SCHEMA_BYTES, MAX_LOGICAL_COLUMNS, MAX_PHYSICAL_COLUMNS};
use crate::reader::CetraFileMeta;
use crate::types::{
    FormatField, FormatSchema, MAX_DECIMAL128_PRECISION, MAX_DECIMAL256_PRECISION,
    MAX_FIXED_BINARY_WIDTH, MAX_FIXED_LIST_LEN, MAX_NESTING_DEPTH, PhysicalType, TimeUnit,
};

/// Largest `Decimal32` precision Arrow allows.
const DECIMAL32_MAX_PRECISION: u8 = 9;
/// Largest `Decimal64` precision Arrow allows.
const DECIMAL64_MAX_PRECISION: u8 = 18;

/// First four bytes of an encapsulated Arrow IPC message (continuation marker).
const ARROW_IPC_CONTINUATION_MARKER: [u8; 4] = [0xFF; 4];
/// Maximum FlatBuffer table nesting depth accepted for an `arrow_schema_ipc` message.
const IPC_VERIFIER_MAX_DEPTH: usize = 32;
/// Maximum FlatBuffer table count accepted for an `arrow_schema_ipc` message.
const IPC_VERIFIER_MAX_TABLES: usize = 65_536;
/// Maximum apparent (DAG-expanded) FlatBuffer size accepted for an `arrow_schema_ipc` message.
const IPC_VERIFIER_MAX_APPARENT_SIZE: usize = MAX_ARROW_SCHEMA_BYTES * 4;
/// Maximum `Field` walk depth; accommodates `MAX_NESTING_DEPTH` nested Maps with `RunEndEncoded`.
const IPC_SCHEMA_MAX_WALK_DEPTH: usize = MAX_NESTING_DEPTH * 3 + 4;
/// Maximum number of `Field` tables walked in one `arrow_schema_ipc` message.
const IPC_SCHEMA_MAX_WALK_NODES: usize = MAX_PHYSICAL_COLUMNS * 4;
/// Maximum number of key/value metadata entries in one `arrow_schema_ipc` message.
const IPC_MAX_METADATA_ENTRIES: usize = 4_096;

const NESTED_WRAPPER_REASON: &str =
    "nested dictionary or run-end-encoded value type is unsupported";
const DEPTH_REASON: &str = "exceeded maximum nesting depth";
const NODE_COUNT_REASON: &str = "schema type node count exceeds MAX_PHYSICAL_COLUMNS";
const IPC_TOO_LARGE_REASON: &str = "arrow_schema_ipc exceeds MAX_ARROW_SCHEMA_BYTES";
const IPC_METADATA_LIMIT_REASON: &str = "arrow schema metadata exceeds limit";

/// Maps an Arrow [`Schema`] to its canonical `cetra-format` v1 [`FormatSchema`].
///
/// - Widens `Decimal32(p, s)` and `Decimal64(p, s)` losslessly to `PhysicalType::Decimal128 { precision: p, scale: s }`.
/// - Canonicalizes `Timestamp(u, Some(""))` to `PhysicalType::Timestamp { unit, tz: None }`.
/// - Maps `LargeUtf8`/`Utf8View` -> `Utf8`, `LargeBinary`/`BinaryView` -> `Binary`,
///   `LargeList` -> `List`, `Interval(*)` -> `Interval`, `Dictionary(K, V)` -> physical `V`,
///   `RunEndEncoded(R, V)` -> physical `V` (with effective nullability `field.is_nullable() || v_field.is_nullable()`).
/// - Rejects `Union`, `ListView`, and `LargeListView` with [`FormatError::UnsupportedType`].
/// - Enforces `MAX_LOGICAL_COLUMNS`, `MAX_PHYSICAL_COLUMNS`, `MAX_NESTING_DEPTH`,
///   non-empty unique column/struct field names, and `PhysicalType` bounds.
pub fn arrow_schema_to_format(schema: &Schema) -> Result<FormatSchema, FormatError> {
    arrow_schema_to_format_inner(schema, false)
}

/// [`arrow_schema_to_format`] with one switch: when `allow_duplicate_top_level` is `true` the
/// top-level duplicate-name check is skipped, so a projected schema with a repeated column (from
/// `project_arrow_schema(.., Some(&[0, 0]), ..)`) can still be converted for a `DecodedBatch`.
/// Every other check is unchanged.
pub(super) fn arrow_schema_to_format_inner(
    schema: &Schema,
    allow_duplicate_top_level: bool,
) -> Result<FormatSchema, FormatError> {
    let fields = schema.fields();
    if fields.len() > MAX_LOGICAL_COLUMNS {
        return Err(FormatError::BoundsExceeded {
            reason: "schema column count exceeds MAX_LOGICAL_COLUMNS",
        });
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(fields.len());
    let mut remaining_nodes = MAX_PHYSICAL_COLUMNS;
    let mut out = Vec::with_capacity(fields.len());
    for field in fields.iter() {
        if field.name().is_empty() {
            return Err(FormatError::InvalidBatch {
                reason: "field name cannot be empty",
            });
        }
        if !allow_duplicate_top_level && !seen.insert(field.name().as_str()) {
            return Err(FormatError::InvalidBatch {
                reason: "duplicate column name",
            });
        }
        let data_type = arrow_data_type_to_physical(
            field.data_type(),
            MAX_NESTING_DEPTH,
            &mut remaining_nodes,
        )?;
        out.push(FormatField::new(
            field.name().as_str(),
            data_type,
            effective_field_nullable(field),
        ));
    }
    FormatSchema::try_new(out)
}

/// Synthesizes a canonical Arrow [`Schema`] from a [`FormatSchema`] (used when a `.cetra`
/// file omits `FLAG_HAS_ARROW_SCHEMA`, e.g., Cetra-native buckets).
///
/// Uses `"item"` (nullable = `true`) for `List`/`FixedSizeList`, and `"entries"` (non-nullable
/// `Struct` of `("key", non-nullable)` + `("value", value_nullable)`) with `keys_sorted = false`
/// for `Map`.
pub fn format_schema_to_arrow(schema: &FormatSchema) -> Schema {
    let fields: Vec<Field> = schema.fields().iter().map(format_field_to_arrow).collect();
    Schema::new(fields)
}

/// Encodes an Arrow [`Schema`] as a standard 8-byte-aligned encapsulated Arrow IPC
/// `Message(header = Schema)` (`[0xFF; 4] || padded_len_le_u32 || Message`, matching Parquet
/// `ARROW:schema` pre-base64 framing).
///
/// Validates `arrow_schema_to_format(schema)?`, enforces `<= IPC_MAX_METADATA_ENTRIES` total
/// metadata entries and `<= MAX_ARROW_SCHEMA_BYTES`. Note: matching Arrow `Schema.fbs` and
/// `arrow-ipc`, `Timestamp(u, Some(""))` encodes identically to naive `Timestamp(u, None)`.
pub fn encode_arrow_schema_ipc(schema: &Schema) -> Result<Vec<u8>, FormatError> {
    arrow_schema_to_format(schema)?;
    if count_metadata_entries(schema) > IPC_MAX_METADATA_ENTRIES {
        return Err(FormatError::BoundsExceeded {
            reason: IPC_METADATA_LIMIT_REASON,
        });
    }
    let encoded = IpcDataGenerator {}.schema_to_bytes_with_dictionary_tracker(
        schema,
        &mut DictionaryTracker::new(true),
        &IpcWriteOptions::default(),
    );
    let message = encoded.ipc_message;
    let pad = (8 - message.len() % 8) % 8;
    let padded_len = message
        .len()
        .checked_add(pad)
        .ok_or(FormatError::BoundsExceeded {
            reason: IPC_TOO_LARGE_REASON,
        })?;
    let frame_len = padded_len
        .checked_add(8)
        .filter(|len| *len <= MAX_ARROW_SCHEMA_BYTES)
        .ok_or(FormatError::BoundsExceeded {
            reason: IPC_TOO_LARGE_REASON,
        })?;
    let padded_i32 = i32::try_from(padded_len).map_err(|_| FormatError::BoundsExceeded {
        reason: IPC_TOO_LARGE_REASON,
    })?;
    let mut out = Vec::with_capacity(frame_len);
    out.extend_from_slice(&ARROW_IPC_CONTINUATION_MARKER);
    out.extend_from_slice(&padded_i32.to_le_bytes());
    out.extend_from_slice(&message);
    out.resize(frame_len, 0);
    Ok(out)
}

/// Decodes and validates encapsulated Arrow IPC `Message(header = Schema)` bytes without ever
/// panicking or expanding exponential FlatBuffer DAGs.
///
/// Enforces `<= MAX_ARROW_SCHEMA_BYTES`, tight `flatbuffers::VerifierOptions`, `MessageHeader::Schema`,
/// `bodyLength() == 0`, strict depth & node-count caps, and `v1` type validity. Never calls
/// `arrow_ipc::convert::fb_to_schema`.
pub fn decode_arrow_schema_ipc(bytes: &[u8]) -> Result<Schema, FormatError> {
    if bytes.len() > MAX_ARROW_SCHEMA_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: IPC_TOO_LARGE_REASON,
        });
    }
    let marker_error = || FormatError::Corrupt {
        reason: "invalid arrow_schema_ipc continuation marker",
    };
    let (Some(marker), Some(len_bytes), Some(body)) =
        (bytes.get(..4), bytes.get(4..8), bytes.get(8..))
    else {
        return Err(marker_error());
    };
    if marker != &ARROW_IPC_CONTINUATION_MARKER[..] {
        return Err(marker_error());
    }
    let len_array = <[u8; 4]>::try_from(len_bytes).map_err(|_| marker_error())?;
    let len = i32::from_le_bytes(len_array);
    if len <= 0 || usize::try_from(len).ok() != Some(body.len()) {
        return Err(FormatError::Corrupt {
            reason: "invalid arrow_schema_ipc message length",
        });
    }

    let opts = flatbuffers::VerifierOptions {
        max_depth: IPC_VERIFIER_MAX_DEPTH,
        max_tables: IPC_VERIFIER_MAX_TABLES,
        max_apparent_size: IPC_VERIFIER_MAX_APPARENT_SIZE,
        ignore_missing_null_terminator: false,
    };
    let message = arrow_ipc::root_as_message_with_opts(&opts, body)
        .map_err(|err| map_verifier_error(&err))?;
    if message.header_type() != arrow_ipc::MessageHeader::Schema {
        return Err(FormatError::Corrupt {
            reason: "arrow_schema_ipc is not a schema message",
        });
    }
    if message.bodyLength() != 0 {
        return Err(FormatError::Corrupt {
            reason: "arrow_schema_ipc message has a body",
        });
    }
    let fb_schema = message.header_as_schema().ok_or(FormatError::Corrupt {
        reason: "arrow_schema_ipc missing Schema header",
    })?;
    if fb_schema.endianness() != arrow_ipc::Endianness::Little {
        return Err(FormatError::Corrupt {
            reason: "unsupported arrow_schema_ipc endianness",
        });
    }
    let fb_fields = fb_schema.fields().ok_or(FormatError::Corrupt {
        reason: "arrow_schema_ipc missing fields",
    })?;
    if fb_fields.len() > MAX_LOGICAL_COLUMNS {
        return Err(FormatError::BoundsExceeded {
            reason: "schema column count exceeds MAX_LOGICAL_COLUMNS",
        });
    }

    let mut nodes = IPC_SCHEMA_MAX_WALK_NODES;
    let mut metadata = IPC_MAX_METADATA_ENTRIES;
    let mut fields = Vec::with_capacity(fb_fields.len());
    for fb_field in fb_fields.iter() {
        fields.push(Arc::new(fb_field_to_arrow(
            &fb_field,
            IPC_SCHEMA_MAX_WALK_DEPTH,
            &mut nodes,
            &mut metadata,
        )?));
    }
    let schema_metadata = read_key_values(fb_schema.custom_metadata(), &mut metadata)?;
    let schema = Schema::new_with_metadata(fields, schema_metadata);
    arrow_schema_to_format(&schema).map_err(|err| match err {
        FormatError::UnsupportedType { .. } | FormatError::BoundsExceeded { .. } => err,
        _ => FormatError::Corrupt {
            reason: "invalid schema in arrow_schema_ipc",
        },
    })?;
    Ok(schema)
}

/// Validates that an Arrow [`Schema`] (e.g. decoded from untrusted `arrow_schema_ipc`) is
/// structurally compatible with a file's [`FormatSchema`] (identical column count, names,
/// nullability, physical types, decimal precision/scale, fixed widths, and struct fields).
///
/// Returns `FormatError::Corrupt` on any structural mismatch so untrusted IPC bytes fail closed.
pub fn validate_arrow_schema_compat(
    arrow_schema: &Schema,
    format_schema: &FormatSchema,
) -> Result<(), FormatError> {
    let derived = arrow_schema_to_format(arrow_schema).map_err(|err| match err {
        FormatError::UnsupportedType { .. } | FormatError::BoundsExceeded { .. } => err,
        _ => FormatError::Corrupt {
            reason: "arrow_schema_ipc incompatible with file schema",
        },
    })?;
    if derived != *format_schema {
        return Err(FormatError::Corrupt {
            reason: "arrow_schema_ipc does not match file FormatSchema",
        });
    }
    Ok(())
}

/// Projects `arrow_schema` according to `projection` (top-level column indices in requested order;
/// `None` keeps all columns, `Some(&[])` produces an empty schema) and `field_paths` (pruning
/// `Struct` / `List<...<Struct>>` / `LargeList<...<Struct>>` / `Dictionary`- or `RunEndEncoded`-wrapped
/// struct sub-trees while preserving Arrow field metadata, nullability, and logical types on all
/// kept fields, matching `CetraFileMeta::resolve_field_paths_and_proj_schema` backtracking).
pub fn project_arrow_schema(
    arrow_schema: &Schema,
    projection: Option<&[usize]>,
    field_paths: &HashMap<String, Vec<String>>,
) -> Result<SchemaRef, FormatError> {
    let fields = arrow_schema.fields();
    let mut roots: HashMap<usize, SelectNode> = HashMap::new();
    for (col_name, paths) in field_paths {
        let idx = fields.iter().position(|f| f.name() == col_name).ok_or(
            FormatError::SchemaMismatch {
                reason: "field_paths column not found in schema",
            },
        )?;
        let Some(field) = fields.get(idx) else {
            return Err(FormatError::InvalidBatch {
                reason: "projection index out of bounds",
            });
        };
        let Some(inner) = peel_arrow_struct_fields(field.data_type()) else {
            return Err(FormatError::SchemaMismatch {
                reason: "field_paths column is not a Struct or List<Struct>",
            });
        };
        if paths.is_empty() {
            return Err(FormatError::SchemaMismatch {
                reason: "field_paths entry must contain at least one path",
            });
        }
        let mut root = SelectNode::Partial(vec![None; inner.len()]);
        for path in paths {
            if path.is_empty()
                || path.starts_with('.')
                || path.ends_with('.')
                || path.contains("..")
            {
                return Err(FormatError::SchemaMismatch {
                    reason: "field_paths contains empty path or segment",
                });
            }
            mark_arrow_path(inner, path, &mut root)?;
        }
        roots.insert(idx, root);
    }

    let indices: Vec<usize> = match projection {
        None => {
            if fields.len() > MAX_LOGICAL_COLUMNS {
                return Err(FormatError::BoundsExceeded {
                    reason: "projected column count exceeds MAX_LOGICAL_COLUMNS",
                });
            }
            (0..fields.len()).collect()
        }
        Some(indices) => {
            if indices.len() > MAX_LOGICAL_COLUMNS {
                return Err(FormatError::BoundsExceeded {
                    reason: "projected column count exceeds MAX_LOGICAL_COLUMNS",
                });
            }
            if indices.iter().any(|&idx| idx >= fields.len()) {
                return Err(FormatError::InvalidBatch {
                    reason: "projection index out of bounds",
                });
            }
            indices.to_vec()
        }
    };
    let mut out: Vec<FieldRef> = Vec::with_capacity(indices.len());
    for idx in indices {
        let Some(field) = fields.get(idx) else {
            return Err(FormatError::InvalidBatch {
                reason: "projection index out of bounds",
            });
        };
        match roots.get(&idx) {
            Some(node) => out.push(Arc::new(rebuild_field(
                field,
                prune_arrow_data_type(field.data_type(), node),
            ))),
            None => out.push(Arc::clone(field)),
        }
    }
    Ok(Arc::new(Schema::new_with_metadata(
        Fields::from(out),
        arrow_schema.metadata().clone(),
    )))
}

/// Resolves a `.cetra` file's Arrow [`SchemaRef`]:
/// - When `meta.schema_meta.arrow_schema_ipc` is `Some(bytes)`, decodes via
///   [`decode_arrow_schema_ipc`] and validates structural compatibility via
///   [`validate_arrow_schema_compat`] (failing closed with `Corrupt` / `BoundsExceeded` / `UnsupportedType`).
/// - When `None`, synthesizes the canonical Arrow schema via [`format_schema_to_arrow`].
pub(super) fn resolve_file_arrow_schema(meta: &CetraFileMeta) -> Result<SchemaRef, FormatError> {
    match meta.schema_meta.arrow_schema_ipc.as_deref() {
        Some(ipc) => {
            let schema = decode_arrow_schema_ipc(ipc)?;
            validate_arrow_schema_compat(&schema, meta.schema())?;
            Ok(Arc::new(schema))
        }
        None => Ok(Arc::new(format_schema_to_arrow(meta.schema()))),
    }
}

/// Checks that every top-level `projection` index is in bounds (`SchemaMismatch`, matching
/// `CetraReader`'s error precedence), then projects `arrow_schema` with [`project_arrow_schema`].
/// Runs before any I/O so out-of-bounds or over-wide requests fail without reading the file.
pub(super) fn validate_and_project_arrow_schema(
    arrow_schema: &Schema,
    projection: Option<&[usize]>,
    field_paths: &HashMap<String, Vec<String>>,
) -> Result<SchemaRef, FormatError> {
    if let Some(indices) = projection
        && indices
            .iter()
            .any(|&idx| idx >= arrow_schema.fields().len())
    {
        return Err(FormatError::SchemaMismatch {
            reason: "projection column index out of bounds",
        });
    }
    project_arrow_schema(arrow_schema, projection, field_paths)
}

/// Effective nullability: in Arrow `RunArray` has no top-level validity bitmap and stores nulls
/// exclusively in `v_field`.
fn effective_field_nullable(field: &Field) -> bool {
    match field.data_type() {
        DataType::RunEndEncoded(_, v_field) => field.is_nullable() || v_field.is_nullable(),
        _ => field.is_nullable(),
    }
}

fn is_wrapper(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Dictionary(_, _) | DataType::RunEndEncoded(_, _)
    )
}

fn child_depth(max_depth: usize) -> Result<usize, FormatError> {
    max_depth.checked_sub(1).ok_or(FormatError::InvalidBatch {
        reason: DEPTH_REASON,
    })
}

fn map_time_unit(unit: ArrowTimeUnit) -> TimeUnit {
    match unit {
        ArrowTimeUnit::Second => TimeUnit::Second,
        ArrowTimeUnit::Millisecond => TimeUnit::Millisecond,
        ArrowTimeUnit::Microsecond => TimeUnit::Microsecond,
        ArrowTimeUnit::Nanosecond => TimeUnit::Nanosecond,
    }
}

fn map_arrow_time_unit(unit: TimeUnit) -> ArrowTimeUnit {
    match unit {
        TimeUnit::Second => ArrowTimeUnit::Second,
        TimeUnit::Millisecond => ArrowTimeUnit::Millisecond,
        TimeUnit::Microsecond => ArrowTimeUnit::Microsecond,
        TimeUnit::Nanosecond => ArrowTimeUnit::Nanosecond,
    }
}

fn check_decimal(
    precision: u8,
    scale: i8,
    max_precision: u8,
    reason: &'static str,
) -> Result<(), FormatError> {
    if precision == 0
        || precision > max_precision
        || scale < -(precision as i8)
        || scale > precision as i8
    {
        return Err(FormatError::InvalidBatch { reason });
    }
    Ok(())
}

/// Maps one Arrow [`DataType`] to a physical type, spending one node of `remaining_nodes` per
/// physical node. `Dictionary` and `RunEndEncoded` wrappers are transparent and spend no node.
fn arrow_data_type_to_physical(
    data_type: &DataType,
    max_depth: usize,
    remaining_nodes: &mut usize,
) -> Result<PhysicalType, FormatError> {
    match data_type {
        DataType::Dictionary(key, value) => {
            if !matches!(
                key.as_ref(),
                DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
            ) {
                return Err(FormatError::InvalidBatch {
                    reason: "dictionary key type must be an integer type",
                });
            }
            if is_wrapper(value) {
                return Err(FormatError::UnsupportedType {
                    reason: NESTED_WRAPPER_REASON,
                });
            }
            arrow_data_type_to_physical(value, max_depth, remaining_nodes)
        }
        DataType::RunEndEncoded(run_ends, values) => {
            if run_ends.is_nullable()
                || !matches!(
                    run_ends.data_type(),
                    DataType::Int16 | DataType::Int32 | DataType::Int64
                )
            {
                return Err(FormatError::InvalidBatch {
                    reason: "run-end index must be a non-nullable Int16, Int32 or Int64",
                });
            }
            if is_wrapper(values.data_type()) {
                return Err(FormatError::UnsupportedType {
                    reason: NESTED_WRAPPER_REASON,
                });
            }
            arrow_data_type_to_physical(values.data_type(), max_depth, remaining_nodes)
        }
        DataType::Union(_, _) => Err(FormatError::UnsupportedType {
            reason: "arrow Union type is unsupported in wire format v1",
        }),
        DataType::ListView(_) => Err(FormatError::UnsupportedType {
            reason: "arrow ListView type is unsupported in wire format v1",
        }),
        DataType::LargeListView(_) => Err(FormatError::UnsupportedType {
            reason: "arrow LargeListView type is unsupported in wire format v1",
        }),
        _ => {
            if *remaining_nodes == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: NODE_COUNT_REASON,
                });
            }
            *remaining_nodes -= 1;
            physical_node(data_type, max_depth, remaining_nodes)
        }
    }
}

/// Maps a non-wrapper, supported Arrow type whose node has already been charged to the budget.
fn physical_node(
    data_type: &DataType,
    max_depth: usize,
    remaining_nodes: &mut usize,
) -> Result<PhysicalType, FormatError> {
    Ok(match data_type {
        DataType::Null => PhysicalType::Null,
        DataType::Boolean => PhysicalType::Bool,
        DataType::Int8 => PhysicalType::Int8,
        DataType::Int16 => PhysicalType::Int16,
        DataType::Int32 => PhysicalType::Int32,
        DataType::Int64 => PhysicalType::Int64,
        DataType::UInt8 => PhysicalType::UInt8,
        DataType::UInt16 => PhysicalType::UInt16,
        DataType::UInt32 => PhysicalType::UInt32,
        DataType::UInt64 => PhysicalType::UInt64,
        DataType::Float16 => PhysicalType::Float16,
        DataType::Float32 => PhysicalType::Float32,
        DataType::Float64 => PhysicalType::Float64,
        DataType::Date32 => PhysicalType::Date32,
        DataType::Date64 => PhysicalType::Date64,
        DataType::Time32(unit) => match unit {
            ArrowTimeUnit::Second | ArrowTimeUnit::Millisecond => {
                PhysicalType::Time32(map_time_unit(*unit))
            }
            _ => {
                return Err(FormatError::InvalidBatch {
                    reason: "Time32 unit must be Second or Millisecond",
                });
            }
        },
        DataType::Time64(unit) => match unit {
            ArrowTimeUnit::Microsecond | ArrowTimeUnit::Nanosecond => {
                PhysicalType::Time64(map_time_unit(*unit))
            }
            _ => {
                return Err(FormatError::InvalidBatch {
                    reason: "Time64 unit must be Microsecond or Nanosecond",
                });
            }
        },
        DataType::Timestamp(unit, tz) => PhysicalType::Timestamp {
            unit: map_time_unit(*unit),
            tz: tz
                .as_deref()
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
        },
        DataType::Duration(unit) => PhysicalType::Duration(map_time_unit(*unit)),
        DataType::Interval(_) => PhysicalType::Interval,
        DataType::Decimal32(precision, scale) => {
            check_decimal(
                *precision,
                *scale,
                DECIMAL32_MAX_PRECISION,
                "decimal32 precision or scale out of range",
            )?;
            PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            }
        }
        DataType::Decimal64(precision, scale) => {
            check_decimal(
                *precision,
                *scale,
                DECIMAL64_MAX_PRECISION,
                "decimal64 precision or scale out of range",
            )?;
            PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            }
        }
        DataType::Decimal128(precision, scale) => {
            check_decimal(
                *precision,
                *scale,
                MAX_DECIMAL128_PRECISION,
                "decimal128 precision or scale out of range",
            )?;
            PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            }
        }
        DataType::Decimal256(precision, scale) => {
            check_decimal(
                *precision,
                *scale,
                MAX_DECIMAL256_PRECISION,
                "decimal256 precision or scale out of range",
            )?;
            PhysicalType::Decimal256 {
                precision: *precision,
                scale: *scale,
            }
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => PhysicalType::Utf8,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => PhysicalType::Binary,
        DataType::FixedSizeBinary(width) => {
            let width = u32::try_from(*width)
                .ok()
                .filter(|w| (1..=MAX_FIXED_BINARY_WIDTH).contains(w))
                .ok_or(FormatError::InvalidBatch {
                    reason: "FixedSizeBinary width out of range (1..=65536)",
                })?;
            PhysicalType::FixedSizeBinary(width)
        }
        DataType::List(item) | DataType::LargeList(item) => {
            let depth = child_depth(max_depth)?;
            let inner = arrow_data_type_to_physical(item.data_type(), depth, remaining_nodes)?;
            PhysicalType::List(Box::new(inner))
        }
        DataType::FixedSizeList(item, len) => {
            let len = u32::try_from(*len)
                .ok()
                .filter(|n| (1..=MAX_FIXED_LIST_LEN).contains(n))
                .ok_or(FormatError::InvalidBatch {
                    reason: "FixedSizeList length out of range (1..=65536)",
                })?;
            let depth = child_depth(max_depth)?;
            let item_type = arrow_data_type_to_physical(item.data_type(), depth, remaining_nodes)?;
            PhysicalType::FixedSizeList {
                item_type: Box::new(item_type),
                len,
            }
        }
        DataType::Map(entries, _keys_sorted) => {
            let depth = child_depth(max_depth)?;
            if entries.is_nullable() {
                return Err(FormatError::InvalidBatch {
                    reason: "map entries field cannot be nullable",
                });
            }
            let DataType::Struct(entry_fields) = entries.data_type() else {
                return Err(FormatError::InvalidBatch {
                    reason: "map entries must be a struct",
                });
            };
            let (Some(key_field), Some(value_field), None) = (
                entry_fields.first(),
                entry_fields.get(1),
                entry_fields.get(2),
            ) else {
                return Err(FormatError::InvalidBatch {
                    reason: "map entries struct must have exactly a key and a value field",
                });
            };
            if effective_field_nullable(key_field) {
                return Err(FormatError::InvalidBatch {
                    reason: "map key field cannot be nullable",
                });
            }
            let key_type =
                arrow_data_type_to_physical(key_field.data_type(), depth, remaining_nodes)?;
            let value_type =
                arrow_data_type_to_physical(value_field.data_type(), depth, remaining_nodes)?;
            PhysicalType::Map {
                key_type: Box::new(key_type),
                value_type: Box::new(value_type),
                value_nullable: effective_field_nullable(value_field),
            }
        }
        DataType::Struct(fields) => {
            let depth = child_depth(max_depth)?;
            let mut seen: HashSet<&str> = HashSet::with_capacity(fields.len());
            let mut out = Vec::with_capacity(fields.len());
            for field in fields.iter() {
                if field.name().is_empty() {
                    return Err(FormatError::InvalidBatch {
                        reason: "struct field name cannot be empty",
                    });
                }
                if !seen.insert(field.name().as_str()) {
                    return Err(FormatError::InvalidBatch {
                        reason: "duplicate struct field name",
                    });
                }
                let data_type =
                    arrow_data_type_to_physical(field.data_type(), depth, remaining_nodes)?;
                out.push(FormatField::new(
                    field.name().as_str(),
                    data_type,
                    effective_field_nullable(field),
                ));
            }
            PhysicalType::Struct(out)
        }
        // Dictionary, RunEndEncoded, Union, ListView and LargeListView are handled by the caller.
        DataType::Dictionary(_, _)
        | DataType::RunEndEncoded(_, _)
        | DataType::Union(_, _)
        | DataType::ListView(_)
        | DataType::LargeListView(_) => {
            return Err(FormatError::UnsupportedType {
                reason: "arrow wrapper type reached the leaf mapping",
            });
        }
    })
}

fn format_field_to_arrow(field: &FormatField) -> Field {
    Field::new(
        &field.name,
        physical_to_arrow(&field.data_type),
        field.nullable,
    )
}

fn physical_to_arrow(data_type: &PhysicalType) -> DataType {
    match data_type {
        PhysicalType::Null => DataType::Null,
        PhysicalType::Bool => DataType::Boolean,
        PhysicalType::Int8 => DataType::Int8,
        PhysicalType::Int16 => DataType::Int16,
        PhysicalType::Int32 => DataType::Int32,
        PhysicalType::Int64 => DataType::Int64,
        PhysicalType::UInt8 => DataType::UInt8,
        PhysicalType::UInt16 => DataType::UInt16,
        PhysicalType::UInt32 => DataType::UInt32,
        PhysicalType::UInt64 => DataType::UInt64,
        PhysicalType::Float16 => DataType::Float16,
        PhysicalType::Float32 => DataType::Float32,
        PhysicalType::Float64 => DataType::Float64,
        PhysicalType::Decimal128 { precision, scale } => DataType::Decimal128(*precision, *scale),
        PhysicalType::Decimal256 { precision, scale } => DataType::Decimal256(*precision, *scale),
        PhysicalType::Date32 => DataType::Date32,
        PhysicalType::Date64 => DataType::Date64,
        PhysicalType::Time32(unit) => DataType::Time32(map_arrow_time_unit(*unit)),
        PhysicalType::Time64(unit) => DataType::Time64(map_arrow_time_unit(*unit)),
        PhysicalType::Timestamp { unit, tz } => {
            DataType::Timestamp(map_arrow_time_unit(*unit), tz.as_deref().map(Arc::from))
        }
        PhysicalType::Duration(unit) => DataType::Duration(map_arrow_time_unit(*unit)),
        PhysicalType::Interval => DataType::Interval(IntervalUnit::MonthDayNano),
        PhysicalType::Utf8 => DataType::Utf8,
        PhysicalType::Binary => DataType::Binary,
        PhysicalType::FixedSizeBinary(width) => {
            DataType::FixedSizeBinary(i32::try_from(*width).unwrap_or(i32::MAX))
        }
        PhysicalType::List(item) => {
            DataType::List(Arc::new(Field::new("item", physical_to_arrow(item), true)))
        }
        PhysicalType::FixedSizeList { item_type, len } => DataType::FixedSizeList(
            Arc::new(Field::new("item", physical_to_arrow(item_type), true)),
            i32::try_from(*len).unwrap_or(i32::MAX),
        ),
        PhysicalType::Map {
            key_type,
            value_type,
            value_nullable,
        } => {
            let entries = DataType::Struct(Fields::from(vec![
                Field::new("key", physical_to_arrow(key_type), false),
                Field::new("value", physical_to_arrow(value_type), *value_nullable),
            ]));
            DataType::Map(Arc::new(Field::new("entries", entries, false)), false)
        }
        PhysicalType::Struct(fields) => DataType::Struct(Fields::from(
            fields.iter().map(format_field_to_arrow).collect::<Vec<_>>(),
        )),
    }
}

// ---------------------------------------------------------------------------------------------
// Encapsulated IPC framing and metadata accounting.
// ---------------------------------------------------------------------------------------------

fn count_metadata_entries(schema: &Schema) -> usize {
    let mut total = schema.metadata().len();
    for field in schema.fields().iter() {
        total = total.saturating_add(count_field_entries(field));
    }
    total
}

fn count_field_entries(field: &Field) -> usize {
    field
        .metadata()
        .len()
        .saturating_add(count_type_entries(field.data_type()))
}

fn count_type_entries(data_type: &DataType) -> usize {
    match data_type {
        DataType::Struct(fields) => {
            let mut total = 0usize;
            for field in fields.iter() {
                total = total.saturating_add(count_field_entries(field));
            }
            total
        }
        DataType::List(item) | DataType::LargeList(item) | DataType::FixedSizeList(item, _) => {
            count_field_entries(item)
        }
        DataType::Map(entries, _) => count_field_entries(entries),
        DataType::Dictionary(_, value) => count_type_entries(value),
        DataType::RunEndEncoded(run_ends, values) => {
            count_field_entries(run_ends).saturating_add(count_field_entries(values))
        }
        _ => 0,
    }
}

fn map_verifier_error(err: &flatbuffers::InvalidFlatbuffer) -> FormatError {
    match err {
        flatbuffers::InvalidFlatbuffer::TooManyTables
        | flatbuffers::InvalidFlatbuffer::ApparentSizeTooLarge
        | flatbuffers::InvalidFlatbuffer::DepthLimitReached => FormatError::BoundsExceeded {
            reason: "arrow_schema_ipc flatbuffer verifier limit exceeded",
        },
        _ => FormatError::Corrupt {
            reason: "invalid arrow_schema_ipc flatbuffer message",
        },
    }
}

/// Spends one unit of a decode budget, failing with `reason` when none is left.
fn take_budget(remaining: &mut usize, reason: &'static str) -> Result<(), FormatError> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or(FormatError::BoundsExceeded { reason })?;
    Ok(())
}

fn read_key_values<'a>(
    entries: Option<flatbuffers::Vector<'a, flatbuffers::ForwardsUOffset<arrow_ipc::KeyValue<'a>>>>,
    remaining: &mut usize,
) -> Result<HashMap<String, String>, FormatError> {
    let mut out = HashMap::new();
    let Some(entries) = entries else {
        return Ok(out);
    };
    for entry in entries.iter() {
        take_budget(remaining, "arrow_schema_ipc metadata entries exceed limit")?;
        let (Some(key), Some(value)) = (entry.key(), entry.value()) else {
            return Err(FormatError::Corrupt {
                reason: "arrow_schema_ipc metadata entry missing key or value",
            });
        };
        out.insert(key.to_owned(), value.to_owned());
    }
    Ok(out)
}

fn corrupt(reason: &'static str) -> FormatError {
    FormatError::Corrupt { reason }
}

/// Decodes one FlatBuffer `Field` table into an Arrow [`Field`].
fn fb_field_to_arrow(
    fb_field: &arrow_ipc::Field<'_>,
    max_depth: usize,
    nodes: &mut usize,
    metadata: &mut usize,
) -> Result<Field, FormatError> {
    take_budget(nodes, "arrow_schema_ipc field count exceeds limit")?;
    let depth = max_depth
        .checked_sub(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "arrow_schema_ipc nesting depth exceeds limit",
        })?;
    let name = fb_field.name().unwrap_or_default().to_owned();
    let value_type = fb_field_data_type(fb_field, depth, nodes, metadata)?;
    let dictionary = fb_field.dictionary();
    let dict_ordered = dictionary.map(|dict| dict.isOrdered());
    let data_type = match dictionary {
        None => value_type,
        Some(dict) => {
            if dict.dictionaryKind() != arrow_ipc::DictionaryKind::DenseArray {
                return Err(corrupt("unsupported arrow_schema_ipc dictionary kind"));
            }
            let index = dict
                .indexType()
                .ok_or(corrupt("arrow_schema_ipc dictionary missing index type"))?;
            DataType::Dictionary(
                Box::new(int_data_type(index.bitWidth(), index.is_signed())?),
                Box::new(value_type),
            )
        }
    };
    let mut field = Field::new(name, data_type, fb_field.nullable());
    if let Some(ordered) = dict_ordered {
        field = field.with_dict_is_ordered(ordered);
    }
    let md = read_key_values(fb_field.custom_metadata(), metadata)?;
    Ok(field.with_metadata(md))
}

fn int_data_type(bit_width: i32, signed: bool) -> Result<DataType, FormatError> {
    Ok(match (bit_width, signed) {
        (8, true) => DataType::Int8,
        (16, true) => DataType::Int16,
        (32, true) => DataType::Int32,
        (64, true) => DataType::Int64,
        (8, false) => DataType::UInt8,
        (16, false) => DataType::UInt16,
        (32, false) => DataType::UInt32,
        (64, false) => DataType::UInt64,
        _ => return Err(corrupt("unsupported arrow_schema_ipc integer width")),
    })
}

fn fb_children(
    fb_field: &arrow_ipc::Field<'_>,
    depth: usize,
    nodes: &mut usize,
    metadata: &mut usize,
) -> Result<Vec<Field>, FormatError> {
    let Some(children) = fb_field.children() else {
        return Ok(Vec::new());
    };
    // Every child consumes one walk node, so a vector longer than the remaining budget is
    // rejected before any capacity is reserved from the untrusted length.
    if children.len() > *nodes {
        return Err(FormatError::BoundsExceeded {
            reason: "arrow_schema_ipc field count exceeds limit",
        });
    }
    let mut out = Vec::with_capacity(children.len());
    for child in children.iter() {
        out.push(fb_field_to_arrow(&child, depth, nodes, metadata)?);
    }
    Ok(out)
}

fn fb_single_child(
    fb_field: &arrow_ipc::Field<'_>,
    depth: usize,
    nodes: &mut usize,
    metadata: &mut usize,
    reason: &'static str,
) -> Result<Field, FormatError> {
    // Check the arity before decoding any child, so a malformed node cannot spend walk budget.
    if fb_field.children().map_or(0, |c| c.len()) != 1 {
        return Err(corrupt(reason));
    }
    let children = fb_children(fb_field, depth, nodes, metadata)?;
    <[Field; 1]>::try_from(children)
        .map(|[child]| child)
        .map_err(|_| corrupt(reason))
}

fn fb_field_data_type(
    fb_field: &arrow_ipc::Field<'_>,
    depth: usize,
    nodes: &mut usize,
    metadata: &mut usize,
) -> Result<DataType, FormatError> {
    use arrow_ipc::Type;
    Ok(match fb_field.type_type() {
        Type::Null => DataType::Null,
        Type::Bool => DataType::Boolean,
        Type::Int => {
            let int = fb_field
                .type_as_int()
                .ok_or(corrupt("arrow_schema_ipc missing int type table"))?;
            int_data_type(int.bitWidth(), int.is_signed())?
        }
        Type::FloatingPoint => {
            let fp = fb_field.type_as_floating_point().ok_or(corrupt(
                "arrow_schema_ipc missing floating point type table",
            ))?;
            match fp.precision() {
                arrow_ipc::Precision::HALF => DataType::Float16,
                arrow_ipc::Precision::SINGLE => DataType::Float32,
                arrow_ipc::Precision::DOUBLE => DataType::Float64,
                _ => {
                    return Err(corrupt(
                        "unsupported arrow_schema_ipc floating point precision",
                    ));
                }
            }
        }
        Type::Binary => DataType::Binary,
        Type::Utf8 => DataType::Utf8,
        Type::LargeBinary => DataType::LargeBinary,
        Type::LargeUtf8 => DataType::LargeUtf8,
        Type::BinaryView => DataType::BinaryView,
        Type::Utf8View => DataType::Utf8View,
        Type::FixedSizeBinary => {
            let fsb = fb_field
                .type_as_fixed_size_binary()
                .ok_or(corrupt("arrow_schema_ipc missing fixed size binary table"))?;
            DataType::FixedSizeBinary(fsb.byteWidth())
        }
        Type::Decimal => {
            let dec = fb_field
                .type_as_decimal()
                .ok_or(corrupt("arrow_schema_ipc missing decimal type table"))?;
            let precision = u8::try_from(dec.precision())
                .map_err(|_| corrupt("arrow_schema_ipc decimal precision out of range"))?;
            let scale = i8::try_from(dec.scale())
                .map_err(|_| corrupt("arrow_schema_ipc decimal scale out of range"))?;
            match dec.bitWidth() {
                32 => DataType::Decimal32(precision, scale),
                64 => DataType::Decimal64(precision, scale),
                128 => DataType::Decimal128(precision, scale),
                256 => DataType::Decimal256(precision, scale),
                _ => return Err(corrupt("unsupported arrow_schema_ipc decimal bit width")),
            }
        }
        Type::Date => {
            let date = fb_field
                .type_as_date()
                .ok_or(corrupt("arrow_schema_ipc missing date type table"))?;
            match date.unit() {
                arrow_ipc::DateUnit::DAY => DataType::Date32,
                arrow_ipc::DateUnit::MILLISECOND => DataType::Date64,
                _ => return Err(corrupt("unsupported arrow_schema_ipc date unit")),
            }
        }
        Type::Time => {
            let time = fb_field
                .type_as_time()
                .ok_or(corrupt("arrow_schema_ipc missing time type table"))?;
            match (time.bitWidth(), time.unit()) {
                (32, arrow_ipc::TimeUnit::SECOND) => DataType::Time32(ArrowTimeUnit::Second),
                (32, arrow_ipc::TimeUnit::MILLISECOND) => {
                    DataType::Time32(ArrowTimeUnit::Millisecond)
                }
                (64, arrow_ipc::TimeUnit::MICROSECOND) => {
                    DataType::Time64(ArrowTimeUnit::Microsecond)
                }
                (64, arrow_ipc::TimeUnit::NANOSECOND) => {
                    DataType::Time64(ArrowTimeUnit::Nanosecond)
                }
                _ => return Err(corrupt("unsupported arrow_schema_ipc time unit or width")),
            }
        }
        Type::Timestamp => {
            let ts = fb_field
                .type_as_timestamp()
                .ok_or(corrupt("arrow_schema_ipc missing timestamp type table"))?;
            let unit = ipc_time_unit(ts.unit())?;
            let tz: Option<Arc<str>> = ts.timezone().filter(|name| !name.is_empty()).map(Arc::from);
            DataType::Timestamp(unit, tz)
        }
        Type::Duration => {
            let dur = fb_field
                .type_as_duration()
                .ok_or(corrupt("arrow_schema_ipc missing duration type table"))?;
            DataType::Duration(ipc_time_unit(dur.unit())?)
        }
        Type::Interval => {
            let interval = fb_field
                .type_as_interval()
                .ok_or(corrupt("arrow_schema_ipc missing interval type table"))?;
            match interval.unit() {
                arrow_ipc::IntervalUnit::YEAR_MONTH => DataType::Interval(IntervalUnit::YearMonth),
                arrow_ipc::IntervalUnit::DAY_TIME => DataType::Interval(IntervalUnit::DayTime),
                arrow_ipc::IntervalUnit::MONTH_DAY_NANO => {
                    DataType::Interval(IntervalUnit::MonthDayNano)
                }
                _ => return Err(corrupt("unsupported arrow_schema_ipc interval unit")),
            }
        }
        Type::List => {
            let child = fb_single_child(
                fb_field,
                depth,
                nodes,
                metadata,
                "arrow_schema_ipc list must have exactly one child",
            )?;
            DataType::List(Arc::new(child))
        }
        Type::LargeList => {
            let child = fb_single_child(
                fb_field,
                depth,
                nodes,
                metadata,
                "arrow_schema_ipc large list must have exactly one child",
            )?;
            DataType::LargeList(Arc::new(child))
        }
        Type::FixedSizeList => {
            let fsl = fb_field.type_as_fixed_size_list().ok_or(corrupt(
                "arrow_schema_ipc missing fixed size list type table",
            ))?;
            let size = fsl.listSize();
            let child = fb_single_child(
                fb_field,
                depth,
                nodes,
                metadata,
                "arrow_schema_ipc fixed size list must have exactly one child",
            )?;
            DataType::FixedSizeList(Arc::new(child), size)
        }
        Type::Struct_ => {
            let children = fb_children(fb_field, depth, nodes, metadata)?;
            DataType::Struct(Fields::from(children))
        }
        Type::RunEndEncoded => {
            if fb_field.children().map_or(0, |c| c.len()) != 2 {
                return Err(corrupt(
                    "arrow_schema_ipc run-end encoded must have exactly two children",
                ));
            }
            let children = fb_children(fb_field, depth, nodes, metadata)?;
            let [run_ends, values] = <[Field; 2]>::try_from(children).map_err(|_| {
                corrupt("arrow_schema_ipc run-end encoded must have exactly two children")
            })?;
            DataType::RunEndEncoded(Arc::new(run_ends), Arc::new(values))
        }
        Type::Map => {
            let map = fb_field
                .type_as_map()
                .ok_or(corrupt("arrow_schema_ipc missing map type table"))?;
            let entries = fb_single_child(
                fb_field,
                depth,
                nodes,
                metadata,
                "arrow_schema_ipc map must have exactly one entries child",
            )?;
            DataType::Map(Arc::new(entries), map.keysSorted())
        }
        Type::Union | Type::ListView | Type::LargeListView => {
            return Err(FormatError::UnsupportedType {
                reason: "arrow type is unsupported in wire format v1",
            });
        }
        _ => return Err(corrupt("unknown arrow_schema_ipc type")),
    })
}

fn ipc_time_unit(unit: arrow_ipc::TimeUnit) -> Result<ArrowTimeUnit, FormatError> {
    Ok(match unit {
        arrow_ipc::TimeUnit::SECOND => ArrowTimeUnit::Second,
        arrow_ipc::TimeUnit::MILLISECOND => ArrowTimeUnit::Millisecond,
        arrow_ipc::TimeUnit::MICROSECOND => ArrowTimeUnit::Microsecond,
        arrow_ipc::TimeUnit::NANOSECOND => ArrowTimeUnit::Nanosecond,
        _ => return Err(corrupt("unknown arrow_schema_ipc time unit")),
    })
}

// ---------------------------------------------------------------------------------------------
// Projection.
// ---------------------------------------------------------------------------------------------

/// Which parts of a struct a `field_paths` entry selects.
#[derive(Clone)]
enum SelectNode {
    /// The whole sub-tree is selected.
    All,
    /// Only the children in `Some` slots are selected (one slot per child, in order).
    Partial(Vec<Option<SelectNode>>),
}

/// Peels `List`, `LargeList`, `Dictionary` and `RunEndEncoded` wrappers down to a `Struct`.
fn peel_arrow_struct_fields(data_type: &DataType) -> Option<&Fields> {
    match data_type {
        DataType::Struct(fields) => Some(fields),
        DataType::List(item) | DataType::LargeList(item) => {
            peel_arrow_struct_fields(item.data_type())
        }
        DataType::Dictionary(_, inner) => peel_arrow_struct_fields(inner),
        DataType::RunEndEncoded(_, values) => peel_arrow_struct_fields(values.data_type()),
        _ => None,
    }
}

/// Marks the dotted path `rem` in `node`, mirroring `mark_path_in_select_tree` in
/// `reader/meta.rs`: an exact child name wins, otherwise the first prefix that resolves to a
/// struct child is tried, backtracking on `SchemaMismatch`.
fn mark_arrow_path(fields: &Fields, rem: &str, node: &mut SelectNode) -> Result<(), FormatError> {
    for (idx, field) in fields.iter().enumerate() {
        if field.name() == rem {
            if let SelectNode::Partial(slots) = node
                && let Some(slot) = slots.get_mut(idx)
            {
                *slot = Some(SelectNode::All);
            }
            return Ok(());
        }
    }
    for (idx, field) in fields.iter().enumerate() {
        let Some(sub_rem) = rem
            .strip_prefix(field.name().as_str())
            .and_then(|r| r.strip_prefix('.'))
        else {
            continue;
        };
        let Some(inner) = peel_arrow_struct_fields(field.data_type()) else {
            continue;
        };
        match node {
            SelectNode::All => {
                let mut dummy = SelectNode::All;
                match mark_arrow_path(inner, sub_rem, &mut dummy) {
                    Ok(()) => return Ok(()),
                    Err(FormatError::SchemaMismatch { .. }) => continue,
                    Err(err) => return Err(err),
                }
            }
            SelectNode::Partial(slots) => {
                let Some(slot) = slots.get_mut(idx) else {
                    continue;
                };
                if let Some(existing) = slot.as_mut() {
                    match mark_arrow_path(inner, sub_rem, existing) {
                        Ok(()) => return Ok(()),
                        Err(FormatError::SchemaMismatch { .. }) => continue,
                        Err(err) => return Err(err),
                    }
                } else {
                    let mut candidate = SelectNode::Partial(vec![None; inner.len()]);
                    match mark_arrow_path(inner, sub_rem, &mut candidate) {
                        Ok(()) => {
                            *slot = Some(candidate);
                            return Ok(());
                        }
                        Err(FormatError::SchemaMismatch { .. }) => continue,
                        Err(err) => return Err(err),
                    }
                }
            }
        }
    }
    Err(FormatError::SchemaMismatch {
        reason: "field_paths path not found in arrow struct",
    })
}

/// Rebuilds `field` with `data_type`, keeping its name, nullability, metadata and
/// `dict_is_ordered`.
fn rebuild_field(field: &Field, data_type: DataType) -> Field {
    let mut out = Field::new(field.name(), data_type, field.is_nullable())
        .with_metadata(field.metadata().clone());
    if let Some(ordered) = field.dict_is_ordered() {
        out = out.with_dict_is_ordered(ordered);
    }
    out
}

fn prune_arrow_field(field: &Field, node: &SelectNode) -> Field {
    rebuild_field(field, prune_arrow_data_type(field.data_type(), node))
}

fn prune_arrow_data_type(data_type: &DataType, node: &SelectNode) -> DataType {
    let slots = match node {
        SelectNode::All => return data_type.clone(),
        SelectNode::Partial(slots) => slots,
    };
    match data_type {
        DataType::Struct(fields) => {
            let kept: Vec<FieldRef> = fields
                .iter()
                .zip(slots.iter())
                .filter_map(|(field, slot)| {
                    slot.as_ref()
                        .map(|child| Arc::new(prune_arrow_field(field, child)))
                })
                .collect();
            DataType::Struct(Fields::from(kept))
        }
        DataType::List(item) => DataType::List(Arc::new(prune_arrow_field(item, node))),
        DataType::LargeList(item) => DataType::LargeList(Arc::new(prune_arrow_field(item, node))),
        DataType::Dictionary(key, value) => {
            DataType::Dictionary(key.clone(), Box::new(prune_arrow_data_type(value, node)))
        }
        DataType::RunEndEncoded(run_ends, values) => DataType::RunEndEncoded(
            Arc::clone(run_ends),
            Arc::new(prune_arrow_field(values, node)),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow_ipc::writer::{DictionaryTracker, IpcDataGenerator, IpcWriteOptions};
    use arrow_schema::{
        DataType, Field, Fields, IntervalUnit, Schema, TimeUnit as ArrowTimeUnit, UnionFields,
        UnionMode,
    };

    use super::*;
    use crate::types::{FormatField, PhysicalType, TimeUnit};

    fn md(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn list_of(item: DataType) -> DataType {
        DataType::List(Arc::new(Field::new("item", item, true)))
    }

    fn map_of(key: DataType, value: DataType, value_nullable: bool, keys_sorted: bool) -> DataType {
        let entries = Field::new(
            "entries",
            DataType::Struct(Fields::from(vec![
                Field::new("keys", key, false),
                Field::new("values", value, value_nullable),
            ])),
            false,
        );
        DataType::Map(Arc::new(entries), keys_sorted)
    }

    fn nested_map(levels: usize) -> DataType {
        let mut dt = DataType::Int32;
        for _ in 0..levels {
            dt = map_of(DataType::Utf8, dt, true, false);
        }
        dt
    }

    fn single(dt: DataType) -> Schema {
        Schema::new(vec![Field::new("x", dt, true)])
    }

    /// Every supported v1 Arrow type, with nulls, nesting, wrappers and metadata.
    fn full_schema() -> Schema {
        let tool_call = DataType::Struct(Fields::from(vec![
            Field::new("name", DataType::Utf8, false),
            Field::new("args", DataType::Utf8, true),
        ]));
        let message = DataType::Struct(Fields::from(vec![
            Field::new("role", DataType::Utf8, false),
            Field::new("content", DataType::Utf8View, true),
            Field::new("tool_calls", list_of(tool_call), true),
        ]));
        let ree_values = Field::new("values", DataType::Utf8, true);
        Schema::new_with_metadata(
            vec![
                Field::new("null_col", DataType::Null, true),
                Field::new("bool_col", DataType::Boolean, true),
                Field::new("i8", DataType::Int8, false),
                Field::new("i16", DataType::Int16, true),
                Field::new("i32", DataType::Int32, true),
                Field::new("i64", DataType::Int64, true),
                Field::new("u8", DataType::UInt8, true),
                Field::new("u16", DataType::UInt16, true),
                Field::new("u32", DataType::UInt32, true),
                Field::new("u64", DataType::UInt64, true),
                Field::new("f16", DataType::Float16, true),
                Field::new("f32", DataType::Float32, true),
                Field::new("f64", DataType::Float64, true),
                Field::new("dec32", DataType::Decimal32(9, 2), true),
                Field::new("dec64", DataType::Decimal64(18, 4), true),
                Field::new("dec128", DataType::Decimal128(38, -5), true),
                Field::new("dec256", DataType::Decimal256(76, 10), true),
                Field::new(
                    "ts_ns",
                    DataType::Timestamp(ArrowTimeUnit::Nanosecond, None),
                    true,
                ),
                Field::new(
                    "ts_utc",
                    DataType::Timestamp(ArrowTimeUnit::Microsecond, Some(Arc::from("UTC"))),
                    true,
                ),
                Field::new("date32", DataType::Date32, true),
                Field::new("date64", DataType::Date64, true),
                Field::new("time32", DataType::Time32(ArrowTimeUnit::Second), true),
                Field::new("time64", DataType::Time64(ArrowTimeUnit::Nanosecond), true),
                Field::new(
                    "duration",
                    DataType::Duration(ArrowTimeUnit::Millisecond),
                    true,
                ),
                Field::new(
                    "interval_ym",
                    DataType::Interval(IntervalUnit::YearMonth),
                    true,
                ),
                Field::new(
                    "interval_dt",
                    DataType::Interval(IntervalUnit::DayTime),
                    true,
                ),
                Field::new(
                    "interval_mdn",
                    DataType::Interval(IntervalUnit::MonthDayNano),
                    true,
                ),
                Field::new("utf8", DataType::Utf8, true),
                Field::new("large_utf8", DataType::LargeUtf8, true),
                Field::new("utf8_view", DataType::Utf8View, true),
                Field::new("binary", DataType::Binary, true),
                Field::new("large_binary", DataType::LargeBinary, true),
                Field::new("binary_view", DataType::BinaryView, true),
                Field::new("fixed4", DataType::FixedSizeBinary(4), true),
                Field::new("list_utf8", list_of(DataType::Utf8), true),
                Field::new(
                    "large_list_i32",
                    DataType::LargeList(Arc::new(Field::new("item", DataType::Int32, true))),
                    true,
                ),
                Field::new(
                    "fixed_list_i32",
                    DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Int32, true)), 3),
                    true,
                ),
                Field::new(
                    "map_utf8",
                    map_of(DataType::Utf8, DataType::Utf8, true, true),
                    true,
                ),
                Field::new("empty_struct", DataType::Struct(Fields::empty()), true),
                Field::new("messages", list_of(message), true),
                Field::new(
                    "dict8",
                    DataType::Dictionary(Box::new(DataType::Int8), Box::new(DataType::Utf8)),
                    true,
                )
                .with_dict_is_ordered(true),
                Field::new(
                    "dict_i32_large",
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::LargeUtf8)),
                    true,
                ),
                Field::new(
                    "ree1",
                    DataType::RunEndEncoded(
                        Arc::new(Field::new("run_ends", DataType::Int16, false)),
                        Arc::new(ree_values),
                    ),
                    false,
                ),
                Field::new(
                    "ree2",
                    DataType::RunEndEncoded(
                        Arc::new(Field::new("ends", DataType::Int64, false)),
                        Arc::new(
                            Field::new("vals", DataType::Int32, false)
                                .with_metadata(md(&[("unit", "tokens")])),
                        ),
                    ),
                    false,
                ),
                Field::new("ext", DataType::Utf8, true)
                    .with_metadata(md(&[("ARROW:extension:name", "example.ext")])),
            ],
            md(&[("origin", "test")]),
        )
    }

    #[test]
    fn arrow_schema_full_v1_type_matrix_and_ipc_round_trip() {
        let schema = full_schema();
        let format = arrow_schema_to_format(&schema).unwrap();
        let by_name = |name: &str| -> &FormatField {
            format.fields().iter().find(|f| f.name == name).unwrap()
        };
        assert_eq!(
            by_name("dec32").data_type,
            PhysicalType::Decimal128 {
                precision: 9,
                scale: 2
            }
        );
        assert_eq!(
            by_name("dec64").data_type,
            PhysicalType::Decimal128 {
                precision: 18,
                scale: 4
            }
        );
        assert_eq!(
            by_name("dec128").data_type,
            PhysicalType::Decimal128 {
                precision: 38,
                scale: -5
            }
        );
        assert_eq!(
            by_name("dec256").data_type,
            PhysicalType::Decimal256 {
                precision: 76,
                scale: 10
            }
        );
        assert_eq!(
            by_name("ts_ns").data_type,
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: None
            }
        );
        assert_eq!(
            by_name("ts_utc").data_type,
            PhysicalType::Timestamp {
                unit: TimeUnit::Microsecond,
                tz: Some("UTC".to_owned())
            }
        );
        assert_eq!(by_name("interval_mdn").data_type, PhysicalType::Interval);
        assert_eq!(by_name("large_utf8").data_type, PhysicalType::Utf8);
        assert_eq!(by_name("utf8_view").data_type, PhysicalType::Utf8);
        assert_eq!(by_name("binary_view").data_type, PhysicalType::Binary);
        assert_eq!(by_name("dict8").data_type, PhysicalType::Utf8);
        assert_eq!(by_name("dict_i32_large").data_type, PhysicalType::Utf8);
        assert!(by_name("map_utf8").data_type.is_map_utf8());
        // A RunEndEncoded column is nullable when its value field is.
        assert!(by_name("ree1").nullable);
        assert!(!by_name("ree2").nullable);
        assert!(by_name("ext").nullable);

        // Encapsulated IPC framing: marker, length, 8-byte alignment, exact size.
        let bytes = encode_arrow_schema_ipc(&schema).unwrap();
        assert_eq!(bytes[..4], ARROW_IPC_CONTINUATION_MARKER);
        let raw = IpcDataGenerator {}.schema_to_bytes_with_dictionary_tracker(
            &schema,
            &mut DictionaryTracker::new(true),
            &IpcWriteOptions::default(),
        );
        assert_eq!(bytes.len(), 8 + raw.ipc_message.len().next_multiple_of(8));
        assert_eq!(bytes.len() % 8, 0);

        let decoded = decode_arrow_schema_ipc(&bytes).unwrap();
        assert_eq!(decoded, schema);
        assert_eq!(
            decoded.field_with_name("dict8").unwrap().dict_is_ordered(),
            Some(true)
        );
        // The stock arrow-ipc reader decodes the same bytes to the same schema.
        let official = arrow_ipc::convert::try_schema_from_ipc_buffer(&bytes).unwrap();
        assert_eq!(official, schema);
        assert_eq!(
            official.field_with_name("dict8").unwrap().dict_is_ordered(),
            Some(true)
        );

        // Timestamp(u, Some("")) canonicalizes to a naive timestamp.
        let empty_tz = Schema::new(vec![Field::new(
            "ts",
            DataType::Timestamp(ArrowTimeUnit::Millisecond, Some(Arc::from(""))),
            true,
        )]);
        let empty_format = arrow_schema_to_format(&empty_tz).unwrap();
        assert_eq!(
            empty_format.fields()[0].data_type,
            PhysicalType::Timestamp {
                unit: TimeUnit::Millisecond,
                tz: None
            }
        );
        let empty_decoded =
            decode_arrow_schema_ipc(&encode_arrow_schema_ipc(&empty_tz).unwrap()).unwrap();
        assert_eq!(
            empty_decoded.field(0).data_type(),
            &DataType::Timestamp(ArrowTimeUnit::Millisecond, None)
        );
        validate_arrow_schema_compat(&empty_tz, &empty_format).unwrap();
        validate_arrow_schema_compat(&empty_decoded, &empty_format).unwrap();

        // A full-depth nested Map round-trips.
        let deep = single(nested_map(MAX_NESTING_DEPTH));
        assert_eq!(
            decode_arrow_schema_ipc(&encode_arrow_schema_ipc(&deep).unwrap()).unwrap(),
            deep
        );

        // Compatibility: the original schema matches; every kind of drift fails closed.
        validate_arrow_schema_compat(&schema, &format).unwrap();
        let edit = |change: &dyn Fn(&mut Vec<FormatField>)| -> FormatSchema {
            let mut fields = format.fields().to_vec();
            change(&mut fields);
            FormatSchema::try_new(fields).unwrap()
        };
        let index_of = |name: &str| format.index_of(name).unwrap();
        let drifted = [
            edit(&|f| {
                f.pop();
            }),
            edit(&|f| f[0].name = "renamed".to_owned()),
            edit(&|f| f[0].nullable = !f[0].nullable),
            edit(&|f| {
                f[index_of("dec128")].data_type = PhysicalType::Decimal128 {
                    precision: 37,
                    scale: -5,
                }
            }),
            edit(&|f| f[index_of("i32")].data_type = PhysicalType::Int64),
        ];
        for bad in &drifted {
            assert!(matches!(
                validate_arrow_schema_compat(&schema, bad),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // format_schema_to_arrow synthesizes a schema that maps back to the same FormatSchema.
        let synthesized = format_schema_to_arrow(&format);
        assert_eq!(arrow_schema_to_format(&synthesized).unwrap(), format);
        validate_arrow_schema_compat(&synthesized, &format).unwrap();
    }

    /// Builds the FlatBuffer frame `[0xFF; 4] || len || body` around an unframed message.
    fn frame(body: &[u8]) -> Vec<u8> {
        let mut out = ARROW_IPC_CONTINUATION_MARKER.to_vec();
        out.extend_from_slice(&i32::try_from(body.len()).unwrap().to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    type Fbb<'a> = flatbuffers::FlatBufferBuilder<'a>;
    type UnionOff = flatbuffers::WIPOffset<flatbuffers::UnionWIPOffset>;

    fn null_union(fbb: &mut Fbb<'_>) -> UnionOff {
        arrow_ipc::NullBuilder::new(fbb).finish().as_union_value()
    }

    fn list_union(fbb: &mut Fbb<'_>) -> UnionOff {
        arrow_ipc::ListBuilder::new(fbb).finish().as_union_value()
    }

    fn struct_union(fbb: &mut Fbb<'_>) -> UnionOff {
        arrow_ipc::Struct_Builder::new(fbb)
            .finish()
            .as_union_value()
    }

    fn timestamp_union(fbb: &mut Fbb<'_>, tz: &str) -> UnionOff {
        let tz = fbb.create_string(tz);
        let mut ts = arrow_ipc::TimestampBuilder::new(fbb);
        ts.add_unit(arrow_ipc::TimeUnit::MILLISECOND);
        ts.add_timezone(tz);
        ts.finish().as_union_value()
    }

    /// One FlatBuffer `Field`; `type_union` `None` leaves the type table out.
    fn craft_field<'a>(
        fbb: &mut Fbb<'a>,
        name: &str,
        type_type: arrow_ipc::Type,
        type_union: Option<UnionOff>,
        children: Option<Vec<flatbuffers::WIPOffset<arrow_ipc::Field<'a>>>>,
        dictionary: Option<flatbuffers::WIPOffset<arrow_ipc::DictionaryEncoding<'a>>>,
    ) -> flatbuffers::WIPOffset<arrow_ipc::Field<'a>> {
        let name = fbb.create_string(name);
        let children = children.map(|c| fbb.create_vector(&c));
        let mut field = arrow_ipc::FieldBuilder::new(fbb);
        field.add_name(name);
        field.add_nullable(true);
        field.add_type_type(type_type);
        if let Some(union) = type_union {
            field.add_type_(union);
        }
        if let Some(children) = children {
            field.add_children(children);
        }
        if let Some(dictionary) = dictionary {
            field.add_dictionary(dictionary);
        }
        field.finish()
    }

    /// An unframed `Message` whose header is a `Schema` built from `fields` (or no header at all).
    fn craft_message<'a>(
        endianness: arrow_ipc::Endianness,
        body_length: i64,
        header: arrow_ipc::MessageHeader,
        build_fields: impl FnOnce(
            &mut Fbb<'a>,
        ) -> Option<Vec<flatbuffers::WIPOffset<arrow_ipc::Field<'a>>>>,
    ) -> Vec<u8> {
        let mut fbb = Fbb::new();
        let fields = build_fields(&mut fbb);
        let schema = fields.map(|fields| {
            let fields = fbb.create_vector(&fields);
            let mut schema = arrow_ipc::SchemaBuilder::new(&mut fbb);
            schema.add_endianness(endianness);
            schema.add_fields(fields);
            schema.finish().as_union_value()
        });
        let mut message = arrow_ipc::MessageBuilder::new(&mut fbb);
        message.add_version(arrow_ipc::MetadataVersion::V5);
        message.add_header_type(header);
        message.add_bodyLength(body_length);
        if let Some(schema) = schema {
            message.add_header(schema);
        }
        let root = message.finish();
        fbb.finish(root, None);
        fbb.finished_data().to_vec()
    }

    /// A one-column schema message with a single field of the given type.
    fn one_field_message(
        type_type: arrow_ipc::Type,
        build_type: impl FnOnce(&mut Fbb<'_>) -> Option<UnionOff>,
    ) -> Vec<u8> {
        craft_message(
            arrow_ipc::Endianness::Little,
            0,
            arrow_ipc::MessageHeader::Schema,
            |fbb| {
                let type_union = build_type(fbb);
                let field = craft_field(fbb, "x", type_type, type_union, None, None);
                Some(vec![field])
            },
        )
    }

    fn ree_of(values: DataType) -> DataType {
        DataType::RunEndEncoded(
            Arc::new(Field::new("run_ends", DataType::Int32, false)),
            Arc::new(Field::new("values", values, true)),
        )
    }

    fn map_with_value(value: Field) -> DataType {
        let entries = Field::new(
            "entries",
            DataType::Struct(Fields::from(vec![
                Field::new("keys", DataType::Utf8, false),
                value,
            ])),
            false,
        );
        DataType::Map(Arc::new(entries), false)
    }

    /// `levels` Maps whose values are `RunEndEncoded(Int32, <next Map>)`, ending in a
    /// `Dictionary(Int32, Utf8)` value field that carries field metadata.
    fn ree_map_chain(levels: usize) -> DataType {
        let leaf = Field::new(
            "values",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            true,
        )
        .with_metadata(md(&[("deepest", "yes")]));
        let mut dt = map_with_value(leaf);
        for _ in 1..levels {
            dt = map_with_value(Field::new("values", ree_of(dt), true));
        }
        dt
    }

    #[test]
    fn ree_map_chain_at_max_nesting_depth_round_trips() {
        let schema = single(ree_map_chain(MAX_NESTING_DEPTH));
        let format = arrow_schema_to_format(&schema).expect("worst-case depth is accepted");
        validate_arrow_schema_compat(&schema, &format).unwrap();
        let decoded = decode_arrow_schema_ipc(&encode_arrow_schema_ipc(&schema).unwrap()).unwrap();
        assert_eq!(decoded, schema);
        assert_eq!(arrow_schema_to_format(&decoded).unwrap(), format);
        validate_arrow_schema_compat(&decoded, &format).unwrap();

        // One level deeper is rejected, so the chain is exactly at the limit.
        let too_deep = single(ree_map_chain(MAX_NESTING_DEPTH + 1));
        assert!(arrow_schema_to_format(&too_deep).is_err());
    }

    #[test]
    fn ipc_round_trips_schema_at_physical_node_limit() {
        // Each column is a struct with 7 `RunEndEncoded(Int32, Utf8)` leaves: 8 physical nodes,
        // so 1,024 columns use exactly MAX_PHYSICAL_COLUMNS nodes.
        let column = |leaves: usize| {
            DataType::Struct(Fields::from(
                (0..leaves)
                    .map(|i| Field::new(format!("leaf{i}"), ree_of(DataType::Utf8), true))
                    .collect::<Vec<_>>(),
            ))
        };
        let schema = |last_leaves: usize| {
            Schema::new(
                (0..MAX_LOGICAL_COLUMNS)
                    .map(|i| {
                        let leaves = if i + 1 == MAX_LOGICAL_COLUMNS {
                            last_leaves
                        } else {
                            7
                        };
                        Field::new(format!("c{i}"), column(leaves), true)
                    })
                    .collect::<Vec<_>>(),
            )
        };

        let at_limit = schema(7);
        let format = arrow_schema_to_format(&at_limit).expect("at the node limit");
        assert_eq!(format.fields().len(), MAX_LOGICAL_COLUMNS);
        let decoded =
            decode_arrow_schema_ipc(&encode_arrow_schema_ipc(&at_limit).unwrap()).unwrap();
        assert_eq!(decoded, at_limit);
        assert_eq!(arrow_schema_to_format(&decoded).unwrap(), format);

        // One more leaf is one node over MAX_PHYSICAL_COLUMNS.
        assert!(matches!(
            arrow_schema_to_format(&schema(8)),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn arrow_schema_rejects_unsupported_and_malformed_ipc_without_panicking() {
        // Unsupported types are rejected with UnsupportedType, both ways.
        let unsupported = [
            DataType::Union(
                UnionFields::try_new(vec![0_i8], vec![Field::new("a", DataType::Int32, true)])
                    .unwrap(),
                UnionMode::Sparse,
            ),
            DataType::ListView(Arc::new(Field::new("item", DataType::Int32, true))),
            DataType::LargeListView(Arc::new(Field::new("item", DataType::Int32, true))),
            DataType::Dictionary(
                Box::new(DataType::Int8),
                Box::new(DataType::Dictionary(
                    Box::new(DataType::Int8),
                    Box::new(DataType::Utf8),
                )),
            ),
            DataType::RunEndEncoded(
                Arc::new(Field::new("run_ends", DataType::Int32, false)),
                Arc::new(Field::new(
                    "values",
                    DataType::Dictionary(Box::new(DataType::Int8), Box::new(DataType::Utf8)),
                    true,
                )),
            ),
        ];
        for dt in unsupported {
            let schema = single(dt);
            assert!(matches!(
                arrow_schema_to_format(&schema),
                Err(FormatError::UnsupportedType { .. })
            ));
            assert!(matches!(
                encode_arrow_schema_ipc(&schema),
                Err(FormatError::UnsupportedType { .. })
            ));
        }

        // Structural rejections.
        let duplicate = Schema::new(vec![
            Field::new("a", DataType::Int32, true),
            Field::new("a", DataType::Utf8, true),
        ]);
        assert!(matches!(
            arrow_schema_to_format(&duplicate),
            Err(FormatError::InvalidBatch { .. })
        ));
        assert!(matches!(
            arrow_schema_to_format(&single_named("", DataType::Int32)),
            Err(FormatError::InvalidBatch { .. })
        ));
        let invalid_types = [
            DataType::Decimal32(10, 0),
            DataType::Decimal32(5, -6),
            DataType::FixedSizeBinary(0),
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Int32, true)), 0),
            DataType::Time32(ArrowTimeUnit::Nanosecond),
            DataType::Timestamp(
                ArrowTimeUnit::Second,
                Some(Arc::from("x".repeat(257).as_str())),
            ),
        ];
        for dt in invalid_types {
            assert!(matches!(
                arrow_schema_to_format(&single(dt)),
                Err(FormatError::InvalidBatch { .. })
            ));
        }
        // Nesting: MAX_NESTING_DEPTH lists are fine, one more is not.
        let lists = |levels: usize| {
            let mut dt = DataType::Int32;
            for _ in 0..levels {
                dt = list_of(dt);
            }
            dt
        };
        assert!(arrow_schema_to_format(&single(lists(MAX_NESTING_DEPTH))).is_ok());
        assert!(matches!(
            arrow_schema_to_format(&single(lists(MAX_NESTING_DEPTH + 1))),
            Err(FormatError::InvalidBatch { .. })
        ));
        // Metadata limit, enforced on encode.
        let too_much_metadata: HashMap<String, String> = (0..=IPC_MAX_METADATA_ENTRIES)
            .map(|i| (format!("k{i}"), "v".to_owned()))
            .collect();
        let heavy = Schema::new(vec![
            Field::new("x", DataType::Int32, true).with_metadata(too_much_metadata),
        ]);
        assert!(matches!(
            encode_arrow_schema_ipc(&heavy),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // Malformed frames.
        assert!(matches!(
            decode_arrow_schema_ipc(&[]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_arrow_schema_ipc(&[0xFF, 0xFF, 0xFF, 0xFF, 1, 0, 0]),
            Err(FormatError::Corrupt { .. })
        ));
        let valid = encode_arrow_schema_ipc(&single(DataType::Int32)).unwrap();
        let mut wrong_marker = valid.clone();
        wrong_marker[0] = 0;
        assert!(matches!(
            decode_arrow_schema_ipc(&wrong_marker),
            Err(FormatError::Corrupt { .. })
        ));
        let mut negative = valid.clone();
        negative[4..8].copy_from_slice(&(-8_i32).to_le_bytes());
        assert!(matches!(
            decode_arrow_schema_ipc(&negative),
            Err(FormatError::Corrupt { .. })
        ));
        let mut length_off = valid.clone();
        let len = i32::from_le_bytes(length_off[4..8].try_into().unwrap());
        length_off[4..8].copy_from_slice(&(len + 8).to_le_bytes());
        assert!(matches!(
            decode_arrow_schema_ipc(&length_off),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_arrow_schema_ipc(&vec![0_u8; MAX_ARROW_SCHEMA_BYTES + 1]),
            Err(FormatError::BoundsExceeded { .. })
        ));
        // Truncated and random bodies fail closed without panicking.
        let truncated = frame(&valid[8..valid.len() - 8]);
        let err = decode_arrow_schema_ipc(&truncated).unwrap_err();
        assert!(err.is_corrupt());
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..64 {
            let body: Vec<u8> = (0..96)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    (state >> 33) as u8
                })
                .collect();
            let err = decode_arrow_schema_ipc(&frame(&body)).unwrap_err();
            assert!(err.is_corrupt());
        }

        // Crafted messages: each must be rejected with a typed error.
        let not_schema = craft_message(
            arrow_ipc::Endianness::Little,
            0,
            arrow_ipc::MessageHeader::NONE,
            |_| None,
        );
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&not_schema)),
            Err(FormatError::Corrupt { .. })
        ));
        let with_body = craft_message(
            arrow_ipc::Endianness::Little,
            8,
            arrow_ipc::MessageHeader::Schema,
            |fbb| {
                let null = null_union(fbb);
                Some(vec![craft_field(
                    fbb,
                    "x",
                    arrow_ipc::Type::Null,
                    Some(null),
                    None,
                    None,
                )])
            },
        );
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&with_body)),
            Err(FormatError::Corrupt { .. })
        ));
        let big_endian = craft_message(
            arrow_ipc::Endianness::Big,
            0,
            arrow_ipc::MessageHeader::Schema,
            |fbb| {
                let null = null_union(fbb);
                Some(vec![craft_field(
                    fbb,
                    "x",
                    arrow_ipc::Type::Null,
                    Some(null),
                    None,
                    None,
                )])
            },
        );
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&big_endian)),
            Err(FormatError::Corrupt { .. })
        ));
        // Missing type table, unknown type discriminant, wrong and missing child counts.
        let missing_type = one_field_message(arrow_ipc::Type::Int, |_| None);
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&missing_type)),
            Err(FormatError::Corrupt { .. })
        ));
        let unknown_type = one_field_message(arrow_ipc::Type(99), |fbb| Some(null_union(fbb)));
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&unknown_type)),
            Err(FormatError::Corrupt { .. })
        ));
        let missing_child = one_field_message(arrow_ipc::Type::List, |fbb| Some(list_union(fbb)));
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&missing_child)),
            Err(FormatError::Corrupt { .. })
        ));
        let two_children = craft_message(
            arrow_ipc::Endianness::Little,
            0,
            arrow_ipc::MessageHeader::Schema,
            |fbb| {
                let list = list_union(fbb);
                let null_union_a = null_union(fbb);
                let null_a = craft_field(
                    fbb,
                    "a",
                    arrow_ipc::Type::Null,
                    Some(null_union_a),
                    None,
                    None,
                );
                let null_union_b = null_union(fbb);
                let null_b = craft_field(
                    fbb,
                    "b",
                    arrow_ipc::Type::Null,
                    Some(null_union_b),
                    None,
                    None,
                );
                let list_field = craft_field(
                    fbb,
                    "x",
                    arrow_ipc::Type::List,
                    Some(list),
                    Some(vec![null_a, null_b]),
                    None,
                );
                Some(vec![list_field])
            },
        );
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&two_children)),
            Err(FormatError::Corrupt { .. })
        ));
        // An unknown DictionaryKind is rejected.
        let bad_kind = craft_message(
            arrow_ipc::Endianness::Little,
            0,
            arrow_ipc::MessageHeader::Schema,
            |fbb| {
                let utf8 = arrow_ipc::Utf8Builder::new(fbb).finish().as_union_value();
                let index = {
                    let mut int = arrow_ipc::IntBuilder::new(fbb);
                    int.add_bitWidth(8);
                    int.add_is_signed(true);
                    int.finish()
                };
                let mut dict = arrow_ipc::DictionaryEncodingBuilder::new(fbb);
                dict.add_id(1);
                dict.add_indexType(index);
                dict.add_dictionaryKind(arrow_ipc::DictionaryKind(7));
                let dict = dict.finish();
                Some(vec![craft_field(
                    fbb,
                    "x",
                    arrow_ipc::Type::Utf8,
                    Some(utf8),
                    None,
                    Some(dict),
                )])
            },
        );
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&bad_kind)),
            Err(FormatError::Corrupt { .. })
        ));
        // A raw empty timezone normalizes to a naive timestamp.
        let empty_timezone = one_field_message(arrow_ipc::Type::Timestamp, |fbb| {
            Some(timestamp_union(fbb, ""))
        });
        let normalized = decode_arrow_schema_ipc(&frame(&empty_timezone)).unwrap();
        assert_eq!(
            normalized.field(0).data_type(),
            &DataType::Timestamp(ArrowTimeUnit::Millisecond, None)
        );
        // A DAG that reuses one Struct table at every level expands past every bound.
        let dag = craft_message(
            arrow_ipc::Endianness::Little,
            0,
            arrow_ipc::MessageHeader::Schema,
            |fbb| {
                let leaf_union = null_union(fbb);
                let mut child = craft_field(
                    fbb,
                    "leaf",
                    arrow_ipc::Type::Null,
                    Some(leaf_union),
                    None,
                    None,
                );
                for _ in 0..20 {
                    let union = struct_union(fbb);
                    child = craft_field(
                        fbb,
                        "level",
                        arrow_ipc::Type::Struct_,
                        Some(union),
                        Some(vec![child, child]),
                        None,
                    );
                }
                Some(vec![child])
            },
        );
        assert!(matches!(
            decode_arrow_schema_ipc(&frame(&dag)),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    fn single_named(name: &str, dt: DataType) -> Schema {
        Schema::new(vec![Field::new(name, dt, true)])
    }

    fn projection_schema() -> Schema {
        let role = Field::new("role", DataType::Utf8, false).with_metadata(md(&[("k", "v")]));
        let tool_call = Field::new(
            "item",
            DataType::Struct(Fields::from(vec![
                Field::new("id", DataType::Utf8, true),
                Field::new("args", DataType::Utf8, true),
            ])),
            true,
        );
        let message = Field::new(
            "item",
            DataType::Struct(Fields::from(vec![
                role,
                Field::new("content", DataType::Utf8View, true),
                Field::new("tool_calls", DataType::List(Arc::new(tool_call)), true),
            ])),
            false,
        );
        let attrs = DataType::Struct(Fields::from(vec![
            Field::new("http.status_code", DataType::Int32, true),
            Field::new(
                "http",
                DataType::Struct(Fields::from(vec![Field::new(
                    "method",
                    DataType::Utf8,
                    true,
                )])),
                true,
            ),
        ]));
        let dict_struct = DataType::Dictionary(
            Box::new(DataType::Int8),
            Box::new(DataType::Struct(Fields::from(vec![
                Field::new("a", DataType::Int32, true),
                Field::new("b", DataType::Int32, true),
            ]))),
        );
        let ree_struct = DataType::RunEndEncoded(
            Arc::new(Field::new("run_ends", DataType::Int32, false)),
            Arc::new(Field::new(
                "values",
                DataType::Struct(Fields::from(vec![
                    Field::new("x", DataType::Int32, true),
                    Field::new("y", DataType::Utf8, true),
                ])),
                true,
            )),
        );
        Schema::new_with_metadata(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("messages", DataType::List(Arc::new(message)), true),
                Field::new("attrs", attrs, true),
                Field::new("dict_struct", dict_struct, true).with_dict_is_ordered(true),
                Field::new("ree_struct", ree_struct, false),
            ],
            md(&[("origin", "projection")]),
        )
    }

    fn paths(column: &str, selected: &[&str]) -> HashMap<String, Vec<String>> {
        HashMap::from([(
            column.to_owned(),
            selected.iter().map(|s| (*s).to_owned()).collect(),
        )])
    }

    fn child_names(fields: &Fields) -> Vec<&str> {
        fields.iter().map(|f| f.name().as_str()).collect()
    }

    #[test]
    fn ipc_child_arity_is_checked_before_children_are_decoded() {
        // Each parent has children that would decode fine on their own, so only the arity
        // check can reject the parent, and it must do so with its own reason.
        let list = "arrow_schema_ipc list must have exactly one child";
        let ree = "arrow_schema_ipc run-end encoded must have exactly two children";
        let cases = [
            (arrow_ipc::Type::List, 2, list),
            (arrow_ipc::Type::List, 0, list),
            (arrow_ipc::Type::RunEndEncoded, 1, ree),
            (arrow_ipc::Type::RunEndEncoded, 3, ree),
        ];
        for (type_type, count, reason) in cases {
            let message = craft_message(
                arrow_ipc::Endianness::Little,
                0,
                arrow_ipc::MessageHeader::Schema,
                |fbb| {
                    let union = match type_type {
                        arrow_ipc::Type::List => Some(list_union(fbb)),
                        _ => Some(
                            arrow_ipc::RunEndEncodedBuilder::new(fbb)
                                .finish()
                                .as_union_value(),
                        ),
                    };
                    let children: Vec<_> = (0..count)
                        .map(|i| {
                            let null = null_union(fbb);
                            craft_field(
                                fbb,
                                &format!("c{i}"),
                                arrow_ipc::Type::Null,
                                Some(null),
                                None,
                                None,
                            )
                        })
                        .collect();
                    let parent = craft_field(fbb, "x", type_type, union, Some(children), None);
                    Some(vec![parent])
                },
            );
            assert!(
                matches!(
                    decode_arrow_schema_ipc(&frame(&message)),
                    Err(FormatError::Corrupt { reason: r }) if r == reason
                ),
                "{type_type:?} with {count} children"
            );
        }
    }

    #[test]
    fn project_none_rejects_more_than_max_logical_columns() {
        let schema = Schema::new(
            (0..=MAX_LOGICAL_COLUMNS)
                .map(|i| Field::new(format!("c{i}"), DataType::Int32, true))
                .collect::<Vec<_>>(),
        );
        assert!(matches!(
            project_arrow_schema(&schema, None, &HashMap::new()),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn project_arrow_schema_projection_and_field_paths() {
        let schema = projection_schema();
        let none = HashMap::new();

        // Projection: None keeps all, Some(&[]) is empty, order is respected, OOB is rejected.
        let all = project_arrow_schema(&schema, None, &none).unwrap();
        assert_eq!(all.as_ref(), &schema);
        assert!(
            project_arrow_schema(&schema, Some(&[]), &none)
                .unwrap()
                .fields()
                .is_empty()
        );
        let reordered = project_arrow_schema(&schema, Some(&[2, 0]), &none).unwrap();
        assert_eq!(child_names(reordered.fields()), ["attrs", "id"]);
        assert!(matches!(
            project_arrow_schema(&schema, Some(&[99]), &none),
            Err(FormatError::InvalidBatch { .. })
        ));

        // List<Struct> pruning keeps Utf8View, field metadata and nullability.
        let pruned = project_arrow_schema(
            &schema,
            Some(&[1]),
            &paths("messages", &["role", "content"]),
        )
        .unwrap();
        let DataType::List(item) = pruned.field(0).data_type() else {
            panic!("messages must stay a list");
        };
        assert!(!item.is_nullable());
        let DataType::Struct(children) = item.data_type() else {
            panic!("list item must stay a struct");
        };
        assert_eq!(child_names(children), ["role", "content"]);
        assert_eq!(children[0].metadata(), &md(&[("k", "v")]));
        assert!(!children[0].is_nullable());
        assert_eq!(children[1].data_type(), &DataType::Utf8View);
        assert!(children[1].is_nullable());

        // Overlapping valid paths keep the whole selected child.
        let overlap = project_arrow_schema(
            &schema,
            Some(&[1]),
            &paths("messages", &["tool_calls", "tool_calls.id"]),
        )
        .unwrap();
        let DataType::List(item) = overlap.field(0).data_type() else {
            panic!("messages must stay a list");
        };
        let DataType::Struct(children) = item.data_type() else {
            panic!("list item must stay a struct");
        };
        assert_eq!(child_names(children), ["tool_calls"]);
        let DataType::List(calls) = children[0].data_type() else {
            panic!("tool_calls must stay a list");
        };
        let DataType::Struct(call_fields) = calls.data_type() else {
            panic!("tool_calls item must stay a struct");
        };
        assert_eq!(child_names(call_fields), ["id", "args"]);

        // Overlapping invalid paths fail closed.
        assert!(matches!(
            project_arrow_schema(
                &schema,
                Some(&[1]),
                &paths("messages", &["tool_calls", "tool_calls.missing"])
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));

        // Dotted child names: an exact name wins, and a prefix backtracks to a struct child.
        let exact =
            project_arrow_schema(&schema, Some(&[2]), &paths("attrs", &["http.status_code"]))
                .unwrap();
        let DataType::Struct(attrs) = exact.field(0).data_type() else {
            panic!("attrs must stay a struct");
        };
        assert_eq!(child_names(attrs), ["http.status_code"]);
        let backtracked =
            project_arrow_schema(&schema, Some(&[2]), &paths("attrs", &["http.method"])).unwrap();
        let DataType::Struct(attrs) = backtracked.field(0).data_type() else {
            panic!("attrs must stay a struct");
        };
        assert_eq!(child_names(attrs), ["http"]);
        let DataType::Struct(http) = attrs[0].data_type() else {
            panic!("http must stay a struct");
        };
        assert_eq!(child_names(http), ["method"]);

        // Dictionary-wrapped struct keeps its wrapper and dict_is_ordered.
        let dict =
            project_arrow_schema(&schema, Some(&[3]), &paths("dict_struct", &["a"])).unwrap();
        let field = dict.field(0);
        assert_eq!(field.dict_is_ordered(), Some(true));
        let DataType::Dictionary(key, value) = field.data_type() else {
            panic!("dict_struct must stay dictionary-encoded");
        };
        assert_eq!(key.as_ref(), &DataType::Int8);
        let DataType::Struct(fields) = value.as_ref() else {
            panic!("dictionary value must stay a struct");
        };
        assert_eq!(child_names(fields), ["a"]);

        // Run-end-encoded struct keeps run-end and value nullability.
        let ree = project_arrow_schema(&schema, Some(&[4]), &paths("ree_struct", &["x"])).unwrap();
        let DataType::RunEndEncoded(run_ends, values) = ree.field(0).data_type() else {
            panic!("ree_struct must stay run-end encoded");
        };
        assert!(!run_ends.is_nullable());
        assert!(values.is_nullable());
        let DataType::Struct(fields) = values.data_type() else {
            panic!("run values must stay a struct");
        };
        assert_eq!(child_names(fields), ["x"]);

        // Paths on a column excluded by the projection are still validated.
        assert!(matches!(
            project_arrow_schema(&schema, Some(&[0]), &paths("messages", &["missing"])),
            Err(FormatError::SchemaMismatch { .. })
        ));
        // Invalid column, invalid nested path, empty path, empty path list, non-struct column.
        assert!(matches!(
            project_arrow_schema(&schema, None, &paths("nope", &["a"])),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(matches!(
            project_arrow_schema(&schema, None, &paths("messages", &["tool_calls.nope"])),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(matches!(
            project_arrow_schema(&schema, None, &paths("messages", &[""])),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(matches!(
            project_arrow_schema(
                &schema,
                None,
                &HashMap::from([("messages".to_owned(), Vec::new())])
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(matches!(
            project_arrow_schema(&schema, None, &paths("id", &["x"])),
            Err(FormatError::SchemaMismatch { .. })
        ));
    }
}
