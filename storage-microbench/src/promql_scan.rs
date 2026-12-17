use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::builder::{StringViewBuilder, UInt64Builder};
use arrow_array::cast::AsArray;
use arrow_array::types::{
    Float64Type, Int64Type, TimestampMillisecondType, TimestampNanosecondType, UInt16Type,
    UInt32Type, UInt64Type,
};
use arrow_array::{
    Array, ArrayRef, Float64Array, ListArray, RecordBatch, StringViewArray, StructArray,
    TimestampMillisecondArray,
};
use arrow_buffer::{OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, Field, Fields, Schema, SchemaRef};
use futures::TryStreamExt;
use parquet_variant::{Variant, VariantPath as PvVariantPath};
use parquet_variant_compute::{GetOptions, VariantArray, variant_get as pv_variant_get};
use vortex::array::VortexSessionExecute;
use vortex::arrow::ExecuteArrowExt;
use vortex::dtype::{DType, Nullability};
use vortex::expr::{Expression, and, eq, get_item, gt_eq, lit, lt_eq, root, select, variant_get};
use vortex::extension::datetime::{TimeUnit, Timestamp};
use vortex::file::VortexFile;
use vortex::functions::variant_get::VariantPath as VxVariantPath;
use vortex::scalar::Scalar;
use vortex::session::VortexSession;
use xxhash_rust::xxh3::xxh3_64;

use crate::dataset::{Dataset, STALE_NAN};
use crate::layouts::{
    Layout, TSDB_CHUNK_SAMPLES, sample_struct_fields, samples_list_field, ts_ms_type,
};
use crate::vortex_io::{WrittenLayout, open_buffer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    /// `__name__ == "http_requests_total" AND namespace == "ns-0"` (filter on promoted hot label).
    SelectiveHot,
    /// `__name__ == "http_requests_total" AND handler == "promql"` (filter on metric-specific/rare label).
    SelectiveRare,
    /// `__name__ == "http_requests_total"` (full metric scan).
    Broad,
}

impl QueryKind {
    pub const ALL: [QueryKind; 3] = [
        QueryKind::SelectiveHot,
        QueryKind::SelectiveRare,
        QueryKind::Broad,
    ];

    pub fn name(self) -> &'static str {
        match self {
            QueryKind::SelectiveHot => "selective_hot",
            QueryKind::SelectiveRare => "selective_rare",
            QueryKind::Broad => "broad",
        }
    }
}

pub fn expected_query_counts(ds: &Dataset, query: QueryKind) -> (usize, usize) {
    let mut s_cnt = 0usize;
    let mut p_cnt = 0usize;
    for s in &ds.series {
        let matches = match query {
            QueryKind::Broad => s.name == "http_requests_total",
            QueryKind::SelectiveHot => s.name == "http_requests_total" && s.hot[1] == "ns-0",
            QueryKind::SelectiveRare => {
                s.name == "http_requests_total"
                    && s.extra
                        .iter()
                        .any(|(k, v)| ds.extra_label_names[*k] == "handler" && v == "promql")
            }
        };
        if matches {
            s_cnt += 1;
            p_cnt += s.timestamps.len();
        }
    }
    (s_cnt, p_cnt)
}

/// Expected `(series, samples)` counts for `__name__ == "http_requests_total"` overlapping
/// `[q_start, q_end]` (on churned datasets where series lie cleanly inside or outside the slot).
pub fn expected_time_range_counts(ds: &Dataset, q_start: i64, q_end: i64) -> (usize, usize) {
    let mut s_cnt = 0usize;
    let mut p_cnt = 0usize;
    for s in &ds.series {
        if s.name == "http_requests_total"
            && let (Some(&first), Some(&last)) = (s.timestamps.first(), s.timestamps.last())
            && first <= q_end
            && last >= q_start
        {
            s_cnt += 1;
            p_cnt += s.timestamps.len();
        }
    }
    (s_cnt, p_cnt)
}

/// Labels belonging to `http_requests_total` (sorted alphabetically, matching `promql-rs`).
const HTTP_REQ_LABELS: [&str; 11] = [
    "__name__",
    "client",
    "cluster",
    "code",
    "handler",
    "instance",
    "job",
    "method",
    "namespace",
    "pod",
    "route",
];

fn promql_schema() -> SchemaRef {
    let label_fields: Fields = HTTP_REQ_LABELS
        .iter()
        .map(|n| Field::new(*n, DataType::Utf8View, false))
        .collect();
    Arc::new(Schema::new(vec![
        Field::new("labels", DataType::Struct(label_fields), false),
        samples_list_field(),
        Field::new("block_start", ts_ms_type(), false),
        Field::new("block_end", ts_ms_type(), false),
        Field::new("series_id", DataType::UInt64, false),
    ]))
}

fn promql_label_fields() -> Fields {
    HTTP_REQ_LABELS
        .iter()
        .map(|n| Field::new(*n, DataType::Utf8View, false))
        .collect()
}

fn coalesce_non_null_utf8view(arr: &StringViewArray) -> ArrayRef {
    if arr.null_count() == 0 {
        return Arc::new(arr.clone());
    }
    let mut b = StringViewBuilder::with_capacity(arr.len());
    for i in 0..arr.len() {
        if arr.is_null(i) {
            b.append_value("");
        } else {
            b.append_value(arr.value(i));
        }
    }
    Arc::new(b.finish())
}

fn build_block_cols(rows: usize, start_ms: i64, end_ms: i64) -> (ArrayRef, ArrayRef) {
    (
        Arc::new(TimestampMillisecondArray::from(vec![start_ms; rows])),
        Arc::new(TimestampMillisecondArray::from(vec![end_ms; rows])),
    )
}

fn projected_subschema(full: &Schema, cols: &[&str]) -> Schema {
    let fields: Vec<Field> = cols
        .iter()
        .map(|c| full.field_with_name(c).expect("field").clone())
        .collect();
    Schema::new(fields)
}

async fn scan_vortex_to_batches(
    session: &VortexSession,
    file: &VortexFile,
    proj_cols: &[&str],
    filter: Option<Expression>,
    target_schema: &Schema,
) -> Vec<RecordBatch> {
    let proj_expr = select(proj_cols.to_vec(), root())
        .bind(file.dtype())
        .expect("bind projection");

    let mut scan = file.scan().expect("scan").with_projection(proj_expr);
    if let Some(f) = filter {
        let filter_expr = f
            .bind(file.dtype())
            .expect("bind filter")
            .optimize_recursive()
            .expect("optimize filter");
        scan = scan.with_filter(filter_expr);
    }

    let mut stream = scan.into_array_stream().expect("array stream");
    let target_field = Field::new_struct("", target_schema.fields().clone(), false);
    let mut ctx = session.create_execution_ctx();
    let mut out = Vec::new();
    while let Some(arr) = stream.try_next().await.expect("next batch") {
        if arr.is_empty() {
            continue;
        }
        let arrow = arr
            .execute_arrow(Some(&target_field), &mut ctx)
            .expect("vortex -> arrow");
        out.push(RecordBatch::from(arrow.as_struct().clone()));
    }
    out
}

/// Scans a native Vortex file without an external Arrow schema, letting Vortex export using the
/// file's own `DType` at the `promql-rs` Arrow boundary.
async fn scan_vortex_to_batches_native(
    session: &VortexSession,
    file: &VortexFile,
    proj_cols: &[&str],
    filter: Option<Expression>,
) -> Vec<RecordBatch> {
    let proj_expr = select(proj_cols.to_vec(), root())
        .bind(file.dtype())
        .expect("bind projection");

    let mut scan = file.scan().expect("scan").with_projection(proj_expr);
    if let Some(f) = filter {
        let filter_expr = f
            .bind(file.dtype())
            .expect("bind filter")
            .optimize_recursive()
            .expect("optimize filter");
        scan = scan.with_filter(filter_expr);
    }

    let mut stream = scan.into_array_stream().expect("array stream");
    let mut ctx = session.create_execution_ctx();
    let mut out = Vec::new();
    while let Some(arr) = stream.try_next().await.expect("next batch") {
        if arr.is_empty() {
            continue;
        }
        let arrow = arr
            .execute_arrow(None, &mut ctx)
            .expect("native vortex -> arrow");
        out.push(RecordBatch::from(arrow.as_struct().clone()));
    }
    out
}

fn ts_ms_lit(ms: i64) -> Expression {
    let ext = Timestamp::new(TimeUnit::Milliseconds, Nullability::NonNullable).erased();
    lit(Scalar::extension_ref(ext, Scalar::from(ms)))
}

fn ts_ns_lit(ms: i64) -> Expression {
    let ext = Timestamp::new_with_tz(
        TimeUnit::Nanoseconds,
        Some("UTC".into()),
        Nullability::NonNullable,
    )
    .erased();
    lit(Scalar::extension_ref(ext, Scalar::from(ms * 1_000_000)))
}

fn with_chunk_time_filter(base: Expression, time_range: Option<(i64, i64)>) -> Expression {
    match time_range {
        Some((q_start, q_end)) => and(
            base,
            and(
                lt_eq(get_item("min_ts", root()), ts_ms_lit(q_end)),
                gt_eq(get_item("max_ts", root()), ts_ms_lit(q_start)),
            ),
        ),
        None => base,
    }
}

fn with_sample_time_filter(base: Expression, time_range: Option<(i64, i64)>) -> Expression {
    match time_range {
        Some((q_start, q_end)) => and(
            base,
            and(
                gt_eq(get_item("timestamp_ms", root()), ts_ms_lit(q_start)),
                lt_eq(get_item("timestamp_ms", root()), ts_ms_lit(q_end)),
            ),
        ),
        None => base,
    }
}

fn wide_filter(query: QueryKind) -> Expression {
    let name_eq = eq(get_item("__name__", root()), lit("http_requests_total"));
    match query {
        QueryKind::Broad => name_eq,
        QueryKind::SelectiveHot => and(name_eq, eq(get_item("lbl_namespace", root()), lit("ns-0"))),
        QueryKind::SelectiveRare => {
            and(name_eq, eq(get_item("lbl_handler", root()), lit("promql")))
        }
    }
}

fn hybrid_pushdown_filter(query: QueryKind) -> Expression {
    let name_eq = eq(get_item("__name__", root()), lit("http_requests_total"));
    match query {
        QueryKind::Broad | QueryKind::SelectiveRare => name_eq,
        QueryKind::SelectiveHot => and(name_eq, eq(get_item("lbl_namespace", root()), lit("ns-0"))),
    }
}

fn variant_pushdown_filter(query: QueryKind) -> Expression {
    let name_eq = eq(get_item("__name__", root()), lit("http_requests_total"));
    let utf8_nullable = Some(DType::Utf8(Nullability::Nullable));
    match query {
        QueryKind::Broad => name_eq,
        QueryKind::SelectiveHot => and(
            name_eq,
            eq(
                variant_get(
                    get_item("labels", root()),
                    VxVariantPath::field("namespace"),
                    utf8_nullable,
                ),
                lit("ns-0"),
            ),
        ),
        QueryKind::SelectiveRare => and(
            name_eq,
            eq(
                variant_get(
                    get_item("labels", root()),
                    VxVariantPath::field("handler"),
                    utf8_nullable,
                ),
                lit("promql"),
            ),
        ),
    }
}

fn extract_variant_label_col(variant_col: &ArrayRef, key: &str) -> ArrayRef {
    let target = Arc::new(Field::new(key, DataType::Utf8View, true));
    let path = PvVariantPath::from(vec![parquet_variant::VariantPathElement::field(key)]);
    let extracted = pv_variant_get(
        variant_col,
        GetOptions::new_with_path(path).with_as_type(Some(target)),
    )
    .expect("variant_get");
    coalesce_non_null_utf8view(extracted.as_string_view())
}

/// Scans a written Vortex layout with predicate and projection pushdown and outputs canonical
/// `promql-rs` 5-column `RecordBatch`es (`labels`, `samples`, `block_start`, `block_end`, `series_id`).
/// Returns `(batches, total_chunks, total_samples)`.
pub async fn scan_to_promql(
    session: &VortexSession,
    written: &WrittenLayout,
    layout: Layout,
    query: QueryKind,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    scan_to_promql_impl(
        session,
        written,
        layout,
        query,
        None,
        block_start,
        block_end,
    )
    .await
}

/// Scans `__name__ == "http_requests_total"` restricted to `[q_start, q_end]` to benchmark
/// top-level `min_ts`/`max_ts` zone-map pruning against schemas that must decode `samples` to
/// filter by time range.
pub async fn scan_time_range_to_promql(
    session: &VortexSession,
    written: &WrittenLayout,
    layout: Layout,
    q_start: i64,
    q_end: i64,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    scan_to_promql_impl(
        session,
        written,
        layout,
        QueryKind::Broad,
        Some((q_start, q_end)),
        block_start,
        block_end,
    )
    .await
}

async fn scan_to_promql_impl(
    session: &VortexSession,
    written: &WrittenLayout,
    layout: Layout,
    query: QueryKind,
    time_range: Option<(i64, i64)>,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    let out_schema = promql_schema();
    let label_fields = promql_label_fields();

    match (layout, written) {
        (Layout::SampleWide, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = [
                "__name__",
                "series_id",
                "timestamp_ms",
                "value",
                "lbl_client",
                "lbl_cluster",
                "lbl_code",
                "lbl_handler",
                "lbl_instance",
                "lbl_job",
                "lbl_method",
                "lbl_namespace",
                "lbl_pod",
                "lbl_route",
            ];
            let sub = projected_subschema(schema, &proj);
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(with_sample_time_filter(wide_filter(query), time_range)),
                &sub,
            )
            .await;
            regroup_sample_wide(&raw, &out_schema, &label_fields, block_start, block_end)
        }
        (Layout::SampleHybrid, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = [
                "__name__",
                "series_id",
                "timestamp_ms",
                "value",
                "lbl_cluster",
                "lbl_namespace",
                "lbl_job",
                "lbl_instance",
                "lbl_pod",
                "lbl__extra",
            ];
            let sub = projected_subschema(schema, &proj);
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(with_sample_time_filter(
                    hybrid_pushdown_filter(query),
                    time_range,
                )),
                &sub,
            )
            .await;
            let require_handler_promql = query == QueryKind::SelectiveRare;
            regroup_sample_hybrid(
                &raw,
                &out_schema,
                &label_fields,
                block_start,
                block_end,
                require_handler_promql,
            )
        }
        (Layout::SampleShreddedVariant, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = ["__name__", "series_id", "timestamp_ms", "value", "labels"];
            let sub = projected_subschema(schema, &proj);
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(with_sample_time_filter(
                    variant_pushdown_filter(query),
                    time_range,
                )),
                &sub,
            )
            .await;
            regroup_sample_variant(&raw, &out_schema, &label_fields, block_start, block_end)
        }
        (Layout::Chunk120Wide | Layout::Chunk2hWide, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = [
                "__name__",
                "series_id",
                "samples",
                "lbl_client",
                "lbl_cluster",
                "lbl_code",
                "lbl_handler",
                "lbl_instance",
                "lbl_job",
                "lbl_method",
                "lbl_namespace",
                "lbl_pod",
                "lbl_route",
            ];
            let sub = projected_subschema(schema, &proj);
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(with_chunk_time_filter(wide_filter(query), time_range)),
                &sub,
            )
            .await;
            let mut out = Vec::with_capacity(raw.len());
            let mut chunks = 0usize;
            let mut samples = 0usize;
            for b in raw {
                let rows = b.num_rows();
                chunks += rows;
                let samples_col = b.column(2).clone();
                let list_arr = samples_col.as_list::<i32>();
                samples +=
                    list_arr.value_offsets()[rows] as usize - list_arr.value_offsets()[0] as usize;

                let mut lcols: Vec<ArrayRef> = Vec::with_capacity(HTTP_REQ_LABELS.len());
                lcols.push(coalesce_non_null_utf8view(b.column(0).as_string_view()));
                for c in 3..13 {
                    lcols.push(coalesce_non_null_utf8view(b.column(c).as_string_view()));
                }
                let labels_struct =
                    Arc::new(StructArray::try_new(label_fields.clone(), lcols, None).unwrap())
                        as ArrayRef;
                let (bs, be) = build_block_cols(rows, block_start, block_end);
                out.push(
                    RecordBatch::try_new(
                        Arc::clone(&out_schema),
                        vec![labels_struct, samples_col, bs, be, b.column(1).clone()],
                    )
                    .unwrap(),
                );
            }
            (out, chunks, samples)
        }
        (Layout::Chunk120SplitWide, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = [
                "__name__",
                "series_id",
                "timestamps",
                "values",
                "lbl_client",
                "lbl_cluster",
                "lbl_code",
                "lbl_handler",
                "lbl_instance",
                "lbl_job",
                "lbl_method",
                "lbl_namespace",
                "lbl_pod",
                "lbl_route",
            ];
            let sub = projected_subschema(schema, &proj);
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(with_chunk_time_filter(wide_filter(query), time_range)),
                &sub,
            )
            .await;
            let mut out = Vec::with_capacity(raw.len());
            let mut chunks = 0usize;
            let mut samples = 0usize;
            let item_field = Arc::new(Field::new(
                "item",
                DataType::Struct(sample_struct_fields()),
                false,
            ));
            for b in raw {
                let rows = b.num_rows();
                chunks += rows;
                let ts_list = b.column(2).as_list::<i32>();
                let val_list = b.column(3).as_list::<i32>();
                samples +=
                    ts_list.value_offsets()[rows] as usize - ts_list.value_offsets()[0] as usize;

                // Zero-copy zip of flat child buffers into List<Struct<timestamp, value>>.
                let sample_struct = StructArray::try_new(
                    sample_struct_fields(),
                    vec![ts_list.values().clone(), val_list.values().clone()],
                    None,
                )
                .unwrap();
                let samples_col = Arc::new(
                    ListArray::try_new(
                        Arc::clone(&item_field),
                        ts_list.offsets().clone(),
                        Arc::new(sample_struct),
                        None,
                    )
                    .unwrap(),
                ) as ArrayRef;

                let mut lcols: Vec<ArrayRef> = Vec::with_capacity(HTTP_REQ_LABELS.len());
                lcols.push(coalesce_non_null_utf8view(b.column(0).as_string_view()));
                for c in 4..14 {
                    lcols.push(coalesce_non_null_utf8view(b.column(c).as_string_view()));
                }
                let labels_struct =
                    Arc::new(StructArray::try_new(label_fields.clone(), lcols, None).unwrap())
                        as ArrayRef;
                let (bs, be) = build_block_cols(rows, block_start, block_end);
                out.push(
                    RecordBatch::try_new(
                        Arc::clone(&out_schema),
                        vec![labels_struct, samples_col, bs, be, b.column(1).clone()],
                    )
                    .unwrap(),
                );
            }
            (out, chunks, samples)
        }
        (
            Layout::Chunk120Hybrid | Layout::Chunk2hHybrid,
            WrittenLayout::Single { bytes, schema },
        ) => {
            let file = open_buffer(session, bytes.clone());
            let proj = [
                "__name__",
                "series_id",
                "samples",
                "lbl_cluster",
                "lbl_namespace",
                "lbl_job",
                "lbl_instance",
                "lbl_pod",
                "lbl__extra",
            ];
            let sub = projected_subschema(schema, &proj);
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(with_chunk_time_filter(
                    hybrid_pushdown_filter(query),
                    time_range,
                )),
                &sub,
            )
            .await;
            let require_handler = query == QueryKind::SelectiveRare;
            let mut out = Vec::with_capacity(raw.len());
            let mut chunks = 0usize;
            let mut samples = 0usize;
            for b in raw {
                let rows = b.num_rows();
                let map_arr = b.column(8).as_map();
                let keys = map_arr.keys().as_string::<i32>();
                let vals = map_arr.values().as_string::<i32>();
                let moff = map_arr.value_offsets();
                let list_arr = b.column(2).as_list::<i32>();

                // Evaluate residual filter on `lbl__extra` when querying a non-promoted label.
                let mut keep_rows: Vec<usize> = Vec::with_capacity(rows);
                let mut extracted: Vec<[&str; 5]> = Vec::with_capacity(rows);
                for r in 0..rows {
                    let (mut cl, mut co, mut ha, mut me, mut ro) = ("", "", "", "", "");
                    if !map_arr.is_null(r) {
                        for k in (moff[r] as usize)..(moff[r + 1] as usize) {
                            let v = if vals.is_null(k) { "" } else { vals.value(k) };
                            match keys.value(k) {
                                "client" => cl = v,
                                "code" => co = v,
                                "handler" => ha = v,
                                "method" => me = v,
                                "route" => ro = v,
                                _ => {}
                            }
                        }
                    }
                    if !require_handler || ha == "promql" {
                        keep_rows.push(r);
                        extracted.push([cl, co, ha, me, ro]);
                    }
                }
                if keep_rows.is_empty() {
                    continue;
                }

                let kept = keep_rows.len();
                chunks += kept;
                let samples_col = if kept == rows {
                    samples += list_arr.value_offsets()[rows] as usize
                        - list_arr.value_offsets()[0] as usize;
                    b.column(2).clone()
                } else {
                    let inner = list_arr.values().as_struct();
                    let src_ts = inner.column(0).as_primitive::<TimestampMillisecondType>();
                    let src_val = inner.column(1).as_primitive::<Float64Type>();
                    let src_off = list_arr.value_offsets();
                    let mut new_off = Vec::with_capacity(kept + 1);
                    new_off.push(0i32);
                    let mut flat_ts = Vec::new();
                    let mut flat_val = Vec::new();
                    for &r in &keep_rows {
                        let s = src_off[r] as usize;
                        let e = src_off[r + 1] as usize;
                        flat_ts.extend_from_slice(&src_ts.values()[s..e]);
                        flat_val.extend_from_slice(&src_val.values()[s..e]);
                        new_off.push(flat_ts.len() as i32);
                    }
                    samples += flat_ts.len();
                    let st = StructArray::try_new(
                        sample_struct_fields(),
                        vec![
                            Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
                            Arc::new(Float64Array::from(flat_val)) as ArrayRef,
                        ],
                        None,
                    )
                    .unwrap();
                    Arc::new(
                        ListArray::try_new(
                            Arc::new(Field::new(
                                "item",
                                DataType::Struct(sample_struct_fields()),
                                false,
                            )),
                            OffsetBuffer::new(ScalarBuffer::from(new_off)),
                            Arc::new(st),
                            None,
                        )
                        .unwrap(),
                    ) as ArrayRef
                };

                let mut client_b = StringViewBuilder::with_capacity(kept);
                let mut code_b = StringViewBuilder::with_capacity(kept);
                let mut handler_b = StringViewBuilder::with_capacity(kept);
                let mut method_b = StringViewBuilder::with_capacity(kept);
                let mut route_b = StringViewBuilder::with_capacity(kept);
                for ex in &extracted {
                    client_b.append_value(ex[0]);
                    code_b.append_value(ex[1]);
                    handler_b.append_value(ex[2]);
                    method_b.append_value(ex[3]);
                    route_b.append_value(ex[4]);
                }

                let pick_sv = |col_idx: usize| -> ArrayRef {
                    let src = b.column(col_idx).as_string_view();
                    if kept == rows {
                        coalesce_non_null_utf8view(src)
                    } else {
                        let mut sb = StringViewBuilder::with_capacity(kept);
                        for &r in &keep_rows {
                            sb.append_value(if src.is_null(r) { "" } else { src.value(r) });
                        }
                        Arc::new(sb.finish())
                    }
                };
                let sid_col: ArrayRef = if kept == rows {
                    b.column(1).clone()
                } else {
                    let src = b.column(1).as_primitive::<UInt64Type>();
                    let mut sb = UInt64Builder::with_capacity(kept);
                    for &r in &keep_rows {
                        sb.append_value(src.value(r));
                    }
                    Arc::new(sb.finish())
                };

                let lcols: Vec<ArrayRef> = vec![
                    pick_sv(0),
                    Arc::new(client_b.finish()),
                    pick_sv(3),
                    Arc::new(code_b.finish()),
                    Arc::new(handler_b.finish()),
                    pick_sv(6),
                    pick_sv(5),
                    Arc::new(method_b.finish()),
                    pick_sv(4),
                    pick_sv(7),
                    Arc::new(route_b.finish()),
                ];
                let labels_struct =
                    Arc::new(StructArray::try_new(label_fields.clone(), lcols, None).unwrap())
                        as ArrayRef;
                let (bs, be) = build_block_cols(kept, block_start, block_end);
                out.push(
                    RecordBatch::try_new(
                        Arc::clone(&out_schema),
                        vec![labels_struct, samples_col, bs, be, sid_col],
                    )
                    .unwrap(),
                );
            }
            (out, chunks, samples)
        }
        (Layout::Chunk2hShreddedVariant, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = ["__name__", "series_id", "labels", "samples"];
            let sub = projected_subschema(schema, &proj);
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(with_chunk_time_filter(
                    variant_pushdown_filter(query),
                    time_range,
                )),
                &sub,
            )
            .await;
            let mut out = Vec::with_capacity(raw.len());
            let mut chunks = 0usize;
            let mut samples = 0usize;
            for b in raw {
                let rows = b.num_rows();
                chunks += rows;
                let samples_col = b.column(3).clone();
                let list_arr = samples_col.as_list::<i32>();
                samples +=
                    list_arr.value_offsets()[rows] as usize - list_arr.value_offsets()[0] as usize;

                let vcol = b.column(2);
                let mut lcols: Vec<ArrayRef> = Vec::with_capacity(HTTP_REQ_LABELS.len());
                lcols.push(coalesce_non_null_utf8view(b.column(0).as_string_view()));
                for key in &HTTP_REQ_LABELS[1..] {
                    lcols.push(extract_variant_label_col(vcol, key));
                }
                let labels_struct =
                    Arc::new(StructArray::try_new(label_fields.clone(), lcols, None).unwrap())
                        as ArrayRef;
                let (bs, be) = build_block_cols(rows, block_start, block_end);
                out.push(
                    RecordBatch::try_new(
                        Arc::clone(&out_schema),
                        vec![labels_struct, samples_col, bs, be, b.column(1).clone()],
                    )
                    .unwrap(),
                );
            }
            (out, chunks, samples)
        }
        (Layout::Chunk2hHotVariant, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = ["__name__", "series_id", "labels", "samples"];
            let sub = projected_subschema(schema, &proj);
            // Push down `__name__` plus shredded `namespace` for SelectiveHot; evaluate rare
            // `handler == "promql"` during the single-pass residual Variant blob decode below so
            // each row's residual blob is parsed at most once.
            let filter = with_chunk_time_filter(
                match query {
                    QueryKind::SelectiveHot => variant_pushdown_filter(QueryKind::SelectiveHot),
                    QueryKind::Broad | QueryKind::SelectiveRare => {
                        eq(get_item("__name__", root()), lit("http_requests_total"))
                    }
                },
                time_range,
            );
            let raw = scan_vortex_to_batches(session, &file, &proj, Some(filter), &sub).await;
            let require_handler = query == QueryKind::SelectiveRare;
            let mut out = Vec::with_capacity(raw.len());
            let mut chunks = 0usize;
            let mut samples = 0usize;

            for b in raw {
                let rows = b.num_rows();
                let va = VariantArray::try_new(b.column(2).as_ref()).expect("variant");
                let metadata = va.metadata_column().as_binary_view();
                let residual_val = va.value_column().as_binary_view();
                let typed = va
                    .typed_value_column()
                    .expect("shredded typed_value")
                    .as_struct();

                // Read shredded hot label columns directly with zero `variant_get` overhead.
                let shredded_sv = |name: &str| -> &StringViewArray {
                    typed
                        .column_by_name(name)
                        .expect("hot shredded field")
                        .as_struct()
                        .column_by_name("typed_value")
                        .expect("typed_value leaf")
                        .as_string_view()
                };
                let sh_cluster = shredded_sv("cluster");
                let sh_instance = shredded_sv("instance");
                let sh_job = shredded_sv("job");
                let sh_namespace = shredded_sv("namespace");
                let sh_pod = shredded_sv("pod");

                // Single-pass decode of each row's residual binary Variant object for non-hot labels.
                let mut keep_rows: Vec<usize> = Vec::with_capacity(rows);
                let mut client_b = StringViewBuilder::with_capacity(rows);
                let mut code_b = StringViewBuilder::with_capacity(rows);
                let mut handler_b = StringViewBuilder::with_capacity(rows);
                let mut method_b = StringViewBuilder::with_capacity(rows);
                let mut route_b = StringViewBuilder::with_capacity(rows);
                let (mut cl, mut co, mut ha, mut me, mut ro) = (
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                );
                for r in 0..rows {
                    cl.clear();
                    co.clear();
                    ha.clear();
                    me.clear();
                    ro.clear();
                    if !residual_val.is_null(r)
                        && let Ok(v) = Variant::try_new(metadata.value(r), residual_val.value(r))
                        && let Some(obj) = v.as_object()
                    {
                        for (k, val) in obj.iter() {
                            if let Some(s) = val.as_string() {
                                match k {
                                    "client" => cl.push_str(s),
                                    "code" => co.push_str(s),
                                    "handler" => ha.push_str(s),
                                    "method" => me.push_str(s),
                                    "route" => ro.push_str(s),
                                    _ => {}
                                }
                            }
                        }
                    }
                    if !require_handler || ha == "promql" {
                        keep_rows.push(r);
                        client_b.append_value(&cl);
                        code_b.append_value(&co);
                        handler_b.append_value(&ha);
                        method_b.append_value(&me);
                        route_b.append_value(&ro);
                    }
                }
                if keep_rows.is_empty() {
                    continue;
                }

                let kept = keep_rows.len();
                chunks += kept;
                let list_arr = b.column(3).as_list::<i32>();
                let samples_col = if kept == rows {
                    samples += list_arr.value_offsets()[rows] as usize
                        - list_arr.value_offsets()[0] as usize;
                    b.column(3).clone()
                } else {
                    let inner = list_arr.values().as_struct();
                    let src_ts = inner.column(0).as_primitive::<TimestampMillisecondType>();
                    let src_val = inner.column(1).as_primitive::<Float64Type>();
                    let src_off = list_arr.value_offsets();
                    let mut new_off = Vec::with_capacity(kept + 1);
                    new_off.push(0i32);
                    let mut flat_ts = Vec::new();
                    let mut flat_val = Vec::new();
                    for &r in &keep_rows {
                        let s = src_off[r] as usize;
                        let e = src_off[r + 1] as usize;
                        flat_ts.extend_from_slice(&src_ts.values()[s..e]);
                        flat_val.extend_from_slice(&src_val.values()[s..e]);
                        new_off.push(flat_ts.len() as i32);
                    }
                    samples += flat_ts.len();
                    let st = StructArray::try_new(
                        sample_struct_fields(),
                        vec![
                            Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
                            Arc::new(Float64Array::from(flat_val)) as ArrayRef,
                        ],
                        None,
                    )
                    .unwrap();
                    Arc::new(
                        ListArray::try_new(
                            Arc::new(Field::new(
                                "item",
                                DataType::Struct(sample_struct_fields()),
                                false,
                            )),
                            OffsetBuffer::new(ScalarBuffer::from(new_off)),
                            Arc::new(st),
                            None,
                        )
                        .unwrap(),
                    ) as ArrayRef
                };

                let pick_sv = |src: &StringViewArray| -> ArrayRef {
                    if kept == rows {
                        coalesce_non_null_utf8view(src)
                    } else {
                        let mut sb = StringViewBuilder::with_capacity(kept);
                        for &r in &keep_rows {
                            sb.append_value(if src.is_null(r) { "" } else { src.value(r) });
                        }
                        Arc::new(sb.finish())
                    }
                };
                let sid_col: ArrayRef = if kept == rows {
                    b.column(1).clone()
                } else {
                    let src = b.column(1).as_primitive::<UInt64Type>();
                    let mut sb = UInt64Builder::with_capacity(kept);
                    for &r in &keep_rows {
                        sb.append_value(src.value(r));
                    }
                    Arc::new(sb.finish())
                };

                let lcols: Vec<ArrayRef> = vec![
                    pick_sv(b.column(0).as_string_view()),
                    Arc::new(client_b.finish()),
                    pick_sv(sh_cluster),
                    Arc::new(code_b.finish()),
                    Arc::new(handler_b.finish()),
                    pick_sv(sh_instance),
                    pick_sv(sh_job),
                    Arc::new(method_b.finish()),
                    pick_sv(sh_namespace),
                    pick_sv(sh_pod),
                    Arc::new(route_b.finish()),
                ];
                let labels_struct =
                    Arc::new(StructArray::try_new(label_fields.clone(), lcols, None).unwrap())
                        as ArrayRef;
                let (bs, be) = build_block_cols(kept, block_start, block_end);
                out.push(
                    RecordBatch::try_new(
                        Arc::clone(&out_schema),
                        vec![labels_struct, samples_col, bs, be, sid_col],
                    )
                    .unwrap(),
                );
            }
            (out, chunks, samples)
        }
        (Layout::Chunk2hUnshreddedVariant, WrittenLayout::Single { bytes, schema }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = ["__name__", "series_id", "labels", "samples"];
            let sub = projected_subschema(schema, &proj);
            // No top-level `min_ts`/`max_ts` columns: push down `__name__` + `variant_get` only,
            // and filter any `time_range` after decoding `samples` below.
            let raw = scan_vortex_to_batches(
                session,
                &file,
                &proj,
                Some(variant_pushdown_filter(query)),
                &sub,
            )
            .await;
            decode_unshredded_variant_batches(
                &raw,
                time_range,
                &out_schema,
                &label_fields,
                block_start,
                block_end,
            )
        }
        (Layout::Chunk2hUnshreddedVariantNative, WrittenLayout::VortexNative { bytes }) => {
            let file = open_buffer(session, bytes.clone());
            let proj = ["__name__", "series_id", "labels", "samples"];
            let raw = scan_vortex_to_batches_native(
                session,
                &file,
                &proj,
                Some(variant_pushdown_filter(query)),
            )
            .await;
            decode_unshredded_variant_batches(
                &raw,
                time_range,
                &out_schema,
                &label_fields,
                block_start,
                block_end,
            )
        }
        (
            Layout::TwoTable,
            WrittenLayout::TwoTable {
                series_bytes,
                series_schema,
                samples_bytes,
                samples_schema,
            },
        ) => {
            let s_file = open_buffer(session, series_bytes.clone());
            let s_proj = [
                "__name__",
                "series_id",
                "series_ordinal",
                "lbl_client",
                "lbl_cluster",
                "lbl_code",
                "lbl_handler",
                "lbl_instance",
                "lbl_job",
                "lbl_method",
                "lbl_namespace",
                "lbl_pod",
                "lbl_route",
            ];
            let s_sub = projected_subschema(series_schema, &s_proj);
            let s_batches = scan_vortex_to_batches(
                session,
                &s_file,
                &s_proj,
                Some(with_chunk_time_filter(wide_filter(query), time_range)),
                &s_sub,
            )
            .await;

            let mut matched: HashMap<u32, (u64, [String; 11])> = HashMap::new();
            let mut min_ord = u32::MAX;
            let mut max_ord = 0u32;
            for b in &s_batches {
                let sids = b.column(1).as_primitive::<UInt64Type>();
                let ords = b.column(2).as_primitive::<UInt32Type>();
                let name = b.column(0).as_string_view();
                let lcols: Vec<&StringViewArray> =
                    (3..13).map(|c| b.column(c).as_string_view()).collect();
                for r in 0..b.num_rows() {
                    let ord = ords.value(r);
                    min_ord = min_ord.min(ord);
                    max_ord = max_ord.max(ord);
                    let mut vals: [String; 11] = std::array::from_fn(|_| String::new());
                    vals[0] = name.value(r).to_string();
                    for i in 0..10 {
                        if !lcols[i].is_null(r) {
                            vals[i + 1] = lcols[i].value(r).to_string();
                        }
                    }
                    matched.insert(ord, (sids.value(r), vals));
                }
            }
            if matched.is_empty() {
                return (Vec::new(), 0, 0);
            }

            let p_file = open_buffer(session, samples_bytes.clone());
            let p_proj = ["series_ordinal", "timestamp_ms", "value"];
            let p_sub = projected_subschema(samples_schema, &p_proj);
            let p_filter = and(
                gt_eq(get_item("series_ordinal", root()), lit(min_ord)),
                lt_eq(get_item("series_ordinal", root()), lit(max_ord)),
            );
            let p_batches =
                scan_vortex_to_batches(session, &p_file, &p_proj, Some(p_filter), &p_sub).await;

            let mut out_sids = UInt64Builder::new();
            let mut out_lbuilders: Vec<StringViewBuilder> =
                (0..11).map(|_| StringViewBuilder::new()).collect();
            let mut offsets: Vec<i32> = vec![0];
            let mut flat_ts: Vec<i64> = Vec::new();
            let mut flat_val: Vec<f64> = Vec::new();
            let mut cur_ord: Option<u32> = None;
            let mut cur_count: usize = 0;

            for b in &p_batches {
                let ords = b.column(0).as_primitive::<UInt32Type>();
                let tss = b.column(1).as_primitive::<TimestampMillisecondType>();
                let vals = b.column(2).as_primitive::<Float64Type>();
                for r in 0..b.num_rows() {
                    let ord = ords.value(r);
                    let Some((sid, lvals)) = matched.get(&ord) else {
                        continue;
                    };
                    if cur_ord != Some(ord) || cur_count >= TSDB_CHUNK_SAMPLES {
                        if cur_ord.is_some() {
                            offsets.push(flat_ts.len() as i32);
                        }
                        out_sids.append_value(*sid);
                        for (i, v) in lvals.iter().enumerate() {
                            out_lbuilders[i].append_value(v);
                        }
                        cur_ord = Some(ord);
                        cur_count = 0;
                    }
                    flat_ts.push(tss.value(r));
                    flat_val.push(vals.value(r));
                    cur_count += 1;
                }
            }
            if cur_ord.is_some() {
                offsets.push(flat_ts.len() as i32);
            }
            finish_regrouped(
                out_schema,
                label_fields,
                out_sids,
                out_lbuilders,
                offsets,
                flat_ts,
                flat_val,
                block_start,
                block_end,
            )
        }
        (
            Layout::TwoTableHybrid,
            WrittenLayout::TwoTable {
                series_bytes,
                series_schema,
                samples_bytes,
                samples_schema,
            },
        ) => {
            let s_file = open_buffer(session, series_bytes.clone());
            let s_proj = [
                "__name__",
                "series_id",
                "series_ordinal",
                "lbl_cluster",
                "lbl_namespace",
                "lbl_job",
                "lbl_instance",
                "lbl_pod",
                "lbl__extra",
            ];
            let s_sub = projected_subschema(series_schema, &s_proj);
            let s_batches = scan_vortex_to_batches(
                session,
                &s_file,
                &s_proj,
                Some(with_chunk_time_filter(
                    hybrid_pushdown_filter(query),
                    time_range,
                )),
                &s_sub,
            )
            .await;

            let require_handler = query == QueryKind::SelectiveRare;
            let mut matched: HashMap<u32, (u64, [String; 11])> = HashMap::new();
            let mut min_ord = u32::MAX;
            let mut max_ord = 0u32;
            fn sv_str(a: &StringViewArray, r: usize) -> &str {
                if a.is_null(r) { "" } else { a.value(r) }
            }
            for b in &s_batches {
                let name = b.column(0).as_string_view();
                let sids = b.column(1).as_primitive::<UInt64Type>();
                let ords = b.column(2).as_primitive::<UInt32Type>();
                let cluster = b.column(3).as_string_view();
                let namespace = b.column(4).as_string_view();
                let job = b.column(5).as_string_view();
                let instance = b.column(6).as_string_view();
                let pod = b.column(7).as_string_view();
                let map_arr = b.column(8).as_map();
                let keys = map_arr.keys().as_string::<i32>();
                let mvals = map_arr.values().as_string::<i32>();
                let moff = map_arr.value_offsets();
                for r in 0..b.num_rows() {
                    let (mut cl, mut co, mut ha, mut me, mut ro) = ("", "", "", "", "");
                    if !map_arr.is_null(r) {
                        for k in (moff[r] as usize)..(moff[r + 1] as usize) {
                            let v = if mvals.is_null(k) { "" } else { mvals.value(k) };
                            match keys.value(k) {
                                "client" => cl = v,
                                "code" => co = v,
                                "handler" => ha = v,
                                "method" => me = v,
                                "route" => ro = v,
                                _ => {}
                            }
                        }
                    }
                    if require_handler && ha != "promql" {
                        continue;
                    }
                    let ord = ords.value(r);
                    min_ord = min_ord.min(ord);
                    max_ord = max_ord.max(ord);
                    let vals = [
                        name.value(r).to_string(),
                        cl.to_string(),
                        sv_str(cluster, r).to_string(),
                        co.to_string(),
                        ha.to_string(),
                        sv_str(instance, r).to_string(),
                        sv_str(job, r).to_string(),
                        me.to_string(),
                        sv_str(namespace, r).to_string(),
                        sv_str(pod, r).to_string(),
                        ro.to_string(),
                    ];
                    matched.insert(ord, (sids.value(r), vals));
                }
            }
            if matched.is_empty() {
                return (Vec::new(), 0, 0);
            }

            let p_file = open_buffer(session, samples_bytes.clone());
            let p_proj = ["series_ordinal", "timestamp_ms", "value"];
            let p_sub = projected_subschema(samples_schema, &p_proj);
            let p_filter = and(
                gt_eq(get_item("series_ordinal", root()), lit(min_ord)),
                lt_eq(get_item("series_ordinal", root()), lit(max_ord)),
            );
            let p_batches =
                scan_vortex_to_batches(session, &p_file, &p_proj, Some(p_filter), &p_sub).await;

            let mut out_sids = UInt64Builder::new();
            let mut out_lbuilders: Vec<StringViewBuilder> =
                (0..11).map(|_| StringViewBuilder::new()).collect();
            let mut offsets: Vec<i32> = vec![0];
            let mut flat_ts: Vec<i64> = Vec::new();
            let mut flat_val: Vec<f64> = Vec::new();
            let mut cur_ord: Option<u32> = None;

            for b in &p_batches {
                let ords = b.column(0).as_primitive::<UInt32Type>();
                let tss = b.column(1).as_primitive::<TimestampMillisecondType>();
                let vals = b.column(2).as_primitive::<Float64Type>();
                for r in 0..b.num_rows() {
                    let ord = ords.value(r);
                    let Some((sid, lvals)) = matched.get(&ord) else {
                        continue;
                    };
                    if cur_ord != Some(ord) {
                        if cur_ord.is_some() {
                            offsets.push(flat_ts.len() as i32);
                        }
                        out_sids.append_value(*sid);
                        for (i, v) in lvals.iter().enumerate() {
                            out_lbuilders[i].append_value(v);
                        }
                        cur_ord = Some(ord);
                    }
                    flat_ts.push(tss.value(r));
                    flat_val.push(vals.value(r));
                }
            }
            if cur_ord.is_some() {
                offsets.push(flat_ts.len() as i32);
            }
            finish_regrouped(
                out_schema,
                label_fields,
                out_sids,
                out_lbuilders,
                offsets,
                flat_ts,
                flat_val,
                block_start,
                block_end,
            )
        }
        (
            Layout::Otap,
            WrittenLayout::Otap {
                metrics_bytes,
                metrics_schema,
                resource_attrs_bytes,
                resource_attrs_schema,
                dp_bytes,
                dp_schema,
                dp_attrs_bytes,
                dp_attrs_schema,
            },
        ) => {
            scan_otap_to_promql(
                session,
                metrics_bytes,
                metrics_schema,
                resource_attrs_bytes,
                resource_attrs_schema,
                dp_bytes,
                dp_schema,
                dp_attrs_bytes,
                dp_attrs_schema,
                query,
                time_range,
                out_schema,
                label_fields,
                block_start,
                block_end,
            )
            .await
        }
        _ => unreachable!("layout/written mismatch"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn scan_otap_to_promql(
    session: &VortexSession,
    metrics_bytes: &vortex::buffer::ByteBuffer,
    metrics_schema: &SchemaRef,
    resource_attrs_bytes: &vortex::buffer::ByteBuffer,
    resource_attrs_schema: &SchemaRef,
    dp_bytes: &vortex::buffer::ByteBuffer,
    dp_schema: &SchemaRef,
    dp_attrs_bytes: &vortex::buffer::ByteBuffer,
    dp_attrs_schema: &SchemaRef,
    query: QueryKind,
    time_range: Option<(i64, i64)>,
    out_schema: SchemaRef,
    label_fields: Fields,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    // 1. Scan univariate_metrics filtered by name == "http_requests_total".
    let m_file = open_buffer(session, metrics_bytes.clone());
    let m_proj = ["id", "resource", "name"];
    let m_sub = projected_subschema(metrics_schema, &m_proj);
    let m_batches = scan_vortex_to_batches(
        session,
        &m_file,
        &m_proj,
        Some(eq(get_item("name", root()), lit("http_requests_total"))),
        &m_sub,
    )
    .await;

    // Map metric_id -> resource_id.
    let mut metric_to_res: HashMap<u16, u16> = HashMap::new();
    for b in &m_batches {
        let ids = b.column(0).as_primitive::<UInt16Type>();
        let res_ids = b
            .column(1)
            .as_struct()
            .column(0)
            .as_primitive::<UInt16Type>();
        for r in 0..b.num_rows() {
            metric_to_res.insert(ids.value(r), res_ids.value(r));
        }
    }
    if metric_to_res.is_empty() {
        return (Vec::new(), 0, 0);
    }

    // 2. Scan resource_attrs and build resource_id -> (cluster, namespace, job, instance).
    let ra_file = open_buffer(session, resource_attrs_bytes.clone());
    let ra_proj = ["parent_id", "key", "str"];
    let ra_sub = projected_subschema(resource_attrs_schema, &ra_proj);
    let ra_batches = scan_vortex_to_batches(session, &ra_file, &ra_proj, None, &ra_sub).await;

    let mut res_labels: HashMap<u16, [String; 4]> = HashMap::new();
    for b in &ra_batches {
        let pids = b.column(0).as_primitive::<UInt16Type>();
        let keys = b.column(1).as_string::<i32>();
        let vals = b.column(2).as_string::<i32>();
        for r in 0..b.num_rows() {
            let entry = res_labels
                .entry(pids.value(r))
                .or_insert_with(|| std::array::from_fn(|_| String::new()));
            match keys.value(r) {
                "cluster" => entry[0] = vals.value(r).to_string(),
                "namespace" => entry[1] = vals.value(r).to_string(),
                "job" => entry[2] = vals.value(r).to_string(),
                "instance" => entry[3] = vals.value(r).to_string(),
                _ => {}
            }
        }
    }

    // Filter metric_ids if SelectiveHot (namespace == "ns-0").
    if query == QueryKind::SelectiveHot {
        metric_to_res.retain(|_, res_id| res_labels.get(res_id).is_some_and(|rl| rl[1] == "ns-0"));
    }
    if metric_to_res.is_empty() {
        return (Vec::new(), 0, 0);
    }
    let min_mid = *metric_to_res.keys().min().unwrap();
    let max_mid = *metric_to_res.keys().max().unwrap();

    // 3. Scan number_data_points filtered to the matched metric_id range.
    let dp_file = open_buffer(session, dp_bytes.clone());
    let dp_proj = ["id", "parent_id", "time_unix_nano", "double_value", "flags"];
    let dp_sub = projected_subschema(dp_schema, &dp_proj);
    let base_dp_filter = and(
        gt_eq(get_item("parent_id", root()), lit(min_mid)),
        lt_eq(get_item("parent_id", root()), lit(max_mid)),
    );
    let dp_filter = match time_range {
        Some((q_start, q_end)) => and(
            base_dp_filter,
            and(
                gt_eq(get_item("time_unix_nano", root()), ts_ns_lit(q_start)),
                lt_eq(get_item("time_unix_nano", root()), ts_ns_lit(q_end)),
            ),
        ),
        None => base_dp_filter,
    };
    let dp_batches =
        scan_vortex_to_batches(session, &dp_file, &dp_proj, Some(dp_filter), &dp_sub).await;

    let mut matched_dps: Vec<(u32, u16, i64, f64)> = Vec::new();
    let mut min_dp = u32::MAX;
    let mut max_dp = 0u32;
    for b in &dp_batches {
        let ids = b.column(0).as_primitive::<UInt32Type>();
        let pids = b.column(1).as_primitive::<UInt16Type>();
        let tss = b.column(2).as_primitive::<TimestampNanosecondType>();
        let vals = b.column(3).as_primitive::<Float64Type>();
        let flags = b.column(4).as_primitive::<UInt32Type>();
        for r in 0..b.num_rows() {
            let pid = pids.value(r);
            if !metric_to_res.contains_key(&pid) {
                continue;
            }
            let dpid = ids.value(r);
            min_dp = min_dp.min(dpid);
            max_dp = max_dp.max(dpid);
            let v = if flags.value(r) & 1 != 0 {
                STALE_NAN
            } else {
                vals.value(r)
            };
            matched_dps.push((dpid, pid, tss.value(r) / 1_000_000, v));
        }
    }
    if matched_dps.is_empty() {
        return (Vec::new(), 0, 0);
    }

    // 4. Scan number_dp_attrs for the matched dp_id range and assemble per-dp labels.
    let dpa_file = open_buffer(session, dp_attrs_bytes.clone());
    let dpa_proj = ["parent_id", "key", "str"];
    let dpa_sub = projected_subschema(dp_attrs_schema, &dpa_proj);
    let dpa_filter = and(
        gt_eq(get_item("parent_id", root()), lit(min_dp)),
        lt_eq(get_item("parent_id", root()), lit(max_dp)),
    );
    let dpa_batches =
        scan_vortex_to_batches(session, &dpa_file, &dpa_proj, Some(dpa_filter), &dpa_sub).await;

    // [client, code, handler, method, pod, route]
    let mut dp_attrs: HashMap<u32, [String; 6]> = HashMap::with_capacity(matched_dps.len());
    for b in &dpa_batches {
        let pids = b.column(0).as_primitive::<UInt32Type>();
        let keys = b.column(1).as_string::<i32>();
        let vals = b.column(2).as_string::<i32>();
        for r in 0..b.num_rows() {
            let entry = dp_attrs
                .entry(pids.value(r))
                .or_insert_with(|| std::array::from_fn(|_| String::new()));
            match keys.value(r) {
                "client" => entry[0] = vals.value(r).to_string(),
                "code" => entry[1] = vals.value(r).to_string(),
                "handler" => entry[2] = vals.value(r).to_string(),
                "method" => entry[3] = vals.value(r).to_string(),
                "pod" => entry[4] = vals.value(r).to_string(),
                "route" => entry[5] = vals.value(r).to_string(),
                _ => {}
            }
        }
    }

    // 5. Reassemble series by full label set hash and pack into promql-rs chunks.
    type SeriesEntry = ([String; 11], Vec<(i64, f64)>);
    let mut by_series: HashMap<u64, SeriesEntry> = HashMap::new();
    let mut hash_buf = Vec::with_capacity(256);
    for (dpid, mid, ts_ms, val) in matched_dps {
        let Some(&res_id) = metric_to_res.get(&mid) else {
            continue;
        };
        let Some(rl) = res_labels.get(&res_id) else {
            continue;
        };
        let Some(da) = dp_attrs.get(&dpid) else {
            continue;
        };
        if query == QueryKind::SelectiveRare && da[2] != "promql" {
            continue;
        }
        // Order matches HTTP_REQ_LABELS:
        // __name__, client, cluster, code, handler, instance, job, method, namespace, pod, route
        let lvals: [&str; 11] = [
            "http_requests_total",
            da[0].as_str(),
            rl[0].as_str(),
            da[1].as_str(),
            da[2].as_str(),
            rl[3].as_str(),
            rl[2].as_str(),
            da[3].as_str(),
            rl[1].as_str(),
            da[4].as_str(),
            da[5].as_str(),
        ];
        hash_buf.clear();
        for (k, v) in HTTP_REQ_LABELS.iter().zip(lvals.iter()) {
            hash_buf.extend_from_slice(k.as_bytes());
            hash_buf.push(0xff);
            hash_buf.extend_from_slice(v.as_bytes());
            hash_buf.push(0xff);
        }
        let sid = xxh3_64(&hash_buf);
        by_series
            .entry(sid)
            .or_insert_with(|| (lvals.map(str::to_string), Vec::new()))
            .1
            .push((ts_ms, val));
    }

    let mut out_sids = UInt64Builder::new();
    let mut out_lbuilders: Vec<StringViewBuilder> =
        (0..11).map(|_| StringViewBuilder::new()).collect();
    let mut offsets: Vec<i32> = vec![0];
    let mut flat_ts = Vec::new();
    let mut flat_val = Vec::new();

    for (sid, (lvals, mut pts)) in by_series {
        pts.sort_unstable_by_key(|(ts, _)| *ts);
        for chunk in pts.chunks(TSDB_CHUNK_SAMPLES) {
            out_sids.append_value(sid);
            for (i, v) in lvals.iter().enumerate() {
                out_lbuilders[i].append_value(v);
            }
            for &(ts, val) in chunk {
                flat_ts.push(ts);
                flat_val.push(val);
            }
            offsets.push(flat_ts.len() as i32);
        }
    }

    finish_regrouped(
        out_schema,
        label_fields,
        out_sids,
        out_lbuilders,
        offsets,
        flat_ts,
        flat_val,
        block_start,
        block_end,
    )
}

fn regroup_sample_wide(
    raw_batches: &[RecordBatch],
    out_schema: &SchemaRef,
    label_fields: &Fields,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    let mut out_sids = UInt64Builder::new();
    let mut out_lbuilders: Vec<StringViewBuilder> =
        (0..11).map(|_| StringViewBuilder::new()).collect();
    let mut offsets: Vec<i32> = vec![0];
    let mut flat_ts: Vec<i64> = Vec::new();
    let mut flat_val: Vec<f64> = Vec::new();
    let mut cur_sid: Option<u64> = None;
    let mut cur_count: usize = 0;

    for b in raw_batches {
        let name = b.column(0).as_string_view();
        let sids = b.column(1).as_primitive::<UInt64Type>();
        let tss = b.column(2).as_primitive::<TimestampMillisecondType>();
        let vals = b.column(3).as_primitive::<Float64Type>();
        let lcols: Vec<&StringViewArray> = (4..14).map(|c| b.column(c).as_string_view()).collect();

        for r in 0..b.num_rows() {
            let sid = sids.value(r);
            if cur_sid != Some(sid) || cur_count >= TSDB_CHUNK_SAMPLES {
                if cur_sid.is_some() {
                    offsets.push(flat_ts.len() as i32);
                }
                out_sids.append_value(sid);
                out_lbuilders[0].append_value(name.value(r));
                for (i, col) in lcols.iter().enumerate() {
                    out_lbuilders[i + 1].append_value(if col.is_null(r) {
                        ""
                    } else {
                        col.value(r)
                    });
                }
                cur_sid = Some(sid);
                cur_count = 0;
            }
            flat_ts.push(tss.value(r));
            flat_val.push(vals.value(r));
            cur_count += 1;
        }
    }
    if cur_sid.is_some() {
        offsets.push(flat_ts.len() as i32);
    }
    finish_regrouped(
        Arc::clone(out_schema),
        label_fields.clone(),
        out_sids,
        out_lbuilders,
        offsets,
        flat_ts,
        flat_val,
        block_start,
        block_end,
    )
}

fn regroup_sample_hybrid(
    raw_batches: &[RecordBatch],
    out_schema: &SchemaRef,
    label_fields: &Fields,
    block_start: i64,
    block_end: i64,
    require_handler_promql: bool,
) -> (Vec<RecordBatch>, usize, usize) {
    let mut out_sids = UInt64Builder::new();
    let mut out_lbuilders: Vec<StringViewBuilder> =
        (0..11).map(|_| StringViewBuilder::new()).collect();
    let mut offsets: Vec<i32> = vec![0];
    let mut flat_ts: Vec<i64> = Vec::new();
    let mut flat_val: Vec<f64> = Vec::new();
    let mut cur_sid: Option<u64> = None;
    let mut cur_skip_sid: Option<u64> = None;
    let mut cur_count: usize = 0;

    fn sv(a: &StringViewArray, r: usize) -> &str {
        if a.is_null(r) { "" } else { a.value(r) }
    }

    for b in raw_batches {
        let name = b.column(0).as_string_view();
        let sids = b.column(1).as_primitive::<UInt64Type>();
        let tss = b.column(2).as_primitive::<TimestampMillisecondType>();
        let vals = b.column(3).as_primitive::<Float64Type>();
        let cluster = b.column(4).as_string_view();
        let namespace = b.column(5).as_string_view();
        let job = b.column(6).as_string_view();
        let instance = b.column(7).as_string_view();
        let pod = b.column(8).as_string_view();
        let map_arr = b.column(9).as_map();
        let keys = map_arr.keys().as_string::<i32>();
        let mvals = map_arr.values().as_string::<i32>();
        let moff = map_arr.value_offsets();

        for r in 0..b.num_rows() {
            let sid = sids.value(r);
            if cur_skip_sid == Some(sid) {
                continue;
            }
            if cur_sid != Some(sid) || cur_count >= TSDB_CHUNK_SAMPLES {
                let (mut cl, mut co, mut ha, mut me, mut ro) = ("", "", "", "", "");
                if !map_arr.is_null(r) {
                    for k in (moff[r] as usize)..(moff[r + 1] as usize) {
                        let v = if mvals.is_null(k) { "" } else { mvals.value(k) };
                        match keys.value(k) {
                            "client" => cl = v,
                            "code" => co = v,
                            "handler" => ha = v,
                            "method" => me = v,
                            "route" => ro = v,
                            _ => {}
                        }
                    }
                }
                if require_handler_promql && ha != "promql" {
                    cur_skip_sid = Some(sid);
                    continue;
                }
                if cur_sid.is_some() {
                    offsets.push(flat_ts.len() as i32);
                }
                out_sids.append_value(sid);
                out_lbuilders[0].append_value(name.value(r));
                out_lbuilders[1].append_value(cl);
                out_lbuilders[2].append_value(sv(cluster, r));
                out_lbuilders[3].append_value(co);
                out_lbuilders[4].append_value(ha);
                out_lbuilders[5].append_value(sv(instance, r));
                out_lbuilders[6].append_value(sv(job, r));
                out_lbuilders[7].append_value(me);
                out_lbuilders[8].append_value(sv(namespace, r));
                out_lbuilders[9].append_value(sv(pod, r));
                out_lbuilders[10].append_value(ro);
                cur_sid = Some(sid);
                cur_count = 0;
            }
            flat_ts.push(tss.value(r));
            flat_val.push(vals.value(r));
            cur_count += 1;
        }
    }
    if cur_sid.is_some() {
        offsets.push(flat_ts.len() as i32);
    }
    finish_regrouped(
        Arc::clone(out_schema),
        label_fields.clone(),
        out_sids,
        out_lbuilders,
        offsets,
        flat_ts,
        flat_val,
        block_start,
        block_end,
    )
}

fn regroup_sample_variant(
    raw_batches: &[RecordBatch],
    out_schema: &SchemaRef,
    label_fields: &Fields,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    let mut out_sids = UInt64Builder::new();
    let mut out_lbuilders: Vec<StringViewBuilder> =
        (0..11).map(|_| StringViewBuilder::new()).collect();
    let mut offsets: Vec<i32> = vec![0];
    let mut flat_ts: Vec<i64> = Vec::new();
    let mut flat_val: Vec<f64> = Vec::new();
    let mut cur_sid: Option<u64> = None;
    let mut cur_count: usize = 0;

    for b in raw_batches {
        let name = b.column(0).as_string_view();
        let sids = b.column(1).as_primitive::<UInt64Type>();
        let tss = b.column(2).as_primitive::<TimestampMillisecondType>();
        let vals = b.column(3).as_primitive::<Float64Type>();
        let vcol = b.column(4);
        let extracted: Vec<ArrayRef> = HTTP_REQ_LABELS[1..]
            .iter()
            .map(|k| extract_variant_label_col(vcol, k))
            .collect();
        let lcols: Vec<&StringViewArray> = extracted.iter().map(|a| a.as_string_view()).collect();

        for r in 0..b.num_rows() {
            let sid = sids.value(r);
            if cur_sid != Some(sid) || cur_count >= TSDB_CHUNK_SAMPLES {
                if cur_sid.is_some() {
                    offsets.push(flat_ts.len() as i32);
                }
                out_sids.append_value(sid);
                out_lbuilders[0].append_value(name.value(r));
                for (i, col) in lcols.iter().enumerate() {
                    out_lbuilders[i + 1].append_value(col.value(r));
                }
                cur_sid = Some(sid);
                cur_count = 0;
            }
            flat_ts.push(tss.value(r));
            flat_val.push(vals.value(r));
            cur_count += 1;
        }
    }
    if cur_sid.is_some() {
        offsets.push(flat_ts.len() as i32);
    }
    finish_regrouped(
        Arc::clone(out_schema),
        label_fields.clone(),
        out_sids,
        out_lbuilders,
        offsets,
        flat_ts,
        flat_val,
        block_start,
        block_end,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_regrouped(
    out_schema: SchemaRef,
    label_fields: Fields,
    mut out_sids: UInt64Builder,
    out_lbuilders: Vec<StringViewBuilder>,
    offsets: Vec<i32>,
    flat_ts: Vec<i64>,
    flat_val: Vec<f64>,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    let num_chunks = offsets.len().saturating_sub(1);
    let total_samples = flat_ts.len();
    if num_chunks == 0 {
        return (Vec::new(), 0, 0);
    }
    let lcols: Vec<ArrayRef> = out_lbuilders
        .into_iter()
        .map(|mut b| Arc::new(b.finish()) as ArrayRef)
        .collect();
    let labels_struct =
        Arc::new(StructArray::try_new(label_fields, lcols, None).unwrap()) as ArrayRef;
    let sample_struct = StructArray::try_new(
        sample_struct_fields(),
        vec![
            Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
            Arc::new(Float64Array::from(flat_val)) as ArrayRef,
        ],
        None,
    )
    .unwrap();
    let samples_col = Arc::new(
        ListArray::try_new(
            Arc::new(Field::new(
                "item",
                DataType::Struct(sample_struct_fields()),
                false,
            )),
            OffsetBuffer::new(ScalarBuffer::from(offsets)),
            Arc::new(sample_struct),
            None,
        )
        .unwrap(),
    ) as ArrayRef;
    let (bs, be) = build_block_cols(num_chunks, block_start, block_end);
    let batch = RecordBatch::try_new(
        out_schema,
        vec![
            labels_struct,
            samples_col,
            bs,
            be,
            Arc::new(out_sids.finish()),
        ],
    )
    .unwrap();
    (vec![batch], num_chunks, total_samples)
}

/// Decodes unshredded Variant chunk batches (`__name__`, `series_id`, `labels`, `samples`) into
/// canonical `promql-rs` `RecordBatch`es in a single pass over each row's binary Variant object.
/// Supports both `Timestamp(Millisecond)` and raw `Int64` sample timestamps (zero-copy re-wrapped
/// at the Arrow boundary) and post-filters `time_range` by inspecting decoded `samples` when
/// top-level `min_ts`/`max_ts` columns are absent.
fn decode_unshredded_variant_batches(
    raw: &[RecordBatch],
    time_range: Option<(i64, i64)>,
    out_schema: &SchemaRef,
    label_fields: &Fields,
    block_start: i64,
    block_end: i64,
) -> (Vec<RecordBatch>, usize, usize) {
    let mut out = Vec::with_capacity(raw.len());
    let mut chunks = 0usize;
    let mut samples = 0usize;

    for b in raw {
        let rows = b.num_rows();
        let samples_raw = b.column(3);
        let list_arr = samples_raw.as_list::<i32>();
        let src_off = list_arr.value_offsets();
        let inner = list_arr.values().as_struct();
        let ts_col = inner.column(0);
        let ts_is_i64 = matches!(ts_col.data_type(), DataType::Int64);
        let src_ts: &[i64] = if ts_is_i64 {
            ts_col.as_primitive::<Int64Type>().values()
        } else {
            ts_col.as_primitive::<TimestampMillisecondType>().values()
        };
        let src_val = inner.column(1).as_primitive::<Float64Type>().values();

        // When `time_range` is active and top-level `min_ts`/`max_ts` do not exist, we must
        // inspect the decoded `samples` timestamps to prune non-overlapping chunks.
        let keep_rows: Vec<usize> = match time_range {
            None => (0..rows).collect(),
            Some((q_start, q_end)) => (0..rows)
                .filter(|&r| {
                    let s = src_off[r] as usize;
                    let e = src_off[r + 1] as usize;
                    s < e && src_ts[s] <= q_end && src_ts[e - 1] >= q_start
                })
                .collect(),
        };
        if keep_rows.is_empty() {
            continue;
        }

        let kept = keep_rows.len();
        chunks += kept;

        let va = VariantArray::try_new(b.column(2).as_ref()).expect("unshredded variant");
        let metadata = va.metadata_column().as_binary_view();
        let val_blob = va.value_column().as_binary_view();

        let mut client_b = StringViewBuilder::with_capacity(kept);
        let mut cluster_b = StringViewBuilder::with_capacity(kept);
        let mut code_b = StringViewBuilder::with_capacity(kept);
        let mut handler_b = StringViewBuilder::with_capacity(kept);
        let mut instance_b = StringViewBuilder::with_capacity(kept);
        let mut job_b = StringViewBuilder::with_capacity(kept);
        let mut method_b = StringViewBuilder::with_capacity(kept);
        let mut namespace_b = StringViewBuilder::with_capacity(kept);
        let mut pod_b = StringViewBuilder::with_capacity(kept);
        let mut route_b = StringViewBuilder::with_capacity(kept);

        let mut vals = [
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ];

        for &r in &keep_rows {
            for v in &mut vals {
                v.clear();
            }
            if !val_blob.is_null(r)
                && let Ok(v) = Variant::try_new(metadata.value(r), val_blob.value(r))
                && let Some(obj) = v.as_object()
            {
                for (k, val) in obj.iter() {
                    if let Some(s) = val.as_string() {
                        match k {
                            "client" => vals[0].push_str(s),
                            "cluster" => vals[1].push_str(s),
                            "code" => vals[2].push_str(s),
                            "handler" => vals[3].push_str(s),
                            "instance" => vals[4].push_str(s),
                            "job" => vals[5].push_str(s),
                            "method" => vals[6].push_str(s),
                            "namespace" => vals[7].push_str(s),
                            "pod" => vals[8].push_str(s),
                            "route" => vals[9].push_str(s),
                            _ => {}
                        }
                    }
                }
            }
            client_b.append_value(&vals[0]);
            cluster_b.append_value(&vals[1]);
            code_b.append_value(&vals[2]);
            handler_b.append_value(&vals[3]);
            instance_b.append_value(&vals[4]);
            job_b.append_value(&vals[5]);
            method_b.append_value(&vals[6]);
            namespace_b.append_value(&vals[7]);
            pod_b.append_value(&vals[8]);
            route_b.append_value(&vals[9]);
        }

        let samples_col: ArrayRef = if kept == rows {
            samples += src_off[rows] as usize - src_off[0] as usize;
            if ts_is_i64 {
                // Zero-copy reinterpret raw `Int64` timestamps as Arrow `Timestamp(Millisecond)`.
                let ts_buf = ts_col.as_primitive::<Int64Type>().values().clone();
                let ts_arr = Arc::new(TimestampMillisecondArray::new(ts_buf, None)) as ArrayRef;
                let st = StructArray::try_new(
                    sample_struct_fields(),
                    vec![ts_arr, inner.column(1).clone()],
                    None,
                )
                .unwrap();
                Arc::new(
                    ListArray::try_new(
                        Arc::new(Field::new(
                            "item",
                            DataType::Struct(sample_struct_fields()),
                            false,
                        )),
                        list_arr.offsets().clone(),
                        Arc::new(st),
                        None,
                    )
                    .unwrap(),
                )
            } else {
                samples_raw.clone()
            }
        } else {
            let mut new_off = Vec::with_capacity(kept + 1);
            new_off.push(0i32);
            let mut flat_ts = Vec::new();
            let mut flat_val = Vec::new();
            for &r in &keep_rows {
                let s = src_off[r] as usize;
                let e = src_off[r + 1] as usize;
                flat_ts.extend_from_slice(&src_ts[s..e]);
                flat_val.extend_from_slice(&src_val[s..e]);
                new_off.push(flat_ts.len() as i32);
            }
            samples += flat_ts.len();
            let st = StructArray::try_new(
                sample_struct_fields(),
                vec![
                    Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
                    Arc::new(Float64Array::from(flat_val)) as ArrayRef,
                ],
                None,
            )
            .unwrap();
            Arc::new(
                ListArray::try_new(
                    Arc::new(Field::new(
                        "item",
                        DataType::Struct(sample_struct_fields()),
                        false,
                    )),
                    OffsetBuffer::new(ScalarBuffer::from(new_off)),
                    Arc::new(st),
                    None,
                )
                .unwrap(),
            )
        };

        let name_col: ArrayRef = if kept == rows {
            coalesce_non_null_utf8view(b.column(0).as_string_view())
        } else {
            let src = b.column(0).as_string_view();
            let mut nb = StringViewBuilder::with_capacity(kept);
            for &r in &keep_rows {
                nb.append_value(if src.is_null(r) { "" } else { src.value(r) });
            }
            Arc::new(nb.finish())
        };

        let sid_col: ArrayRef = if kept == rows {
            b.column(1).clone()
        } else {
            let src = b.column(1).as_primitive::<UInt64Type>();
            let mut sb = UInt64Builder::with_capacity(kept);
            for &r in &keep_rows {
                sb.append_value(src.value(r));
            }
            Arc::new(sb.finish())
        };

        let lcols: Vec<ArrayRef> = vec![
            name_col,
            Arc::new(client_b.finish()),
            Arc::new(cluster_b.finish()),
            Arc::new(code_b.finish()),
            Arc::new(handler_b.finish()),
            Arc::new(instance_b.finish()),
            Arc::new(job_b.finish()),
            Arc::new(method_b.finish()),
            Arc::new(namespace_b.finish()),
            Arc::new(pod_b.finish()),
            Arc::new(route_b.finish()),
        ];
        let labels_struct =
            Arc::new(StructArray::try_new(label_fields.clone(), lcols, None).unwrap()) as ArrayRef;
        let (bs, be) = build_block_cols(kept, block_start, block_end);
        out.push(
            RecordBatch::try_new(
                Arc::clone(out_schema),
                vec![labels_struct, samples_col, bs, be, sid_col],
            )
            .unwrap(),
        );
    }

    (out, chunks, samples)
}
