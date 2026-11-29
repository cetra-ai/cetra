//! Complete text dumps of the plan types.
//!
//! The `Debug` of the plan types hides values, so the oracle never uses it. Every `match` below
//! names every variant and binds every field, so a field added upstream breaks this file.

use std::collections::BTreeMap;
use std::fmt::{Debug, Display, Write};

use cetra_column::types::{EventItem, Field, Interval, LinkItem, ScalarValue, Schema};
use cetra_query::exec::hash_agg::{AggExpr, AggFunc};
use cetra_query::exec::sort_key::SortKey;
use cetra_query::exec::sort_window::{FrameBound, WindowFunc, WindowSpec};
use cetra_query::exec::source::{IdLookupHint, MapProjection, SubstringHint, TimeRangeHint};
use cetra_query::ir::Expr;
use cetra_query::sql::LogicalPlan;

use crate::fnv::fnv1a64;

/// Appends formatted text to `$out`; writing to a `String` cannot fail.
macro_rules! put {
    ($out:expr, $($arg:tt)*) => {{
        let _ = write!($out, $($arg)*);
    }};
}

/// The whole logical plan: one node per line, children indented two spaces deeper.
pub fn dump_plan(plan: &LogicalPlan) -> String {
    let mut out = String::new();
    write_plan(&mut out, plan, 0);
    out
}

/// One expression on one line.
pub fn dump_expr(expr: &Expr) -> String {
    let mut out = String::new();
    write_expr(&mut out, expr);
    out
}

/// One scalar on one line.
pub fn dump_scalar(value: &ScalarValue) -> String {
    let mut out = String::new();
    write_scalar(&mut out, value);
    out
}

/// One schema on one line.
pub fn dump_schema(schema: &Schema) -> String {
    let mut out = String::new();
    write_schema(&mut out, schema);
    out
}

// ---------------------------------------------------------------------------
// Shape helpers (rule R7): `(Name field=value ...)`, tuple fields are `0=`, `1=`.
// ---------------------------------------------------------------------------

/// `(name` + the fields written by `fields` + `)`.
fn node(out: &mut String, name: &str, fields: impl FnOnce(&mut String)) {
    put!(out, "({name}");
    fields(out);
    put!(out, ")");
}

/// ` name=` + the value written by `write`.
fn field(out: &mut String, name: &str, write: impl FnOnce(&mut String)) {
    put!(out, " {name}=");
    write(out);
}

/// A tuple variant: `(name 0=value)`.
fn tuple(out: &mut String, name: &str, write: impl FnOnce(&mut String)) {
    node(out, name, |out| field(out, "0", write));
}

/// `[a, b, c]`, or `[]` when empty.
fn write_list<T>(out: &mut String, items: &[T], write: impl Fn(&mut String, &T)) {
    out.push('[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        write(out, item);
    }
    out.push(']');
}

/// `none`, or `some(value)`.
fn write_option<T>(out: &mut String, value: Option<&T>, write: impl Fn(&mut String, &T)) {
    match value {
        None => out.push_str("none"),
        Some(inner) => {
            out.push_str("some(");
            write(out, inner);
            out.push(')');
        }
    }
}

/// A Rust tuple: `<a, b>`.
fn write_pair<A, B>(
    out: &mut String,
    left: &A,
    right: &B,
    write_left: impl Fn(&mut String, &A),
    write_right: impl Fn(&mut String, &B),
) {
    out.push('<');
    write_left(out, left);
    out.push_str(", ");
    write_right(out, right);
    out.push('>');
}

/// Rule R5: any integer or `bool`, with `{}`.
fn write_display<T: Display + ?Sized>(out: &mut String, value: &T) {
    put!(out, "{value}");
}

/// Rule R2 and R6: `{:?}` (strings, chars and plain enums).
fn write_debug<T: Debug + ?Sized>(out: &mut String, value: &T) {
    put!(out, "{value:?}");
}

/// Rule R3: lowercase hex, two digits per byte, prefixed with `x`.
fn write_hex(out: &mut String, bytes: &[u8]) {
    out.push('x');
    for byte in bytes {
        put!(out, "{byte:02x}");
    }
}

/// Rule R4: `{:?}` then `#` and the bit pattern as 16 hex digits.
fn write_f64(out: &mut String, value: &f64) {
    put!(out, "{value:?}#{:016x}", value.to_bits());
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

fn write_schema(out: &mut String, schema: &Schema) {
    out.push('[');
    for (index, field_def) in schema.fields().iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&dump_field(field_def));
    }
    out.push(']');
}

/// One field on one line, as `dump_schema` writes each field of a schema.
pub fn dump_field(field: &Field) -> String {
    let Field {
        name,
        data_type,
        nullable,
    } = field;
    format!("(Field name={name:?} type={data_type:?} nullable={nullable})")
}

// ---------------------------------------------------------------------------
// Scalars and their items
// ---------------------------------------------------------------------------

fn write_scalar(out: &mut String, scalar: &ScalarValue) {
    match scalar {
        ScalarValue::Null(data_type) => tuple(out, "Null", |out| write_debug(out, data_type)),
        ScalarValue::Bool(v) => tuple(out, "Bool", |out| write_display(out, v)),
        ScalarValue::I64(v) => tuple(out, "I64", |out| write_display(out, v)),
        ScalarValue::F64(v) => tuple(out, "F64", |out| write_f64(out, v)),
        ScalarValue::Decimal128 {
            value,
            precision,
            scale,
        } => node(out, "Decimal128", |out| {
            field(out, "value", |out| write_display(out, value));
            field(out, "precision", |out| write_display(out, precision));
            field(out, "scale", |out| write_display(out, scale));
        }),
        ScalarValue::TimestampNs { value, utc } => node(out, "TimestampNs", |out| {
            field(out, "value", |out| write_display(out, value));
            field(out, "utc", |out| write_display(out, utc));
        }),
        ScalarValue::Date(v) => tuple(out, "Date", |out| write_display(out, v)),
        ScalarValue::Interval(interval) => tuple(out, "Interval", |out| {
            write_interval(out, interval);
        }),
        ScalarValue::Utf8(v) => tuple(out, "Utf8", |out| write_debug(out, v)),
        ScalarValue::Binary(v) => tuple(out, "Binary", |out| write_hex(out, v)),
        ScalarValue::FixedBytes8(v) => tuple(out, "FixedBytes8", |out| write_hex(out, v)),
        ScalarValue::FixedBytes16(v) => tuple(out, "FixedBytes16", |out| write_hex(out, v)),
        ScalarValue::List { item_type, values } => node(out, "List", |out| {
            field(out, "item_type", |out| write_debug(out, item_type));
            field(out, "values", |out| {
                write_list(out, values.as_slice(), write_scalar);
            });
        }),
        ScalarValue::MapUtf8(entries) => tuple(out, "MapUtf8", |out| {
            write_list(out, entries.as_slice(), write_map_entry);
        }),
        ScalarValue::Events(items) => tuple(out, "Events", |out| {
            write_list(out, items.as_slice(), write_event);
        }),
        ScalarValue::Links(items) => tuple(out, "Links", |out| {
            write_list(out, items.as_slice(), write_link);
        }),
    }
}

fn write_interval(out: &mut String, interval: &Interval) {
    let Interval {
        months,
        days,
        nanos,
    } = interval;
    node(out, "Interval", |out| {
        field(out, "months", |out| write_display(out, months));
        field(out, "days", |out| write_display(out, days));
        field(out, "nanos", |out| write_display(out, nanos));
    });
}

fn write_map_entry(out: &mut String, entry: &(String, Option<String>)) {
    let (key, value) = entry;
    write_pair(out, key, value, write_debug, |out, value| {
        write_option(out, value.as_ref(), write_debug);
    });
}

fn write_event(out: &mut String, item: &EventItem) {
    let EventItem {
        time,
        name,
        attributes,
    } = item;
    node(out, "EventItem", |out| {
        field(out, "time", |out| write_display(out, time));
        field(out, "name", |out| write_debug(out, name));
        field(out, "attributes", |out| {
            write_option(out, attributes.as_ref(), write_debug);
        });
    });
}

fn write_link(out: &mut String, item: &LinkItem) {
    let LinkItem {
        trace_id,
        span_id,
        attributes,
    } = item;
    node(out, "LinkItem", |out| {
        field(out, "trace_id", |out| write_hex(out, trace_id));
        field(out, "span_id", |out| write_hex(out, span_id));
        field(out, "attributes", |out| {
            write_option(out, attributes.as_ref(), write_debug);
        });
    });
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

fn write_expr(out: &mut String, expr: &Expr) {
    match expr {
        Expr::Column {
            index,
            name,
            data_type,
        } => node(out, "Column", |out| {
            field(out, "index", |out| write_display(out, index));
            field(out, "name", |out| write_debug(out, name));
            field(out, "data_type", |out| write_debug(out, data_type));
        }),
        Expr::Literal(scalar) => tuple(out, "Literal", |out| write_scalar(out, scalar)),
        Expr::Unary {
            op,
            expr,
            data_type,
        } => node(out, "Unary", |out| {
            field(out, "op", |out| write_debug(out, op));
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "data_type", |out| write_debug(out, data_type));
        }),
        Expr::Binary {
            left,
            op,
            right,
            data_type,
        } => node(out, "Binary", |out| {
            field(out, "left", |out| write_expr(out, left));
            field(out, "op", |out| write_debug(out, op));
            field(out, "right", |out| write_expr(out, right));
            field(out, "data_type", |out| write_debug(out, data_type));
        }),
        Expr::Cast { expr, target, mode } => node(out, "Cast", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "target", |out| write_debug(out, target));
            field(out, "mode", |out| write_debug(out, mode));
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => node(out, "Between", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "low", |out| write_expr(out, low));
            field(out, "high", |out| write_expr(out, high));
            field(out, "negated", |out| write_display(out, negated));
        }),
        Expr::InList {
            expr,
            list,
            negated,
            redacted,
        } => node(out, "InList", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "list", |out| {
                write_list(out, list.as_slice(), write_expr);
            });
            field(out, "negated", |out| write_display(out, negated));
            field(out, "redacted", |out| write_display(out, redacted));
        }),
        Expr::Like {
            expr,
            pattern,
            escape,
            case_insensitive,
            negated,
        } => node(out, "Like", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "pattern", |out| write_expr(out, pattern));
            field(out, "escape", |out| {
                write_option(out, escape.as_ref(), write_debug);
            });
            field(out, "case_insensitive", |out| {
                write_display(out, case_insensitive);
            });
            field(out, "negated", |out| write_display(out, negated));
        }),
        Expr::Case {
            operand,
            when_then,
            else_expr,
            data_type,
        } => node(out, "Case", |out| {
            field(out, "operand", |out| {
                write_option(out, operand.as_deref(), write_expr);
            });
            field(out, "when_then", |out| {
                write_list(out, when_then.as_slice(), write_when_then);
            });
            field(out, "else_expr", |out| {
                write_option(out, else_expr.as_deref(), write_expr);
            });
            field(out, "data_type", |out| write_debug(out, data_type));
        }),
        Expr::MapIndex { map, key } => node(out, "MapIndex", |out| {
            field(out, "map", |out| write_expr(out, map));
            field(out, "key", |out| write_expr(out, key));
        }),
        Expr::MakeArray { elems, item_type } => node(out, "MakeArray", |out| {
            field(out, "elems", |out| {
                write_list(out, elems.as_slice(), write_expr);
            });
            field(out, "item_type", |out| write_debug(out, item_type));
        }),
        Expr::Call {
            func,
            args,
            data_type,
        } => node(out, "Call", |out| {
            field(out, "func", |out| write_debug(out, func));
            field(out, "args", |out| {
                write_list(out, args.as_slice(), write_expr);
            });
            field(out, "data_type", |out| write_debug(out, data_type));
        }),
    }
}

fn write_when_then(out: &mut String, pair: &(Expr, Expr)) {
    let (condition, result) = pair;
    write_pair(out, condition, result, write_expr, write_expr);
}

// ---------------------------------------------------------------------------
// Aggregates, sort keys and window functions
// ---------------------------------------------------------------------------

fn write_agg_expr(out: &mut String, agg: &AggExpr) {
    let AggExpr {
        func,
        filter,
        output_name,
    } = agg;
    node(out, "AggExpr", |out| {
        field(out, "func", |out| write_agg_func(out, func));
        field(out, "filter", |out| {
            write_option(out, filter.as_ref(), write_expr);
        });
        field(out, "output_name", |out| write_debug(out, output_name));
    });
}

fn write_agg_func(out: &mut String, func: &AggFunc) {
    match func {
        AggFunc::CountStar => put!(out, "(CountStar)"),
        AggFunc::Count(expr) => tuple(out, "Count", |out| write_expr(out, expr)),
        AggFunc::CountDistinct(expr) => tuple(out, "CountDistinct", |out| write_expr(out, expr)),
        AggFunc::Sum(expr) => tuple(out, "Sum", |out| write_expr(out, expr)),
        AggFunc::SumCostDecimal(expr) => tuple(out, "SumCostDecimal", |out| write_expr(out, expr)),
        AggFunc::Avg(expr) => tuple(out, "Avg", |out| write_expr(out, expr)),
        AggFunc::Min(expr) => tuple(out, "Min", |out| write_expr(out, expr)),
        AggFunc::Max(expr) => tuple(out, "Max", |out| write_expr(out, expr)),
        AggFunc::BoolOr(expr) => tuple(out, "BoolOr", |out| write_expr(out, expr)),
        AggFunc::BoolAnd(expr) => tuple(out, "BoolAnd", |out| write_expr(out, expr)),
        AggFunc::ApproxPercentileCont { expr, quantile } => {
            node(out, "ApproxPercentileCont", |out| {
                field(out, "expr", |out| write_expr(out, expr));
                field(out, "quantile", |out| write_f64(out, quantile));
            });
        }
        AggFunc::PercentileCont { expr, quantile } => node(out, "PercentileCont", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "quantile", |out| write_f64(out, quantile));
        }),
        AggFunc::ArrayAgg { expr, distinct } => node(out, "ArrayAgg", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "distinct", |out| write_display(out, distinct));
        }),
        AggFunc::FirstNonNullByOrder { value, order_by } => {
            node(out, "FirstNonNullByOrder", |out| {
                field(out, "value", |out| write_expr(out, value));
                field(out, "order_by", |out| {
                    write_list(out, order_by.as_slice(), write_sort_key);
                });
            });
        }
        AggFunc::FirstByOrder { value, order_by } => node(out, "FirstByOrder", |out| {
            field(out, "value", |out| write_expr(out, value));
            field(out, "order_by", |out| {
                write_list(out, order_by.as_slice(), write_sort_key);
            });
        }),
        AggFunc::TagUnion(expr) => tuple(out, "TagUnion", |out| write_expr(out, expr)),
    }
}

fn write_sort_key(out: &mut String, key: &SortKey) {
    let SortKey {
        expr,
        descending,
        nulls_first,
    } = key;
    node(out, "SortKey", |out| {
        field(out, "expr", |out| write_expr(out, expr));
        field(out, "descending", |out| write_display(out, descending));
        field(out, "nulls_first", |out| write_display(out, nulls_first));
    });
}

fn write_window_spec(out: &mut String, spec: &WindowSpec) {
    let WindowSpec {
        partition_by,
        order_by,
        frame,
        func,
        output_name,
    } = spec;
    node(out, "WindowSpec", |out| {
        field(out, "partition_by", |out| {
            write_list(out, partition_by.as_slice(), write_expr);
        });
        field(out, "order_by", |out| {
            write_list(out, order_by.as_slice(), write_sort_key);
        });
        field(out, "frame", |out| {
            write_option(
                out,
                frame.as_ref(),
                |out, bounds: &(FrameBound, FrameBound)| {
                    let (start, end) = bounds;
                    write_pair(out, start, end, write_debug, write_debug);
                },
            );
        });
        field(out, "func", |out| write_window_func(out, func));
        field(out, "output_name", |out| write_debug(out, output_name));
    });
}

fn write_window_func(out: &mut String, func: &WindowFunc) {
    match func {
        WindowFunc::RowNumber => put!(out, "(RowNumber)"),
        WindowFunc::Rank => put!(out, "(Rank)"),
        WindowFunc::DenseRank => put!(out, "(DenseRank)"),
        WindowFunc::Lag {
            expr,
            offset,
            default,
        } => node(out, "Lag", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "offset", |out| write_display(out, offset));
            field(out, "default", |out| {
                write_option(out, default.as_ref(), write_expr);
            });
        }),
        WindowFunc::Lead {
            expr,
            offset,
            default,
        } => node(out, "Lead", |out| {
            field(out, "expr", |out| write_expr(out, expr));
            field(out, "offset", |out| write_display(out, offset));
            field(out, "default", |out| {
                write_option(out, default.as_ref(), write_expr);
            });
        }),
        WindowFunc::FirstValue(expr) => tuple(out, "FirstValue", |out| write_expr(out, expr)),
        WindowFunc::LastValue(expr) => tuple(out, "LastValue", |out| write_expr(out, expr)),
        WindowFunc::Sum(expr) => tuple(out, "Sum", |out| write_expr(out, expr)),
        WindowFunc::Count(expr) => tuple(out, "Count", |out| {
            write_option(out, expr.as_ref(), write_expr);
        }),
        WindowFunc::Avg(expr) => tuple(out, "Avg", |out| write_expr(out, expr)),
        WindowFunc::Min(expr) => tuple(out, "Min", |out| write_expr(out, expr)),
        WindowFunc::Max(expr) => tuple(out, "Max", |out| write_expr(out, expr)),
    }
}

// ---------------------------------------------------------------------------
// Scan hints
// ---------------------------------------------------------------------------

fn write_time_range(out: &mut String, hint: &TimeRangeHint) {
    let TimeRangeHint {
        min_ns,
        max_ns,
        around_ns,
    } = hint;
    node(out, "TimeRangeHint", |out| {
        field(out, "min_ns", |out| {
            write_option(out, min_ns.as_ref(), write_display);
        });
        field(out, "max_ns", |out| {
            write_option(out, max_ns.as_ref(), write_display);
        });
        field(out, "around_ns", |out| {
            write_option(out, around_ns.as_ref(), write_display);
        });
    });
}

fn write_id_lookup(out: &mut String, hint: &IdLookupHint) {
    match hint {
        IdLookupHint::Fixed16 { column, values } => node(out, "Fixed16", |out| {
            field(out, "column", |out| write_debug(out, column));
            field(out, "values", |out| {
                write_list(out, values.as_slice(), |out, id: &[u8; 16]| {
                    write_hex(out, id);
                });
            });
        }),
        IdLookupHint::Fixed8 { column, values } => node(out, "Fixed8", |out| {
            field(out, "column", |out| write_debug(out, column));
            field(out, "values", |out| {
                write_list(out, values.as_slice(), |out, id: &[u8; 8]| {
                    write_hex(out, id);
                });
            });
        }),
        IdLookupHint::Utf8 { column, values } => node(out, "Utf8", |out| {
            field(out, "column", |out| write_debug(out, column));
            field(out, "values", |out| {
                write_list(out, values.as_slice(), write_debug);
            });
        }),
    }
}

fn write_substring(out: &mut String, hint: &SubstringHint) {
    let SubstringHint {
        column,
        needle,
        case_insensitive,
    } = hint;
    node(out, "SubstringHint", |out| {
        field(out, "column", |out| write_debug(out, column));
        field(out, "needle", |out| write_debug(out, needle));
        field(out, "case_insensitive", |out| {
            write_display(out, case_insensitive);
        });
    });
}

/// `map_projections` in the map's own key order, as R8 tuples.
fn write_map_projections(out: &mut String, projections: &BTreeMap<String, MapProjection>) {
    out.push('[');
    for (index, (key, projection)) in projections.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        write_pair(out, key, projection, write_debug, write_debug);
    }
    out.push(']');
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

/// Writes one plan node on its own line at `depth`, then its children one level deeper.
fn write_plan(out: &mut String, plan: &LogicalPlan, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
    let children = write_plan_node(out, plan);
    out.push('\n');
    for child in children {
        write_plan(out, child, depth + 1);
    }
}

/// Writes the `(Variant ...)` text of one node, without its children, and returns the children in
/// declaration order.
fn write_plan_node<'a>(out: &mut String, plan: &'a LogicalPlan) -> Vec<&'a LogicalPlan> {
    match plan {
        LogicalPlan::Scan {
            table,
            kind,
            full_schema,
            projection,
            filters,
            time_range,
            id_lookups,
            substrings,
            map_projections,
            limit,
            schema,
        } => {
            // The full raw schema is fixed by the catalog and repeated in every scan: hash it.
            let full_hash = fnv1a64(dump_schema(full_schema).as_bytes());
            let full_len = full_schema.len();
            node(out, "Scan", |out| {
                field(out, "table", |out| write_debug(out, table));
                field(out, "kind", |out| write_debug(out, kind));
                field(out, "full_schema", |out| {
                    put!(out, "#{full_hash:016x}/{full_len}");
                });
                field(out, "projection", |out| {
                    write_option(out, projection.as_ref(), |out, columns: &Vec<usize>| {
                        write_list(out, columns.as_slice(), write_display);
                    });
                });
                field(out, "filters", |out| {
                    write_list(out, filters.as_slice(), write_expr);
                });
                field(out, "time_range", |out| write_time_range(out, time_range));
                field(out, "id_lookups", |out| {
                    write_list(out, id_lookups.as_slice(), write_id_lookup);
                });
                field(out, "substrings", |out| {
                    write_list(
                        out,
                        substrings.as_slice(),
                        |out, group: &Vec<SubstringHint>| {
                            write_list(out, group.as_slice(), write_substring);
                        },
                    );
                });
                field(out, "map_projections", |out| {
                    write_map_projections(out, map_projections);
                });
                field(out, "limit", |out| {
                    write_option(out, limit.as_ref(), write_display);
                });
                field(out, "schema", |out| write_schema(out, schema));
            });
            Vec::new()
        }
        LogicalPlan::Values { schema, rows } => {
            node(out, "Values", |out| {
                field(out, "schema", |out| write_schema(out, schema));
                field(out, "rows", |out| {
                    write_list(out, rows.as_slice(), |out, row: &Vec<Expr>| {
                        write_list(out, row.as_slice(), write_expr);
                    });
                });
            });
            Vec::new()
        }
        LogicalPlan::EmptyRow { schema } => {
            node(out, "EmptyRow", |out| {
                field(out, "schema", |out| write_schema(out, schema));
            });
            Vec::new()
        }
        LogicalPlan::Filter { input, predicate } => {
            node(out, "Filter", |out| {
                field(out, "predicate", |out| write_expr(out, predicate));
            });
            vec![input.as_ref()]
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => {
            node(out, "Project", |out| {
                field(out, "exprs", |out| {
                    write_list(out, exprs.as_slice(), write_expr);
                });
                field(out, "schema", |out| write_schema(out, schema));
            });
            vec![input.as_ref()]
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggs,
            schema,
        } => {
            node(out, "Aggregate", |out| {
                field(out, "group_by", |out| {
                    write_list(out, group_by.as_slice(), write_group_by);
                });
                field(out, "aggs", |out| {
                    write_list(out, aggs.as_slice(), write_agg_expr);
                });
                field(out, "schema", |out| write_schema(out, schema));
            });
            vec![input.as_ref()]
        }
        LogicalPlan::Window {
            input,
            partition_by,
            order_by,
            specs,
            schema,
        } => {
            node(out, "Window", |out| {
                field(out, "partition_by", |out| {
                    write_list(out, partition_by.as_slice(), write_expr);
                });
                field(out, "order_by", |out| {
                    write_list(out, order_by.as_slice(), write_sort_key);
                });
                field(out, "specs", |out| {
                    write_list(out, specs.as_slice(), write_window_spec);
                });
                field(out, "schema", |out| write_schema(out, schema));
            });
            vec![input.as_ref()]
        }
        LogicalPlan::Sort { input, keys } => {
            node(out, "Sort", |out| {
                field(out, "keys", |out| {
                    write_list(out, keys.as_slice(), write_sort_key);
                });
            });
            vec![input.as_ref()]
        }
        LogicalPlan::Limit { input, skip, fetch } => {
            node(out, "Limit", |out| {
                field(out, "skip", |out| write_display(out, skip));
                field(out, "fetch", |out| {
                    write_option(out, fetch.as_ref(), write_display);
                });
            });
            vec![input.as_ref()]
        }
        LogicalPlan::TopK {
            input,
            keys,
            limit,
            offset,
        } => {
            node(out, "TopK", |out| {
                field(out, "keys", |out| {
                    write_list(out, keys.as_slice(), write_sort_key);
                });
                field(out, "limit", |out| write_display(out, limit));
                field(out, "offset", |out| write_display(out, offset));
            });
            vec![input.as_ref()]
        }
        LogicalPlan::Distinct { input } => {
            node(out, "Distinct", |_| {});
            vec![input.as_ref()]
        }
        LogicalPlan::Join {
            left,
            right,
            kind,
            left_keys,
            right_keys,
            null_equals_null,
            residual,
            schema,
        } => {
            node(out, "Join", |out| {
                field(out, "kind", |out| write_debug(out, kind));
                field(out, "left_keys", |out| {
                    write_list(out, left_keys.as_slice(), write_expr);
                });
                field(out, "right_keys", |out| {
                    write_list(out, right_keys.as_slice(), write_expr);
                });
                field(out, "null_equals_null", |out| {
                    write_display(out, null_equals_null);
                });
                field(out, "residual", |out| {
                    write_option(out, residual.as_ref(), write_expr);
                });
                field(out, "schema", |out| write_schema(out, schema));
            });
            vec![left.as_ref(), right.as_ref()]
        }
        LogicalPlan::Union {
            inputs,
            all,
            schema,
        } => {
            node(out, "Union", |out| {
                field(out, "all", |out| write_display(out, all));
                field(out, "schema", |out| write_schema(out, schema));
            });
            inputs.iter().collect()
        }
        LogicalPlan::Unnest {
            input,
            columns,
            preserve_nulls,
            schema,
        } => {
            node(out, "Unnest", |out| {
                field(out, "columns", |out| {
                    write_list(out, columns.as_slice(), write_display);
                });
                field(out, "preserve_nulls", |out| {
                    write_display(out, preserve_nulls);
                });
                field(out, "schema", |out| write_schema(out, schema));
            });
            vec![input.as_ref()]
        }
        LogicalPlan::Explain { inner, schema } => {
            node(out, "Explain", |out| {
                field(out, "schema", |out| write_schema(out, schema));
            });
            vec![inner.as_ref()]
        }
    }
}

fn write_group_by(out: &mut String, entry: &(String, Expr)) {
    let (name, expr) = entry;
    write_pair(out, name, expr, write_debug, write_expr);
}

#[cfg(test)]
mod tests {
    use cetra_column::types::DataType;

    use super::*;
    use crate::catalog::oracle_catalog;
    use crate::outcome::{on_worker_stack, sql_outcome};

    fn sql(text: &str) -> String {
        sql_outcome(&oracle_catalog(), text, &serde_json::Map::new())
    }

    #[test]
    fn a_scalar_dump_shows_the_value() {
        assert!(dump_scalar(&ScalarValue::Utf8("a\nb".into())).contains("\"a\\nb\""));
        assert!(dump_scalar(&ScalarValue::I64(42)).contains("42"));
        assert!(dump_scalar(&ScalarValue::F64(1.5)).contains("1.5#3ff8000000000000"));
        assert!(dump_scalar(&ScalarValue::Binary(vec![0, 255])).contains("x00ff"));
    }

    #[test]
    fn two_plans_that_differ_by_a_literal_dump_differently() {
        let a = sql("SELECT 1 FROM spans WHERE name = 'a'");
        let b = sql("SELECT 1 FROM spans WHERE name = 'b'");
        assert_ne!(a, b);
        assert!(a.contains("\"a\""), "{a}");
        assert!(b.contains("\"b\""), "{b}");
    }

    #[test]
    fn a_plan_dump_has_one_line_per_node() {
        let outcome = sql("SELECT name FROM spans ORDER BY name LIMIT 5");
        let mut lines = outcome.lines();
        assert_eq!(lines.next(), Some("OK"));
        assert!(
            lines
                .next()
                .is_some_and(|line| line.starts_with("columns "))
        );
        let plan: Vec<&str> = lines.collect();
        assert!(!plan.is_empty());
        assert!(plan.iter().all(|line| !line.is_empty()));
        assert!(plan[0].starts_with('('), "{}", plan[0]);
        assert!(
            plan.iter()
                .all(|line| line.trim_start_matches(' ').starts_with('(')),
            "{outcome}"
        );
        assert!(plan.iter().any(|line| line.starts_with("  (")), "{outcome}");
    }

    #[test]
    fn a_chain_of_512_operators_dumps_on_a_worker_stack() {
        let mut text = String::from("SELECT duration_ns");
        for _ in 0..512 {
            text.push_str(" + duration_ns");
        }
        text.push_str(" FROM spans");
        let outcome =
            on_worker_stack(move || sql_outcome(&oracle_catalog(), &text, &serde_json::Map::new()));
        assert!(
            outcome.starts_with("OK"),
            "{}",
            outcome.chars().take(200).collect::<String>()
        );
    }

    #[test]
    fn a_scan_writes_its_full_schema_as_a_hash() {
        let outcome = sql("SELECT name FROM spans");
        let start = outcome
            .find("full_schema=#")
            .expect("the scan has a full schema")
            + "full_schema=#".len();
        let hash = &outcome[start..start + 16];
        assert!(
            hash.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{hash}"
        );
        assert_eq!(outcome.as_bytes()[start + 16], b'/');
    }

    #[test]
    fn nested_and_special_values_are_dumped() {
        let list = ScalarValue::List {
            item_type: DataType::Utf8,
            values: vec![
                ScalarValue::Utf8("first".into()),
                ScalarValue::Utf8("second".into()),
            ],
        };
        let dumped = dump_scalar(&list);
        assert!(
            dumped.contains("\"first\"") && dumped.contains("\"second\""),
            "{dumped}"
        );
        assert!(dump_scalar(&ScalarValue::F64(f64::NAN)).contains("NaN#7ff8000000000000"));
        assert!(dump_scalar(&ScalarValue::Null(DataType::I64)).contains("I64"));
    }
}
